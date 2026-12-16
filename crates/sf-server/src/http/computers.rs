//! Computer HTTP handlers.

use std::{collections::BTreeMap, time::Duration};

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::Permission,
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
        Retention, StopMode,
    },
    ids::{ComputerId, NodeId, ProjectId},
};
use sf_db::ComputerRow;
use sf_proto::node::{Command, CommandOutcome};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_LIMIT: u32 = 100;

#[derive(Deserialize)]
pub(super) struct CreateComputerRequest {
    name: Option<String>,
    resources: Option<ResourcesRequest>,
    persistent: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct ResourcesRequest {
    vcpus: Option<i64>,
    memory_mib: Option<i64>,
    disk_gib: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct StopComputerRequest {
    mode: StopMode,
}

#[derive(Serialize)]
pub(super) struct ComputerResponse {
    id: ComputerId,
    project_id: ProjectId,
    name: Option<String>,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    persistent: bool,
    resources: Resources,
    node_id: Option<NodeId>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    started_at: Option<OffsetDateTime>,
}

impl ComputerResponse {
    fn from_row(row: ComputerRow) -> Self {
        let (state, reason) = match &row.state {
            ComputerState::Pending => ("pending", None),
            ComputerState::Creating => ("creating", None),
            ComputerState::Running => ("running", None),
            ComputerState::Paused => ("paused", None),
            ComputerState::Suspended => ("suspended", None),
            ComputerState::Stopped => ("stopped", None),
            ComputerState::Destroyed => ("destroyed", None),
            ComputerState::Failed { reason } => ("failed", Some(reason.clone())),
        };
        Self {
            id: row.id,
            project_id: row.project_id,
            name: row.name,
            state,
            reason,
            persistent: row.persistent,
            resources: row.spec.resources,
            node_id: row.node_id,
            created_at: row.created_at,
            started_at: row.started_at,
        }
    }

    fn with_state(mut self, state: &'static str) -> Self {
        self.state = state;
        self.reason = None;
        self
    }
}

async fn resolve_project(
    state: &AppState,
    auth: &Auth,
    slug: &str,
) -> Result<sf_db::Project, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    state
        .tenancy
        .get_project_by_slug(org, slug)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn load_computer(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<ComputerRow, ApiError> {
    let id = raw_id
        .parse::<ComputerId>()
        .map_err(|_| ApiError::BadRequest("invalid computer id".to_owned()))?;
    let row = state.computers.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(row.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    Ok(row)
}

const DEFAULT_VCPUS: i64 = 2;
const DEFAULT_MEMORY_MIB: i64 = 2048;
const DEFAULT_DISK_GIB: i64 = 10;

fn validate_resources(resources: Option<ResourcesRequest>) -> Result<Resources, ApiError> {
    let resources = resources.unwrap_or(ResourcesRequest {
        vcpus: None,
        memory_mib: None,
        disk_gib: None,
    });
    let vcpus = resources.vcpus.unwrap_or(DEFAULT_VCPUS);
    let memory_mib = resources.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB);
    let disk_gib = resources.disk_gib.unwrap_or(DEFAULT_DISK_GIB);
    if !(1..=64).contains(&vcpus) {
        return Err(ApiError::BadRequest(
            "vcpus must be between 1 and 64".to_owned(),
        ));
    }
    if !(128..=262_144).contains(&memory_mib) {
        return Err(ApiError::BadRequest(
            "memory_mib must be between 128 and 262144".to_owned(),
        ));
    }
    if !(1..=1024).contains(&disk_gib) {
        return Err(ApiError::BadRequest(
            "disk_gib must be between 1 and 1024".to_owned(),
        ));
    }
    let vcpus = u16::try_from(vcpus)
        .map_err(|_| ApiError::BadRequest("vcpus must be between 1 and 64".to_owned()))?;
    let memory_mib = u32::try_from(memory_mib)
        .map_err(|_| ApiError::BadRequest("memory_mib is out of range".to_owned()))?;
    let disk_gib = u32::try_from(disk_gib)
        .map_err(|_| ApiError::BadRequest("disk_gib is out of range".to_owned()))?;
    Ok(Resources {
        vcpus,
        memory_mib,
        disk_gib,
    })
}

/// Creates a pending computer in the project's default pool.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
    payload: Result<Json<CreateComputerRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ComputerResponse>), ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    auth.require(Permission::ComputersManage, Some(project.id))?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let resources = validate_resources(request.resources)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let pool_id = state
        .pools
        .default_pool_for_org(org)
        .await?
        .ok_or_else(|| ApiError::Conflict("no pool available for org".to_owned()))?;
    let persistent = request.persistent.unwrap_or(false);
    let retention = if persistent {
        Retention::Persistent {
            idle_suspend_secs: 1800,
        }
    } else {
        Retention::Ephemeral { ttl_secs: 3600 }
    };
    let spec = ComputerSpec {
        boot: BootSource::Oci {
            reference: "sf/dev".to_owned(),
            digest: String::new(),
        },
        resources,
        retention,
        egress: EgressPolicy {
            default: state.default_egress,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
        },
        env: BTreeMap::new(),
        min_isolation: IsolationLevel::MicroVm,
        arch: None,
        node_selector: BTreeMap::new(),
    };
    let row = state
        .computers
        .create(sf_db::NewComputer {
            org_id: org,
            project_id: project.id,
            pool_id,
            name: request.name,
            spec,
            created_by: auth.0.principal,
        })
        .await?;
    Ok((StatusCode::CREATED, Json(ComputerResponse::from_row(row))))
}

/// Lists up to 100 computers in the project, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
) -> Result<Json<Vec<ComputerResponse>>, ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    auth.require(Permission::ComputersView, Some(project.id))?;
    let rows = state
        .computers
        .list_for_project(project.id, LIST_LIMIT)
        .await?;
    Ok(Json(
        rows.into_iter().map(ComputerResponse::from_row).collect(),
    ))
}

