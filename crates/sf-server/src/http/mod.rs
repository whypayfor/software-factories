//! HTTP API state, router and extractors.

mod api_keys;
mod audit;
pub mod auth;
mod computers;
pub mod error;
mod exec;
mod files;
mod github;
pub(crate) mod goal_files;
mod goals;
mod inbox;
mod invites;
pub(crate) mod login;
mod members;
mod memories;
mod minions;
mod models;
mod nodes;
#[cfg(test)]
mod org_tests;
mod personal_nodes;
mod projects;
mod providers;
mod routes;
mod secrets;
mod service_accounts;
mod sessions;
mod setup;
mod sse;
mod teams;
mod voice;
pub(crate) mod web;

use std::sync::Arc;

use axum::Router;
use sf_core::{
    compute::{EgressDefault, IsolationLevel},
    store::{BlobStore, EventBus, EventStore},
};
use sf_db::{
    AuditLog, Computers, Db, GithubStore, LoginTokens, Providers, Secrets, Sessions, Tenancy,
};

use std::path::PathBuf;

use crate::voice::VoiceManifest;

use self::{auth::Authenticator, login::LoginLimiter};
use crate::{
    control::{SecretDeliverer, SessionOrchestrator},
    nodes::NodeHub,
    pg::PgNodeRegistry,
};

/// Shared state available to HTTP handlers.
#[derive(Clone)]
pub struct AppState {
    /// Resolves bearer tokens to authentication contexts.
    pub authenticator: Arc<dyn Authenticator>,
    /// Database pool for setup status queries.
    pub db: Db,
    /// Append-only audit log.
    pub audit: AuditLog,
    /// Tenancy repository for orgs, users and projects.
    pub tenancy: Arc<Tenancy>,
    /// Provider repository for provider management routes.
    pub providers: Arc<Providers>,
    /// Secret repository for secret management routes.
    pub secrets: Arc<Secrets>,
    /// Secret delivery and use recording.
    pub secret_delivery: Arc<SecretDeliverer>,
    /// Whether provider test requests may reach non-public addresses.
    pub allow_private_providers: bool,
    /// Computer repository.
    pub computers: Arc<Computers>,
    /// Session repository.
    pub sessions: Arc<Sessions>,
    /// Login token repository.
    pub(crate) login_tokens: Arc<LoginTokens>,
    /// Failed sign-in attempt limiter.
    pub(crate) login_limiter: LoginLimiter,
    /// Pool and node registry.
    pub pools: Arc<PgNodeRegistry>,
    /// Session event store.
    pub events: Arc<dyn EventStore>,
    /// Session event bus.
    pub bus: Arc<dyn EventBus>,
    /// Live node hub.
    pub hub: NodeHub,
    /// Blob store holding goal file objects.
    pub blob_store: Arc<dyn BlobStore>,
    /// Session orchestrator.
    pub orchestrator: Arc<SessionOrchestrator>,
    /// Minimum isolation required by new sessions.
    pub default_min_isolation: IsolationLevel,
    /// Default egress policy for new computers.
    pub default_egress: EgressDefault,
    /// Directory holding voice model files.
    pub voice_dir: PathBuf,
    /// Whether voice model files sit directly in `voice_dir`.
    pub voice_dir_override: bool,
    /// Pinned voice model manifest.
    pub voice_manifest: &'static VoiceManifest,
}

impl AppState {
    /// Creates an organisation management repository backed by this state's db.
    pub(crate) fn org_store(&self) -> sf_db::OrgStore {
        sf_db::OrgStore::new(self.db.clone())
    }

    /// Creates a minion repository backed by this state's db.
    pub(crate) fn minion_store(&self) -> sf_db::MinionStore {
        sf_db::MinionStore::new(self.db.clone())
    }

    /// Creates a goal repository backed by this state's db.
    pub(crate) fn goal_store(&self) -> sf_db::GoalStore {
        sf_db::GoalStore::new(self.db.clone())
    }

    /// Creates a goal file store backed by this state's db and blob store.
    pub(crate) fn goal_file_store(&self) -> sf_db::GoalFileStore {
        sf_db::GoalFileStore::new(self.db.clone(), Arc::clone(&self.blob_store))
    }

    /// Creates a GitHub repository backed by this state's db and secret key.
    pub(crate) fn github_store(&self) -> GithubStore {
        GithubStore::from_secrets(self.db.clone(), self.secrets.as_ref().clone())
    }
}

