//! Pool and node management HTTP handlers.

use std::collections::BTreeMap;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    compute::Arch,
    ids::{NodeId, OrgId, PoolId, UserId},
};
use sf_db::{AuditAction, AuditActor};
use sf_proto::node::Capacity;
use time::{Duration, OffsetDateTime};

use super::{AppState, auth::Auth, error::ApiError};
use crate::pg::node_registry::{JoinTokenId, PoolRecord};

const DEFAULT_TTL_MINUTES: u32 = 60;
const MIN_TTL_MINUTES: u32 = 5;
const MAX_TTL_MINUTES: u32 = 1440;

#[derive(Serialize)]
pub(super) struct NodesResponse {
    server_version: &'static str,
    pools: Vec<PoolResponse>,
}

#[derive(Serialize)]
struct PoolResponse {
    id: PoolId,
    name: String,
    org_id: Option<OrgId>,
    instance: bool,
    nodes: Vec<NodeResponse>,
}

#[derive(Serialize)]
struct NodeResponse {
    id: NodeId,
    name: String,
    online: bool,
    agent_version: String,
    #[serde(with = "time::serde::rfc3339::option")]
    last_heartbeat_at: Option<OffsetDateTime>,
    capabilities: NodeCapabilitiesResponse,
    capacity: Capacity,
    labels: BTreeMap<String, String>,
    live_computers: i64,
    owner: Option<NodeOwnerResponse>,
}

#[derive(Serialize)]
struct NodeOwnerResponse {
    id: UserId,
    email: String,
}

#[derive(Serialize)]
struct NodeCapabilitiesResponse {
    backend: String,
    arch: Arch,
}

#[derive(Deserialize, Default)]
pub(super) struct CreateJoinTokenRequest {
    ttl_minutes: Option<u32>,
}

#[derive(Serialize)]
pub(super) struct CreatedJoinTokenResponse {
    id: JoinTokenId,
    token: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    url: String,
}

pub(super) fn node_link_url(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("http");
    let ws_scheme = if scheme.eq_ignore_ascii_case("https") {
        "wss"
    } else {
        "ws"
    };
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    format!("{ws_scheme}://{host}/v1/node/connect")
}

#[derive(Serialize)]
pub(super) struct JoinTokensResponse {
    join_tokens: Vec<JoinTokenResponse>,
}