/// Returns one computer in the caller's org.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    auth.require(Permission::ComputersView, Some(row.project_id))?;
    Ok(Json(ComputerResponse::from_row(row)))
}

/// Stops a computer by sending a command to its node.
pub(super) async fn stop(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<StopComputerRequest>, JsonRejection>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    auth.require(Permission::ComputersManage, Some(row.project_id))?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let command = Command::StopComputer {
        computer_id: row.id,
        mode: request.mode,
    };
    send_lifecycle_command(&state, &row, command).await?;
    let implied_state = match request.mode {
        StopMode::Pause => "paused",
        StopMode::Suspend => "suspended",
        StopMode::Shutdown | StopMode::Kill => "stopped",
    };
    Ok(Json(
        ComputerResponse::from_row(row).with_state(implied_state),
    ))
}

/// Starts a computer by sending a command to its node.
pub(super) async fn start(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ComputerResponse>, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    auth.require(Permission::ComputersManage, Some(row.project_id))?;
    let command = Command::StartComputer {
        computer_id: row.id,
    };
    send_lifecycle_command(&state, &row, command).await?;
    Ok(Json(ComputerResponse::from_row(row).with_state("running")))
}

async fn send_lifecycle_command(
    state: &AppState,
    row: &ComputerRow,
    command: Command,
) -> Result<(), ApiError> {
    let node = row
        .node_id
        .ok_or_else(|| ApiError::Conflict("computer has no node".to_owned()))?;
    let outcome = state
        .hub
        .send_command(node, command, COMMAND_TIMEOUT)
        .await
        .map_err(|error| ApiError::Conflict(error.to_string()))?;
    match outcome {
        CommandOutcome::Ok => Ok(()),
        CommandOutcome::Error { message, .. } => Err(ApiError::Conflict(message)),
        CommandOutcome::Snapshot(_) => {
            Err(ApiError::Conflict("unexpected snapshot outcome".to_owned()))
        }
    }
}

