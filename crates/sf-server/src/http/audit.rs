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
    authz::Permission,
    ids::{ComputerId, SessionId},
};
use sf_db::{AuditAction, AuditActor, AuditCursor, AuditEventRow, AuditFilter};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{AppState, auth::Auth, error::ApiError};

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 500;
const EXPORT_PAGE: u32 = 500;

#[derive(Debug, Default, Deserialize)]
pub(super) struct AuditQuery {
    actor: Option<String>,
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
    actor: ActorItem,
    credential: Option<CredentialItem>,
    action: &'static str,
    target: String,
    detail: Value,
    ip: Option<String>,
    user_agent: Option<String>,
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
        actor: ActorItem {
            kind: row.actor_kind,
            id: row.actor_id,
            display: row.actor_display,
        },
        credential,
        action: row.action.as_str(),
        target: row.target,
        detail: row.detail,
        ip: row.ip,
        user_agent: row.user_agent,
    }
}

fn parse_query(query: &AuditQuery) -> Result<(AuditFilter, u32), ApiError> {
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
    Ok((
        AuditFilter {
            actor: query.actor.clone().filter(|value| !value.is_empty()),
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
    let (filter, limit) = parse_query(&query)?;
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
    let (filter, _) = parse_query(&query)?;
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
        ids::{ApprovalId, ComputerId, NodeId, OrgId, PoolId, ProviderId, SessionId, UserId},
        session::SessionStatus,
    };
    use sf_db::{
        ApiKeys, AuditAction, AuditActor, AuditContext, AuditCredential, Computers, Db,
        ModelPriceRow, ProviderKind, Sessions, Tenancy, test_db,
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
        format!(
            "/tmp/sf-audit-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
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
                        gateway_api: GatewayApi::default(),
                        cwd: "/workspace".to_owned(),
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
                "/v1/providers",
                Some(&self.env.owner_key),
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

    async fn count_action(db: &Db, action: AuditAction) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
            .bind(action.as_str())
            .fetch_one(db.pool())
            .await
            .expect("counts audit events")
    }

    async fn latest_event(db: &Db, action: AuditAction) -> Option<ObservedAudit> {
        let row = sqlx::query(
            "SELECT actor_kind, actor_user_id, actor_service_account_id,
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
        let actor_id = match actor_kind.as_str() {
            "user" => actor_user_id.map(|id| UserId::from_uuid(id).to_string()),
            "service_account" => actor_service_account_id
                .map(|id| sf_core::ids::ServiceAccountId::from_uuid(id).to_string()),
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

    async fn perform_action(env: &mut AuditEnv, action: AuditAction) -> (Db, ExpectedAudit) {
        let db = env.env.db.clone();
        let owner = env.env.owner_user;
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
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["name", "kind", "base_url", "enabled", "models", "api_key"],
                        Some("api_key"),
                        Some(org),
                    ),
                )
            }
            AuditAction::ProviderUpdated => {
                let id = env.provider_id.expect("provider from previous case");
                let (status, body) = send_json(
                    &env.env.state,
                    "PATCH",
                    &format!("/v1/providers/{id}"),
                    Some(&env.env.owner_key),
                    Some(&json!({"enabled": false})),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["enabled"],
                        Some("api_key"),
                        Some(org),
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
                    &format!("/v1/providers/{id}"),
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
                        vec!["name", "kind"],
                        Some("api_key"),
                        Some(org),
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
                    &format!("/v1/providers/{id}/test"),
                    Some(&env.env.owner_key),
                    None,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "response was {body}");
                assert_eq!(body["ok"], false);
                (
                    db,
                    expected(
                        AuditActor::User(owner),
                        id.to_string(),
                        vec!["ok", "outcome"],
                        Some("api_key"),
                        Some(org),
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
                        ],
                        Some("api_key"),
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
                    .reconcile_node(env.real_node_id, Vec::new())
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
            "/v1/providers",
            Some(&env.env.owner_key),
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
            "/v1/providers",
            Some(&env.env.member_key),
            Some(&json!({
                "name": "denied-provider",
                "kind": "openai",
                "api_key": "sk-denied",
                "models": [{"model": "m1", "input": 1.0, "output": 2.0}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied = latest_event(&env.env.db, AuditAction::ProviderCreated)
            .await
            .expect("denied event");
        assert_eq!(denied.actor_kind, "user");
        assert_eq!(denied.actor_id, Some(env.env.member_user.to_string()));
        assert_eq!(denied.target, env.env.org.to_string());
        assert_eq!(denied.detail["outcome"], "denied");
        assert_eq!(denied.credential_kind.as_deref(), Some("api_key"));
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
            &format!("/v1/providers/{id}/test"),
            Some(&env.env.owner_key),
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
        let provider = env
            .create_provider_http("isolation-provider", "openai", None, "sk-iso")
            .await;
        let (status, body) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=provider.created&limit=10",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events array");
        let event = events
            .iter()
            .find(|item| item["target"] == provider.to_string())
            .expect("provider event present");
        assert!(event["id"].is_i64());
        assert!(event["ts"].is_string());
        assert_eq!(event["actor"]["kind"], "user");
        assert_eq!(event["actor"]["id"], env.env.owner_user.to_string());
        assert_eq!(event["actor"]["display"], "Owner");
        assert_eq!(event["credential"]["kind"], "api_key");
        assert!(event["credential"]["id"].as_str().is_some());
        assert_eq!(event["action"], "provider.created");
        assert_eq!(event["target"], provider.to_string());
        assert!(event["detail"].is_object());
        assert_eq!(event["ip"], "127.0.0.1");
        assert!(event.get("user_agent").is_some());
        assert!(body["next_cursor"].is_null());
        let reads_before = count_action(&env.env.db, AuditAction::AuditRead).await;
        let (status, _) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=provider.created",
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
            "/v1/audit?action=provider.created",
            Some(&env.env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let other_events = other["events"].as_array().expect("events array");
        assert!(
            other_events
                .iter()
                .all(|item| item["action"] != "provider.created")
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
            .create_provider_http("filter-a", "openai", None, "sk-a")
            .await;
        let second = env
            .create_provider_http("filter-b", "openai", None, "sk-b")
            .await;
        let third = env
            .create_provider_http("filter-c", "openai", None, "sk-c")
            .await;
        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM audit_events WHERE action = 'provider.created' ORDER BY id ASC",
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
            "/v1/audit?action=provider.created&limit=2",
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let first_page = page["events"].as_array().expect("events array");
        assert_eq!(first_page.len(), 2);
        assert_eq!(first_page[0]["target"], third.to_string());
        assert_eq!(first_page[1]["target"], second.to_string());
        let cursor = page["next_cursor"]
            .as_str()
            .expect("next cursor")
            .to_owned();
        let (status, page_two) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?action=provider.created&limit=2&cursor={cursor}"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let second_page = page_two["events"].as_array().expect("events array");
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0]["target"], first.to_string());
        assert!(page_two["next_cursor"].is_null());
        let (status, page_again) = send_json(
            &env.env.state,
            "GET",
            &format!("/v1/audit?action=provider.created&limit=2&cursor={cursor}"),
            Some(&env.env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page_again["events"], page_two["events"]);
        let (status, area) = send_json(
            &env.env.state,
            "GET",
            "/v1/audit?action=provider.*",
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
        assert_eq!(target_events[0]["action"], "provider.created");
        let (status, by_actor) = send_json(
            &env.env.state,
            "GET",
            &format!(
                "/v1/audit?actor={}&action=provider.created",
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
                "/v1/audit?action=provider.created&since={}&until={}",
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
        assert_eq!(window_events[0]["target"], third.to_string());
        assert_eq!(window_events[1]["target"], second.to_string());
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
            "/v1/audit/export?format=jsonl&action=provider.created",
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
            assert_eq!(item["action"], "provider.created");
        }
        let exported = latest_event(&env.env.db, AuditAction::AuditExported)
            .await
            .expect("exported event");
        assert_eq!(exported.target, env.env.org.to_string());
        assert_eq!(exported.detail["format"], "jsonl");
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
            "/v1/providers",
            Some(&key),
            Some(&json!({
                "name": "bot-provider",
                "kind": "openai",
                "api_key": "sk-bot",
                "models": [{"model": "m1", "input": 1.0, "output": 2.0}],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        let event = latest_event(&env.env.db, AuditAction::ProviderCreated)
            .await
            .expect("provider event");
        assert_eq!(event.actor_kind, "service_account");
        assert_eq!(event.actor_id, Some(service_account.to_string()));
        assert_eq!(event.credential_kind.as_deref(), Some("api_key"));
    }
}
