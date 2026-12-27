//! Audit log read and export endpoints.

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Query, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sf_core::{
    authz::{Permission, Principal},
    ids::{ComputerId, OrgId, ServiceAccountId, SessionId, UserId},
};
use sf_db::{
    ActivityEntity, AuditAction, AuditActor, AuditCursor, AuditEventRow, AuditFilter, GoalId,
    MinionId,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{AppState, auth::Auth, error::ApiError};

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;
const EXPORT_PAGE: u32 = 500;

#[derive(Debug, Default, Deserialize)]
pub(super) struct ActivityQuery {
    entity: Option<String>,
    include_agents: Option<bool>,
    limit: Option<u32>,
    cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct AuditQuery {
    actor: Option<String>,
    actor_kind: Option<String>,
    on_behalf_of: Option<String>,
    include_agents: Option<bool>,
    action: Option<String>,
    target: Option<String>,
    session: Option<String>,
    computer: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
    format: Option<String>,
}

#[derive(Serialize)]
pub(super) struct AuditResponse {
    events: Vec<AuditItem>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct AuditItem {
    id: i64,
    #[serde(with = "time::serde::rfc3339")]
    ts: OffsetDateTime,
    org_id: Option<OrgId>,
    actor: ActorItem,
    on_behalf_of: Option<Principal>,
    credential: Option<CredentialItem>,
    action: &'static str,
    target: String,
    detail: Value,
    ip: Option<String>,
    user_agent: Option<String>,
    session_id: Option<SessionId>,
    computer_id: Option<ComputerId>,
    chain_seq: Option<i64>,
    prev_hash: Option<String>,
    hash: Option<String>,
}

#[derive(Serialize)]
pub(super) struct VerifyResponse {
    events: i64,
    sealed: i64,
    unsealed: i64,
    first_break: Option<ChainBreakItem>,
}

#[derive(Serialize)]
pub(super) struct ChainBreakItem {
    id: i64,
    chain_seq: i64,
}

#[derive(Serialize)]
pub(super) struct HeadResponse {
    chain_seq: Option<i64>,
    hash: Option<String>,
}

#[derive(Serialize)]
struct ActorItem {
    kind: String,
    id: Option<String>,
    display: String,
}

#[derive(Serialize)]
struct CredentialItem {
    kind: &'static str,
    id: Option<String>,
}

fn item_from_row(row: AuditEventRow) -> AuditItem {
    let credential = row.credential.map(|credential| CredentialItem {
        kind: credential.kind(),
        id: credential.api_key_id().map(|id| id.to_string()),
    });
    AuditItem {
        id: row.id,
        ts: row.ts,
        org_id: row.org_id,
        actor: ActorItem {
            kind: row.actor_kind,
            id: row.actor_id,
            display: row.actor_display,
        },
        on_behalf_of: row.on_behalf_of,
        credential,
        action: row.action.as_str(),
        target: row.target,
        detail: row.detail,
        ip: row.ip,
        user_agent: row.user_agent,
        session_id: row.session_id,
        computer_id: row.computer_id,
        chain_seq: row.chain_seq,
        prev_hash: row.prev_hash.map(hex::encode),
        hash: row.hash.map(hex::encode),
    }
}

fn agent_specific_filter(query: &AuditQuery) -> bool {
    query.actor_kind.as_deref() == Some("agent")
        || query
            .on_behalf_of
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || query.actor.as_deref() == Some("agent")
        || query
            .action
            .as_deref()
            .is_some_and(|value| value == "agent" || value.starts_with("agent."))
        || query
            .session
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || query
            .computer
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || query
            .actor
            .as_deref()
            .is_some_and(|value| value.parse::<SessionId>().is_ok())
}

fn parse_query(
    query: &AuditQuery,
    default_include_agents: bool,
) -> Result<(AuditFilter, u32), ApiError> {
    let session = match query.session.as_deref() {
        Some(raw) => Some(
            raw.parse::<SessionId>()
                .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?,
        ),
        None => None,
    };
    let computer = match query.computer.as_deref() {
        Some(raw) => Some(
            raw.parse::<ComputerId>()
                .map_err(|_| ApiError::BadRequest("invalid computer id".to_owned()))?,
        ),
        None => None,
    };
    let since = match query.since.as_deref() {
        Some(raw) => Some(
            OffsetDateTime::parse(raw, &Rfc3339)
                .map_err(|_| ApiError::BadRequest("invalid since timestamp".to_owned()))?,
        ),
        None => None,
    };
    let until = match query.until.as_deref() {
        Some(raw) => Some(
            OffsetDateTime::parse(raw, &Rfc3339)
                .map_err(|_| ApiError::BadRequest("invalid until timestamp".to_owned()))?,
        ),
        None => None,
    };
    let cursor = match query.cursor.as_deref() {
        Some(raw) => Some(
            AuditCursor::parse(raw)
                .ok_or_else(|| ApiError::BadRequest("invalid cursor".to_owned()))?,
        ),
        None => None,
    };
    let limit = match query.limit {
        Some(0) => return Err(ApiError::BadRequest("limit must be positive".to_owned())),
        Some(limit) => limit.min(MAX_LIMIT),
        None => DEFAULT_LIMIT,
    };
    let include_agents = query
        .include_agents
        .unwrap_or(default_include_agents || agent_specific_filter(query));
    Ok((
        AuditFilter {
            actor: query.actor.clone().filter(|value| !value.is_empty()),
            actor_kind: query.actor_kind.clone().filter(|value| !value.is_empty()),
            on_behalf_of: query.on_behalf_of.clone().filter(|value| !value.is_empty()),
            include_agents,
            action: query.action.clone().filter(|value| !value.is_empty()),
            target: query.target.clone().filter(|value| !value.is_empty()),
            session,
            computer,
            since,
            until,
            cursor,
        },
        limit,
    ))
}

fn filters_detail(query: &AuditQuery) -> Value {
    serde_json::json!({
        "actor": query.actor,
        "actor_kind": query.actor_kind,
        "on_behalf_of": query.on_behalf_of,
        "include_agents": query.include_agents,
        "action": query.action,
        "target": query.target,
        "session": query.session,
        "computer": query.computer,
        "since": query.since,
        "until": query.until,
    })
}

async fn authorize(
    state: &AppState,
    auth: &Auth,
    action: AuditAction,
) -> Result<sf_core::ids::OrgId, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    if !auth.0.can(Permission::AuditView, None) {
        crate::audit::record_denied(
            &state.audit,
            Some(org),
            AuditActor::from_principal(auth.0.principal),
            action,
            &org.to_string(),
            &auth.audit_context(None, None),
            "audit.view",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    Ok(org)
}

/// Lists audit events for the caller's org, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<AuditResponse>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let org = authorize(&state, &auth, AuditAction::AuditRead).await?;
    let (filter, limit) = parse_query(&query, false)?;
    let page = state.audit.list(org, &filter, limit).await?;
    let count = page.events.len();
    crate::audit::record_now(
        &state.audit,
        Some(org),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::AuditRead,
        &org.to_string(),
        serde_json::json!({
            "filters": filters_detail(&query),
            "count": count,
        }),
        &auth.audit_context(None, None),
    )
    .await?;
    Ok(Json(AuditResponse {
        events: page.events.into_iter().map(item_from_row).collect(),
        next_cursor: page.next_cursor,
    }))
}

/// Verifies the caller's org audit hash chain.
pub(super) async fn verify(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<VerifyResponse>, ApiError> {
    let org = authorize(&state, &auth, AuditAction::AuditRead).await?;
    let result = state.audit.verify(org).await?;
    Ok(Json(VerifyResponse {
        events: result.events,
        sealed: result.sealed,
        unsealed: result.unsealed,
        first_break: result.first_break.map(|point| ChainBreakItem {
            id: point.id,
            chain_seq: point.chain_seq,
        }),
    }))
}

/// Returns the latest sealed audit chain position for the caller's org.
pub(super) async fn head(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<HeadResponse>, ApiError> {
    let org = authorize(&state, &auth, AuditAction::AuditRead).await?;
    let head = state.audit.head(org).await?;
    Ok(Json(HeadResponse {
        chain_seq: head.chain_seq,
        hash: head.hash,
    }))
}

/// Streams audit events for the caller's org as JSON Lines.
pub(super) async fn export(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    if let Some(format) = query.format.as_deref()
        && format != "jsonl"
    {
        return Err(ApiError::BadRequest("format must be jsonl".to_owned()));
    }
    let org = authorize(&state, &auth, AuditAction::AuditExported).await?;
    let (filter, _) = parse_query(&query, true)?;
    let first_page = state.audit.list(org, &filter, EXPORT_PAGE).await?;
    let first_text = encode_export_lines(first_page.events)?;
    let next_cursor = first_page
        .next_cursor
        .and_then(|raw| AuditCursor::parse(&raw));
    crate::audit::record_now(
        &state.audit,
        Some(org),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::AuditExported,
        &org.to_string(),
        serde_json::json!({
            "filters": filters_detail(&query),
            "format": "jsonl",
        }),
        &auth.audit_context(None, None),
    )
    .await?;
    if first_text.is_empty() && next_cursor.is_none() {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-ndjson")
            .body(Body::empty())
            .map_err(|error| ApiError::Internal(Box::new(error)));
    }
    let audit = state.audit.clone();
    let stream = futures::stream::unfold(
        Some((audit, org, filter, next_cursor, Some(first_text))),
        move |state| async move {
            let mut current = state?;
            loop {
                let (audit, org, mut filter, cursor, pending) = current;
                if let Some(text) = pending {
                    let next_state = cursor
                        .map(|cursor| (audit.clone(), org, filter.clone(), Some(cursor), None));
                    return Some((Ok(Bytes::from(text)), next_state));
                }
                let cursor = cursor?;
                filter.cursor = Some(cursor);
                match audit.list(org, &filter, EXPORT_PAGE).await {
                    Ok(page) => {
                        let text = match encode_export_lines(page.events) {
                            Ok(text) => text,
                            Err(error) => {
                                return Some((Err(std::io::Error::other(error)), None));
                            }
                        };
                        let next = page.next_cursor.and_then(|raw| AuditCursor::parse(&raw));
                        if text.is_empty() {
                            current = (audit, org, filter, next, None);
                            continue;
                        }
                        return Some((
                            Ok(Bytes::from(text)),
                            Some((audit, org, filter, next, None)),
                        ));
                    }
                    Err(error) => {
                        return Some((Err(std::io::Error::other(error)), None));
                    }
                }
            }
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from_stream(stream))
        .map_err(|error| ApiError::Internal(Box::new(error)))
}

enum ResolvedActivity {
    User(UserId),
    Minion {
        id: MinionId,
        service_account: ServiceAccountId,
    },
    Computer(ComputerId),
    Session(SessionId),
    Goal(GoalId),
}

impl ResolvedActivity {
    fn entity_string(&self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Minion { id, .. } => format!("minion:{id}"),
            Self::Computer(id) => format!("computer:{id}"),
            Self::Session(id) => format!("session:{id}"),
            Self::Goal(id) => format!("goal:{id}"),
        }
    }

    fn into_db(self) -> ActivityEntity {
        match self {
            Self::User(id) => ActivityEntity::User(id),
            Self::Minion {
                id,
                service_account,
            } => ActivityEntity::Minion {
                id,
                service_account,
            },
            Self::Computer(id) => ActivityEntity::Computer(id),
            Self::Session(id) => ActivityEntity::Session(id),
            Self::Goal(id) => ActivityEntity::Goal(id),
        }
    }
}

async fn resolve_activity(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    raw: Option<&str>,
) -> Result<ResolvedActivity, ApiError> {
    let raw = raw.ok_or(ApiError::NotFound)?;
    let (kind, raw_id) = raw.split_once(':').ok_or(ApiError::NotFound)?;
    match kind {
        "user" => {
            let user = raw_id.parse::<UserId>().map_err(|_| ApiError::NotFound)?;
            match state.org_store().get_member(org, user).await {
                Ok(_) => {}
                Err(sf_db::OrgError::NotFound) => return Err(ApiError::NotFound),
                Err(error) => return Err(error.into()),
            }
            let self_read = auth.0.principal == Principal::User(user);
            if !auth.0.can(Permission::MembersManage, None) && !self_read {
                return Err(ApiError::NotFound);
            }
            Ok(ResolvedActivity::User(user))
        }
        "minion" => {
            let id = raw_id.parse::<MinionId>().map_err(|_| ApiError::NotFound)?;
            let minion = state
                .minion_store()
                .get(org, id)
                .await?
                .ok_or(ApiError::NotFound)?;
            if !super::minions::can_edit_minion(state, auth, org, &minion).await? {
                return Err(ApiError::NotFound);
            }
            Ok(ResolvedActivity::Minion {
                id,
                service_account: minion.service_account_id,
            })
        }
        "computer" => {
            let id = raw_id
                .parse::<ComputerId>()
                .map_err(|_| ApiError::NotFound)?;
            let computer = state.computers.get(id).await?.ok_or(ApiError::NotFound)?;
            if computer.org_id != org
                || !auth
                    .0
                    .can(Permission::ComputersManage, Some(computer.project_id))
            {
                return Err(ApiError::NotFound);
            }
            Ok(ResolvedActivity::Computer(id))
        }
        "goal" => {
            let id = raw_id.parse::<GoalId>().map_err(|_| ApiError::NotFound)?;
            let goal = state
                .goal_store()
                .get(org, id)
                .await?
                .ok_or(ApiError::NotFound)?;
            let manage = auth
                .0
                .can(Permission::GoalsManageAll, Some(goal.project_id));
            let member = matches!(
                auth.0.principal,
                Principal::User(user) if goal.members.iter().any(|entry| entry.user == user)
            );
            if !manage && !member {
                return Err(ApiError::NotFound);
            }
            Ok(ResolvedActivity::Goal(id))
        }
        "session" => {
            let id = raw_id
                .parse::<SessionId>()
                .map_err(|_| ApiError::NotFound)?;
            let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
            if session.org_id != org {
                return Err(ApiError::NotFound);
            }
            let extras = state.sessions.extras(id).await?.unwrap_or_default();
            let view_all = auth
                .0
                .can(Permission::SessionsViewAll, Some(session.project_id));
            let view_own = auth
                .0
                .can(Permission::SessionsViewOwn, Some(session.project_id));
            let owned = session.created_by == auth.0.principal
                || matches!(
                    auth.0.principal,
                    Principal::User(user) if extras.requested_by == Some(user)
                );
            if !view_all && !(view_own && owned) {
                return Err(ApiError::NotFound);
            }
            Ok(ResolvedActivity::Session(id))
        }
        _ => Err(ApiError::NotFound),
    }
}

/// Reads events scoped to one entity for the caller's org, newest first.
pub(super) async fn activity(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<ActivityQuery>, QueryRejection>,
) -> Result<Json<AuditResponse>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let resolved = resolve_activity(&state, &auth, org, query.entity.as_deref()).await?;
    let limit = match query.limit {
        Some(0) => return Err(ApiError::BadRequest("limit must be positive".to_owned())),
        Some(limit) => limit.min(MAX_LIMIT),
        None => DEFAULT_LIMIT,
    };
    let cursor = match query.cursor.as_deref() {
        Some(raw) => Some(
            AuditCursor::parse(raw)
                .ok_or_else(|| ApiError::BadRequest("invalid cursor".to_owned()))?,
        ),
        None => None,
    };
    let include_agents = query.include_agents.unwrap_or(false);
    let entity_string = resolved.entity_string();
    let page = state
        .audit
        .list_activity(org, resolved.into_db(), include_agents, cursor, limit)
        .await?;
    let count = page.events.len();
    let actor = AuditActor::from_principal(auth.0.principal);
    if !state
        .audit
        .has_recent_activity_read(org, actor, &entity_string)
        .await?
    {
        crate::audit::record_now(
            &state.audit,
            Some(org),
            actor,
            AuditAction::AuditRead,
            &org.to_string(),
            serde_json::json!({
                "entity": entity_string,
                "count": count,
            }),
            &auth.audit_context(None, None),
        )
        .await?;
    }
    Ok(Json(AuditResponse {
        events: page.events.into_iter().map(item_from_row).collect(),
        next_cursor: page.next_cursor,
    }))
}

fn encode_export_lines(events: Vec<AuditEventRow>) -> Result<String, ApiError> {
    let mut text = String::new();
    for row in events {
        let line = serde_json::to_string(&item_from_row(row))
            .map_err(|error| ApiError::Internal(Box::new(error)))?;
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };

    use axum::http::{StatusCode, header};
    use futures::SinkExt;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_compute::fake::FakeBackend;
    use sf_core::{
        authz::Principal,
        compute::{ComputerState, StopMode},
        ids::{
            ApprovalId, ComputerId, GoalId, NodeId, OrgId, PoolId, ProviderId, RunId, SessionId,
            UserId,
        },
        session::{
            EventBody, NewSessionEvent, SessionStatus, StopReason, TokenUsage, ToolKind, ToolStatus,
        },
    };
    use sf_db::{
        ApiKeys, AuditAction, AuditActor, AuditContext, AuditCredential, Computers, Db,
        DigestTrigger, GithubAccountKind, MemoryDigestStore, ModelPriceRow, NewGithubApp,
        NewGithubInstallation, ProviderKind, Sessions, Tenancy, test_db,
    };
    use sf_proto::{
        GatewayApi, PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
        node::{Command, CommandOutcome},
    };
    use sqlx::Row;
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream,
        tungstenite::{Message as WsMessage, client::IntoClientRequest},
    };
    use uuid::Uuid;

    use super::*;
    use crate::{
        control::{
            ingest::ControlEvents,
            test_support::{
                IdentityFile, RunningNode, WAIT_TIMEOUT, spawn_node, test_spec, wait_until,
            },
        },
        github::{
            TEST_PRIVATE_KEY_PEM,
            fake::{FakeInstallation, FakePullRequestOutcome, FakeServer},
        },
        http::test_support::{RouteEnv, request, send_json, test_env},
        nodes::{NodeEvents, NodeRegistry, router as node_router},
    };

    const PASSWORD: &str = "correct-horse-battery";

    type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

    fn cli_context() -> AuditContext {
        AuditContext {
            credential: Some(AuditCredential::Cli),
            ..AuditContext::default()
        }
    }

    fn rfc3339_query(ts: time::OffsetDateTime) -> String {
        ts.format(&Rfc3339)
            .expect("formats timestamp")
            .replace('+', "%2B")
    }

    fn control_events(env: &AuditEnv) -> ControlEvents {
        ControlEvents::new(
            Computers::new(env.env.db.clone()),
            Sessions::new(env.env.db.clone()),
            Arc::clone(&env.env.state.events),
            Arc::clone(&env.env.state.bus),
            Duration::from_millis(200),
        )
    }

    fn unique_path(name: &str) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir()
            .join(format!(
                "sf-audit-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn recording_guest() -> sf_compute::fake::GuestHandler {
        Arc::new(move |_id, stream| {
            tokio::spawn(async move {
                let mut guest = GuestSide::new(stream);
                loop {
                    match guest.recv().await {
                        Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                            let _ = guest
                                .send(&GuestResponse::Hello {
                                    protocol_version: PROTOCOL_VERSION,
                                    agent_version: "test".to_owned(),
                                    goal_files: true,
                                })
                                .await;
                        }
                        Ok(Some(Incoming::Message(_) | Incoming::Data { .. })) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            });
        })
    }

    struct AuditEnv {
        env: RouteEnv,
        pool: PoolId,
        real_node_id: NodeId,
        recording_node_id: NodeId,
        api_addr: SocketAddr,
        servers: Vec<JoinHandle<()>>,
        _real_identity: IdentityFile,
        _recording_identity: IdentityFile,
        _real_node: RunningNode,
        _recording_node: RunningNode,
        client: reqwest::Client,
        instance_admin_user: UserId,
        instance_admin_key: String,
        provider_id: Option<ProviderId>,
        api_key_id: Option<sf_core::ids::ApiKeyId>,
        login_token: Option<String>,
        session_id: Option<SessionId>,
        computer_id: Option<ComputerId>,
    }

    impl Drop for AuditEnv {
        fn drop(&mut self) {
            for server in &self.servers {
                server.abort();
            }
        }
    }

    impl AuditEnv {
        async fn start() -> Option<Self> {
            let env = test_env().await?;
            let instance_admin_user = env
                .state
                .tenancy
                .create_user("instance-admin@example.com", "Instance Admin", true)
                .await
                .expect("creates instance admin");
            env.state
                .tenancy
                .bind_role(
                    env.org,
                    None,
                    Principal::User(instance_admin_user.id),
                    sf_core::authz::BuiltinRole::Owner,
                )
                .await
                .expect("binds instance admin");
            let (_, instance_admin_key) = ApiKeys::new(env.db.clone())
                .create(
                    env.org,
                    Principal::User(instance_admin_user.id),
                    "instance-admin",
                    None,
                    None,
                )
                .await
                .expect("creates instance admin key");
            let provider_id = env
                .state
                .providers
                .create(
                    Some(env.org),
                    "test",
                    ProviderKind::OpenAiCompatible,
                    Some("http://example.test/v1"),
                    "secret",
                )
                .await
                .expect("creates test provider");
            let price = ModelPriceRow {
                input_micros_per_mtok: 1_000_000,
                cached_input_micros_per_mtok: 0,
                output_micros_per_mtok: 2_000_000,
            };
            env.state
                .providers
                .replace_provider_prices(
                    provider_id,
                    ProviderKind::OpenAiCompatible,
                    &[("model".to_owned(), price), ("other".to_owned(), price)],
                )
                .await
                .expect("stores test prices");
            sqlx::query("ALTER TABLE audit_events DISABLE TRIGGER audit_events_append_only")
                .execute(env.db.pool())
                .await
                .expect("disables append-only trigger for test setup");
            sqlx::query(
                "DELETE FROM audit_events WHERE action = 'provider.created' AND target = $1",
            )
            .bind(provider_id.to_string())
            .execute(env.db.pool())
            .await
            .expect("removes seed provider audit event");
            sqlx::query("ALTER TABLE audit_events ENABLE TRIGGER audit_events_append_only")
                .execute(env.db.pool())
                .await
                .expect("re-enables append-only trigger");
            let pool = env
                .state
                .pools
                .create_pool(None, "default")
                .await
                .expect("creates pool");
            let join_token = env
                .state
                .pools
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let hub = env.state.hub.clone();
            let node_app = node_router(hub.clone());
            let node_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds node listener");
            let node_addr = node_listener.local_addr().expect("node address");
            let node_server = tokio::spawn(async move {
                let _ = axum::serve(node_listener, node_app).await;
            });
            let api_app = crate::http::router(env.state.clone());
            let api_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds api listener");
            let api_addr = api_listener.local_addr().expect("api address");
            let api_server = tokio::spawn(async move {
                let _ = axum::serve(
                    api_listener,
                    api_app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await;
            });
            let host = Arc::new(sf_guest::SessionHost::new());
            let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _ = sf_guest::serve(stream, host).await;
                });
            });
            let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
            let real_identity = IdentityFile::new("audit-real");
            let node_url = format!("ws://{node_addr}/v1/node/connect");
            let real_node = spawn_node(node_url.clone(), &real_identity, Some(join_token), backend);
            wait_until(
                || async {
                    env.state
                        .pools
                        .list()
                        .await
                        .expect("lists nodes")
                        .iter()
                        .any(|node| node.online && hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            let real_node_id = env
                .state
                .pools
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| node.online && hub.is_connected(node.node_id))
                .expect("online node")
                .node_id;
            let recording_token = env
                .state
                .pools
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let recording_backend = Arc::new(FakeBackend::new(
                FakeBackend::default_capabilities(),
                recording_guest(),
            ));
            let recording_identity = IdentityFile::new("audit-recording");
            let recording_node = spawn_node(
                node_url,
                &recording_identity,
                Some(recording_token),
                recording_backend,
            );
            wait_until(
                || async {
                    env.state
                        .pools
                        .list()
                        .await
                        .expect("lists nodes")
                        .iter()
                        .filter(|node| node.online && hub.is_connected(node.node_id))
                        .count()
                        >= 2
                },
                WAIT_TIMEOUT,
            )
            .await;
            let recording_node_id = env
                .state
                .pools
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| {
                    node.node_id != real_node_id && node.online && hub.is_connected(node.node_id)
                })
                .expect("recording node online")
                .node_id;
            Some(Self {
                env,
                pool,
                real_node_id,
                recording_node_id,
                api_addr,
                servers: vec![node_server, api_server],
                _real_identity: real_identity,
                _recording_identity: recording_identity,
                _real_node: real_node,
                _recording_node: recording_node,
                client: reqwest::Client::new(),
                instance_admin_user: instance_admin_user.id,
                instance_admin_key,
                provider_id: None,
                api_key_id: None,
                login_token: None,
                session_id: None,
                computer_id: None,
            })
        }

        async fn create_computer_row(&self) -> ComputerId {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&self.env.owner_key),
                Some(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            created["id"]
                .as_str()
                .expect("id is string")
                .parse()
                .expect("computer id parses")
        }

        async fn create_running_real_computer(&self) -> ComputerId {
            let id = self.create_computer_row().await;
            assert!(
                self.env
                    .state
                    .computers
                    .assign_node(id, self.real_node_id)
                    .await
                    .expect("assigns node")
            );
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.real_node_id,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: test_spec(),
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            self.env
                .state
                .computers
                .set_state(id, &ComputerState::Running)
                .await
                .expect("sets running");
            id
        }

        async fn create_stopped_real_computer(&self) -> ComputerId {
            let id = self.create_running_real_computer().await;
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.real_node_id,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Shutdown,
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("stop command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            self.env
                .state
                .computers
                .set_state(id, &ComputerState::Stopped)
                .await
                .expect("sets stopped");
            id
        }

        async fn create_agent_session(&self) -> (SessionId, ComputerId) {
            let session = self.create_recording_session().await;
            let row = self
                .env
                .state
                .sessions
                .get(session)
                .await
                .expect("loads session")
                .expect("session exists");
            (session, row.computer_id.expect("session has computer"))
        }

        async fn create_recording_session(&self) -> SessionId {
            let computer = self.create_computer_row().await;
            assert!(
                self.env
                    .state
                    .computers
                    .assign_node(computer, self.recording_node_id)
                    .await
                    .expect("assigns recording node")
            );
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.recording_node_id,
                    Command::CreateComputer {
                        computer_id: computer,
                        spec: test_spec(),
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            self.env
                .state
                .computers
                .set_state(computer, &ComputerState::Running)
                .await
                .expect("sets running");
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/sessions",
                Some(&self.env.owner_key),
                Some(&json!({
                    "model": "test/model",
                    "computer_id": computer.to_string(),
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            let session: SessionId = created["id"]
                .as_str()
                .expect("session id string")
                .parse()
                .expect("session id parses");
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.recording_node_id,
                    Command::StartSession {
                        computer_id: computer,
                        session_id: session,
                        agent: "opencode".to_owned(),
                        model: "test/model".to_owned(),
                        gateway_url: "http://gateway.test".to_owned(),
                        gateway_token: "token".to_owned(),
                        goal_file_token: None,
                        gateway_api: GatewayApi::default(),
                        cwd: "/workspace".to_owned(),
                        instructions: String::new(),
                        goal_tools: false,
                        memory_tools: false,
                        resume: false,
                        next_local_seq: 0,
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("start session command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            session
        }

        async fn connect_exec(&self, computer: ComputerId) -> WsClient {
            let url = format!("ws://{}/v1/computers/{computer}/exec", self.api_addr);
            let mut request = url.into_client_request().expect("request builds");
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {}", self.env.owner_key)
                    .parse()
                    .expect("header value parses"),
            );
            request.headers_mut().insert(
                header::USER_AGENT,
                "audit-test-agent".parse().expect("header value parses"),
            );
            let (client, response) = tokio_tungstenite::connect_async(request)
                .await
                .expect("websocket connects");
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
            client
        }

        async fn wait_for_target_action(&self, action: AuditAction, target: &str) {
            wait_until(
                || async {
                    let count: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM audit_events WHERE action = $1 AND target = $2",
                    )
                    .bind(action.as_str())
                    .bind(target)
                    .fetch_one(self.env.db.pool())
                    .await
                    .expect("counts audit events");
                    count > 0
                },
                WAIT_TIMEOUT,
            )
            .await;
        }

        async fn open_exec(&self, computer: ComputerId, argv: &[&str]) {
            let mut client = self.connect_exec(computer).await;
            client
                .send(WsMessage::Text(
                    json!({"type": "start", "argv": argv, "cwd": null, "tty": null})
                        .to_string()
                        .into(),
                ))
                .await
                .expect("start message sends");
            self.wait_for_target_action(AuditAction::ComputerExecOpened, &computer.to_string())
                .await;
            let _ = client.close(None).await;
        }

        async fn open_terminal(&self, computer: ComputerId, argv: &[&str]) {
            let mut client = self.connect_exec(computer).await;
            client
                .send(WsMessage::Text(
                    json!({
                        "type": "start",
                        "argv": argv,
                        "cwd": null,
                        "tty": {"cols": 80, "rows": 24},
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("start message sends");
            self.wait_for_target_action(AuditAction::ComputerTerminalOpened, &computer.to_string())
                .await;
            let _ = client.close(None).await;
        }

        async fn put_file(&self, computer: ComputerId, path: &str, body: &[u8]) -> StatusCode {
            self.client
                .put(format!(
                    "http://{}/v1/computers/{computer}/files/content?path={path}",
                    self.api_addr
                ))
                .bearer_auth(&self.env.owner_key)
                .body(body.to_vec())
                .send()
                .await
                .expect("put file sends")
                .status()
        }

        async fn get_file(&self, computer: ComputerId, path: &str) -> StatusCode {
            let response = self
                .client
                .get(format!(
                    "http://{}/v1/computers/{computer}/files/content?path={path}",
                    self.api_addr
                ))
                .bearer_auth(&self.env.owner_key)
                .send()
                .await
                .expect("get file sends");
            let status = response.status();
            let _ = response.bytes().await.expect("file body reads");
            status
        }

        async fn list_files(&self, computer: ComputerId, path: &str) -> StatusCode {
            self.client
                .get(format!(
                    "http://{}/v1/computers/{computer}/files?path={path}",
                    self.api_addr
                ))
                .bearer_auth(&self.env.owner_key)
                .send()
                .await
                .expect("list files sends")
                .status()
        }

        async fn delete_file(&self, computer: ComputerId, path: &str) -> StatusCode {
            self.client
                .delete(format!(
                    "http://{}/v1/computers/{computer}/files?path={path}",
                    self.api_addr
                ))
                .bearer_auth(&self.env.owner_key)
                .send()
                .await
                .expect("delete file sends")
                .status()
        }

        async fn create_secret_http(
            &self,
            owner: &str,
            name: &str,
            value: &str,
            hosts: &[&str],
        ) -> String {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                &format!("/v1/secrets?owner={owner}"),
                Some(&self.env.owner_key),
                Some(&json!({
                    "name": name,
                    "value": value,
                    "hosts": hosts,
                    "injection": {
                        "kind": "header",
                        "header": "authorization",
                        "prefix": "Bearer ",
                    },
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            created["id"].as_str().expect("secret id string").to_owned()
        }

        async fn create_running_row_on_real_node(&self) -> ComputerId {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&self.env.owner_key),
                Some(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1},
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            let id: ComputerId = created["id"]
                .as_str()
                .expect("computer id string")
                .parse()
                .expect("computer id parses");
            assert!(
                self.env
                    .state
                    .computers
                    .assign_node(id, self.real_node_id)
                    .await
                    .expect("assigns node")
            );
            self.env
                .state
                .computers
                .set_state(id, &ComputerState::Running)
                .await
                .expect("sets running");
            id
        }

        async fn create_private_goal(&self, name: &str) -> String {
            let (status, goal) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/goals",
                Some(&self.env.owner_key),
                Some(&json!({"name": name, "visibility": "private"})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {goal}");
            goal["id"].as_str().expect("goal id").to_owned()
        }

        async fn put_goal_file(&self, goal: &str, path: &str, body: &[u8]) {
            let response = self
                .client
                .put(format!(
                    "http://{}/v1/goals/{goal}/files/content?path={path}",
                    self.api_addr
                ))
                .bearer_auth(&self.env.owner_key)
                .body(body.to_vec())
                .send()
                .await
                .expect("put goal file sends");
            assert_eq!(response.status(), StatusCode::OK);
        }

        async fn create_provider_http(
            &self,
            name: &str,
            kind: &str,
            base_url: Option<&str>,
            api_key: &str,
        ) -> ProviderId {
            let mut body = json!({
                "name": name,
                "kind": kind,
                "api_key": api_key,
                "models": [{"model": "m1", "input": 1.0, "output": 2.0}],
            });
            if let Some(base_url) = base_url {
                body["base_url"] = json!(base_url);
            }
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/instance/providers",
                Some(&self.instance_admin_key),
                Some(&body),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            created["id"]
                .as_str()
                .expect("provider id string")
                .parse()
                .expect("provider id parses")
        }
    }

    struct ObservedAudit {
        actor_kind: String,
        actor_id: Option<String>,
        credential_kind: Option<String>,
        target: String,
        detail: Value,
        org_id: Option<Uuid>,
    }

    struct ExpectedAudit {
        actor: AuditActor,
        target: String,
        detail_keys: Vec<&'static str>,
        credential_kind: Option<&'static str>,
        org: Option<OrgId>,
    }

    async fn disable_audit_trigger(db: &Db) {
        sqlx::query("ALTER TABLE audit_events DISABLE TRIGGER audit_events_append_only")
            .execute(db.pool())
            .await
            .expect("disables audit append-only trigger in the test schema");
    }

    async fn count_action(db: &Db, action: AuditAction) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
            .bind(action.as_str())
            .fetch_one(db.pool())
            .await
            .expect("counts audit events")
    }

    async fn latest_event(db: &Db, action: AuditAction) -> Option<ObservedAudit> {
        let row = sqlx::query(
            "SELECT actor_kind, actor_user_id, actor_service_account_id, actor_session_id,
                    credential_kind, target, detail, org_id
             FROM audit_events
             WHERE action = $1
             ORDER BY id DESC
             LIMIT 1",
        )
        .bind(action.as_str())
        .fetch_optional(db.pool())
        .await
        .expect("queries audit events")?;
        let actor_kind: String = row.try_get("actor_kind").expect("actor_kind");
        let actor_user_id: Option<Uuid> = row.try_get("actor_user_id").expect("actor_user_id");
        let actor_service_account_id: Option<Uuid> = row
            .try_get("actor_service_account_id")
            .expect("actor_service_account_id");
        let actor_session_id: Option<Uuid> =
            row.try_get("actor_session_id").expect("actor_session_id");
        let actor_id = match actor_kind.as_str() {
            "user" => actor_user_id.map(|id| UserId::from_uuid(id).to_string()),
            "service_account" => actor_service_account_id
                .map(|id| sf_core::ids::ServiceAccountId::from_uuid(id).to_string()),
            "agent" => actor_session_id.map(|id| SessionId::from_uuid(id).to_string()),
            _ => None,
        };
        Some(ObservedAudit {
            actor_kind,
            actor_id,
            credential_kind: row.try_get("credential_kind").expect("credential_kind"),
            target: row.try_get("target").expect("target"),
            detail: row.try_get("detail").expect("detail"),
            org_id: row.try_get("org_id").expect("org_id"),
        })
    }

    fn assert_detail_keys(detail: &Value, expected: &[&str]) {
        let object = detail.as_object().expect("detail is an object");
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        actual.sort_unstable();
        let mut expected: Vec<&str> = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected, "detail was {detail}");
    }

    async fn link_audit_fake_github(env: &AuditEnv, fake: &FakeServer, installation_id: i64) {
        fake.fake.add_installation(FakeInstallation::org(
            installation_id,
            601,
            "acme-audit",
            None,
        ));
        sqlx::query("DELETE FROM github_installations")
            .execute(env.env.db.pool())
            .await
            .expect("clears installations");
        sqlx::query("DELETE FROM github_app")
            .execute(env.env.db.pool())
            .await
            .expect("clears app");
        env.env
            .state
            .github_store()
            .create_app_audited(
                NewGithubApp {
                    app_id: 9101,
                    slug: "audit-app".to_owned(),
                    client_id: "Iv1.audit".to_owned(),
                    bot_user_id: 9102,
                    web_url: fake.base_url.clone(),
                    api_url: format!("{}/api/v3", fake.base_url),
                    private_key: TEST_PRIVATE_KEY_PEM.to_owned(),
                    client_secret: "audit-client-secret".to_owned(),
                    webhook_secret: "audit-webhook-secret".to_owned(),
                    webhooks_enabled: false,
                    created_by: env.env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("creates audit app");
        env.env
            .state
            .github_store()
            .link_installation_audited(
                NewGithubInstallation {
                    installation_id,
                    org_id: env.env.org,
                    account_id: 601,
                    account_login: "acme-audit".to_owned(),
                    account_kind: GithubAccountKind::Organization,
                    suspended_at: None,
                    linked_by: env.env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("links audit installation");
    }

    async fn perform_action(env: &mut AuditEnv, action: AuditAction) -> (Db, ExpectedAudit) {
        let db = env.env.db.clone();
        let owner = env.env.owner_user;
        let instance_admin = env.instance_admin_user;
        let org = env.env.org;
        let cli = cli_context();
        let expected = |actor: AuditActor,
                        target: String,
                        detail_keys: Vec<&'static str>,
                        credential_kind: Option<&'static str>,
                        expected_org: Option<OrgId>| ExpectedAudit {
            actor,
            target,
            detail_keys,
            credential_kind,
            org: expected_org,
        };
        match action {
            AuditAction::AuthLogin => {
                env.env
                    .state
                    .tenancy
                    .set_password_audited("owner@example.com", PASSWORD, AuditActor::Cli, &cli)
                    .await
                    .expect("sets password");
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/auth/login",
                    None,
                    Some(&json!({"email": "owner@example.com", "password": PASSWORD})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                env.login_token = Some(body["token"].as_str().expect("token").to_owned());
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["org"],
                        Some("login_token"),
                        Some(org),
                    ),
                )
            }
            AuditAction::AuthLoginFailed => {
                let (status, _) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/auth/login",
                    None,
                    Some(&json!({"email": "owner@example.com", "password": "wrong-password"})),
                )
                .await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["outcome", "reason"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::AuthLogout => {
                let token = env
                    .login_token
                    .clone()
                    .expect("login token from previous case");
                let response = request(
                    &env.env.state,
                    "POST",
                    "/v1/auth/logout",
                    Some(&token),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec![],
                        Some("login_token"),
                        Some(org),
                    ),
                )
            }
            AuditAction::AuthPasswordSet => {
                env.env
                    .state
                    .tenancy
                    .set_password_audited(
                        "owner@example.com",
                        "another-long-password",
                        AuditActor::Cli,
                        &cli,
                    )
                    .await
                    .expect("sets password");
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        owner.to_string(),
                        vec!["email"],
                        Some("cli"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ApiKeyCreated => {
                let keys = ApiKeys::new(env.env.db.clone());
                let (id, _) = keys
                    .create_audited(
                        org,
                        Principal::User(owner),
                        "audit-key",
                        None,
                        None,
                        AuditActor::Cli,
                        &cli,
                    )
                    .await
                    .expect("creates api key");
                env.api_key_id = Some(id);
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        id.to_string(),
                        vec!["name", "owner_kind", "owner_id", "scopes", "expires_at"],
                        Some("cli"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ApiKeyRevoked => {
                let id = match env.api_key_id {
                    Some(id) => id,
                    None => {
                        let keys = ApiKeys::new(env.env.db.clone());
                        keys.create_audited(
                            org,
                            Principal::User(owner),
                            "audit-key-revoke",
                            None,
                            None,
                            AuditActor::Cli,
                            &cli,
                        )
                        .await
                        .expect("creates api key")
                        .0
                    }
                };
                ApiKeys::new(env.env.db.clone())
                    .revoke_audited(id, AuditActor::Cli, &cli)
                    .await
                    .expect("revokes api key");
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        id.to_string(),
                        vec!["name"],
                        Some("cli"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ProviderCreated => {
                let id = env
                    .create_provider_http("audit-provider", "openai", None, "sk-audit")
                    .await;
                env.provider_id = Some(id);
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        id.to_string(),
                        vec![
                            "name", "kind", "base_url", "enabled", "all_orgs", "models", "api_key",
                        ],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::ProviderUpdated => {
                let id = env.provider_id.expect("provider from previous case");
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/instance/providers/{id}"),
                    Some(&env.instance_admin_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        id.to_string(),
                        vec!["enabled"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::ProviderDeleted => {
                let id = env
                    .create_provider_http("audit-delete-provider", "openai", None, "sk-delete")
                    .await;
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/instance/providers/{id}"),
                    Some(&env.instance_admin_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        id.to_string(),
                        vec!["name", "kind"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::ProviderTested => {
                let id = env
                    .create_provider_http(
                        "audit-test-provider",
                        "openai-compatible",
                        Some("http://127.0.0.1:9/v1"),
                        "sk-test",
                    )
                    .await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/instance/providers/{id}/test"),
                    Some(&env.instance_admin_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                assert_eq!(body["ok"], false);
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        id.to_string(),
                        vec!["ok", "outcome"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::ProviderAccessUpdated => {
                let id = env.provider_id.expect("provider from previous case");
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    &format!("/v1/instance/providers/{id}/access"),
                    Some(&env.instance_admin_key),
                    Some(&json!({"all_orgs": false, "orgs": []})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        id.to_string(),
                        vec!["before", "after"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::PriceSet => {
                env.env
                    .state
                    .providers
                    .set_price_audited(
                        ProviderKind::OpenAi,
                        "audit-model",
                        ModelPriceRow {
                            input_micros_per_mtok: 1_000_000,
                            cached_input_micros_per_mtok: 100_000,
                            output_micros_per_mtok: 2_000_000,
                        },
                        AuditActor::Cli,
                        &cli,
                    )
                    .await
                    .expect("sets price");
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        "audit-model".to_owned(),
                        vec![
                            "kind",
                            "model",
                            "input_micros_per_mtok",
                            "cached_input_micros_per_mtok",
                            "output_micros_per_mtok",
                        ],
                        Some("cli"),
                        None,
                    ),
                )
            }
            AuditAction::SecretCreated => {
                let id = env
                    .create_secret_http(
                        "org",
                        "AUDIT_CREATED",
                        "MARKER-audit-created",
                        &["api.example.com"],
                    )
                    .await;
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["name", "owner_kind", "owner_id", "hosts", "injection"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SecretUpdated => {
                let id = env
                    .create_secret_http(
                        "org",
                        "AUDIT_UPDATED",
                        "MARKER-audit-updated",
                        &["api.example.com"],
                    )
                    .await;
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/secrets/{id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"hosts": ["other.example.com"]})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["changed"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SecretDeleted => {
                let id = env
                    .create_secret_http(
                        "org",
                        "AUDIT_DELETED",
                        "MARKER-audit-deleted",
                        &["api.example.com"],
                    )
                    .await;
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/secrets/{id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["name", "owner_kind", "owner_id"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SecretDelivered => {
                let id = env.create_running_row_on_real_node().await;
                assert!(
                    env.env
                        .state
                        .secret_delivery
                        .deliver_computer(id)
                        .await
                        .expect("delivers secrets")
                );
                (
                    db,
                    expected(
                        AuditActor::System,
                        id.to_string(),
                        vec!["computer_id", "secrets", "node_id"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::SecretUsed => {
                let secret_id = env
                    .create_secret_http(
                        "org",
                        "AUDIT_USED",
                        "MARKER-audit-used",
                        &["api.example.com"],
                    )
                    .await;
                let computer = env.create_running_row_on_real_node().await;
                let uses = vec![sf_proto::node::SecretUse {
                    name: "AUDIT_USED".to_owned(),
                    host: "api.example.com".to_owned(),
                    count: 2,
                }];
                env.env
                    .state
                    .hub
                    .events()
                    .secrets_used(env.real_node_id, computer, uses)
                    .await;
                (
                    db,
                    expected(
                        AuditActor::System,
                        secret_id,
                        vec!["computer_id", "session_id", "name", "host", "count"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::CreditGranted => {
                env.env
                    .state
                    .tenancy
                    .add_credit_audited(org, 1_000_000, AuditActor::Cli, &cli)
                    .await
                    .expect("adds credit");
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        org.to_string(),
                        vec!["delta_micros", "before_micros", "after_micros"],
                        Some("cli"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SessionCreated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/sessions",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "model": "test/model",
                        "max_cost_micros": 250_000,
                        "title": "Audit session",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                let id: SessionId = body["id"]
                    .as_str()
                    .expect("session id")
                    .parse()
                    .expect("session id parses");
                env.session_id = Some(id);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec![
                            "model",
                            "computer_id",
                            "spend_cap_micros",
                            "existing_computer",
                            "manifest_requested_sha256",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SessionEnvironmentChanged => {
                let session = env.create_recording_session().await;
                env.env
                    .state
                    .sessions
                    .resolve_manifest(
                        session,
                        json!({"node_id": "nod_first", "kernel_sha256": "aaa"}),
                    )
                    .await
                    .expect("resolves manifest first");
                env.env
                    .state
                    .sessions
                    .resolve_manifest(
                        session,
                        json!({"node_id": "nod_second", "kernel_sha256": "bbb"}),
                    )
                    .await
                    .expect("resolves manifest second");
                (
                    db,
                    expected(
                        AuditActor::System,
                        session.to_string(),
                        vec!["keys"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::SessionCancelled => {
                let session = env.create_recording_session().await;
                let response = request(
                    &env.env.state,
                    "POST",
                    &format!("/v1/sessions/{session}/cancel"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        session.to_string(),
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::SessionEnded => {
                let session = env.session_id.expect("session from previous case");
                assert!(
                    env.env
                        .state
                        .sessions
                        .set_status_ended(session, SessionStatus::Completed, Some("finished"))
                        .await
                        .expect("ends session")
                );
                (
                    db,
                    expected(
                        AuditActor::System,
                        session.to_string(),
                        vec!["status", "reason"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::ApprovalDecided => {
                let session = env.create_recording_session().await;
                let approval = ApprovalId::new();
                env.env
                    .state
                    .sessions
                    .record_approval(session, approval, "approve push")
                    .await
                    .expect("records approval");
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/sessions/{session}/approvals/{approval}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"allowed": true})),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        approval.to_string(),
                        vec!["allowed", "decision"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::AgentRunStarted => {
                let (session, computer) = env.create_agent_session().await;
                env.env
                    .state
                    .events
                    .append(
                        session,
                        vec![NewSessionEvent {
                            run_id: Some(RunId::new()),
                            ts: time::OffsetDateTime::now_utc(),
                            body: EventBody::RunStarted,
                        }],
                    )
                    .await
                    .expect("appends run started");
                (
                    db,
                    expected(
                        AuditActor::Agent(session),
                        computer.to_string(),
                        vec!["run_id", "seq"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::AgentRunEnded => {
                let (session, computer) = env.create_agent_session().await;
                let run_id = RunId::new();
                let now = time::OffsetDateTime::now_utc();
                env.env
                    .state
                    .events
                    .append(
                        session,
                        vec![
                            NewSessionEvent {
                                run_id: Some(run_id),
                                ts: now,
                                body: EventBody::RunStarted,
                            },
                            NewSessionEvent {
                                run_id: None,
                                ts: now,
                                body: EventBody::ModelUsage {
                                    model: "test/model".to_owned(),
                                    usage: TokenUsage {
                                        input_tokens: 10,
                                        cached_input_tokens: 2,
                                        output_tokens: 5,
                                        cost_micros: 100,
                                    },
                                },
                            },
                            NewSessionEvent {
                                run_id: Some(run_id),
                                ts: now,
                                body: EventBody::RunCompleted {
                                    stop_reason: StopReason::EndTurn,
                                },
                            },
                        ],
                    )
                    .await
                    .expect("appends run completion");
                (
                    db,
                    expected(
                        AuditActor::Agent(session),
                        computer.to_string(),
                        vec![
                            "run_id",
                            "seq",
                            "stop_reason",
                            "cost_micros",
                            "input_tokens",
                            "cached_input_tokens",
                            "output_tokens",
                        ],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::AgentToolCall => {
                let (session, computer) = env.create_agent_session().await;
                env.env
                    .state
                    .events
                    .append(
                        session,
                        vec![NewSessionEvent {
                            run_id: Some(RunId::new()),
                            ts: time::OffsetDateTime::now_utc(),
                            body: EventBody::ToolCall {
                                tool_call_id: "call-audit".to_owned(),
                                title: "echo hi".to_owned(),
                                kind: ToolKind::Execute,
                                status: ToolStatus::Completed,
                                output: Some("hi".to_owned()),
                                output_blob: None,
                            },
                        }],
                    )
                    .await
                    .expect("appends tool call");
                (
                    db,
                    expected(
                        AuditActor::Agent(session),
                        computer.to_string(),
                        vec!["tool_call_id", "kind", "title", "status", "seq", "run_id"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerCreated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/computers",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1},
                        "env": {"AUDIT_NAME": "value"},
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                let id: ComputerId = body["id"]
                    .as_str()
                    .expect("computer id")
                    .parse()
                    .expect("computer id parses");
                env.computer_id = Some(id);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec![
                            "image",
                            "resources",
                            "lifetime",
                            "egress_default",
                            "allow_hosts_count",
                            "deny_hosts_count",
                            "env_names",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerStarted => {
                let id = env.create_stopped_real_computer().await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/computers/{id}/start"),
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerResumed => {
                let id = env.create_running_real_computer().await;
                let outcome = env
                    .env
                    .state
                    .hub
                    .send_command(
                        env.real_node_id,
                        Command::StopComputer {
                            computer_id: id,
                            mode: StopMode::Suspend,
                        },
                        WAIT_TIMEOUT,
                    )
                    .await
                    .expect("suspend command completes");
                assert_eq!(outcome, CommandOutcome::Ok);
                wait_until(
                    || async {
                        env.env
                            .state
                            .computers
                            .get(id)
                            .await
                            .expect("gets computer")
                            .is_some_and(|row| row.state == ComputerState::Suspended)
                    },
                    WAIT_TIMEOUT,
                )
                .await;
                env.env
                    .state
                    .orchestrator
                    .ensure_running(id, crate::control::WakeTrigger::GoalAgentStart)
                    .await
                    .expect("wakes computer");
                (
                    db,
                    expected(
                        AuditActor::System,
                        id.to_string(),
                        vec!["duration_ms", "trigger"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerSuspended => {
                let id = env.create_running_real_computer().await;
                assert!(
                    env.env
                        .state
                        .computers
                        .set_suspended(id, json!({"idle_secs": 60, "duration_ms": 5}),)
                        .await
                        .expect("marks suspended")
                );
                (
                    db,
                    expected(
                        AuditActor::System,
                        id.to_string(),
                        vec!["idle_secs", "duration_ms"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerStopped => {
                let id = env.create_running_real_computer().await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/computers/{id}/stop"),
                    Some(&env.env.owner_key),
                    Some(&json!({"mode": "shutdown"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["mode"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerDeleted => {
                let id = env.create_running_real_computer().await;
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/computers/{id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerFailed => {
                let id = env.computer_id.expect("computer from previous case");
                assert!(
                    env.env
                        .state
                        .computers
                        .set_state(
                            id,
                            &ComputerState::Failed {
                                reason: "audit failure".to_owned(),
                            },
                        )
                        .await
                        .expect("sets failed")
                );
                (
                    db,
                    expected(
                        AuditActor::System,
                        id.to_string(),
                        vec!["reason"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerExecOpened => {
                let id = env.create_running_real_computer().await;
                env.open_exec(id, &["echo", "hello"]).await;
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["argv"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerTerminalOpened => {
                let id = env.create_running_real_computer().await;
                env.open_terminal(id, &["bash", "-l"]).await;
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["argv"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerFileRead => {
                let id = env.create_running_real_computer().await;
                let path = unique_path("read");
                assert_eq!(env.put_file(id, &path, b"read me").await, StatusCode::OK);
                assert_eq!(env.get_file(id, &path).await, StatusCode::OK);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["path", "size"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerFileWritten => {
                let id = env.create_running_real_computer().await;
                let path = unique_path("write");
                assert_eq!(env.put_file(id, &path, b"write me").await, StatusCode::OK);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["path", "size"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerFileDeleted => {
                let id = env.create_running_real_computer().await;
                let path = unique_path("delete");
                assert_eq!(env.put_file(id, &path, b"delete me").await, StatusCode::OK);
                assert_eq!(env.delete_file(id, &path).await, StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["path"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ComputerFilesListed => {
                let id = env.create_running_real_computer().await;
                assert_eq!(env.list_files(id, "/tmp").await, StatusCode::OK);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["path"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::NodeJoinTokenCreated => {
                crate::app::create_join_token(
                    &env.env.db,
                    "default",
                    None,
                    time::Duration::hours(1),
                )
                .await
                .expect("creates join token");
                (
                    db,
                    expected(
                        AuditActor::Cli,
                        env.pool.to_string(),
                        vec!["pool_id", "org_id", "ttl_seconds"],
                        Some("cli"),
                        None,
                    ),
                )
            }
            AuditAction::NodeRegistered => {
                control_events(env)
                    .node_registered(env.real_node_id, env.pool, "audit-1.0")
                    .await;
                (
                    db,
                    expected(
                        AuditActor::System,
                        env.real_node_id.to_string(),
                        vec!["pool_id", "agent_version"],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::NodeConnected => {
                control_events(env).node_connected(env.real_node_id).await;
                (
                    db,
                    expected(
                        AuditActor::System,
                        env.real_node_id.to_string(),
                        vec![],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::NodeDisconnected => {
                control_events(env)
                    .node_disconnected(env.real_node_id)
                    .await;
                (
                    db,
                    expected(
                        AuditActor::System,
                        env.real_node_id.to_string(),
                        vec![],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::NodeComputersReconciled => {
                control_events(env)
                    .reconcile_node(env.real_node_id, Vec::new(), &[])
                    .await;
                (
                    db,
                    expected(
                        AuditActor::System,
                        env.real_node_id.to_string(),
                        vec!["reported", "failed", "destroyed", "updated"],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::InstanceBootstrapped => {
                let fresh = test_db().await.expect("fresh test database");
                crate::app::bootstrap(&fresh, "admin@example.com", "acme", "web")
                    .await
                    .expect("bootstraps");
                let org = Tenancy::new(fresh.clone())
                    .get_org_by_slug("acme")
                    .await
                    .expect("reads org")
                    .expect("org exists")
                    .id;
                (
                    fresh,
                    expected(
                        AuditActor::Cli,
                        org.to_string(),
                        vec!["admin_email", "org", "project"],
                        Some("cli"),
                        Some(org),
                    ),
                )
            }
            AuditAction::AuditRead => {
                let response = request(
                    &env.env.state,
                    "GET",
                    "/v1/audit?action=provider.created&limit=10",
                    Some(&env.env.owner_key),
                    None,
                    &[("user-agent", "audit-reader")],
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                let _ = response
                    .into_body()
                    .collect()
                    .await
                    .expect("body collects")
                    .to_bytes();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["filters", "count"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::AuditExported => {
                let response = request(
                    &env.env.state,
                    "GET",
                    "/v1/audit/export?format=jsonl&action=provider.created",
                    Some(&env.env.owner_key),
                    None,
                    &[("user-agent", "audit-exporter")],
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                let _ = response
                    .into_body()
                    .collect()
                    .await
                    .expect("body collects")
                    .to_bytes();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["filters", "format"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemberInvited => {
                let (status, invite) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/invites",
                    Some(&env.env.owner_key),
                    Some(&json!({"email": "audit-invited@example.com", "role": "viewer"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {invite}");
                let invite_id = invite["id"].as_str().expect("invite id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        invite_id,
                        vec!["email", "role"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemberInviteRevoked => {
                let (status, invite) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/invites",
                    Some(&env.env.owner_key),
                    Some(&json!({"email": "audit-revoked@example.com", "role": "member"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {invite}");
                let invite_id = invite["id"].as_str().expect("invite id").to_owned();
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/invites/{invite_id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        invite_id,
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemberJoined => {
                let (status, invite) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/invites",
                    Some(&env.env.owner_key),
                    Some(&json!({"email": "audit-joined@example.com", "role": "member"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {invite}");
                let token = invite["token"].as_str().expect("invite token");
                let (status, accepted) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/invites/accept",
                    None,
                    Some(&json!({
                        "token": token,
                        "display_name": "Audit Joined",
                        "password": PASSWORD,
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {accepted}");
                let user_id = accepted["user"]["id"].as_str().expect("user id").to_owned();
                let actor_id = user_id.parse::<UserId>().expect("user id parses");
                (
                    db,
                    expected(
                        AuditActor::User(actor_id),
                        user_id,
                        vec!["invite", "role"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::MemberRoleChanged => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/members/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    Some(&json!({"role": "admin"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        env.env.member_user.to_string(),
                        vec!["previous", "role"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemberRemoved => {
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/members/{}", env.env.viewer_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        env.env.viewer_user.to_string(),
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::TeamCreated => {
                let (status, team) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/teams",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-create"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {team}");
                let team_id = team["id"].as_str().expect("team id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        team_id,
                        vec!["name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::TeamRenamed => {
                let (status, team) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/teams",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-rename"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {team}");
                let team_id = team["id"].as_str().expect("team id").to_owned();
                let (status, renamed) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/teams/{team_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-rename-2"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {renamed}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        team_id,
                        vec!["name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::TeamDeleted => {
                let (status, team) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/teams",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-delete"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {team}");
                let team_id = team["id"].as_str().expect("team id").to_owned();
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/teams/{team_id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        team_id,
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::TeamMemberAdded => {
                let (status, team) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/teams",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-add"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {team}");
                let team_id = team["id"].as_str().expect("team id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!("/v1/teams/{team_id}/members/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        team_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::TeamMemberRemoved => {
                let (status, team) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/teams",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-team-remove"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {team}");
                let team_id = team["id"].as_str().expect("team id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!("/v1/teams/{team_id}/members/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/teams/{team_id}/members/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        team_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::RoleBindingSet => {
                let (status, binding) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/role-bindings",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "subject": {"kind": "user", "id": env.env.member_user.to_string()},
                        "scope": {"kind": "project", "id": env.env.project.to_string()},
                        "role": "viewer",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {binding}");
                let binding_id = binding["id"].as_str().expect("binding id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        binding_id,
                        vec!["role", "scope", "subject"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::RoleBindingRemoved => {
                let (status, binding) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/role-bindings",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "subject": {"kind": "user", "id": env.env.member_user.to_string()},
                        "scope": {"kind": "project", "id": env.env.project.to_string()},
                        "role": "viewer",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {binding}");
                let binding_id = binding["id"].as_str().expect("binding id").to_owned();
                let (status, body) = send_json(
                    &env.env.state,
                    "DELETE",
                    "/v1/role-bindings",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "subject": {"kind": "user", "id": env.env.member_user.to_string()},
                        "scope": {"kind": "project", "id": env.env.project.to_string()},
                        "role": "viewer",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        binding_id,
                        vec!["role", "scope", "subject"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ServiceAccountCreated => {
                let (status, account) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/service-accounts",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-bot-create"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {account}");
                let account_id = account["id"].as_str().expect("account id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        account_id,
                        vec!["name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ServiceAccountUpdated => {
                let (status, account) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/service-accounts",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-bot-update"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {account}");
                let account_id = account["id"].as_str().expect("account id").to_owned();
                let (status, updated) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/service-accounts/{account_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-bot-update-2"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {updated}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        account_id,
                        vec!["name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ServiceAccountDeleted => {
                let (status, account) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/service-accounts",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-bot-delete"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {account}");
                let account_id = account["id"].as_str().expect("account id").to_owned();
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/service-accounts/{account_id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        account_id,
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ProjectCreated => {
                let (status, project) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects",
                    Some(&env.env.owner_key),
                    Some(&json!({"slug": "audit-project", "name": "Audit Project"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {project}");
                let project_id = project["id"].as_str().expect("project id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        project_id,
                        vec!["slug", "name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ProjectRenamed => {
                let (status, project) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects",
                    Some(&env.env.owner_key),
                    Some(&json!({"slug": "audit-rename", "name": "Audit Rename"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {project}");
                let project_id = project["id"].as_str().expect("project id").to_owned();
                let (status, renamed) = send_json(
                    &env.env.state,
                    "PATCH",
                    "/v1/projects/audit-rename",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit Rename 2"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {renamed}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        project_id,
                        vec!["slug", "name"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ProjectArchived => {
                let (status, project) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects",
                    Some(&env.env.owner_key),
                    Some(&json!({"slug": "audit-archive", "name": "Audit Archive"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {project}");
                let project_id = project["id"].as_str().expect("project id").to_owned();
                let (status, archived) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/audit-archive/archive",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {archived}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        project_id,
                        vec!["slug"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionCreated => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-create"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec![
                            "name",
                            "description",
                            "default_model",
                            "computer",
                            "locked",
                            "service_account_id",
                            "creator_access",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionUpdated => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-update"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let (status, updated) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/minions/{minion_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"default_model": "test/model"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {updated}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec!["changed", "before", "after"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionDeleted => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-delete"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/minions/{minion_id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec![],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionAccessGranted => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-grant"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!(
                        "/v1/minions/{minion_id}/access/user/{}",
                        env.env.member_user
                    ),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec!["subject_kind", "subject_id"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionAccessRevoked => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-revoke"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!(
                        "/v1/minions/{minion_id}/access/user/{}",
                        env.env.member_user
                    ),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!(
                        "/v1/minions/{minion_id}/access/user/{}",
                        env.env.member_user
                    ),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec!["subject_kind", "subject_id"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionEditorAdded => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-editor-add"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!("/v1/minions/{minion_id}/editors/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MinionEditorRemoved => {
                let (status, minion) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/minions",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "audit-minion-editor-remove"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {minion}");
                let minion_id = minion["id"].as_str().expect("minion id").to_owned();
                let response = request(
                    &env.env.state,
                    "PUT",
                    &format!("/v1/minions/{minion_id}/editors/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/minions/{minion_id}/editors/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        minion_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalCreated => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal", "visibility": "private"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec![
                            "name",
                            "visibility",
                            "minion_id",
                            "image",
                            "orchestrator_model",
                            "default_placement",
                            "max_agents",
                            "max_cost_micros",
                            "max_run_cost_micros",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalUpdated => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal update", "visibility": "private"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, updated) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/goals/{goal_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal updated"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {updated}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["changed", "before", "after"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalMemberAdded => {
                let minion: String = sqlx::query_scalar(
                    "SELECT 'mnn_' || replace(id::text, '-', '')
                     FROM minions
                     WHERE org_id = $1 AND is_default",
                )
                .bind(org.as_uuid())
                .fetch_one(env.env.db.pool())
                .await
                .expect("reads default minion");
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "name": "Audit goal member add",
                        "visibility": "shared",
                        "minion": minion,
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, added) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/members"),
                    Some(&env.env.owner_key),
                    Some(&json!({"user": env.env.member_user.to_string()})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {added}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalMemberRemoved => {
                let minion: String = sqlx::query_scalar(
                    "SELECT 'mnn_' || replace(id::text, '-', '')
                     FROM minions
                     WHERE org_id = $1 AND is_default",
                )
                .bind(org.as_uuid())
                .fetch_one(env.env.db.pool())
                .await
                .expect("reads default minion");
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "name": "Audit goal member remove",
                        "visibility": "shared",
                        "minion": minion,
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, added) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/members"),
                    Some(&env.env.owner_key),
                    Some(&json!({"user": env.env.member_user.to_string()})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {added}");
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/goals/{goal_id}/members/{}", env.env.member_user),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["user"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalTaskCreated => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal task create", "visibility": "private"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, task) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/tasks"),
                    Some(&env.env.owner_key),
                    Some(&json!({"title": "Audit task"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {task}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["task_id", "number", "title"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalTaskUpdated => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal task update", "visibility": "private"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, task) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/tasks"),
                    Some(&env.env.owner_key),
                    Some(&json!({"title": "Audit task update"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {task}");
                let (status, updated) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/goals/{goal_id}/tasks/1"),
                    Some(&env.env.owner_key),
                    Some(&json!({"result": "done"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {updated}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["task_id", "number", "changed"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalAgentStarted => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({"name": "Audit goal agent", "visibility": "private"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, agent) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/agents"),
                    Some(&env.env.owner_key),
                    Some(&json!({"model": "test/model"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {agent}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["session_id", "model", "placement", "task_number"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalFileWritten => {
                let goal_id = env.create_private_goal("Audit goal file write").await;
                env.put_goal_file(&goal_id, "/note.txt", b"hello").await;
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["path", "size", "version"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalFileDeleted => {
                let goal_id = env.create_private_goal("Audit goal file delete").await;
                env.put_goal_file(&goal_id, "/note.txt", b"hello").await;
                let response = env
                    .client
                    .delete(format!(
                        "http://{}/v1/goals/{goal_id}/files?path=/note.txt",
                        env.api_addr
                    ))
                    .bearer_auth(&env.env.owner_key)
                    .send()
                    .await
                    .expect("delete goal file sends");
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["path"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalFileRenamed => {
                let goal_id = env.create_private_goal("Audit goal file rename").await;
                env.put_goal_file(&goal_id, "/note.txt", b"hello").await;
                let response = env
                    .client
                    .post(format!(
                        "http://{}/v1/goals/{goal_id}/files/rename",
                        env.api_addr
                    ))
                    .bearer_auth(&env.env.owner_key)
                    .json(&json!({"from": "/note.txt", "to": "/renamed.txt"}))
                    .send()
                    .await
                    .expect("rename goal file sends");
                assert_eq!(response.status(), StatusCode::OK);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["from", "to"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalFileDownloaded => {
                let goal_id = env.create_private_goal("Audit goal file download").await;
                env.put_goal_file(&goal_id, "/note.txt", b"hello").await;
                let response = env
                    .client
                    .get(format!(
                        "http://{}/v1/goals/{goal_id}/files/content?path=/note.txt",
                        env.api_addr
                    ))
                    .bearer_auth(&env.env.owner_key)
                    .send()
                    .await
                    .expect("download goal file sends");
                assert_eq!(response.status(), StatusCode::OK);
                let _ = response.bytes().await.expect("download body");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["path", "size"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubAppCreated => {
                env.env
                    .state
                    .github_store()
                    .create_app_audited(
                        sf_db::NewGithubApp {
                            app_id: 9001,
                            slug: "audit-app".to_owned(),
                            client_id: "Iv1.audit".to_owned(),
                            bot_user_id: 9002,
                            web_url: "https://github.com".to_owned(),
                            api_url: "https://api.github.com".to_owned(),
                            private_key: "-----BEGIN RSA PRIVATE KEY-----\naudit\n-----END RSA PRIVATE KEY-----".to_owned(),
                            client_secret: "audit-client-secret".to_owned(),
                            webhook_secret: "audit-webhook-secret".to_owned(),
                            webhooks_enabled: false,
                            created_by: owner,
                        },
                        AuditActor::User(owner),
                        &AuditContext::default(),
                    )
                    .await
                    .expect("creates github app");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        "9001".to_owned(),
                        vec!["app_id", "slug", "web_url", "api_url"],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::GithubAppRemoved => {
                env.env
                    .state
                    .github_store()
                    .remove_app_audited(AuditActor::User(owner), &AuditContext::default())
                    .await
                    .expect("removes github app");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        "9001".to_owned(),
                        vec!["app_id", "slug"],
                        None,
                        None,
                    ),
                )
            }
            AuditAction::GithubInstallationLinked => {
                env.env
                    .state
                    .github_store()
                    .link_installation_audited(
                        sf_db::NewGithubInstallation {
                            installation_id: 207,
                            org_id: org,
                            account_id: 42,
                            account_login: "acme-org".to_owned(),
                            account_kind: sf_db::GithubAccountKind::Organization,
                            suspended_at: None,
                            linked_by: owner,
                        },
                        AuditActor::User(owner),
                        &AuditContext::default(),
                    )
                    .await
                    .expect("links github installation");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        "207".to_owned(),
                        vec!["org_id", "account_id", "account_login", "account_kind"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubInstallationUnlinked => {
                env.env
                    .state
                    .github_store()
                    .unlink_installation_audited(
                        org,
                        AuditActor::User(owner),
                        &AuditContext::default(),
                    )
                    .await
                    .expect("unlinks github installation");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        "207".to_owned(),
                        vec!["account_id", "account_login", "account_kind"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubLinkRefused => {
                crate::audit::record_now(
                    &env.env.state.audit,
                    Some(org),
                    AuditActor::User(owner),
                    AuditAction::GithubLinkRefused,
                    &org.to_string(),
                    json!({
                        "reason": "not_org_admin",
                        "org_id": org.to_string(),
                        "installation_id": 207,
                    }),
                    &AuditContext::default(),
                )
                .await
                .expect("records refused link");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["reason", "org_id", "installation_id"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubProtectedPathsUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/github/protected-paths",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "rules": [{"pattern": "docs/**", "allow_additions": false}],
                        "on_match": "deny",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["rules", "on_match", "is_default"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalMessagePosted => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "name": "Audit goal message",
                        "visibility": "private",
                        "orchestrator_model": "test/model",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, posted) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/messages"),
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "audit message"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {posted}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["author", "length"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalOrchestratorStarted => {
                let (status, goal) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/projects/web/goals",
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "name": "Audit goal orchestrator",
                        "visibility": "private",
                        "orchestrator_model": "test/model",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {goal}");
                let goal_id = goal["id"].as_str().expect("goal id").to_owned();
                let (status, posted) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/messages"),
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "start orchestrator"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {posted}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["session_id", "model"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubTokenIssued => {
                let fake = FakeServer::start().await;
                fake.fake
                    .add_installation(FakeInstallation::org(7101, 601, "acme-audit", None));
                sqlx::query("DELETE FROM github_installations")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears installations");
                sqlx::query("DELETE FROM github_app")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears app");
                env.env
                    .state
                    .github_store()
                    .create_app_audited(
                        NewGithubApp {
                            app_id: 9101,
                            slug: "audit-app".to_owned(),
                            client_id: "Iv1.audit".to_owned(),
                            bot_user_id: 9102,
                            web_url: "https://github.com".to_owned(),
                            api_url: format!("{}/api/v3", fake.base_url),
                            private_key: TEST_PRIVATE_KEY_PEM.to_owned(),
                            client_secret: "audit-client-secret".to_owned(),
                            webhook_secret: "audit-webhook-secret".to_owned(),
                            webhooks_enabled: false,
                            created_by: owner,
                        },
                        AuditActor::User(owner),
                        &AuditContext::default(),
                    )
                    .await
                    .expect("creates token test app");
                env.env
                    .state
                    .github_store()
                    .link_installation_audited(
                        NewGithubInstallation {
                            installation_id: 7101,
                            org_id: org,
                            account_id: 601,
                            account_login: "acme-audit".to_owned(),
                            account_kind: GithubAccountKind::Organization,
                            suspended_at: None,
                            linked_by: owner,
                        },
                        AuditActor::User(owner),
                        &AuditContext::default(),
                    )
                    .await
                    .expect("links token test installation");
                fake.fake.set_token_responses(vec![(
                    "ghs-audit-token-marker".to_owned(),
                    "2026-12-17T01:00:00Z".to_owned(),
                )]);
                let (status, body) = send_json(
                    &env.env.state,
                    "GET",
                    "/v1/github/repositories",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::System,
                        "7101".to_owned(),
                        vec!["installation_id", "permissions", "expires_at"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::PullRequestOpened => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7201).await;
                fake.fake
                    .add_repository("acme/audit-repo", 901, "main", &["feature"]);
                let goal_id = env.create_private_goal("Audit pull request").await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/pull-requests"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "repository": "acme/audit-repo",
                        "head": "feature",
                        "title": "Audit PR",
                        "body": "Body",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec![
                            "pull_request_id",
                            "repository",
                            "number",
                            "head",
                            "base",
                            "task",
                            "url",
                            "existing",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PullRequestOpenRefused => {
                sqlx::query("DELETE FROM github_installations")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears installations");
                sqlx::query("DELETE FROM github_app")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears app");
                let goal_id = env.create_private_goal("Audit refused pull request").await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/pull-requests"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "repository": "acme/audit-repo",
                        "head": "feature",
                        "title": "Audit PR",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CONFLICT, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["reason", "repository", "head", "task"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PullRequestProtectedPathsHit => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7204).await;
                fake.fake
                    .add_repository("acme/audit-repo", 904, "main", &["feature"]);
                fake.fake.set_compare_files(
                    "acme/audit-repo",
                    "main",
                    "feature",
                    vec![json!({
                        "filename": ".github/workflows/ci.yml",
                        "status": "modified",
                        "additions": 2,
                        "deletions": 1,
                    })],
                );
                let (status, reset) = send_json(
                    &env.env.state,
                    "DELETE",
                    "/v1/github/protected-paths",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {reset}");
                let goal_id = env.create_private_goal("Audit protected hit").await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/pull-requests"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "repository": "acme/audit-repo",
                        "head": "feature",
                        "title": "Protected PR",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                assert_eq!(body["draft"], true);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec![
                            "repository",
                            "head",
                            "base",
                            "head_sha",
                            "on_match",
                            "outcome",
                            "task",
                            "files",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PullRequestOutcomeUnknown => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7202).await;
                fake.fake
                    .add_repository("acme/audit-repo", 902, "main", &["feature"]);
                fake.fake
                    .queue_pull_request_outcome(FakePullRequestOutcome::ServerErrorAfterCreate);
                let goal_id = env.create_private_goal("Audit unknown pull request").await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/pull-requests"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "repository": "acme/audit-repo",
                        "head": "feature",
                        "title": "Audit PR",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                assert_eq!(body["state"], "unknown");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec![
                            "pull_request_id",
                            "request_id",
                            "repository",
                            "head",
                            "task",
                            "error",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PullRequestReconciled => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7203).await;
                fake.fake
                    .add_repository("acme/audit-repo", 903, "main", &["feature"]);
                fake.fake
                    .queue_pull_request_outcome(FakePullRequestOutcome::ServerErrorAfterCreate);
                let goal_id = env
                    .create_private_goal("Audit reconciled pull request")
                    .await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/pull-requests"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "repository": "acme/audit-repo",
                        "head": "feature",
                        "title": "Audit PR",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                assert_eq!(body["state"], "unknown");
                let poller = crate::github::pull_requests::PullRequestPoller::new(
                    env.env.state.github_store(),
                    sf_db::GoalPullRequestStore::new(env.env.db.clone()),
                    env.env.state.audit.clone(),
                );
                poller.poll_once().await.expect("reconciles");
                (
                    db,
                    expected(
                        AuditActor::System,
                        goal_id,
                        vec![
                            "pull_request_id",
                            "request_id",
                            "repository",
                            "number",
                            "task",
                            "outcome",
                        ],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalScheduleCreated => {
                let goal_id = env.create_private_goal("Audit created schedule").await;
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit schedule",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec![
                            "schedule_id",
                            "title",
                            "cron",
                            "github",
                            "created_via",
                            "webhook_enabled",
                        ],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalScheduleUpdated => {
                let goal_id = env.create_private_goal("Audit updated schedule").await;
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit schedule",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id = created["id"].as_str().expect("schedule id");
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/goals/{goal_id}/schedules/{schedule_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"title": "Updated audit schedule"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["schedule_id", "changed", "github", "webhook_enabled"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalScheduleWebhookRotated => {
                let goal_id = env
                    .create_private_goal("Audit rotated schedule webhook")
                    .await;
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit schedule",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                        "webhook": true,
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id = created["id"].as_str().expect("schedule id");
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules/{schedule_id}/webhook/rotate"),
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["schedule_id"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalScheduleDeleted => {
                let goal_id = env.create_private_goal("Audit deleted schedule").await;
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit schedule",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id = created["id"].as_str().expect("schedule id");
                let response = request(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/goals/{goal_id}/schedules/{schedule_id}"),
                    Some(&env.env.owner_key),
                    None,
                    &[],
                )
                .await;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["schedule_id"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalScheduleDisabled => {
                let goal_id = env.create_private_goal("Audit disabled schedule").await;
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit schedule",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id = created["id"].as_str().expect("schedule id");
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/goals/{goal_id}/schedules/{schedule_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["schedule_id", "reason"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalRunStarted => {
                let goal_id = env.create_private_goal("Audit run started").await;
                let goal_uuid: GoalId = goal_id.parse().expect("goal id");
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit run",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id: sf_db::ScheduleId = created["id"]
                    .as_str()
                    .expect("schedule id")
                    .parse()
                    .expect("schedule id parses");
                let session = env
                    .env
                    .create_session(
                        env.env.org,
                        env.env.project,
                        env.env.owner_user,
                        "Audit orchestrator",
                    )
                    .await;
                sqlx::query(
                    "UPDATE sessions
                     SET goal_id = $2, goal_role = 'orchestrator', status = 'idle'
                     WHERE id = $1",
                )
                .bind(session.id.as_uuid())
                .bind(goal_uuid.as_uuid())
                .execute(env.env.db.pool())
                .await
                .expect("marks orchestrator");
                let attempt = sf_db::GoalScheduleStore::new(env.env.db.clone())
                    .fire_at(
                        env.env.org,
                        goal_uuid,
                        schedule_id,
                        sf_db::ScheduleTrigger::Manual,
                        None,
                        None,
                        OffsetDateTime::now_utc(),
                        None,
                        None,
                    )
                    .await
                    .expect("fires schedule");
                assert!(matches!(
                    attempt,
                    sf_db::goal_schedules::ScheduleFireAttempt::Fired(_)
                ));
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["run_id", "number", "schedule_id", "trigger"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GoalRunEnded => {
                let goal_id = env.create_private_goal("Audit run ended").await;
                let goal_uuid: GoalId = goal_id.parse().expect("goal id");
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    &format!("/v1/goals/{goal_id}/schedules"),
                    Some(&env.env.owner_key),
                    Some(&json!({
                        "title": "Audit run",
                        "cron": "0 9 * * 1-5",
                        "prompt": "Check CI",
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let schedule_id: sf_db::ScheduleId = created["id"]
                    .as_str()
                    .expect("schedule id")
                    .parse()
                    .expect("schedule id parses");
                let session = env
                    .env
                    .create_session(
                        env.env.org,
                        env.env.project,
                        env.env.owner_user,
                        "Audit orchestrator",
                    )
                    .await;
                sqlx::query(
                    "UPDATE sessions
                     SET goal_id = $2, goal_role = 'orchestrator', status = 'idle'
                     WHERE id = $1",
                )
                .bind(session.id.as_uuid())
                .bind(goal_uuid.as_uuid())
                .execute(env.env.db.pool())
                .await
                .expect("marks orchestrator");
                let attempt = sf_db::GoalScheduleStore::new(env.env.db.clone())
                    .fire_at(
                        env.env.org,
                        goal_uuid,
                        schedule_id,
                        sf_db::ScheduleTrigger::Manual,
                        None,
                        None,
                        OffsetDateTime::now_utc(),
                        None,
                        None,
                    )
                    .await
                    .expect("fires schedule");
                assert!(matches!(
                    attempt,
                    sf_db::goal_schedules::ScheduleFireAttempt::Fired(_)
                ));
                let (status, updated) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/goals/{goal_id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"status": "done"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {updated}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        goal_id,
                        vec!["run_id", "number", "status", "cost_micros"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubIssueCreated => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7301).await;
                fake.fake
                    .add_repository("acme/audit-repo", 903, "main", &["feature"]);
                let goal_id_text = env.create_private_goal("Audit issue created").await;
                let goal_id: GoalId = goal_id_text.parse().expect("goal id parses");
                let session = env
                    .env
                    .create_session(
                        env.env.org,
                        env.env.project,
                        env.env.owner_user,
                        "Issue audit",
                    )
                    .await;
                crate::github::issues::create_issue(
                    &env.env.state,
                    env.env.org,
                    goal_id,
                    crate::github::issues::CreateIssueInput {
                        repository: "acme/audit-repo".to_owned(),
                        title: "Audit issue".to_owned(),
                        body: Some("Body".to_owned()),
                        labels: Vec::new(),
                    },
                    session.id,
                    None,
                    AuditActor::Agent(session.id),
                    &AuditContext::default(),
                )
                .await
                .expect("creates issue");
                (
                    db,
                    expected(
                        AuditActor::Agent(session.id),
                        goal_id_text,
                        vec!["repository", "number", "url", "goal"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubIssueCommented => {
                let fake = FakeServer::start().await;
                link_audit_fake_github(env, &fake, 7302).await;
                fake.fake
                    .add_repository("acme/audit-repo", 904, "main", &["feature"]);
                let goal_id_text = env.create_private_goal("Audit issue commented").await;
                let goal_id: GoalId = goal_id_text.parse().expect("goal id parses");
                let session = env
                    .env
                    .create_session(
                        env.env.org,
                        env.env.project,
                        env.env.owner_user,
                        "Issue audit",
                    )
                    .await;
                let issue = crate::github::issues::create_issue(
                    &env.env.state,
                    env.env.org,
                    goal_id,
                    crate::github::issues::CreateIssueInput {
                        repository: "acme/audit-repo".to_owned(),
                        title: "Audit issue".to_owned(),
                        body: None,
                        labels: Vec::new(),
                    },
                    session.id,
                    None,
                    AuditActor::Agent(session.id),
                    &AuditContext::default(),
                )
                .await
                .expect("creates issue");
                crate::github::issues::comment_on_issue(
                    &env.env.state,
                    env.env.org,
                    goal_id,
                    crate::github::issues::CommentIssueInput {
                        repository: "acme/audit-repo".to_owned(),
                        number: issue.number,
                        body: "Audit comment".to_owned(),
                    },
                    session.id,
                    None,
                    AuditActor::Agent(session.id),
                    &AuditContext::default(),
                )
                .await
                .expect("comments on issue");
                (
                    db,
                    expected(
                        AuditActor::Agent(session.id),
                        goal_id_text,
                        vec!["repository", "number", "url", "goal"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::GithubIssueRefused => {
                sqlx::query("DELETE FROM github_installations")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears installations");
                sqlx::query("DELETE FROM github_app")
                    .execute(env.env.db.pool())
                    .await
                    .expect("clears app");
                let goal_id_text = env.create_private_goal("Audit issue refused").await;
                let goal_id: GoalId = goal_id_text.parse().expect("goal id parses");
                let session = env
                    .env
                    .create_session(
                        env.env.org,
                        env.env.project,
                        env.env.owner_user,
                        "Issue audit",
                    )
                    .await;
                let error = crate::github::issues::create_issue(
                    &env.env.state,
                    env.env.org,
                    goal_id,
                    crate::github::issues::CreateIssueInput {
                        repository: "acme/audit-repo".to_owned(),
                        title: "Audit issue".to_owned(),
                        body: None,
                        labels: Vec::new(),
                    },
                    session.id,
                    None,
                    AuditActor::Agent(session.id),
                    &AuditContext::default(),
                )
                .await
                .expect_err("refuses without installation");
                assert!(matches!(
                    error,
                    crate::github::issues::IssueError::Refused {
                        reason: "no_installation",
                        ..
                    }
                ));
                (
                    db,
                    expected(
                        AuditActor::Agent(session.id),
                        goal_id_text,
                        vec!["reason", "repository"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoryCreated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/memories",
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "Audit created memory"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                let id = body["id"].as_str().expect("memory id").to_owned();
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["memory_id", "scope"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoryUpdated => {
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/memories",
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "Audit updated memory before"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let id = created["id"].as_str().expect("memory id").to_owned();
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/memories/{id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "Audit updated memory after"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["memory_id", "scope"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoryDeleted => {
                let (status, created) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/memories",
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "Audit deleted memory"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {created}");
                let id = created["id"].as_str().expect("memory id").to_owned();
                let (status, body) = send_json(
                    &env.env.state,
                    "DELETE",
                    &format!("/v1/memories/{id}"),
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id,
                        vec!["memory_id", "scope"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesExported => {
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/memories",
                    Some(&env.env.owner_key),
                    Some(&json!({"text": "Audit exported memory"})),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                let (status, body) = send_json(
                    &env.env.state,
                    "GET",
                    "/v1/memories/export",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["scope", "count"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesDeletedAll => {
                let (status, body) = send_json(
                    &env.env.state,
                    "DELETE",
                    "/v1/memories",
                    Some(&env.env.owner_key),
                    Some(&json!({"confirm": "delete all"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["scope", "count"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesOrganisationSettingUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/organisation/memories/settings",
                    Some(&env.env.owner_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["enabled"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesDigestSettingUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/organisation/memories/digest",
                    Some(&env.env.owner_key),
                    Some(&json!({"enabled": true, "model": "test/model"})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["enabled", "model"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesDigestRunStarted => {
                sqlx::query(
                    "UPDATE orgs
                     SET memories_enabled = true, memories_digest_enabled = true,
                         memories_digest_model = 'test/model'
                     WHERE id = $1",
                )
                .bind(org.as_uuid())
                .execute(env.env.db.pool())
                .await
                .expect("enables digest");
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/organisation/memories/digest/run",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        org.to_string(),
                        vec!["run_id", "trigger"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::MemoriesDigestPublished => {
                sqlx::query(
                    "UPDATE orgs
                     SET memories_enabled = true, memories_digest_enabled = true,
                         memories_digest_model = 'test/model'
                     WHERE id = $1",
                )
                .bind(org.as_uuid())
                .execute(env.env.db.pool())
                .await
                .expect("enables digest");
                let store = MemoryDigestStore::new(env.env.db.clone());
                let now = time::OffsetDateTime::now_utc();
                let run = store
                    .start_run_audited(
                        org,
                        DigestTrigger::Manual,
                        now,
                        true,
                        AuditActor::System,
                        &AuditContext::default(),
                    )
                    .await
                    .expect("starts run")
                    .expect("run created");
                let session = env
                    .env
                    .create_session(org, env.env.project, owner, "Digest audit")
                    .await;
                store
                    .attach_session(run.id, session.id)
                    .await
                    .expect("attaches session");
                store
                    .publish_audited(
                        org,
                        run.id,
                        session.id,
                        &["Digest audit entry".to_owned()],
                        AuditActor::Agent(session.id),
                        &AuditContext::default(),
                        now,
                    )
                    .await
                    .expect("publishes digest");
                (
                    db,
                    expected(
                        AuditActor::Agent(session.id),
                        org.to_string(),
                        vec!["run_id", "count"],
                        None,
                        Some(org),
                    ),
                )
            }
            AuditAction::InstanceMemoriesUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/instance/memories",
                    Some(&env.instance_admin_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        "instance".to_owned(),
                        vec!["enabled"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::InstanceVoiceUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/instance/voice",
                    Some(&env.instance_admin_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        "instance".to_owned(),
                        vec!["enabled"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
            AuditAction::PersonalNodeJoinTokenCreated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "POST",
                    "/v1/me/personal-node/join-token",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["pool_id", "ttl_seconds"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PersonalNodePreferenceUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/me/personal-node",
                    Some(&env.env.owner_key),
                    Some(&json!({"preferred": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["pool_id", "preferred"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::PersonalNodeRemoved => {
                let (status, body) = send_json(
                    &env.env.state,
                    "DELETE",
                    "/v1/me/personal-node",
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        owner.to_string(),
                        vec!["pool_id", "nodes_removed"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::InstancePersonalNodesUpdated => {
                let (status, body) = send_json(
                    &env.env.state,
                    "PUT",
                    "/v1/instance/personal-nodes",
                    Some(&env.instance_admin_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(instance_admin),
                        "instance".to_owned(),
                        vec!["enabled"],
                        Some("api_key"),
                        None,
                    ),
                )
            }
        }
    }

    #[tokio::test]
    async fn every_audited_action_records_one_expected_event() {
        let Some(mut env) = AuditEnv::start().await else {
            return;
        };
        let mut seen = std::collections::BTreeSet::new();
        for action in AuditAction::ALL {
            let bootstrap = *action == AuditAction::InstanceBootstrapped;
            let before = if bootstrap {
                0
            } else {
                count_action(&env.env.db, *action).await
            };
            let (db, expected) = perform_action(&mut env, *action).await;
            let after = count_action(&db, *action).await;
            assert_eq!(after, before + 1, "action {action} count");
            assert!(seen.insert(*action));
            let row = latest_event(&db, *action)
                .await
                .expect("audit event exists");
            match expected.actor {
                AuditActor::User(id) => {
                    let expected_id = id.to_string();
                    assert_eq!(row.actor_kind, "user", "actor kind for {action}");
                    assert_eq!(
                        row.actor_id.as_deref(),
                        Some(expected_id.as_str()),
                        "actor id for {action}"
                    );
                }
                AuditActor::ServiceAccount(id) => {
                    let expected_id = id.to_string();
                    assert_eq!(row.actor_kind, "service_account", "actor kind for {action}");
                    assert_eq!(
                        row.actor_id.as_deref(),
                        Some(expected_id.as_str()),
                        "actor id for {action}"
                    );
                }
                AuditActor::Agent(id) => {
                    let expected_id = id.to_string();
                    assert_eq!(row.actor_kind, "agent", "actor kind for {action}");
                    assert_eq!(
                        row.actor_id.as_deref(),
                        Some(expected_id.as_str()),
                        "actor id for {action}"
                    );
                }
                AuditActor::System => {
                    assert_eq!(row.actor_kind, "system", "actor kind for {action}");
                    assert_eq!(row.actor_id, None, "actor id for {action}");
                }
                AuditActor::Cli => {
                    assert_eq!(row.actor_kind, "cli", "actor kind for {action}");
                    assert_eq!(row.actor_id, None, "actor id for {action}");
                }
            }
            assert_eq!(row.target, expected.target, "target for {action}");
            assert_detail_keys(&row.detail, &expected.detail_keys);
            assert_eq!(
                row.credential_kind.as_deref(),
                expected.credential_kind,
                "credential for {action}"
            );
            assert_eq!(
                row.org_id,
                expected.org.map(|id| id.as_uuid()),
                "org for {action}"
            );
        }
        assert_eq!(seen.len(), AuditAction::ALL.len());
    }

    #[tokio::test]
    async fn goal_agent_session_gets_requested_manifest_with_goal_fields() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let (status, goal) = send_json(
            &env.env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.env.owner_key),
            Some(&json!({"name": "Manifest goal", "visibility": "private"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {goal}");
        let goal_id = goal["id"].as_str().expect("goal id").to_owned();
        let (status, agent) = send_json(
            &env.env.state,
            "POST",
            &format!("/v1/goals/{goal_id}/agents"),
            Some(&env.env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {agent}");
        let session_id = agent["id"].as_str().expect("session id");
        let (status, manifest) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/sessions/{session_id}/manifest"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {manifest}");
        assert_eq!(manifest["requested"]["goal_id"], goal_id);
        assert_eq!(manifest["requested"]["goal_role"], "agent");
        assert_eq!(manifest["requested"]["model"], "test/model");
        assert!(manifest["resolved"].is_null());
    }

    #[tokio::test]
    async fn audit_verify_and_head_report_chain_state() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        env.create_provider_http("verify-provider", "openai", None, "sk-verify")
            .await;
        env.create_secret_http(
            "org",
            "VERIFY_SECRET",
            "MARKER-verify-secret",
            &["api.example.com"],
        )
        .await;
        let (status, verify) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/verify",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {verify}");
        assert!(verify["events"].as_i64().is_some_and(|value| value > 0));
        assert_eq!(verify["sealed"], 0);
        assert_eq!(verify["unsealed"], verify["events"]);
        assert!(verify["first_break"].is_null());
        let (status, head) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/head",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(head["chain_seq"].is_null());
        assert!(head["hash"].is_null());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut sealed_total = 0;
        loop {
            sealed_total += env
                .env
                .state
                .audit
                .seal_pending()
                .await
                .expect("seals pending events");
            let unsealed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_events WHERE org_id = $1 AND chain_seq IS NULL",
            )
            .bind(env.env.org.as_uuid())
            .fetch_one(env.env.db.pool())
            .await
            .expect("counts unsealed events");
            if unsealed == 0 {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(sealed_total > 0);
        let (status, verify) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/verify",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {verify}");
        assert!(verify["first_break"].is_null());
        assert_eq!(verify["unsealed"], 0);
        assert_eq!(verify["sealed"], verify["events"]);
        let (status, head) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/head",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head["chain_seq"], verify["sealed"]);
        assert!(head["hash"].as_str().is_some_and(|value| value.len() == 64));
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/verify",
            Some(&env.env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn audit_detail_never_contains_secrets_and_exec_argv_is_truncated() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let provider_marker = "sk-MARKER-provider-secret-7f3a";
        let password_marker = "pw-MARKER-password-secret-7f3a";
        let stdin_marker = "stdin-MARKER-secret-7f3a";
        let file_marker = "file-MARKER-contents-7f3a";
        let prompt_marker = "prompt-MARKER-text-7f3a";
        let long_argument = "a".repeat(5000);
        env.create_provider_http("marker-provider", "openai", None, provider_marker)
            .await;
        env.env
            .state
            .tenancy
            .set_password_audited(
                "owner@example.com",
                password_marker,
                AuditActor::Cli,
                &cli_context(),
            )
            .await
            .expect("sets marker password");
        let computer = env.create_running_real_computer().await;
        let mut client = env.connect_exec(computer).await;
        client
            .send(WsMessage::Text(
                json!({
                    "type": "start",
                    "argv": ["cat", long_argument],
                    "cwd": null,
                    "tty": null,
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("start message sends");
        client
            .send(WsMessage::Binary(stdin_marker.as_bytes().to_vec().into()))
            .await
            .expect("stdin sends");
        env.wait_for_target_action(AuditAction::ComputerExecOpened, &computer.to_string())
            .await;
        let _ = client.close(None).await;
        let path = unique_path("marker");
        assert_eq!(
            env.put_file(computer, &path, file_marker.as_bytes()).await,
            StatusCode::OK
        );
        let (status, body) = send_json(
            &env.env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.env.owner_key),
            Some(&json!({
                "model": "test/model",
                "prompt": prompt_marker,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.env.db.pool())
                .await
                .expect("reads audit rows");
        for row in &rows {
            for marker in [
                provider_marker,
                password_marker,
                stdin_marker,
                file_marker,
                prompt_marker,
            ] {
                assert!(!row.contains(marker), "audit row leaked marker: {row}");
            }
            assert!(!row.contains(&long_argument));
        }
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'computer.exec_opened' AND target = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(computer.to_string())
        .fetch_one(env.env.db.pool())
        .await
        .expect("reads exec audit");
        let argv = detail["argv"].as_array().expect("argv array");
        let long = argv[1].as_str().expect("long argument");
        assert_eq!(long.chars().count(), 200);
        let actions: Vec<String> = sqlx::query_scalar("SELECT DISTINCT action FROM audit_events")
            .fetch_all(env.env.db.pool())
            .await
            .expect("reads actions");
        for action in [
            "provider.created",
            "auth.password_set",
            "computer.exec_opened",
            "computer.file_written",
            "session.created",
        ] {
            assert!(actions.iter().any(|value| value == action), "{action}");
        }
    }

    #[tokio::test]
    async fn failed_changes_leave_no_audit_event() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let before = count_action(&env.env.db, AuditAction::ProviderCreated).await;
        let _ = env
            .create_provider_http("duplicate-provider", "openai", None, "sk-one")
            .await;
        let (status, _) = send_json(
            &env.env.state,
            "POST",
            "/v1/instance/providers",
            Some(&env.instance_admin_key),
            Some(&json!({
                "name": "duplicate-provider",
                "kind": "openai",
                "api_key": "sk-two",
                "models": [{"model": "m1", "input": 1.0, "output": 2.0}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            count_action(&env.env.db, AuditAction::ProviderCreated).await,
            before + 1
        );
        let password_before = count_action(&env.env.db, AuditAction::AuthPasswordSet).await;
        assert!(
            env.env
                .state
                .tenancy
                .set_password_audited(
                    "nobody@example.com",
                    "long-enough-password",
                    AuditActor::Cli,
                    &cli_context(),
                )
                .await
                .is_err()
        );
        assert_eq!(
            count_action(&env.env.db, AuditAction::AuthPasswordSet).await,
            password_before
        );
        let credit_before = count_action(&env.env.db, AuditAction::CreditGranted).await;
        assert!(
            env.env
                .state
                .tenancy
                .add_credit_audited(OrgId::new(), 100, AuditActor::Cli, &cli_context(),)
                .await
                .is_err()
        );
        assert_eq!(
            count_action(&env.env.db, AuditAction::CreditGranted).await,
            credit_before
        );
    }

    #[tokio::test]
    async fn denied_and_failed_actions_are_recorded() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let (status, _) = send_json(
            &env.env.state,
            "POST",
            "/v1/minions",
            Some(&env.env.member_key),
            Some(&json!({"name": "denied-minion"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied = latest_event(&env.env.db, AuditAction::MinionCreated)
            .await
            .expect("denied event");
        assert_eq!(denied.actor_kind, "user");
        assert_eq!(denied.actor_id, Some(env.env.member_user.to_string()));
        assert_eq!(denied.target, env.env.org.to_string());
        assert_eq!(denied.detail["outcome"], "denied");
        assert_eq!(denied.credential_kind.as_deref(), Some("api_key"));
        let (status, _) = send_json(
            &env.env.state,
            "POST",
            "/v1/instance/providers",
            Some(&env.env.member_key),
            Some(&json!({
                "name": "denied-provider",
                "kind": "openai",
                "api_key": "sk-denied",
                "models": [{"model": "m1", "input": 1.0, "output": 2.0}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let denied_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'provider.created' AND org_id IS NULL",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts instance provider events");
        assert_eq!(denied_before, 0);
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit",
            Some(&env.env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_read = latest_event(&env.env.db, AuditAction::AuditRead)
            .await
            .expect("denied audit read");
        assert_eq!(denied_read.detail["outcome"], "denied");
        assert_eq!(denied_read.actor_id, Some(env.env.member_user.to_string()));
        env.env
            .state
            .tenancy
            .set_password_audited(
                "owner@example.com",
                PASSWORD,
                AuditActor::Cli,
                &cli_context(),
            )
            .await
            .expect("sets password");
        let (status, _) = send_json(
            &env.env.state,
            "POST",
            "/v1/auth/login",
            None,
            Some(&json!({"email": "owner@example.com", "password": "wrong-password"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let failed = latest_event(&env.env.db, AuditAction::AuthLoginFailed)
            .await
            .expect("failed login event");
        assert_eq!(failed.detail["outcome"], "failed");
        assert_eq!(failed.target, env.env.owner_user.to_string());
        let id = env
            .create_provider_http(
                "test-failure-provider",
                "openai-compatible",
                Some("http://127.0.0.1:9/v1"),
                "sk-test",
            )
            .await;
        let (status, _) = send_json(
            &env.env.state,
            "POST",
            &format!("/v1/instance/providers/{id}/test"),
            Some(&env.instance_admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tested = latest_event(&env.env.db, AuditAction::ProviderTested)
            .await
            .expect("tested event");
        assert_eq!(tested.detail["outcome"], "failed");
        assert_eq!(tested.detail["ok"], false);
    }

    #[tokio::test]
    async fn audit_api_isolates_orgs_records_reads_and_exposes_fields() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let secret = env
            .create_secret_http(
                "org",
                "ISOLATION_SECRET",
                "MARKER-isolation-secret",
                &["api.example.com"],
            )
            .await;
        let (status, body) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=secret.created&limit=10",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events array");
        let event = events
            .iter()
            .find(|item| item["target"] == secret)
            .expect("secret event present");
        assert!(event["id"].is_i64());
        assert!(event["ts"].is_string());
        assert_eq!(event["actor"]["kind"], "user");
        assert_eq!(event["actor"]["id"], env.env.owner_user.to_string());
        assert_eq!(event["actor"]["display"], "Owner");
        assert_eq!(event["credential"]["kind"], "api_key");
        assert!(event["credential"]["id"].as_str().is_some());
        assert_eq!(event["action"], "secret.created");
        assert_eq!(event["target"], secret);
        assert!(event["detail"].is_object());
        assert_eq!(event["ip"], "127.0.0.1");
        assert!(event.get("user_agent").is_some());
        assert!(body["next_cursor"].is_null());
        let reads_before = count_action(&env.env.db, AuditAction::AuditRead).await;
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=secret.created",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            count_action(&env.env.db, AuditAction::AuditRead).await,
            reads_before + 1
        );
        let (status, other) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=secret.created",
            Some(&env.env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let other_events = other["events"].as_array().expect("events array");
        assert!(
            other_events
                .iter()
                .all(|item| item["action"] != "secret.created")
        );
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?session=not-an-id",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn audit_filters_pagination_and_export_stream() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let first = env
            .create_secret_http("org", "FILTER_A", "MARKER-filter-a", &["api.example.com"])
            .await;
        let second = env
            .create_secret_http("org", "FILTER_B", "MARKER-filter-b", &["api.example.com"])
            .await;
        let third = env
            .create_secret_http("org", "FILTER_C", "MARKER-filter-c", &["api.example.com"])
            .await;
        disable_audit_trigger(&env.env.db).await;
        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM audit_events WHERE action = 'secret.created' ORDER BY id ASC",
        )
        .fetch_all(env.env.db.pool())
        .await
        .expect("reads ids");
        for (index, id) in ids.iter().enumerate() {
            let ts = base + time::Duration::seconds(i64::try_from(index).unwrap_or(0));
            sqlx::query("UPDATE audit_events SET ts = $2 WHERE id = $1")
                .bind(id)
                .bind(ts)
                .execute(env.env.db.pool())
                .await
                .expect("sets ts");
        }
        let (status, page) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=secret.created&limit=2",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let first_page = page["events"].as_array().expect("events array");
        assert_eq!(first_page.len(), 2);
        assert_eq!(first_page[0]["target"], third);
        assert_eq!(first_page[1]["target"], second);
        let cursor = page["next_cursor"]
            .as_str()
            .expect("next cursor")
            .to_owned();
        let (status, page_two) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?action=secret.created&limit=2&cursor={cursor}"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let second_page = page_two["events"].as_array().expect("events array");
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0]["target"], first);
        assert!(page_two["next_cursor"].is_null());
        let (status, page_again) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?action=secret.created&limit=2&cursor={cursor}"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page_again["events"], page_two["events"]);
        let (status, area) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=secret.*",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let area_events = area["events"].as_array().expect("events array");
        assert_eq!(area_events.len(), 3);
        let (status, by_target) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?target={second}"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let target_events = by_target["events"].as_array().expect("events array");
        assert_eq!(target_events.len(), 1);
        assert_eq!(target_events[0]["action"], "secret.created");
        let (status, by_actor) = send_json(
            &env.env.state,
            "GET",
            &format!(
                "/v1/audit?actor={}&action=secret.created",
                env.env.owner_user
            ),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            by_actor["events"].as_array().expect("events array").len(),
            3
        );
        let (status, _by_kind) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?actor=system&action=node.connected",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, window) = send_json(
            &env.env.state,
            "GET",
            &format!(
                "/v1/audit?action=secret.created&since={}&until={}",
                rfc3339_query(base + time::Duration::seconds(1)),
                rfc3339_query(base + time::Duration::seconds(2)),
            ),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let window_events = window["events"].as_array().expect("events array");
        assert_eq!(window_events.len(), 2);
        assert_eq!(window_events[0]["target"], third);
        assert_eq!(window_events[1]["target"], second);
        let session_created = {
            let (status, body) = send_json(
                &env.env.state,
                "POST",
                "/v1/projects/web/sessions",
                Some(&env.env.owner_key),
                Some(&json!({"model": "test/model"})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {body}");
            let session: SessionId = body["id"]
                .as_str()
                .expect("session id")
                .parse()
                .expect("session id parses");
            let computer: ComputerId = body["computer_id"]
                .as_str()
                .expect("computer id")
                .parse()
                .expect("computer id parses");
            (session, computer)
        };
        let (status, by_session) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?session={}", session_created.0),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let session_events = by_session["events"].as_array().expect("events array");
        assert!(
            session_events
                .iter()
                .any(|item| item["action"] == "session.created")
        );
        let (status, by_computer) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?computer={}", session_created.1),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let computer_events = by_computer["events"].as_array().expect("events array");
        assert!(
            computer_events
                .iter()
                .any(|item| item["action"] == "session.created")
        );
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit/export?format=xml",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response = request(
            &env.env.state,
            "GET",
            "/v1/audit/export?format=jsonl&action=secret.created",
            Some(&env.env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in lines {
            let item: Value = serde_json::from_str(line).expect("jsonl line is json");
            assert_eq!(item["action"], "secret.created");
        }
        let exported = latest_event(&env.env.db, AuditAction::AuditExported)
            .await
            .expect("exported event");
        assert_eq!(exported.target, env.env.org.to_string());
        assert_eq!(exported.detail["format"], "jsonl");
    }

    #[tokio::test]
    async fn agent_tool_calls_are_audited_once_with_safe_details() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let (session, computer) = env.create_agent_session().await;
        let run_id = RunId::new();
        let now = time::OffsetDateTime::now_utc();
        let output_marker = "output-MARKER-agent-audit-7f3a";
        let content_marker = "content-MARKER-agent-audit-7f3a";
        let diff = format!(
            "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,3 @@\n keep\n-old\n+new\n+{content_marker}\n"
        );
        let events = vec![
            NewSessionEvent {
                run_id: Some(run_id),
                ts: now,
                body: EventBody::ToolCall {
                    tool_call_id: "call_exec".to_owned(),
                    title: "echo output".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::Pending,
                    output: None,
                    output_blob: None,
                },
            },
            NewSessionEvent {
                run_id: Some(run_id),
                ts: now,
                body: EventBody::ToolCall {
                    tool_call_id: "call_exec".to_owned(),
                    title: "echo output".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::InProgress,
                    output: Some("partial".to_owned()),
                    output_blob: None,
                },
            },
            NewSessionEvent {
                run_id: Some(run_id),
                ts: now,
                body: EventBody::ToolCall {
                    tool_call_id: "call_exec".to_owned(),
                    title: "echo output".to_owned(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::Completed,
                    output: Some(output_marker.to_owned()),
                    output_blob: None,
                },
            },
            NewSessionEvent {
                run_id: Some(run_id),
                ts: now,
                body: EventBody::ToolCall {
                    tool_call_id: "call_edit".to_owned(),
                    title: "edit notes.txt".to_owned(),
                    kind: ToolKind::Edit,
                    status: ToolStatus::Completed,
                    output: Some(diff.clone()),
                    output_blob: None,
                },
            },
            NewSessionEvent {
                run_id: Some(run_id),
                ts: now,
                body: EventBody::ToolCall {
                    tool_call_id: "call_read".to_owned(),
                    title: "read missing.txt".to_owned(),
                    kind: ToolKind::Read,
                    status: ToolStatus::Failed,
                    output: Some(format!("{output_marker} not found")),
                    output_blob: None,
                },
            },
        ];
        env.env
            .state
            .events
            .append_from_guest(session, 1, events.clone())
            .await
            .expect("appends tool calls");
        let redelivered = env
            .env
            .state
            .events
            .append_from_guest(session, 1, events)
            .await
            .expect("redelivery is ignored");
        assert!(redelivered.is_empty());
        env.env
            .state
            .events
            .append_from_guest(
                session,
                6,
                vec![NewSessionEvent {
                    run_id: Some(run_id),
                    ts: now,
                    body: EventBody::ToolCall {
                        tool_call_id: "call_exec".to_owned(),
                        title: "echo output".to_owned(),
                        kind: ToolKind::Execute,
                        status: ToolStatus::Failed,
                        output: None,
                        output_blob: None,
                    },
                }],
            )
            .await
            .expect("appends later update");
        let rows: Vec<Value> = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'agent.tool_call' AND session_id = $1
             ORDER BY id ASC",
        )
        .bind(session.as_uuid())
        .fetch_all(env.env.db.pool())
        .await
        .expect("reads tool audit details");
        assert_eq!(rows.len(), 3, "details were {rows:?}");
        let run_id = run_id.to_string();
        assert_eq!(rows[0]["tool_call_id"], "call_exec");
        assert_eq!(rows[0]["kind"], "execute");
        assert_eq!(rows[0]["title"], "echo output");
        assert_eq!(rows[0]["status"], "completed");
        assert_eq!(rows[0]["seq"], 3);
        assert_eq!(rows[0]["run_id"], run_id);
        assert!(rows[0].get("path").is_none());
        assert_eq!(rows[1]["tool_call_id"], "call_edit");
        assert_eq!(rows[1]["kind"], "edit");
        assert_eq!(rows[1]["title"], "edit notes.txt");
        assert_eq!(rows[1]["status"], "completed");
        assert_eq!(rows[1]["seq"], 4);
        assert_eq!(rows[1]["run_id"], run_id);
        assert_eq!(rows[1]["path"], "notes.txt");
        assert_eq!(rows[1]["added_lines"], 2);
        assert_eq!(rows[1]["removed_lines"], 1);
        assert_eq!(rows[2]["tool_call_id"], "call_read");
        assert_eq!(rows[2]["kind"], "read");
        assert_eq!(rows[2]["status"], "failed");
        assert_eq!(rows[2]["seq"], 5);
        assert!(rows[2].get("path").is_none());
        let all_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.env.db.pool())
                .await
                .expect("reads all audit rows");
        for row in &all_rows {
            assert!(
                !row.contains(output_marker),
                "audit row leaked output: {row}"
            );
            assert!(
                !row.contains(content_marker),
                "audit row leaked content: {row}"
            );
            assert!(!row.contains("-old\\n+new"), "audit row leaked diff: {row}");
        }
        let (status, by_action) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=agent.*",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let agent_events = by_action["events"].as_array().expect("events array");
        assert_eq!(
            agent_events
                .iter()
                .filter(|event| event["action"] == "agent.tool_call")
                .count(),
            3
        );
        for event in agent_events {
            assert_eq!(event["actor"]["kind"], "agent");
            assert_eq!(event["actor"]["id"], session.to_string());
            assert_eq!(event["on_behalf_of"]["kind"], "user");
            assert_eq!(event["on_behalf_of"]["id"], env.env.owner_user.to_string());
        }
        let (status, default_page) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?limit=500",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            default_page["events"]
                .as_array()
                .expect("events array")
                .iter()
                .all(|event| !event["action"]
                    .as_str()
                    .expect("action")
                    .starts_with("agent."))
        );
        for query in [
            "/v1/audit?actor_kind=agent&action=agent.tool_call&limit=500".to_owned(),
            format!(
                "/v1/audit?on_behalf_of={}&action=agent.tool_call&limit=500",
                env.env.owner_user
            ),
            format!("/v1/audit?session={session}&action=agent.tool_call&limit=500"),
            format!("/v1/audit?computer={computer}&action=agent.tool_call&limit=500"),
            "/v1/audit?include_agents=true&action=agent.tool_call&limit=500".to_owned(),
        ] {
            let (status, body) = send_json(
                &env.env.state,
                "GET",
                &query,
                Some(&env.env.owner_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "query was {query}");
            assert_eq!(
                body["events"].as_array().expect("events array").len(),
                3,
                "query was {query}"
            );
        }
        let (status, tool_page) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?session={session}&action=agent.tool_call&limit=500"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for event in tool_page["events"].as_array().expect("events array") {
            assert_eq!(event["action"], "agent.tool_call");
            assert_eq!(event["target"], computer.to_string());
        }
        let response = request(
            &env.env.state,
            "GET",
            "/v1/audit/export?format=jsonl",
            Some(&env.env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf8");
        let exported_tool_calls = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("jsonl line is json"))
            .filter(|item| item["action"] == "agent.tool_call")
            .count();
        assert_eq!(exported_tool_calls, 3);
    }

    #[tokio::test]
    async fn agent_runs_record_started_and_ended_with_usage_totals() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let (session, computer) = env.create_agent_session().await;
        let first = RunId::new();
        let second = RunId::new();
        let now = time::OffsetDateTime::now_utc();
        env.env
            .state
            .events
            .append_from_guest(
                session,
                1,
                vec![
                    NewSessionEvent {
                        run_id: Some(first),
                        ts: now,
                        body: EventBody::RunStarted,
                    },
                    NewSessionEvent {
                        run_id: None,
                        ts: now,
                        body: EventBody::ModelUsage {
                            model: "test/model".to_owned(),
                            usage: TokenUsage {
                                input_tokens: 10,
                                cached_input_tokens: 2,
                                output_tokens: 5,
                                cost_micros: 100,
                            },
                        },
                    },
                    NewSessionEvent {
                        run_id: None,
                        ts: now,
                        body: EventBody::ModelUsage {
                            model: "test/model".to_owned(),
                            usage: TokenUsage {
                                input_tokens: 20,
                                cached_input_tokens: 1,
                                output_tokens: 7,
                                cost_micros: 250,
                            },
                        },
                    },
                    NewSessionEvent {
                        run_id: Some(first),
                        ts: now,
                        body: EventBody::RunCompleted {
                            stop_reason: StopReason::EndTurn,
                        },
                    },
                    NewSessionEvent {
                        run_id: Some(second),
                        ts: now,
                        body: EventBody::RunStarted,
                    },
                    NewSessionEvent {
                        run_id: None,
                        ts: now,
                        body: EventBody::ModelUsage {
                            model: "test/model".to_owned(),
                            usage: TokenUsage {
                                input_tokens: 3,
                                cached_input_tokens: 0,
                                output_tokens: 1,
                                cost_micros: 50,
                            },
                        },
                    },
                    NewSessionEvent {
                        run_id: Some(second),
                        ts: now,
                        body: EventBody::RunFailed {
                            error: "boom".to_owned(),
                        },
                    },
                ],
            )
            .await
            .expect("appends runs");
        let started: Vec<Value> = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'agent.run_started' AND session_id = $1
             ORDER BY id ASC",
        )
        .bind(session.as_uuid())
        .fetch_all(env.env.db.pool())
        .await
        .expect("reads run started details");
        assert_eq!(started.len(), 2);
        assert_eq!(started[0]["run_id"], first.to_string());
        assert_eq!(started[0]["seq"], 1);
        assert_eq!(started[1]["run_id"], second.to_string());
        assert_eq!(started[1]["seq"], 5);
        let ended: Vec<Value> = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'agent.run_ended' AND session_id = $1
             ORDER BY id ASC",
        )
        .bind(session.as_uuid())
        .fetch_all(env.env.db.pool())
        .await
        .expect("reads run ended details");
        assert_eq!(ended.len(), 2);
        assert_eq!(ended[0]["run_id"], first.to_string());
        assert_eq!(ended[0]["seq"], 4);
        assert_eq!(ended[0]["stop_reason"], "end_turn");
        assert_eq!(ended[0]["cost_micros"], 350);
        assert_eq!(ended[0]["input_tokens"], 30);
        assert_eq!(ended[0]["cached_input_tokens"], 3);
        assert_eq!(ended[0]["output_tokens"], 12);
        assert_eq!(ended[1]["run_id"], second.to_string());
        assert_eq!(ended[1]["seq"], 7);
        assert_eq!(ended[1]["stop_reason"], "failed");
        assert_eq!(ended[1]["cost_micros"], 50);
        assert_eq!(ended[1]["input_tokens"], 3);
        assert_eq!(ended[1]["cached_input_tokens"], 0);
        assert_eq!(ended[1]["output_tokens"], 1);
        let model_calls: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'agent.model_call'",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts model call audit rows");
        assert_eq!(model_calls, 0);
        let (status, body) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?actor_kind=agent&action=agent.run_ended",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["actor"]["kind"], "agent");
        assert_eq!(events[0]["actor"]["id"], session.to_string());
        assert_eq!(events[0]["target"], computer.to_string());
        assert_eq!(events[0]["on_behalf_of"]["kind"], "user");
        assert_eq!(
            events[0]["on_behalf_of"]["id"],
            env.env.owner_user.to_string()
        );
    }

    #[tokio::test]
    async fn agent_audit_write_and_event_append_roll_back_together() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let (session, _computer) = env.create_agent_session().await;
        let seq_before: i64 = sqlx::query_scalar("SELECT last_seq FROM sessions WHERE id = $1")
            .bind(session.as_uuid())
            .fetch_one(env.env.db.pool())
            .await
            .expect("reads last seq");
        let events_before: i64 =
            sqlx::query_scalar("SELECT count(*) FROM session_events WHERE session_id = $1")
                .bind(session.as_uuid())
                .fetch_one(env.env.db.pool())
                .await
                .expect("counts session events");
        let audits_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'agent.tool_call'",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts agent tool audits");
        sqlx::query(
            "ALTER TABLE audit_events
             ADD CONSTRAINT audit_events_reject_agent_tool_call
             CHECK (action <> 'agent.tool_call')",
        )
        .execute(env.env.db.pool())
        .await
        .expect("adds failure constraint");
        let result = env
            .env
            .state
            .events
            .append_from_guest(
                session,
                1,
                vec![NewSessionEvent {
                    run_id: Some(RunId::new()),
                    ts: time::OffsetDateTime::now_utc(),
                    body: EventBody::ToolCall {
                        tool_call_id: "call_rollback".to_owned(),
                        title: "echo rolled back".to_owned(),
                        kind: ToolKind::Execute,
                        status: ToolStatus::Completed,
                        output: None,
                        output_blob: None,
                    },
                }],
            )
            .await;
        assert!(result.is_err());
        let seq_after: i64 = sqlx::query_scalar("SELECT last_seq FROM sessions WHERE id = $1")
            .bind(session.as_uuid())
            .fetch_one(env.env.db.pool())
            .await
            .expect("reads last seq");
        assert_eq!(seq_after, seq_before);
        let events_after: i64 =
            sqlx::query_scalar("SELECT count(*) FROM session_events WHERE session_id = $1")
                .bind(session.as_uuid())
                .fetch_one(env.env.db.pool())
                .await
                .expect("counts session events");
        assert_eq!(events_after, events_before);
        let audits_after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'agent.tool_call'",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts agent tool audits");
        assert_eq!(audits_after, audits_before);
    }

    #[tokio::test]
    async fn service_account_actions_are_attributed_to_the_service_account() {
        let Some(env) = AuditEnv::start().await else {
            return;
        };
        let service_account = sf_core::ids::ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.env.org.as_uuid())
            .bind("audit-bot")
            .execute(env.env.db.pool())
            .await
            .expect("inserts service account");
        env.env
            .state
            .tenancy
            .bind_role(
                env.env.org,
                None,
                Principal::ServiceAccount(service_account),
                sf_core::authz::BuiltinRole::Owner,
            )
            .await
            .expect("binds owner");
        let (_, key) = ApiKeys::new(env.env.db.clone())
            .create(
                env.env.org,
                Principal::ServiceAccount(service_account),
                "bot-key",
                None,
                None,
            )
            .await
            .expect("creates key");
        let (status, body) = send_json(
            &env.env.state,
            "POST",
            "/v1/secrets?owner=org",
            Some(&key),
            Some(&json!({
                "name": "BOT_SECRET",
                "value": "MARKER-bot-secret",
                "hosts": ["api.example.com"],
                "injection": {
                    "kind": "header",
                    "header": "authorization",
                    "prefix": "Bearer ",
                },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        let event = latest_event(&env.env.db, AuditAction::SecretCreated)
            .await
            .expect("secret event");
        assert_eq!(event.actor_kind, "service_account");
        assert_eq!(event.actor_id, Some(service_account.to_string()));
        assert_eq!(event.credential_kind.as_deref(), Some("api_key"));
    }
}

#[cfg(test)]
mod activity_tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        ids::{ComputerId, ServiceAccountId, SessionId, UserId},
    };
    use sf_db::{ApiKeys, AuditAction, AuditActor, AuditContext, MinionId};
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::http::test_support::{RouteEnv, request, send_json, test_env};

    async fn disable_audit_trigger(db: &sf_db::Db) {
        sqlx::query("ALTER TABLE audit_events DISABLE TRIGGER audit_events_append_only")
            .execute(db.pool())
            .await
            .expect("disables audit append-only trigger in the test schema");
    }

    async fn create_user_with_role(
        env: &RouteEnv,
        email: &str,
        display_name: &str,
        role: BuiltinRole,
    ) -> (UserId, String) {
        let user = env
            .state
            .tenancy
            .create_user(email, display_name, false)
            .await
            .expect("creates user");
        env.state
            .tenancy
            .bind_role(env.org, None, Principal::User(user.id), role)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(user.id), "test-key", None, None)
            .await
            .expect("creates key");
        (user.id, key)
    }

    async fn plant_event(
        env: &RouteEnv,
        org: sf_core::ids::OrgId,
        actor: AuditActor,
        action: AuditAction,
        target: &str,
        detail: Value,
        context: &AuditContext,
    ) -> i64 {
        let mut tx = env.db.pool().begin().await.expect("begins tx");
        let id = env
            .state
            .audit
            .record(&mut tx, Some(org), actor, action, target, detail, context)
            .await
            .expect("records event");
        tx.commit().await.expect("commits tx");
        id
    }

    async fn plant_simple(
        env: &RouteEnv,
        actor: AuditActor,
        action: AuditAction,
        target: &str,
        marker: &str,
    ) -> i64 {
        plant_event(
            env,
            env.org,
            actor,
            action,
            target,
            json!({"marker": marker}),
            &AuditContext::default(),
        )
        .await
    }

    fn events_text(body: &Value) -> String {
        body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn event_ids(body: &Value) -> Vec<i64> {
        body["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|event| event["id"].as_i64().expect("id"))
            .collect()
    }

    async fn create_minion(env: &RouteEnv, name: &str) -> (MinionId, ServiceAccountId) {
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&json!({"name": name})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id = created["id"]
            .as_str()
            .expect("minion id")
            .parse()
            .expect("minion id parses");
        let service_account = created["service_account_id"]
            .as_str()
            .expect("service account id")
            .parse()
            .expect("service account id parses");
        (id, service_account)
    }

    async fn create_computer(env: &RouteEnv) -> ComputerId {
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses")
    }

    #[tokio::test]
    async fn user_activity_includes_actor_and_target_events_and_hides_others() {
        let Some(env) = test_env().await else { return };
        let (admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        let member_actor = plant_simple(
            &env,
            AuditActor::User(env.member_user),
            AuditAction::ProviderCreated,
            "prov_member_actor",
            "member-actor",
        )
        .await;
        let member_target = plant_simple(
            &env,
            AuditActor::User(env.owner_user),
            AuditAction::MemberRoleChanged,
            &env.member_user.to_string(),
            "member-target",
        )
        .await;
        let neighbour = plant_simple(
            &env,
            AuditActor::User(env.owner_user),
            AuditAction::MemberRoleChanged,
            &env.viewer_user.to_string(),
            "neighbour-target",
        )
        .await;
        let foreign = plant_event(
            &env,
            env.other_org,
            AuditActor::User(env.other_user),
            AuditAction::ProviderCreated,
            &env.member_user.to_string(),
            json!({"marker": "foreign-org"}),
            &AuditContext::default(),
        )
        .await;

        let (status, owner_body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {owner_body}");
        let owner_ids = event_ids(&owner_body);
        assert!(owner_ids.contains(&member_actor));
        assert!(owner_ids.contains(&member_target));
        assert!(!owner_ids.contains(&neighbour));
        assert!(!owner_ids.contains(&foreign));
        let owner_text = events_text(&owner_body);
        assert!(!owner_text.contains("neighbour-target"));
        assert!(!owner_text.contains("foreign-org"));

        let (status, admin_body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.member_user),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {admin_body}");
        let admin_ids = event_ids(&admin_body);
        assert!(admin_ids.contains(&member_actor));
        assert!(admin_ids.contains(&member_target));
        assert!(!admin_ids.contains(&neighbour));

        let (status, self_body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.member_user),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {self_body}");
        assert!(event_ids(&self_body).contains(&member_actor));

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.viewer_user),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.member_user),
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, viewer_self) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.viewer_user),
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {viewer_self}");
        assert!(event_ids(&viewer_self).contains(&neighbour));

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=user:{}", env.other_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        for entity in [
            "",
            "entity=",
            "entity=bogus",
            "entity=user:not-an-id",
            "entity=owner:usr_1",
            "entity=user:00000000-0000-0000-0000-000000000000",
        ] {
            let (status, _) = send_json(
                &env.state,
                "GET",
                &format!("/v1/activity?{entity}"),
                Some(&env.owner_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "entity was {entity}");
        }

        let (status, _) =
            send_json(&env.state, "GET", "/v1/audit", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_json(&env.state, "GET", "/v1/audit", Some(&admin_key), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let response = request(
            &env.state,
            "GET",
            "/v1/audit/export?format=jsonl",
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let _ = admin_id;
    }

    #[tokio::test]
    async fn minion_activity_includes_target_and_service_account_actor_only_for_editors() {
        let Some(env) = test_env().await else { return };
        let (_admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        let (minion_id, service_account) = create_minion(&env, "activity-minion").await;
        let (neighbour_id, _) = create_minion(&env, "neighbour-minion").await;
        let service_actor = plant_simple(
            &env,
            AuditActor::ServiceAccount(service_account),
            AuditAction::SessionCreated,
            "ses_minion_actor",
            "service-actor",
        )
        .await;
        let neighbour_event = plant_simple(
            &env,
            AuditActor::User(env.owner_user),
            AuditAction::MinionUpdated,
            &neighbour_id.to_string(),
            "neighbour-minion",
        )
        .await;

        for (key, expected) in [
            (&env.owner_key, StatusCode::OK),
            (&admin_key, StatusCode::OK),
            (&env.member_key, StatusCode::NOT_FOUND),
            (&env.viewer_key, StatusCode::NOT_FOUND),
            (&env.other_org_key, StatusCode::NOT_FOUND),
        ] {
            let (status, body) = send_json(
                &env.state,
                "GET",
                &format!("/v1/activity?entity=minion:{minion_id}"),
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, expected, "body was {body}");
            if expected == StatusCode::OK {
                let ids = event_ids(&body);
                assert!(ids.contains(&service_actor));
                assert!(!ids.contains(&neighbour_event));
                let text = events_text(&body);
                assert!(text.contains("minion.created"));
                assert!(text.contains("service-actor"));
                assert!(!text.contains("neighbour-minion"));
            }
        }

        let (status, granted) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{minion_id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "body was {granted}");
        let (status, member_body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=minion:{minion_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {member_body}");
        assert!(event_ids(&member_body).contains(&service_actor));

        let (status, locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{minion_id}"),
            Some(&env.owner_key),
            Some(&json!({"locked": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {locked}");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=minion:{minion_id}"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a locked minion excludes admins"
        );
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=minion:{minion_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=minion:{minion_id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn computer_activity_matches_target_and_context_for_managers_only() {
        let Some(env) = test_env().await else { return };
        let (_admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let computer = create_computer(&env).await;
        let neighbour = create_computer(&env).await;
        let context_event = plant_event(
            &env,
            env.org,
            AuditActor::User(env.owner_user),
            AuditAction::SessionCreated,
            &SessionId::new().to_string(),
            json!({"marker": "context-computer"}),
            &AuditContext {
                computer_id: Some(computer),
                ..AuditContext::default()
            },
        )
        .await;
        let neighbour_event = plant_event(
            &env,
            env.org,
            AuditActor::User(env.owner_user),
            AuditAction::SessionCreated,
            &SessionId::new().to_string(),
            json!({"marker": "neighbour-computer"}),
            &AuditContext {
                computer_id: Some(neighbour),
                ..AuditContext::default()
            },
        )
        .await;

        for (key, expected) in [
            (&env.owner_key, StatusCode::OK),
            (&admin_key, StatusCode::OK),
            (&env.member_key, StatusCode::OK),
            (&env.viewer_key, StatusCode::NOT_FOUND),
            (&env.other_org_key, StatusCode::NOT_FOUND),
        ] {
            let (status, body) = send_json(
                &env.state,
                "GET",
                &format!("/v1/activity?entity=computer:{computer}"),
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, expected, "body was {body}");
            if expected == StatusCode::OK {
                let ids = event_ids(&body);
                assert!(ids.contains(&context_event));
                assert!(!ids.contains(&neighbour_event));
                let text = events_text(&body);
                assert!(text.contains("computer.created"));
                assert!(text.contains("context-computer"));
                assert!(!text.contains("neighbour-computer"));
            }
        }
    }

    #[tokio::test]
    async fn session_activity_matches_target_and_context_and_includes_agents_on_request() {
        let Some(env) = test_env().await else { return };
        let (_admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        let member_session = env
            .create_session(env.org, env.project, env.member_user, "Member chat")
            .await;
        let owner_session = env
            .create_session(env.org, env.project, env.owner_user, "Owner chat")
            .await;
        let context_event = plant_event(
            &env,
            env.org,
            AuditActor::User(env.owner_user),
            AuditAction::SessionEnded,
            "other-target",
            json!({"marker": "context-session"}),
            &AuditContext {
                session_id: Some(member_session.id),
                ..AuditContext::default()
            },
        )
        .await;
        let agent_event = plant_event(
            &env,
            env.org,
            AuditActor::Agent(member_session.id),
            AuditAction::AgentToolCall,
            "cmp_agent_target",
            json!({"marker": "agent-session"}),
            &AuditContext {
                session_id: Some(member_session.id),
                ..AuditContext::default()
            },
        )
        .await;
        let neighbour_event = plant_event(
            &env,
            env.org,
            AuditActor::User(env.owner_user),
            AuditAction::SessionEnded,
            "other-target",
            json!({"marker": "neighbour-session"}),
            &AuditContext {
                session_id: Some(owner_session.id),
                ..AuditContext::default()
            },
        )
        .await;

        let (status, owner_body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=session:{}", member_session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {owner_body}");
        let ids = event_ids(&owner_body);
        assert!(ids.contains(&context_event));
        assert!(!ids.contains(&agent_event));
        assert!(!ids.contains(&neighbour_event));
        let text = events_text(&owner_body);
        assert!(text.contains("session.created"));
        assert!(text.contains("context-session"));
        assert!(!text.contains("agent-session"));
        assert!(!text.contains("neighbour-session"));

        let (status, with_agents) = send_json(
            &env.state,
            "GET",
            &format!(
                "/v1/activity?entity=session:{}&include_agents=true",
                member_session.id
            ),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {with_agents}");
        assert!(event_ids(&with_agents).contains(&agent_event));
        let agent_item = with_agents["events"]
            .as_array()
            .expect("events")
            .iter()
            .find(|event| event["id"].as_i64() == Some(agent_event))
            .expect("agent event present");
        assert_eq!(agent_item["actor"]["kind"], "agent");
        assert_eq!(agent_item["actor"]["id"], member_session.id.to_string());

        for (key, expected) in [
            (&env.owner_key, StatusCode::OK),
            (&admin_key, StatusCode::OK),
            (&env.member_key, StatusCode::OK),
            (&env.viewer_key, StatusCode::OK),
            (&env.other_org_key, StatusCode::NOT_FOUND),
        ] {
            let (status, body) = send_json(
                &env.state,
                "GET",
                &format!("/v1/activity?entity=session:{}", member_session.id),
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, expected, "body was {body}");
        }
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=session:{}", owner_session.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=session:{}", owner_session.id),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn activity_paginates_newest_first_with_cursors() {
        let Some(env) = test_env().await else { return };
        disable_audit_trigger(&env.db).await;
        sqlx::query("DELETE FROM audit_events")
            .execute(env.db.pool())
            .await
            .expect("clears fixture audit events");
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        let mut planted = Vec::new();
        for index in 0..5 {
            let id = plant_simple(
                &env,
                AuditActor::User(env.owner_user),
                AuditAction::MemberRoleChanged,
                &env.member_user.to_string(),
                &format!("event-{index}"),
            )
            .await;
            sqlx::query("UPDATE audit_events SET ts = $2 WHERE id = $1")
                .bind(id)
                .bind(base + time::Duration::seconds(index))
                .execute(env.db.pool())
                .await
                .expect("sets timestamp");
            planted.push(id);
        }
        let entity = format!("user:{}", env.member_user);
        let (status, first) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity={entity}&limit=2"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {first}");
        let first_ids = event_ids(&first);
        assert_eq!(first_ids, vec![planted[4], planted[3]]);
        let cursor = first["next_cursor"]
            .as_str()
            .expect("next cursor")
            .to_owned();
        let (status, second) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity={entity}&limit=2&cursor={cursor}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {second}");
        let second_ids = event_ids(&second);
        assert_eq!(second_ids, vec![planted[2], planted[1]]);
        let cursor = second["next_cursor"]
            .as_str()
            .expect("next cursor")
            .to_owned();
        let (status, third) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity={entity}&limit=2&cursor={cursor}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {third}");
        assert_eq!(event_ids(&third), vec![planted[0]]);
        assert!(third["next_cursor"].is_null());

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity={entity}&limit=0"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity={entity}&cursor=nope"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn activity_audit_read_is_recorded_at_most_once_per_minute() {
        let Some(env) = test_env().await else { return };
        let (admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        disable_audit_trigger(&env.db).await;
        sqlx::query("DELETE FROM audit_events")
            .execute(env.db.pool())
            .await
            .expect("clears fixture audit events");
        plant_simple(
            &env,
            AuditActor::User(env.owner_user),
            AuditAction::MemberRoleChanged,
            &env.member_user.to_string(),
            "rate-limit-event",
        )
        .await;
        let entity = format!("user:{}", env.member_user);
        let path = format!("/v1/activity?entity={entity}");

        let (status, body) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        let reads_for = |actor: Uuid| {
            let db = env.db.clone();
            let entity = entity.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT detail::text FROM audit_events
                     WHERE action = 'audit.read'
                       AND detail->>'entity' = $1
                       AND actor_user_id = $2
                     ORDER BY id ASC",
                )
                .bind(entity)
                .bind(actor)
                .fetch_all(db.pool())
                .await
                .expect("reads audit.read rows")
            }
        };
        let owner_reads = reads_for(env.owner_user.as_uuid()).await;
        assert_eq!(owner_reads.len(), 1);
        let detail: Value = serde_json::from_str(&owner_reads[0]).expect("detail json");
        assert_eq!(detail["entity"], entity);
        assert_eq!(detail["count"], 1);

        let (status, _) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reads_for(env.owner_user.as_uuid()).await.len(), 1);

        sqlx::query(
            "UPDATE audit_events SET ts = now() - interval '2 minutes'
             WHERE action = 'audit.read' AND detail->>'entity' = $1 AND actor_user_id = $2",
        )
        .bind(&entity)
        .bind(env.owner_user.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("ages audit.read row");
        let (status, _) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reads_for(env.owner_user.as_uuid()).await.len(), 2);

        let (status, _) = send_json(&env.state, "GET", &path, Some(&admin_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reads_for(admin_id.as_uuid()).await.len(), 1);
    }

    #[tokio::test]
    async fn admin_cannot_read_audit_but_can_read_activity_of_managed_entities() {
        let Some(env) = test_env().await else { return };
        let (_admin_id, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        let (minion_id, _) = create_minion(&env, "admin-activity-minion").await;
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let computer = create_computer(&env).await;
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Admin visible chat")
            .await;
        let (status, _) = send_json(&env.state, "GET", "/v1/audit", Some(&admin_key), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let response = request(
            &env.state,
            "GET",
            "/v1/audit/export?format=jsonl",
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        for entity in [
            format!("user:{}", env.member_user),
            format!("minion:{minion_id}"),
            format!("computer:{computer}"),
            format!("session:{}", session.id),
        ] {
            let (status, body) = send_json(
                &env.state,
                "GET",
                &format!("/v1/activity?entity={entity}"),
                Some(&admin_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "entity {entity}: {body}");
        }
    }
}