/// Destroys a computer through its node, refusing when the node is offline.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let row = load_computer(&state, &auth, &raw_id).await?;
    auth.require(Permission::ComputersManage, Some(row.project_id))?;
    if row.state == ComputerState::Destroyed {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Some(node) = row.node_id {
        if !state.hub.is_connected(node) {
            return Err(ApiError::Conflict("node_offline".to_owned()));
        }
        match state
            .hub
            .send_command(
                node,
                Command::DestroyComputer {
                    computer_id: row.id,
                },
                COMMAND_TIMEOUT,
            )
            .await
        {
            Ok(CommandOutcome::Ok | CommandOutcome::Snapshot(_)) => {}
            Ok(CommandOutcome::Error { message, .. }) => {
                tracing::warn!(
                    computer_id = %row.id,
                    node_id = %node,
                    message = %message,
                    "node failed to destroy computer"
                );
            }
            Err(error) => {
                tracing::warn!(
                    computer_id = %row.id,
                    node_id = %node,
                    error = %error,
                    "failed to send destroy command to node"
                );
                return Err(ApiError::Conflict("node_offline".to_owned()));
            }
        }
    }
    state
        .computers
        .set_state(row.id, &ComputerState::Destroyed)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use crate::{
        control::{
            ingest::ControlEvents,
            scheduler::Scheduler,
            test_support::{IdentityFile, RunningNode, WAIT_TIMEOUT, spawn_node, wait_until},
        },
        http::{
            AppState,
            test_support::{RouteEnv, request, send_json, test_env},
        },
        nodes::{HubConfig, NodeHub, NodeRegistry, router as node_router},
    };
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{
            BootSource, ComputerState, EgressDefault, EgressPolicy, IsolationLevel, Retention,
        },
        ids::ComputerId,
    };
    use sf_db::{Computers, Sessions, insert_test_node};
    use tokio::{net::TcpListener, task::JoinHandle};

    fn create_body(name: Option<&str>, persistent: Option<bool>) -> Value {
        let mut body = json!({
            "resources": {"vcpus": 2, "memory_mib": 1024, "disk_gib": 10},
        });
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        if let Some(persistent) = persistent {
            body["persistent"] = json!(persistent);
        }
        body
    }

    async fn create_pool(env: &RouteEnv) -> sf_core::ids::PoolId {
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool")
    }

    async fn create_computer(env: &RouteEnv, body: &Value) -> ComputerId {
        let (status, value) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {value}");
        value["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses")
    }

    async fn set_created_at(env: &RouteEnv, id: ComputerId, at: time::OffsetDateTime) {
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
    }

    struct Server {
        task: JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct NodeEnv {
        env: RouteEnv,
        backend: Arc<FakeBackend>,
        _identity: IdentityFile,
        node: RunningNode,
        _server: Server,
    }

    impl NodeEnv {
        async fn start(env: RouteEnv) -> Self {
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
            let registry: Arc<dyn NodeRegistry> = env.state.pools.clone();
            let control_events = Arc::new(ControlEvents::new(
                Computers::new(env.db.clone()),
                Sessions::new(env.db.clone()),
                Arc::clone(&env.state.events),
                Arc::clone(&env.state.bus),
                Duration::from_millis(200),
            ));
            let hub = NodeHub::new(
                registry.clone(),
                control_events.clone(),
                HubConfig {
                    heartbeat_secs: 1,
                    lease_secs: 5,
                },
            );
            control_events.set_hub(hub.clone());
            let app = node_router(hub.clone());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds listener");
            let addr = listener.local_addr().expect("listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let mut capabilities = FakeBackend::default_capabilities();
            capabilities.isolation = IsolationLevel::MicroVm;
            let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
            let backend = Arc::new(FakeBackend::new(capabilities, guest));
            let identity = IdentityFile::new("http-computers");
            let node = spawn_node(
                format!("ws://{addr}/v1/node/connect"),
                &identity,
                Some(join_token),
                Arc::clone(&backend),
            );
            wait_until(
                || async {
                    let listed = env.state.pools.list().await.expect("lists nodes");
                    listed
                        .iter()
                        .any(|node| node.online && hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            let state = AppState {
                authenticator: Arc::clone(&env.state.authenticator),
                tenancy: Arc::clone(&env.state.tenancy),
                computers: Arc::clone(&env.state.computers),
                sessions: Arc::clone(&env.state.sessions),
                login_tokens: Arc::clone(&env.state.login_tokens),
                login_limiter: env.state.login_limiter.clone(),
                pools: Arc::clone(&env.state.pools),
                events: Arc::clone(&env.state.events),
                bus: Arc::clone(&env.state.bus),
                hub: hub.clone(),
                orchestrator: Arc::clone(&env.state.orchestrator),
                default_min_isolation: env.state.default_min_isolation,
                default_egress: env.state.default_egress,
            };
            let env = RouteEnv { state, ..env };
            Self {
                env,
                backend,
                _identity: identity,
                node,
                _server: Server { task },
            }
        }
    }

    #[tokio::test]
    async fn create_list_get_and_delete_computer_round_trip() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(Some("dev"), None)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id: ComputerId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        assert_eq!(created["project_id"], json!(env.project.to_string()));
        assert_eq!(created["name"], "dev");
        assert_eq!(created["state"], "pending");
        assert!(created.get("reason").is_none());
        assert_eq!(created["persistent"], false);
        assert_eq!(
            created["resources"],
            json!({"vcpus": 2, "memory_mib": 1024, "disk_gib": 10})
        );
        assert!(created["node_id"].is_null());
        assert!(created["created_at"].is_string());
        assert!(created["started_at"].is_null());
        assert!(created.get("spec").is_none());
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            stored.spec.boot,
            BootSource::Oci {
                reference: "sf/dev".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(
            stored.spec.retention,
            Retention::Ephemeral { ttl_secs: 3600 }
        );
        assert_eq!(stored.spec.egress, EgressPolicy::default());
        assert_eq!(stored.spec.min_isolation, IsolationLevel::MicroVm);
        assert_eq!(stored.spec.arch, None);
        assert!(stored.spec.node_selector.is_empty());
        assert_eq!(
            stored.created_by,
            sf_core::authz::Principal::User(env.owner_user)
        );

        let (status, persistent) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(Some("keep"), Some(true))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {persistent}");
        let persistent_id: ComputerId = persistent["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        assert_eq!(persistent["persistent"], true);
        let stored_persistent = env
            .state
            .computers
            .get(persistent_id)
            .await
            .expect("gets persistent")
            .expect("persistent exists");
        assert_eq!(
            stored_persistent.spec.retention,
            Retention::Persistent {
                idle_suspend_secs: 1800
            }
        );

        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&env, id, base).await;
        set_created_at(&env, persistent_id, base + time::Duration::seconds(10)).await;
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ids: Vec<String> = listed
            .as_array()
            .expect("list is array")
            .iter()
            .map(|item| item["id"].as_str().expect("id is string").to_owned())
            .collect();
        assert_eq!(ids, vec![persistent_id.to_string(), id.to_string()]);

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], id.to_string());
        assert_eq!(fetched["name"], "dev");

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{persistent_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let destroyed = env
            .state
            .computers
            .get(persistent_id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(destroyed.state, ComputerState::Destroyed);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{persistent_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], id.to_string());

        env.state
            .computers
            .set_state(
                id,
                &ComputerState::Failed {
                    reason: "out of memory".to_owned(),
                },
            )
            .await
            .expect("marks failed");
        let (status, failed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["reason"], "out of memory");
    }

    #[tokio::test]
    async fn create_computer_defaults_resources_when_omitted() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert!(created["name"].is_null());
        assert_eq!(
            created["resources"],
            json!({"vcpus": 2, "memory_mib": 2048, "disk_gib": 10})
        );

        let (status, partial) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 4}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {partial}");
        assert_eq!(
            partial["resources"],
            json!({"vcpus": 4, "memory_mib": 2048, "disk_gib": 10})
        );
    }

    #[tokio::test]
    async fn create_computer_uses_configured_default_egress() {
        let Some(mut env) = test_env().await else {
            return;
        };
        let _pool = create_pool(&env).await;
        env.state.default_egress = EgressDefault::Allow;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            stored.spec.egress,
            EgressPolicy {
                default: EgressDefault::Allow,
                allow_hosts: Vec::new(),
                deny_hosts: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn create_computer_validates_resource_ranges_and_body() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let invalid = [
            json!({"resources": {"vcpus": 0, "memory_mib": 512, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 65, "memory_mib": 512, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 127, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 262145, "disk_gib": 1}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 0}}),
            json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1025}}),
        ];
        for body in invalid {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert_eq!(response["error"]["code"], "bad_request");
        }

        let response = request(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": "nope"})),
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            None,
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn create_computer_without_pool_conflicts() {
        let Some(env) = test_env().await else { return };
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let message = body["error"]["message"]
            .as_str()
            .expect("message is string");
        assert!(message.contains("pool"), "message was {message:?}");
    }

    #[tokio::test]
    async fn viewer_cannot_create_or_delete_computers() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.viewer_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.viewer_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.viewer_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(stored.state, ComputerState::Pending);

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().expect("array").len(), 1);
    }

    #[tokio::test]
    async fn key_from_another_org_gets_not_found_for_computer_and_project() {
        let Some(env) = test_env().await else { return };
        let _pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/computers/{id}"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/computers",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.other_org_key),
            Some(&create_body(None, None)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.other_org_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/unknown/computers",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn stop_and_start_without_node_or_connection_conflict() {
        let Some(env) = test_env().await else { return };
        let pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "computer has no node");
        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/start"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "computer has no node");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "explode"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let node = insert_test_node(&env.db, pool).await;
        assert!(
            env.state
                .computers
                .assign_node(id, node)
                .await
                .expect("assigns node")
        );
        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "kill"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node not connected");
    }

    #[tokio::test]
    async fn stop_returns_conflict_with_the_node_error_message() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;
        let node_id = env
            .state
            .pools
            .list()
            .await
            .expect("lists nodes")
            .into_iter()
            .find(|node| env.state.hub.is_connected(node.node_id))
            .expect("node is connected")
            .node_id;
        assert!(
            env.state
                .computers
                .assign_node(id, node_id)
                .await
                .expect("assigns node")
        );

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["message"], "not found");

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn stop_and_start_responses_carry_the_implied_state_for_each_mode() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;

        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            Arc::clone(&env.state.pools) as Arc<dyn NodeRegistry>,
            env.state.hub.clone(),
        );
        assert_eq!(scheduler.run_once().await.expect("runs scheduler"), 1);
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;

        for (mode, expected_name, expected_state) in [
            ("pause", "paused", ComputerState::Paused),
            ("suspend", "suspended", ComputerState::Suspended),
            ("shutdown", "stopped", ComputerState::Stopped),
            ("kill", "stopped", ComputerState::Stopped),
        ] {
            let (status, stopped) = send_json(
                &env.state,
                "POST",
                &format!("/v1/computers/{id}/stop"),
                Some(&env.owner_key),
                Some(&json!({"mode": mode})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "mode {mode} gave {stopped}");
            assert_eq!(
                stopped["state"], expected_name,
                "mode {mode} response was {stopped}"
            );
            let state_for_wait = expected_state.clone();
            wait_until(
                move || {
                    let state = state_for_wait.clone();
                    async move {
                        env.state
                            .computers
                            .get(id)
                            .await
                            .expect("gets computer")
                            .is_some_and(|row| row.state == state)
                    }
                },
                WAIT_TIMEOUT,
            )
            .await;

            let (status, started) = send_json(
                &env.state,
                "POST",
                &format!("/v1/computers/{id}/start"),
                Some(&env.owner_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "start gave {started}");
            assert_eq!(started["state"], "running");
            wait_until(
                || async {
                    env.state
                        .computers
                        .get(id)
                        .await
                        .expect("gets computer")
                        .is_some_and(|row| row.state == ComputerState::Running)
                },
                WAIT_TIMEOUT,
            )
            .await;
        }

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn stop_start_and_delete_round_trip_through_real_node() {
        let Some(env) = test_env().await else { return };
        let node_env = NodeEnv::start(env).await;
        let env = &node_env.env;
        let id = create_computer(env, &create_body(Some("dev"), None)).await;

        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            Arc::clone(&env.state.pools) as Arc<dyn NodeRegistry>,
            env.state.hub.clone(),
        );
        assert_eq!(scheduler.run_once().await.expect("runs scheduler"), 1);
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;

        let (status, stopped) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/stop"),
            Some(&env.owner_key),
            Some(&json!({"mode": "pause"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {stopped}");
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Paused)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert_eq!(
            node_env
                .backend
                .state(id)
                .await
                .expect("reads backend state"),
            ComputerState::Paused
        );

        let (status, started) = send_json(
            &env.state,
            "POST",
            &format!("/v1/computers/{id}/start"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {started}");
        wait_until(
            || async {
                env.state
                    .computers
                    .get(id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert_eq!(
            node_env
                .backend
                .state(id)
                .await
                .expect("reads backend state"),
            ComputerState::Running
        );

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            node_env.backend.state(id).await.is_err(),
            "destroy command removes the computer from the node"
        );
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(stored.state, ComputerState::Destroyed);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        node_env.node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn delete_returns_conflict_when_node_is_offline() {
        let Some(env) = test_env().await else { return };
        let pool = create_pool(&env).await;
        let id = create_computer(&env, &create_body(Some("dev"), None)).await;
        let node = insert_test_node(&env.db, pool).await;
        assert!(
            env.state
                .computers
                .assign_node(id, node)
                .await
                .expect("assigns node")
        );

        let (status, body) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/computers/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
        let stored = env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(stored.state, ComputerState::Creating);
    }
}
