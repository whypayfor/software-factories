//! Personal node HTTP handlers.

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{
    authz::Principal,
    ids::{ComputerId, NodeId, OrgId, UserId},
    session::{EventBody, NewSessionEvent, SessionStatus},
    store::{BusMessage, StoreError},
};
use sf_db::{AuditActor, InstanceSettingsStore};
use sf_proto::node::Capacity;
use time::{Duration, OffsetDateTime};

use super::{AppState, auth::Auth, error::ApiError, nodes::node_link_url};
use crate::nodes::NodeStatus;

const PERSONAL_JOIN_TOKEN_TTL_MINUTES: i64 = 15;

/// Error returned by the personal node HTTP handlers.
pub(super) enum PersonalNodeHttpError {
    /// A standard API error.
    Api(ApiError),
    /// A personal-node-specific error code and message.
    Coded {
        status: StatusCode,
        code: &'static str,
        message: &'static str,
    },
}

impl From<ApiError> for PersonalNodeHttpError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<StoreError> for PersonalNodeHttpError {
    fn from(error: StoreError) -> Self {
        Self::Api(error.into())
    }
}

impl IntoResponse for PersonalNodeHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Coded {
                status,
                code,
                message,
            } => (
                status,
                Json(json!({"error": {"code": code, "message": message}})),
            )
                .into_response(),
        }
    }
}

fn personal_nodes_disabled() -> PersonalNodeHttpError {
    PersonalNodeHttpError::Coded {
        status: StatusCode::CONFLICT,
        code: "personal_nodes_disabled",
        message: "personal nodes are disabled",
    }
}

fn require_person(auth: &Auth) -> Result<(UserId, OrgId), PersonalNodeHttpError> {
    match auth.0.principal {
        Principal::User(user) => {
            let org = auth
                .0
                .org
                .ok_or(PersonalNodeHttpError::Api(ApiError::NotFound))?;
            Ok((user, org))
        }
        Principal::ServiceAccount(_) => Err(PersonalNodeHttpError::Api(ApiError::NotFound)),
    }
}

fn require_instance_admin(auth: &Auth) -> Result<(), ApiError> {
    if auth.0.instance_admin {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Serialize)]
struct PersonalNodeItem {
    id: NodeId,
    status: NodeStatus,
    #[serde(with = "time::serde::rfc3339::option")]
    last_heartbeat_at: Option<OffsetDateTime>,
    agent_version: String,
    capacity: Capacity,
}

#[derive(Serialize)]
pub(super) struct PersonalNodeResponse {
    enabled: bool,
    preferred: bool,
    node: Option<PersonalNodeItem>,
}

#[derive(Deserialize)]
pub(super) struct SetPreferredRequest {
    preferred: bool,
}

#[derive(Serialize)]
pub(super) struct PersonalJoinTokenResponse {
    token: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    url: String,
}

#[derive(Serialize)]
pub(super) struct PersonalNodesSettingResponse {
    enabled: bool,
}

#[derive(Deserialize)]
pub(super) struct SetPersonalNodesEnabledRequest {
    enabled: bool,
}

async fn personal_node_response(
    state: &AppState,
    org: OrgId,
    user: UserId,
) -> Result<PersonalNodeResponse, PersonalNodeHttpError> {
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .personal_nodes_enabled()
        .await?;
    let (preferred, node) = match state.pools.personal_pool(org, user).await? {
        Some(pool) => {
            let node = state
                .pools
                .newest_personal_node(pool.id)
                .await?
                .map(|item| PersonalNodeItem {
                    id: item.id,
                    status: item.status,
                    last_heartbeat_at: item.last_heartbeat_at,
                    agent_version: item.agent_version,
                    capacity: item.capacity,
                });
            (pool.preferred, node)
        }
        None => (true, None),
    };
    Ok(PersonalNodeResponse {
        enabled,
        preferred,
        node,
    })
}

async fn end_sessions_on_computer(
    state: &AppState,
    computer_id: ComputerId,
    reason: &str,
) -> Result<(), PersonalNodeHttpError> {
    for session in state.sessions.list_active_on_computer(computer_id).await? {
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason.to_owned()),
            },
        };
        let stored = state.events.append(session.id, vec![event]).await?;
        if let Some(last) = stored.last() {
            state
                .bus
                .publish(session.id, BusMessage::Appended { last_seq: last.seq })
                .await?;
        }
        state
            .sessions
            .set_status_ended(session.id, SessionStatus::Failed, Some(reason))
            .await?;
    }
    Ok(())
}