#[derive(Serialize)]
struct JoinTokenResponse {
    id: JoinTokenId,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

async fn load_pool(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(OrgId, PoolRecord), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let id = raw_id
        .parse::<PoolId>()
        .map_err(|_| ApiError::BadRequest("invalid pool id".to_owned()))?;
    let pool = state.pools.get_pool(id).await?.ok_or(ApiError::NotFound)?;
    if matches!(pool.org_id, Some(owner) if owner != org) || pool.owner_user_id.is_some() {
        return Err(ApiError::NotFound);
    }
    Ok((org, pool))
}

async fn require_instance_admin_for_pool(
    state: &AppState,
    auth: &Auth,
    pool: &PoolRecord,
) -> Result<(), ApiError> {
    if pool.org_id.is_none() && !auth.0.instance_admin {
        crate::audit::record_denied(
            &state.audit,
            auth.0.org,
            AuditActor::from_principal(auth.0.principal),
            AuditAction::NodeJoinTokenCreated,
            &pool.id.to_string(),
            &auth.audit_context(None, None),
            "instance_admin",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

/// Lists the caller's usable pools with their nodes and live computer counts.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<NodesResponse>, ApiError> {
    auth.require(Permission::PoolsView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let viewer = match auth.0.principal {
        Principal::User(id) => Some(id),
        Principal::ServiceAccount(_) => None,
    };
    let pools = state
        .pools
        .list_pools_with_nodes(org, viewer, auth.0.instance_admin)
        .await?
        .into_iter()
        .map(|pool| PoolResponse {
            id: pool.id,
            name: pool.name,
            org_id: pool.org_id,
            instance: pool.org_id.is_none(),
            nodes: pool
                .nodes
                .into_iter()
                .map(|node| NodeResponse {
                    id: node.id,
                    name: node.name,
                    online: node.online,
                    agent_version: node.agent_version,
                    last_heartbeat_at: node.last_heartbeat_at,
                    capabilities: NodeCapabilitiesResponse {
                        backend: node.capabilities.backend,
                        arch: node.capabilities.arch,
                    },
                    capacity: node.capacity,
                    labels: node.labels,
                    live_computers: node.live_computers,
                    owner: node.owner.map(|owner| NodeOwnerResponse {
                        id: owner.id,
                        email: owner.email,
                    }),
                })
                .collect(),
        })
        .collect();
    Ok(Json(NodesResponse {
        server_version: env!("CARGO_PKG_VERSION"),
        pools,
    }))
}

/// Lists unexpired, unused join tokens for a pool without their token strings.
pub(super) async fn list_join_tokens(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<JoinTokensResponse>, ApiError> {
    let (_, pool) = load_pool(&state, &auth, &raw_id).await?;
    auth.require(Permission::PoolsManage, None)?;
    if pool.org_id.is_none() && !auth.0.instance_admin {
        return Err(ApiError::Forbidden);
    }
    let join_tokens = state
        .pools
        .list_join_tokens(pool.id)
        .await?
        .into_iter()
        .map(|token| JoinTokenResponse {
            id: token.id,
            created_at: token.created_at,
            expires_at: token.expires_at,
        })
        .collect();
    Ok(Json(JoinTokensResponse { join_tokens }))
}

/// Creates a one-time join token for a pool and returns it once.
pub(super) async fn create_join_token(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<CreatedJoinTokenResponse>), ApiError> {
    let (_, pool) = load_pool(&state, &auth, &raw_id).await?;
    auth.require_audited(
        &state,
        Permission::PoolsManage,
        AuditAction::NodeJoinTokenCreated,
        &pool.id.to_string(),
    )
    .await?;
    require_instance_admin_for_pool(&state, &auth, &pool).await?;
    let request = if body.is_empty() {
        CreateJoinTokenRequest::default()
    } else {
        serde_json::from_slice::<CreateJoinTokenRequest>(&body)
            .map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?
    };
    let ttl_minutes = request.ttl_minutes.unwrap_or(DEFAULT_TTL_MINUTES);
    if !(MIN_TTL_MINUTES..=MAX_TTL_MINUTES).contains(&ttl_minutes) {
        return Err(ApiError::BadRequest(format!(
            "ttl_minutes must be between {MIN_TTL_MINUTES} and {MAX_TTL_MINUTES}"
        )));
    }
    let created = state
        .pools
        .create_join_token_with_metadata_audited(
            pool.id,
            Duration::minutes(i64::from(ttl_minutes)),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedJoinTokenResponse {
            id: created.id,
            token: created.token,
            created_at: created.created_at,
            expires_at: created.expires_at,
            url: node_link_url(&headers),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        compute::{Arch, BackendCapabilities, IsolationLevel},
        ids::{ComputerId, NodeId, PoolId},
    };
    use sf_db::{ApiKeys, Tenancy, insert_test_node};
    use sf_proto::node::Capacity;
    use time::Duration;

    use crate::{
        http::test_support::{RouteEnv, send_json, test_env},
        nodes::registry::{NodeHello, NodeRegistry, sha256_bytes},
    };

    fn hello(agent_version: &str, labels: BTreeMap<String, String>) -> NodeHello {
        NodeHello {
            agent_version: agent_version.to_owned(),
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
                vcpus_free: 3,
                memory_mib_total: 16_384,
                memory_mib_free: 8_192,
                disk_gib_total: 100,
                disk_gib_free: 80,
            },
            labels,
        }
    }

    async fn add_node(
        env: &RouteEnv,
        pool: PoolId,
        agent_version: &str,
        labels: BTreeMap<String, String>,
    ) -> NodeId {
        let token = env
            .state
            .pools
            .create_join_token(pool, Duration::minutes(5))
            .await
            .expect("creates join token");
        let record = env
            .state
            .pools
            .redeem_join_token(
                &token,
                sha256_bytes("test-node-secret-value"),
                &hello(agent_version, labels),
            )
            .await
            .expect("redeems")
            .expect("token is valid");
        record.node_id
    }

    async fn user_key(
        env: &RouteEnv,
        email: &str,
        role: Option<BuiltinRole>,
        instance_admin: bool,
    ) -> String {
        let tenancy = Tenancy::new(env.db.clone());
        let user = tenancy
            .create_user(email, email, instance_admin)
            .await
            .expect("creates user");
        if let Some(role) = role {
            tenancy
                .bind_role(env.org, None, Principal::User(user.id), role)
                .await
                .expect("binds role");
        }
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(user.id), "test", None, None)
            .await
            .expect("creates key");
        key
    }

    async fn insert_computer(
        env: &RouteEnv,
        pool: PoolId,
        node: NodeId,
        state: &str,
    ) -> ComputerId {
        let id = ComputerId::new();
        sqlx::query(
            "INSERT INTO computers
             (id, org_id, project_id, pool_id, node_id, spec, persistent, state)
             VALUES ($1, $2, $3, $4, $5, '{}'::jsonb, false, $6)",
        )
        .bind(id.as_uuid())
        .bind(env.org.as_uuid())
        .bind(env.project.as_uuid())
        .bind(pool.as_uuid())
        .bind(node.as_uuid())
        .bind(state)
        .execute(env.db.pool())
        .await
        .expect("inserts computer");
        id
    }

    #[tokio::test]
    async fn nodes_list_includes_org_and_instance_pools_with_details() {
        let Some(env) = test_env().await else { return };
        let org_pool = env
            .state
            .pools
            .create_pool(Some(env.org), "private")
            .await
            .expect("creates org pool");
        let instance_pool = env
            .state
            .pools
            .create_pool(None, "shared")
            .await
            .expect("creates instance pool");
        let other_pool = env
            .state
            .pools
            .create_pool(Some(env.other_org), "other")
            .await
            .expect("creates other org pool");
        let org_node = add_node(
            &env,
            org_pool,
            "0.0.0+abc",
            BTreeMap::from([
                ("name".to_owned(), "builder-1".to_owned()),
                ("region".to_owned(), "eu".to_owned()),
            ]),
        )
        .await;
        let instance_node = add_node(&env, instance_pool, "1.0.0", BTreeMap::new()).await;
        add_node(&env, other_pool, "1.0.0", BTreeMap::new()).await;
        env.state
            .pools
            .set_online(org_node, true)
            .await
            .expect("sets online");
        env.state
            .pools
            .heartbeat(
                org_node,
                Capacity {
                    vcpus_total: 8,
                    vcpus_free: 3,
                    memory_mib_total: 16_384,
                    memory_mib_free: 6_144,
                    disk_gib_total: 100,
                    disk_gib_free: 70,
                },
            )
            .await
            .expect("records heartbeat");
        insert_computer(&env, org_pool, org_node, "running").await;
        insert_computer(&env, org_pool, org_node, "destroyed").await;
        insert_computer(&env, org_pool, org_node, "failed").await;

        let (status, body) =
            send_json(&env.state, "GET", "/v1/nodes", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["server_version"], env!("CARGO_PKG_VERSION"));
        let pools = body["pools"].as_array().expect("pools array");
        assert_eq!(pools.len(), 2);
        let private = pools
            .iter()
            .find(|pool| pool["id"] == org_pool.to_string())
            .expect("org pool listed");
        assert_eq!(private["name"], "private");
        assert_eq!(private["org_id"], env.org.to_string());
        assert_eq!(private["instance"], false);
        let node = &private["nodes"][0];
        assert_eq!(node["id"], org_node.to_string());
        assert_eq!(node["name"], "builder-1");
        assert_eq!(node["online"], true);
        assert_eq!(node["agent_version"], "0.0.0+abc");
        assert!(node["last_heartbeat_at"].is_string());
        assert_eq!(
            node["capabilities"],
            json!({"backend": "fake", "arch": "x86_64"})
        );
        assert_eq!(
            node["capacity"],
            json!({
                "vcpus_total": 8,
                "vcpus_free": 3,
                "memory_mib_total": 16384,
                "memory_mib_free": 6144,
                "disk_gib_total": 100,
                "disk_gib_free": 70,
            })
        );
        assert_eq!(node["labels"], json!({"name": "builder-1", "region": "eu"}));
        assert_eq!(node["live_computers"], 1);
        assert_eq!(node["owner"], Value::Null);

        let shared = pools
            .iter()
            .find(|pool| pool["id"] == instance_pool.to_string())
            .expect("instance pool listed");
        assert_eq!(shared["org_id"], Value::Null);
        assert_eq!(shared["instance"], true);
        assert_eq!(shared["nodes"][0]["id"], instance_node.to_string());
        assert_eq!(shared["nodes"][0]["online"], false);
        assert!(shared["nodes"][0]["last_heartbeat_at"].is_null());
        assert_eq!(shared["nodes"][0]["live_computers"], 0);
        assert!(
            !pools
                .iter()
                .any(|pool| pool["id"] == other_pool.to_string())
        );
        assert!(!body.to_string().contains("test-node-secret-value"));
        assert!(!body.to_string().contains("secret_sha256"));

        let (status, other_body) = send_json(
            &env.state,
            "GET",
            "/v1/nodes",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let other_pools = other_body["pools"].as_array().expect("pools array");
        assert_eq!(other_pools.len(), 2);
        assert!(
            other_pools
                .iter()
                .any(|pool| pool["id"] == instance_pool.to_string())
        );
        assert!(
            !other_pools
                .iter()
                .any(|pool| pool["id"] == org_pool.to_string())
        );

        let (status, _) =
            send_json(&env.state, "GET", "/v1/nodes", Some(&env.viewer_key), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send_json(&env.state, "GET", "/v1/nodes", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn nodes_list_decodes_test_fixture_nodes() {
        let Some(env) = test_env().await else { return };
        let pool = sf_db::insert_test_pool(&env.db, Some(env.org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let (status, body) =
            send_json(&env.state, "GET", "/v1/nodes", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        let pools = body["pools"].as_array().expect("pools array");
        let listed = pools
            .iter()
            .find(|item| item["id"] == pool.to_string())
            .expect("pool listed");
        assert_eq!(listed["nodes"][0]["id"], node.to_string());
        assert_eq!(listed["nodes"][0]["capacity"]["vcpus_total"], 4);
        assert_eq!(listed["nodes"][0]["capacity"]["vcpus_free"], 4);
    }

    #[tokio::test]
    async fn join_tokens_are_created_once_listed_without_secret_and_usable() {
        let Some(env) = test_env().await else { return };
        let pool = env
            .state
            .pools
            .create_pool(Some(env.org), "private")
            .await
            .expect("creates org pool");
        let path = format!("/v1/pools/{pool}/join-tokens");

        let (status, body) = send_json(
            &env.state,
            "POST",
            &path,
            Some(&env.owner_key),
            Some(&json!({"ttl_minutes": 4})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {body}");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &path,
            Some(&env.owner_key),
            Some(&json!({"ttl_minutes": 1441})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, created) =
            send_json(&env.state, "POST", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let token = created["token"]
            .as_str()
            .expect("token is a string")
            .to_owned();
        assert_eq!(token.len(), 64);
        assert!(
            created["id"]
                .as_str()
                .expect("token id")
                .starts_with("jnt_")
        );
        assert!(created["created_at"].is_string());
        assert!(created["expires_at"].is_string());
        assert_eq!(
            created.to_string().matches(&token).count(),
            1,
            "token appears only in its own field"
        );
        let created_id = created["id"].as_str().expect("token id").to_owned();

        let audit: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'node.join_token_created' AND target = $1
             ORDER BY id DESC LIMIT 1",
        )
        .bind(pool.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads audit detail");
        assert_eq!(audit["ttl_seconds"], 3600);
        assert_eq!(audit["pool_id"], pool.to_string());
        assert_eq!(audit["org_id"], env.org.to_string());

        let (status, listed) =
            send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {listed}");
        let tokens = listed["join_tokens"].as_array().expect("join_tokens array");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0]["id"], created_id.as_str());
        assert!(tokens[0]["created_at"].is_string());
        assert!(tokens[0]["expires_at"].is_string());
        assert!(tokens[0].get("token").is_none());
        assert!(!listed.to_string().contains(&token));

        let registered = env
            .state
            .pools
            .redeem_join_token(
                &token,
                sha256_bytes("node-secret-value"),
                &hello("0.0.0+abc", BTreeMap::new()),
            )
            .await
            .expect("redeem runs");
        let registered = registered.expect("join token registers a node");
        assert_eq!(registered.pool_id, pool);

        let (status, _) = send_json(
            &env.state,
            "POST",
            &path,
            Some(&env.owner_key),
            Some(&json!({"ttl_minutes": 1440})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (_, listed) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        let tokens = listed["join_tokens"].as_array().expect("join_tokens array");
        assert_eq!(tokens.len(), 1);

        let (status, expired_body) = send_json(
            &env.state,
            "POST",
            &path,
            Some(&env.owner_key),
            Some(&json!({"ttl_minutes": 5})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {expired_body}");
        let expired_id = expired_body["id"]
            .as_str()
            .expect("expired token id")
            .to_owned();
        assert_ne!(expired_id, created_id);
        let expired_token = expired_body["token"].as_str().expect("token").to_owned();
        sqlx::query(
            "UPDATE node_join_tokens
             SET expires_at = now() - interval '1 minute'
             WHERE token_sha256 = $1",
        )
        .bind(sha256_bytes(&expired_token).to_vec())
        .execute(env.db.pool())
        .await
        .expect("expires token");
        let (_, listed) = send_json(&env.state, "GET", &path, Some(&env.owner_key), None).await;
        let tokens = listed["join_tokens"].as_array().expect("join_tokens array");
        assert_eq!(tokens.len(), 1);
        assert!(!tokens.iter().any(|item| item["id"] == expired_id.as_str()));
        assert!(!listed.to_string().contains(&expired_token));
    }

    #[tokio::test]
    async fn join_token_permissions_cover_roles_instance_pools_and_cross_org() {
        let Some(env) = test_env().await else { return };
        let org_pool = env
            .state
            .pools
            .create_pool(Some(env.org), "private")
            .await
            .expect("creates org pool");
        let instance_pool = env
            .state
            .pools
            .create_pool(None, "shared")
            .await
            .expect("creates instance pool");
        let org_path = format!("/v1/pools/{org_pool}/join-tokens");
        let instance_path = format!("/v1/pools/{instance_pool}/join-tokens");

        let (status, _) = send_json(
            &env.state,
            "POST",
            &org_path,
            Some(&env.member_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            send_json(&env.state, "GET", &org_path, Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &org_path,
            Some(&env.viewer_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let admin_key = user_key(&env, "admin@example.com", Some(BuiltinRole::Admin), false).await;
        let (status, admin_created) = send_json(
            &env.state,
            "POST",
            &org_path,
            Some(&admin_key),
            Some(&json!({"ttl_minutes": 15})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {admin_created}");

        let (status, owner_created) = send_json(
            &env.state,
            "POST",
            &org_path,
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {owner_created}");

        let (status, body) = send_json(
            &env.state,
            "POST",
            &instance_path,
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &instance_path,
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let instance_admin_key = user_key(&env, "instance-admin@example.com", None, true).await;
        let (status, instance_created) = send_json(
            &env.state,
            "POST",
            &instance_path,
            Some(&instance_admin_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "response was {instance_created}"
        );
        let (status, _) = send_json(
            &env.state,
            "GET",
            &instance_path,
            Some(&instance_admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send_json(
            &env.state,
            "POST",
            &org_path,
            Some(&env.other_org_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) =
            send_json(&env.state, "GET", &org_path, Some(&env.other_org_key), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/pools/{}/join-tokens", PoolId::new()),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let denied_audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'node.join_token_created'
               AND target = $1
               AND detail->>'outcome' = 'denied'
               AND detail->>'reason' = 'pools.manage'",
        )
        .bind(org_pool.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts denied audit rows");
        assert_eq!(denied_audit, 2);

        let denied_instance: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'node.join_token_created'
               AND target = $1
               AND detail->>'outcome' = 'denied'
               AND detail->>'reason' = 'instance_admin'",
        )
        .bind(instance_pool.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts instance admin denial");
        assert_eq!(denied_instance, 1);

        let created_audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'node.join_token_created'
               AND detail->>'ttl_seconds' IS NOT NULL
               AND target = $1",
        )
        .bind(org_pool.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts creation audit rows");
        assert_eq!(created_audit, 2);

        let other_org = env.other_org;
        let other_pool = env
            .state
            .pools
            .create_pool(Some(other_org), "other")
            .await
            .expect("creates other org pool");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/pools/{other_pool}/join-tokens"),
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