/// Builds the HTTP API router.
pub fn router(state: AppState) -> Router {
    routes::router(state)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use async_trait::async_trait;
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
        response::IntoResponse,
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{AuthContext, Permission, Principal},
        ids::{OrgId, ProjectId, UserId},
        store::StoreError,
    };
    use sf_db::test_db;
    use tower::ServiceExt;

    use super::{
        AppState,
        auth::{Auth, Authenticated, Authenticator},
        error::ApiError,
        router,
    };

    const VALID_TOKEN: &str = "test-token";

    struct FixedAuthenticator {
        context: AuthContext,
    }

    #[async_trait]
    impl Authenticator for FixedAuthenticator {
        async fn authenticate(
            &self,
            bearer_token: &str,
        ) -> Result<Option<Authenticated>, ApiError> {
            if bearer_token == VALID_TOKEN {
                Ok(Some(Authenticated {
                    context: self.context.clone(),
                    credential: Some(sf_db::AuditCredential::LoginToken),
                }))
            } else {
                Ok(None)
            }
        }
    }

    fn context() -> AuthContext {
        AuthContext {
            principal: Principal::User(UserId::new()),
            org: Some(OrgId::new()),
            instance_admin: false,
            org_permissions: BTreeSet::from([
                Permission::SessionsCreate,
                Permission::MembersView,
                Permission::ApiKeysManageOwn,
            ]),
            project_permissions: Vec::new(),
        }
    }

    async fn state(context: AuthContext) -> Option<AppState> {
        let db = test_db().await?;
        let authenticator = std::sync::Arc::new(FixedAuthenticator { context });
        Some(super::test_support::state_with(db, authenticator))
    }

    async fn send(state: AppState, request: Request<Body>) -> (StatusCode, Value, String) {
        let response = router(state)
            .oneshot(request)
            .await
            .expect("request succeeds");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf-8");
        let value = serde_json::from_str(&text).expect("body is json");
        (status, value, text)
    }

    fn get(path: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(path)
            .body(Body::empty())
            .expect("request builds")
    }

    fn get_with_auth(path: &str, authorization: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(path)
            .header(header::AUTHORIZATION, authorization)
            .body(Body::empty())
            .expect("request builds")
    }

    #[tokio::test]
    async fn healthz_returns_ok_without_authentication() {
        let Some(state) = state(context()).await else {
            return;
        };
        let (status, body, _) = send(state, get("/healthz")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"status": "ok"}));
    }

    #[tokio::test]
    async fn whoami_returns_full_context_for_valid_token() {
        let ctx = context();
        let Some(state) = state(ctx.clone()).await else {
            return;
        };
        let (status, body, _) = send(
            state,
            get_with_auth("/v1/whoami", &format!("Bearer {VALID_TOKEN}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let principal = serde_json::to_value(ctx.principal).expect("principal serializes");
        assert_eq!(
            body,
            json!({
                "principal": principal,
                "org": ctx.org.map(|org| org.to_string()),
                "org_name": null,
                "user": null,
                "instance_admin": false,
                "permissions": ["api_keys.manage_own", "members.view", "sessions.create"],
            })
        );
    }

    #[tokio::test]
    async fn whoami_rejects_missing_authorization_header() {
        let Some(state) = state(context()).await else {
            return;
        };
        let (status, body, _) = send(state, get("/v1/whoami")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn whoami_rejects_non_bearer_scheme() {
        let Some(state) = state(context()).await else {
            return;
        };
        let (status, body, _) = send(
            state,
            get_with_auth("/v1/whoami", &format!("Basic {VALID_TOKEN}")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn whoami_rejects_unknown_token() {
        let Some(state) = state(context()).await else {
            return;
        };
        let (status, body, _) =
            send(state, get_with_auth("/v1/whoami", "Bearer wrong-token")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn unknown_path_returns_not_found_error() {
        let Some(state) = state(context()).await else {
            return;
        };
        let (status, body, _) = send(state, get("/v1/unknown")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"error": {"code": "not_found", "message": "not found"}})
        );
    }

    #[tokio::test]
    async fn require_returns_forbidden_for_missing_permission() {
        let auth = Auth(context(), sf_db::AuditContext::default());
        let error = auth
            .require(Permission::InstanceManage, Some(ProjectId::new()))
            .expect_err("permission is not granted");
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("body is json");
        assert_eq!(
            body,
            json!({"error": {"code": "forbidden", "message": "forbidden"}})
        );
    }

    #[tokio::test]
    async fn internal_error_does_not_leak_its_cause() {
        let error = ApiError::Internal(Box::new(std::io::Error::other("secret database password")));
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf-8");
        assert!(!text.contains("secret"));
        let body: Value = serde_json::from_str(&text).expect("body is json");
        assert_eq!(
            body,
            json!({"error": {"code": "internal", "message": "internal error"}})
        );
    }

    #[test]
    fn store_errors_map_to_api_errors() {
        assert!(matches!(
            ApiError::from(StoreError::NotFound),
            ApiError::NotFound
        ));
        assert!(matches!(
            ApiError::from(StoreError::Conflict("already exists".to_owned())),
            ApiError::Conflict(message) if message == "already exists"
        ));
        assert!(matches!(
            ApiError::from(StoreError::Backend(Box::new(std::io::Error::other(
                "connection refused"
            )))),
            ApiError::Internal(_)
        ));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use axum::{
        Router,
        body::Body,
        http::{Method, Request, StatusCode, header},
        response::Response,
    };
    use http_body_util::BodyExt;
    use serde_json::Value;
    use sf_core::{
        authz::{BuiltinRole, Principal},
        compute::{EgressDefault, IsolationLevel},
        ids::{OrgId, ProjectId, UserId},
        memory::MemoryBlobStore,
        policy::Policy,
        session::Session,
        store::{BlobStore, EventBus, EventStore, JobQueue},
    };
    use sf_db::{
        ApiKeys, AuditLog, Computers, Db, NewSession, PgEventStore, PgJobQueue, Sessions, Tenancy,
        test_db,
    };
    use sf_gateway::token::TokenSigner;
    use tower::ServiceExt;

    use super::{AppState, auth::Authenticator, login::LoginLimiter, router};
    use crate::{
        control::{
            OrchestratorConfig, SecretDeliverer, SessionOrchestrator, ingest::ControlEvents,
        },
        nodes::{HubConfig, NodeHub, NodeRegistry},
        pg::{PgAuthenticator, PgNodeRegistry},
    };

    pub(crate) fn state_with(db: Db, authenticator: Arc<dyn Authenticator>) -> AppState {
        let tenancy = Arc::new(Tenancy::new(db.clone()));
        let audit = AuditLog::new(db.clone());
        let computers = Arc::new(Computers::new(db.clone()));
        let sessions = Arc::new(Sessions::new(db.clone()));
        let login_tokens = Arc::new(sf_db::LoginTokens::new(db.clone()));
        let pools = Arc::new(PgNodeRegistry::new(db.clone()));
        let registry: Arc<dyn NodeRegistry> = pools.clone();
        let events: Arc<dyn EventStore> = Arc::new(PgEventStore::new(db.clone()));
        let bus: Arc<dyn EventBus> = Arc::new(sf_core::memory::MemoryEventBus::default());
        let jobs: Arc<dyn JobQueue> = Arc::new(PgJobQueue::new(db.clone()));
        let control_events = Arc::new(ControlEvents::new(
            Computers::new(db.clone()),
            Sessions::new(db.clone()),
            Arc::clone(&events),
            Arc::clone(&bus),
            std::time::Duration::from_millis(200),
        ));
        let hub = NodeHub::new(
            registry,
            control_events.clone(),
            HubConfig {
                heartbeat_secs: 1,
                lease_secs: 120,
            },
        );
        control_events.set_hub(hub.clone());
        let signer = Arc::new(
            TokenSigner::new(b"0123456789abcdef0123456789abcdef")
                .expect("test secret is long enough"),
        );
        let secret_key = sf_db::SecretKey::from_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .expect("test provider key is valid");
        let providers = sf_db::Providers::new(db.clone(), secret_key.clone());
        let secrets = Arc::new(sf_db::Secrets::new(db.clone(), secret_key));
        let secret_delivery = Arc::new(SecretDeliverer::new(
            Arc::clone(&secrets),
            Arc::clone(&computers),
            Arc::clone(&sessions),
            hub.clone(),
            audit.clone(),
        ));
        control_events.set_secret_delivery(Arc::clone(&secret_delivery));
        let orchestrator = Arc::new(
            SessionOrchestrator::new(
                Sessions::new(db.clone()),
                Computers::new(db.clone()),
                providers.clone(),
                pools.clone(),
                hub.clone(),
                jobs,
                Arc::clone(&events),
                Arc::clone(&bus),
                signer,
                OrchestratorConfig {
                    gateway_url: "http://gateway.test".to_owned(),
                    workspace_dir: std::env::temp_dir().to_string_lossy().into_owned(),
                    default_egress: EgressDefault::Deny,
                },
            )
            .with_secret_delivery(Arc::clone(&secret_delivery)),
        );
        AppState {
            authenticator,
            db,
            audit,
            tenancy,
            providers: Arc::new(providers),
            secrets,
            secret_delivery,
            allow_private_providers: false,
            computers,
            sessions,
            login_tokens,
            login_limiter: LoginLimiter::default(),
            pools,
            events,
            bus,
            hub,
            blob_store: Arc::new(MemoryBlobStore::default()) as Arc<dyn BlobStore>,
            orchestrator,
            default_min_isolation: IsolationLevel::MicroVm,
            default_egress: EgressDefault::Deny,
            voice_dir: std::env::temp_dir().join("sf-voice-test"),
            voice_dir_override: false,
            voice_manifest: crate::voice::pinned(),
        }
    }

    pub(crate) struct RouteEnv {
        pub(crate) state: AppState,
        pub(crate) db: Db,
        pub(crate) org: OrgId,
        pub(crate) project: ProjectId,
        pub(crate) owner_user: UserId,
        pub(crate) member_user: UserId,
        pub(crate) viewer_user: UserId,
        pub(crate) other_org: OrgId,
        pub(crate) other_project: ProjectId,
        pub(crate) other_user: UserId,
        pub(crate) owner_key: String,
        pub(crate) member_key: String,
        pub(crate) viewer_key: String,
        pub(crate) other_org_key: String,
    }

    impl RouteEnv {
        pub(crate) async fn new(db: Db) -> Self {
            let tenancy = Tenancy::new(db.clone());
            let keys = ApiKeys::new(db.clone());
            let org = tenancy
                .create_org("acme", "Acme")
                .await
                .expect("creates org");
            let owner = tenancy
                .create_user("owner@example.com", "Owner", false)
                .await
                .expect("creates owner");
            let member = tenancy
                .create_user("member@example.com", "Member", false)
                .await
                .expect("creates member");
            let viewer = tenancy
                .create_user("viewer@example.com", "Viewer", false)
                .await
                .expect("creates viewer");
            let project = tenancy
                .create_project(org.id, "web", "Web")
                .await
                .expect("creates project");
            tenancy
                .bind_role(org.id, None, Principal::User(owner.id), BuiltinRole::Owner)
                .await
                .expect("binds owner");
            tenancy
                .bind_role(
                    org.id,
                    None,
                    Principal::User(member.id),
                    BuiltinRole::Member,
                )
                .await
                .expect("binds member");
            tenancy
                .bind_role(
                    org.id,
                    None,
                    Principal::User(viewer.id),
                    BuiltinRole::Viewer,
                )
                .await
                .expect("binds viewer");
            let (_, owner_key) = keys
                .create(org.id, Principal::User(owner.id), "owner", None, None)
                .await
                .expect("creates owner key");
            let (_, member_key) = keys
                .create(org.id, Principal::User(member.id), "member", None, None)
                .await
                .expect("creates member key");
            let (_, viewer_key) = keys
                .create(org.id, Principal::User(viewer.id), "viewer", None, None)
                .await
                .expect("creates viewer key");

            let other_org = tenancy
                .create_org("globex", "Globex")
                .await
                .expect("creates other org");
            let other_user = tenancy
                .create_user("other@example.com", "Other", false)
                .await
                .expect("creates other user");
            let other_project = tenancy
                .create_project(other_org.id, "secret", "Secret")
                .await
                .expect("creates other project");
            tenancy
                .bind_role(
                    other_org.id,
                    None,
                    Principal::User(other_user.id),
                    BuiltinRole::Owner,
                )
                .await
                .expect("binds other owner");
            let (_, other_org_key) = keys
                .create(
                    other_org.id,
                    Principal::User(other_user.id),
                    "other",
                    None,
                    None,
                )
                .await
                .expect("creates other key");

            let state = state_with(db.clone(), Arc::new(PgAuthenticator::new(db.clone())));
            Self {
                state,
                db,
                org: org.id,
                project: project.id,
                owner_user: owner.id,
                member_user: member.id,
                viewer_user: viewer.id,
                other_org: other_org.id,
                other_project: other_project.id,
                other_user: other_user.id,
                owner_key,
                member_key,
                viewer_key,
                other_org_key,
            }
        }

        pub(crate) async fn create_session(
            &self,
            org: OrgId,
            project: ProjectId,
            created_by: UserId,
            title: &str,
        ) -> Session {
            self.state
                .sessions
                .create(NewSession {
                    org_id: org,
                    project_id: project,
                    created_by: Principal::User(created_by),
                    requested_by: None,
                    instructions: String::new(),
                    agent: "opencode".to_owned(),
                    model: "anthropic/claude".to_owned(),
                    policy: Policy::default(),
                    title: title.to_owned(),
                })
                .await
                .expect("creates session")
        }
    }

    pub(crate) async fn test_env() -> Option<RouteEnv> {
        let db = test_db().await?;
        Some(RouteEnv::new(db).await)
    }

    pub(crate) fn app(state: &AppState) -> Router {
        router(state.clone())
    }

    pub(crate) async fn request(
        state: &AppState,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
    ) -> Response {
        let method = Method::from_bytes(method.as_bytes()).expect("valid method");
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let request_body = match body {
            Some(body) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let mut request = builder.body(request_body).expect("request builds");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        app(state).oneshot(request).await.expect("request succeeds")
    }

    pub(crate) async fn send_json(
        state: &AppState,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let response = request(state, method, uri, token, body, &[]).await;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("body is json")
        };
        (status, value)
    }
}