/// Returns the instance personal-node switch and the caller's personal node.
pub(super) async fn get_personal_node(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<PersonalNodeResponse>, PersonalNodeHttpError> {
    let (user, org) = require_person(&auth)?;
    Ok(Json(personal_node_response(&state, org, user).await?))
}

/// Creates a one-time join token for the caller's personal pool.
pub(super) async fn create_join_token(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<PersonalJoinTokenResponse>), PersonalNodeHttpError> {
    let (user, org) = require_person(&auth)?;
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .personal_nodes_enabled()
        .await?;
    if !enabled {
        return Err(personal_nodes_disabled());
    }
    let created = state
        .pools
        .create_personal_join_token_audited(
            org,
            user,
            Duration::minutes(PERSONAL_JOIN_TOKEN_TTL_MINUTES),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(PersonalJoinTokenResponse {
            token: created.token,
            expires_at: created.expires_at,
            url: node_link_url(&headers),
        }),
    ))
}

/// Updates whether the caller prefers their personal node.
pub(super) async fn set_preferred(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetPreferredRequest>, JsonRejection>,
) -> Result<Json<PersonalNodeResponse>, PersonalNodeHttpError> {
    let (user, org) = require_person(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let updated = state
        .pools
        .set_personal_preferred_audited(
            org,
            user,
            request.preferred,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    if updated.is_none() {
        return Err(PersonalNodeHttpError::Api(ApiError::NotFound));
    }
    Ok(Json(personal_node_response(&state, org, user).await?))
}

/// Removes the caller's personal nodes and personal pool.
pub(super) async fn remove_personal_node(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<StatusCode, PersonalNodeHttpError> {
    let (user, org) = require_person(&auth)?;
    let Some(pool) = state.pools.personal_pool(org, user).await? else {
        return Ok(StatusCode::NO_CONTENT);
    };
    for node in state.pools.list_nodes_in_pool(pool.id).await? {
        let computers = state.computers.mark_node_lost_all(node).await?;
        for computer_id in computers {
            end_sessions_on_computer(&state, computer_id, "node lost").await?;
        }
        state.hub.disconnect_node(node);
    }
    state
        .pools
        .delete_personal_pool_audited(
            org,
            user,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Returns the instance personal-nodes switch for instance admins.
pub(super) async fn get_instance_setting(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<PersonalNodesSettingResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .personal_nodes_enabled()
        .await?;
    Ok(Json(PersonalNodesSettingResponse { enabled }))
}

/// Updates the instance personal-nodes switch for instance admins.
pub(super) async fn set_instance_setting(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetPersonalNodesEnabledRequest>, JsonRejection>,
) -> Result<Json<PersonalNodesSettingResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .set_personal_nodes_enabled_audited(
            request.enabled,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(PersonalNodesSettingResponse { enabled }))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use axum::http::StatusCode;
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        compute::{
            Arch, BackendCapabilities, BootSource, ComputerSpec, ComputerState, EgressPolicy,
            IsolationLevel, Resources, Retention,
        },
        ids::{ComputerId, NodeId, PoolId, UserId},
        session::SessionStatus,
    };
    use sf_db::{ApiKeys, Computers, NewComputer, NewSession, Tenancy, insert_test_pool};
    use sf_proto::{
        PROTOCOL_VERSION,
        node::{Capacity, ControlMessage, NodeAuth, NodeMessage},
    };
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    use crate::{
        control::{
            WakeTrigger,
            test_support::{IdentityFile, WAIT_TIMEOUT, spawn_node, test_backend, wait_until},
        },
        http::test_support::{RouteEnv, send_json, test_env},
        nodes::{NodeHello, NodeRegistry, registry::sha256_bytes},
    };

    struct NodeServer {
        url: String,
        task: JoinHandle<()>,
    }

    impl Drop for NodeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start_node_server(env: &RouteEnv) -> NodeServer {
        let app = crate::nodes::router(env.state.hub.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds node listener");
        let addr = listener.local_addr().expect("node listener address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        NodeServer {
            url: format!("ws://{addr}/v1/node/connect"),
            task,
        }
    }

    fn hello() -> NodeHello {
        NodeHello {
            agent_version: "0.1.0".to_owned(),
            capabilities: BackendCapabilities {
                backend: "fake".to_owned(),
                isolation: IsolationLevel::MicroVm,
                arch: Arch::X86_64,
                disk_snapshot: true,
                memory_snapshot: true,
                pause: true,
                fork: false,
                docker_in_guest: false,
            },
            capacity: Capacity {
                vcpus_total: 8,
                vcpus_free: 8,
                memory_mib_total: 16384,
                memory_mib_free: 8192,
                disk_gib_total: 100,
                disk_gib_free: 80,
            },
            labels: BTreeMap::new(),
        }
    }

    fn computer_spec() -> ComputerSpec {
        ComputerSpec {
            boot: BootSource::Oci {
                reference: "ghcr.io/acme/dev".to_owned(),
                digest: "sha256:abc".to_owned(),
            },
            resources: Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: 1,
            },
            retention: Retention::Ephemeral { ttl_secs: 3600 },
            egress: EgressPolicy::default(),
            env: BTreeMap::new(),
            min_isolation: IsolationLevel::MicroVm,
            arch: Some(Arch::X86_64),
            node_selector: BTreeMap::new(),
        }
    }

    async fn make_instance_admin(env: &RouteEnv) -> (UserId, String) {
        let tenancy = Tenancy::new(env.db.clone());
        let user = tenancy
            .create_user("instance-personal@example.com", "Instance Admin", true)
            .await
            .expect("creates instance admin");
        tenancy
            .bind_role(env.org, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(user.id),
                "instance-admin",
                None,
                None,
            )
            .await
            .expect("creates instance admin key");
        (user.id, key)
    }

    async fn create_service_account_key(env: &RouteEnv) -> String {
        let service_account = sf_core::ids::ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("personal-bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::ServiceAccount(service_account),
                "bot",
                None,
                None,
            )
            .await
            .expect("creates service account key");
        key
    }

    async fn create_pool_and_redeem_node(env: &RouteEnv, owner: UserId) -> (PoolId, NodeId) {
        let pool = env
            .state
            .pools
            .ensure_personal_pool(env.org, owner)
            .await
            .expect("ensures personal pool");
        let token = env
            .state
            .pools
            .create_join_token(pool, time::Duration::minutes(5))
            .await
            .expect("creates join token");
        let record = env
            .state
            .pools
            .redeem_join_token(&token, sha256_bytes("personal-node-secret"), &hello())
            .await
            .expect("redeems")
            .expect("token is valid");
        (pool, record.node_id)
    }

    async fn insert_computer_on_node(env: &RouteEnv, node: NodeId, owner: UserId) -> ComputerId {
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        let computer = Computers::new(env.db.clone())
            .create(NewComputer {
                org_id: env.org,
                project_id: env.project,
                pool_id: pool,
                name: None,
                spec: computer_spec(),
                created_by: Principal::User(owner),
                requested_by: None,
            })
            .await
            .expect("creates computer");
        assert!(
            env.state
                .computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            env.state
                .computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        computer.id
    }

    #[tokio::test]
    async fn join_token_creates_pool_once_and_a_fake_node_joins() {
        let Some(env) = test_env().await else {
            return;
        };
        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["preferred"], true);
        assert!(body["node"].is_null());

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let token = created["token"].as_str().expect("token").to_owned();
        assert_eq!(token.len(), 64);
        assert!(created["expires_at"].is_string());
        assert!(
            created["url"]
                .as_str()
                .expect("url")
                .ends_with("/v1/node/connect")
        );
        assert!(!created.to_string().contains("ttl"));
        let pool = env
            .state
            .pools
            .personal_pool(env.org, env.owner_user)
            .await
            .expect("reads personal pool")
            .expect("personal pool exists");
        let pools: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pools WHERE owner_user_id = $1 AND org_id = $2",
        )
        .bind(env.owner_user.as_uuid())
        .bind(env.org.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("counts pools");
        assert_eq!(pools, 1);
        let name: String = sqlx::query_scalar("SELECT name FROM pools WHERE id = $1")
            .bind(pool.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads pool name");
        assert_eq!(name, format!("personal-{}", env.owner_user));

        let audit: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'personal_node.join_token_created'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads join token audit");
        assert_eq!(audit["pool_id"], pool.id.to_string());
        assert_eq!(audit["ttl_seconds"], 900);

        let server = start_node_server(&env).await;
        let identity = IdentityFile::new("personal-route-join");
        let node = spawn_node(server.url.clone(), &identity, Some(token), test_backend());
        wait_until(
            || async {
                let (status, body) = send_json(
                    &env.state,
                    "GET",
                    "/v1/me/personal-node",
                    Some(&env.owner_key),
                    None,
                )
                .await;
                status == StatusCode::OK && body["node"]["status"] == "online"
            },
            WAIT_TIMEOUT,
        )
        .await;
        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["node"]["status"], "online");
        assert!(body["node"]["id"].is_string());
        assert!(body["node"]["agent_version"].is_string());
        assert_eq!(body["node"]["capacity"]["vcpus_total"], 4);

        let (_admin, admin_key) = make_instance_admin(&env).await;
        let (status, nodes) =
            send_json(&env.state, "GET", "/v1/nodes", Some(&admin_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {nodes}");
        let personal_id = pool.id.to_string();
        let pools = nodes["pools"].as_array().expect("pools");
        let personal = pools
            .iter()
            .find(|pool| pool["id"] == personal_id.as_str())
            .expect("personal pool listed");
        assert_eq!(
            personal["nodes"][0]["owner"],
            json!({"id": env.owner_user.to_string(), "email": "owner@example.com"})
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn second_join_token_invalidates_first_and_preferred_toggles_with_audit() {
        let Some(env) = test_env().await else {
            return;
        };
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            Some(&json!({"preferred": false})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, first) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        let (_, second) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        let first_token = first["token"].as_str().expect("first token");
        let second_token = second["token"].as_str().expect("second token");
        let first_redeem = env
            .state
            .pools
            .redeem_join_token(first_token, sha256_bytes("secret-one"), &hello())
            .await
            .expect("redeem runs");
        assert_eq!(first_redeem, None);
        let second_redeem = env
            .state
            .pools
            .redeem_join_token(second_token, sha256_bytes("secret-two"), &hello())
            .await
            .expect("redeem runs")
            .expect("second token is valid");
        assert_eq!(second_redeem.owner_user_id, Some(env.owner_user));

        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["preferred"], true);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            Some(&json!({"preferred": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["preferred"], false);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'personal_node.preference_updated'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit rows");
        assert_eq!(count, 1);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            Some(&json!({"preferred": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'personal_node.preference_updated'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit rows");
        assert_eq!(count, 1);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            Some(&json!({"preferred": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["preferred"], true);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'personal_node.preference_updated'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit rows");
        assert_eq!(count, 2);

        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/me/personal-node",
            Some(&env.other_org_key),
            Some(&json!({"preferred": false})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn users_are_isolated_and_service_accounts_get_not_found() {
        let Some(env) = test_env().await else {
            return;
        };
        let (_, created) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert!(created["token"].is_string());
        let pool = env
            .state
            .pools
            .personal_pool(env.org, env.owner_user)
            .await
            .expect("reads pool")
            .expect("pool exists");

        for key in [&env.member_key, &env.other_org_key] {
            let (status, body) =
                send_json(&env.state, "GET", "/v1/me/personal-node", Some(key), None).await;
            assert_eq!(status, StatusCode::OK, "response was {body}");
            assert!(body["node"].is_null());
            let (status, _) = send_json(
                &env.state,
                "PUT",
                "/v1/me/personal-node",
                Some(key),
                Some(&json!({"preferred": false})),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, _) = send_json(
                &env.state,
                "DELETE",
                "/v1/me/personal-node",
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let (_, listed) =
            send_json(&env.state, "GET", "/v1/nodes", Some(&env.member_key), None).await;
        assert!(
            !listed.to_string().contains(&pool.id.to_string()),
            "another user saw the personal pool: {listed}"
        );
        assert!(
            env.state
                .pools
                .personal_pool(env.org, env.owner_user)
                .await
                .expect("reads pool")
                .is_some()
        );

        let service_key = create_service_account_key(&env).await;
        for (method, path, body) in [
            ("GET", "/v1/me/personal-node".to_owned(), None),
            ("POST", "/v1/me/personal-node/join-token".to_owned(), None),
            (
                "PUT",
                "/v1/me/personal-node".to_owned(),
                Some(json!({"preferred": false})),
            ),
            ("DELETE", "/v1/me/personal-node".to_owned(), None),
        ] {
            let (status, response) =
                send_json(&env.state, method, &path, Some(&service_key), body.as_ref()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {response}");
        }
    }

    #[tokio::test]
    async fn delete_removes_pool_and_nodes_and_fails_live_computers() {
        let Some(env) = test_env().await else {
            return;
        };
        let (pool, node) = create_pool_and_redeem_node(&env, env.owner_user).await;
        let computer = insert_computer_on_node(&env, node, env.owner_user).await;
        let session = env
            .state
            .sessions
            .create(NewSession {
                org_id: env.org,
                project_id: env.project,
                created_by: Principal::User(env.owner_user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "anthropic/claude".to_owned(),
                policy: sf_core::policy::Policy::default(),
                title: "Personal delete".to_owned(),
            })
            .await
            .expect("creates session");
        assert!(
            env.state
                .sessions
                .attach_computer(session.id, computer)
                .await
                .expect("attaches computer")
        );
        assert!(
            env.state
                .sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("sets running")
        );

        let (status, body) = send_json(
            &env.state,
            "DELETE",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
        let pools: i64 = sqlx::query_scalar("SELECT count(*) FROM pools WHERE id = $1")
            .bind(pool.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts pools");
        assert_eq!(pools, 0);
        let nodes: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE id = $1")
            .bind(node.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts nodes");
        assert_eq!(nodes, 0);
        let row = env
            .state
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            row.state,
            ComputerState::Failed {
                reason: "node lost".to_owned()
            }
        );
        let session_row = env
            .state
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Failed);
        let audit: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'personal_node.removed'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads removal audit");
        assert_eq!(audit["pool_id"], pool.to_string());
        assert_eq!(audit["nodes_removed"], 1);
        let (_, body) = send_json(
            &env.state,
            "GET",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert!(body["node"].is_null());
        assert_eq!(body["preferred"], true);
    }

    #[tokio::test]
    async fn instance_switch_requires_admin_gates_tokens_and_refuses_node_link() {
        let Some(env) = test_env().await else {
            return;
        };
        let (_admin_id, admin_key) = make_instance_admin(&env).await;
        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/instance/personal-nodes",
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body, json!({"enabled": true}));
        for key in [&env.owner_key, &env.member_key] {
            let (status, _) = send_json(
                &env.state,
                "GET",
                "/v1/instance/personal-nodes",
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, _) = send_json(
                &env.state,
                "PUT",
                "/v1/instance/personal-nodes",
                Some(key),
                Some(&json!({"enabled": false})),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        let (_, created) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/personal-nodes",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body, json!({"enabled": false}));
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'instance.personal_nodes_updated'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit rows");
        assert_eq!(audit_count, 1);
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/personal-nodes",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'instance.personal_nodes_updated'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts audit rows");
        assert_eq!(audit_count, 1);

        let (status, disabled) = send_json(
            &env.state,
            "POST",
            "/v1/me/personal-node/join-token",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {disabled}");
        assert_eq!(disabled["error"]["code"], "personal_nodes_disabled");

        let server = start_node_server(&env).await;
        let (mut socket, _response) = tokio_tungstenite::connect_async(server.url.clone())
            .await
            .expect("websocket connects");
        let hello = NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".to_owned(),
            auth: NodeAuth::JoinToken { token },
            capabilities: hello().capabilities,
            capacity: hello().capacity,
            labels: BTreeMap::new(),
            computers: Vec::new(),
            goal_files: false,
        };
        socket
            .send(WsMessage::Text(
                serde_json::to_string(&hello).expect("serializes").into(),
            ))
            .await
            .expect("hello sends");
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("message arrives")
            .expect("socket open")
            .expect("valid message");
        let text = match message {
            WsMessage::Text(text) => text,
            other => panic!("unexpected message {other:?}"),
        };
        let control: ControlMessage = serde_json::from_str(text.as_str()).expect("control json");
        match control {
            ControlMessage::Rejected { reason } => {
                assert_eq!(reason, "personal nodes are disabled");
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        let nodes: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes")
            .fetch_one(env.db.pool())
            .await
            .expect("counts nodes");
        assert_eq!(nodes, 0);
    }

    #[tokio::test]
    async fn suspended_computer_resumes_on_personal_node_and_is_lost_when_removed() {
        let Some(env) = test_env().await else {
            return;
        };
        let (_pool, node) = create_pool_and_redeem_node(&env, env.owner_user).await;
        let computer = insert_computer_on_node(&env, node, env.owner_user).await;
        let row = env
            .state
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert!(
            env.state
                .computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        let (connection_id, mut rx, cancel) = env.state.hub.connect(node);
        let orchestrator = Arc::clone(&env.state.orchestrator);
        let wake = tokio::spawn(async move {
            orchestrator
                .ensure_running(computer, WakeTrigger::Prompt)
                .await
        });
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("command timeout")
                .expect("connection open");
            if let crate::nodes::hub::LinkOutgoing::Message(ControlMessage::Command {
                command_id,
                command: sf_proto::node::Command::StartComputer { computer_id },
            }) = outgoing
            {
                assert_eq!(computer_id, computer);
                env.state.hub.complete_command(
                    node,
                    connection_id,
                    command_id,
                    sf_proto::node::CommandOutcome::Ok,
                );
                env.state
                    .computers
                    .set_state(computer, &ComputerState::Running)
                    .await
                    .expect("sets running");
                break;
            }
        }
        wake.await
            .expect("wake joins")
            .expect("computer resumes on its node");
        let resumed = env
            .state
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(resumed.node_id, Some(node));
        assert_eq!(resumed.pool_id, row.pool_id);
        cancel.cancel();

        assert!(
            env.state
                .computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("suspends again")
        );
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let lost = env
            .state
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            lost.state,
            ComputerState::Failed {
                reason: "node lost".to_owned()
            }
        );
        assert_eq!(lost.node_id, None);
    }

    #[tokio::test]
    async fn removing_personal_node_fails_persistent_computer_spared_by_grace() {
        let Some(env) = test_env().await else {
            return;
        };
        let (_pool, node) = create_pool_and_redeem_node(&env, env.owner_user).await;
        let mut spec = computer_spec();
        spec.retention = Retention::Persistent {
            idle_suspend_secs: 60,
        };
        let computer = Computers::new(env.db.clone())
            .create(NewComputer {
                org_id: env.org,
                project_id: env.project,
                pool_id: insert_test_pool(&env.db, Some(env.org)).await,
                name: None,
                spec,
                created_by: Principal::User(env.owner_user),
                requested_by: None,
            })
            .await
            .expect("creates computer");
        assert!(
            env.state
                .computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            env.state
                .computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        assert!(
            env.state
                .computers
                .set_state(computer.id, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        let session = env
            .state
            .sessions
            .create(NewSession {
                org_id: env.org,
                project_id: env.project,
                created_by: Principal::User(env.owner_user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "anthropic/claude".to_owned(),
                policy: sf_core::policy::Policy::default(),
                title: "Personal persistent".to_owned(),
            })
            .await
            .expect("creates session");
        assert!(
            env.state
                .sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches computer")
        );
        assert!(
            env.state
                .sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("sets running")
        );

        let live = env
            .state
            .computers
            .mark_node_lost(node)
            .await
            .expect("marks node lost");
        assert_eq!(live, vec![computer.id]);
        let spared = env
            .state
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(spared.state, ComputerState::Suspended);

        let (status, body) = send_json(
            &env.state,
            "DELETE",
            "/v1/me/personal-node",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
        let removed = env
            .state
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            removed.state,
            ComputerState::Failed {
                reason: "node lost".to_owned()
            }
        );
        assert_eq!(removed.node_id, None);
        let session_row = env
            .state
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Failed);
        let stored = env
            .state
            .events
            .read(session.id, 0, 10)
            .await
            .expect("reads events");
        assert!(matches!(
            stored.last().map(|event| &event.body),
            Some(sf_core::session::EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            }) if reason == "node lost"
        ));
    }
}
