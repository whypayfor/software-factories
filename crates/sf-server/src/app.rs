//! Whole-server assembly: configuration, component wiring, serving and bootstrap.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::Router;
use sf_core::{
    authz::Principal,
    compute::{EgressDefault, IsolationLevel},
    store::{BlobStore, EventBus, EventStore, JobQueue, StoreError, UsageLedger},
};
use sf_db::{
    ApiKeys, AuditAction, AuditActor, AuditContext, AuditCredential, AuditLog, Computers, Db,
    DbError, FsBlobStore, GoalFileStore, GoalPullRequestStore, LoginTokens, PgEventBus,
    PgEventStore, PgJobQueue, PgUsageLedger, Providers, S3BlobStore, S3BlobStoreConfig, SecretKey,
    Secrets, Sessions, Tenancy, find_pool,
};
use sf_gateway::{
    proxy::{GatewayState, router as gateway_router, upstream_http_client},
    token::{TokenError, TokenSigner},
    upstream::GatewayBackend,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{
    control::{
        AuditSealer, GoalFileGc, OrchestratorConfig, Reaper, SecretDeliverer, SessionOrchestrator,
        Suspender, ingest::ControlEvents, scheduler::Scheduler,
    },
    github::{events::GithubEventPoller, pull_requests::PullRequestPoller},
    goals::{GoalMcpState, ScheduleRunner, WakeupDeliverer, router as goal_router},
    http::{
        AppState,
        auth::Authenticator,
        login::LoginLimiter,
        router as api_router,
        web::{self, WebSource},
    },
    memories::{DigestRunner, MemoryMcpState, router as memory_router},
    nodes::{HubConfig, NodeHub, router as node_router},
    pg::{PgAuthenticator, PgGatewayBackend, PgNodeRegistry},
};

/// Configuration for assembling a whole control-plane server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Postgres connection URL.
    pub database_url: String,
    /// Address to bind the HTTP server to.
    pub listen: SocketAddr,
    /// Public base URL computers use to reach this server.
    pub public_url: String,
    /// Exactly 64 hexadecimal characters used for credentials and tokens.
    pub secret_key_hex: String,
    /// Directory for blob storage when `blob_store` is not set.
    pub blob_dir: PathBuf,
    /// Blob store URL (`file:///abs/path` or `s3://bucket/prefix`).
    pub blob_store: Option<String>,
    /// AWS region for the S3 blob store.
    pub s3_region: Option<String>,
    /// Endpoint URL for an S3-compatible blob store.
    pub s3_endpoint: Option<String>,
    /// Interval between node heartbeats, in seconds.
    pub heartbeat_secs: u32,
    /// Heartbeat silence after which a node is considered lost, in seconds.
    pub lease_secs: u32,
    /// Delay before marking a disconnected node's computers lost.
    pub node_loss_grace: Duration,
    /// Minimum isolation required by new sessions.
    pub default_min_isolation: IsolationLevel,
    /// Default egress policy for new computers.
    pub default_egress: EgressDefault,
    /// Directory inside a computer where agents start. `/workspace` in the
    /// guest image.
    pub workspace_dir: String,
    /// Directory containing the built web UI, if it is served by this server.
    pub web_dir: Option<PathBuf>,
    /// Whether provider requests may reach non-public addresses.
    pub allow_private_providers: bool,
    /// Directory holding voice model files.
    pub voice_dir: PathBuf,
    /// Whether voice model files sit directly in `voice_dir`.
    pub voice_dir_override: bool,
}

/// The rows created by [`bootstrap`].
pub struct BootstrapOutput {
    /// API key for the bootstrap admin.
    pub api_key: String,
    /// One-time node join token for the default pool.
    pub join_token: String,
    /// Slug of the first org.
    pub org_slug: String,
    /// Slug of the first project.
    pub project_slug: String,
}

/// Why the server could not be built, started or bootstrapped.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// The database could not be reached or migrated.
    #[error(transparent)]
    Database(#[from] DbError),
    /// A storage operation failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The configured secret key is not 64 hexadecimal characters.
    #[error("invalid secret_key_hex: expected 64 hexadecimal characters")]
    InvalidSecretKey,
    /// The configured blob store is invalid.
    #[error("invalid blob store: {0}")]
    InvalidBlobStore(String),
    /// The gateway token secret was rejected.
    #[error(transparent)]
    Token(#[from] TokenError),
    /// The HTTP client for upstream providers could not be built.
    #[error("failed to build provider http client: {0}")]
    HttpClient(reqwest::Error),
    /// The server could not bind or serve.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The instance has already been bootstrapped.
    #[error("already bootstrapped")]
    AlreadyBootstrapped,
    /// No pool with the requested name exists.
    #[error("no pool named {0}")]
    PoolNotFound(String),
    /// No org with the requested slug exists.
    #[error("no org with slug {0}")]
    OrgNotFound(String),
}

/// A fully assembled control-plane server.
pub struct Server {
    router: Router,
    listen: SocketAddr,
    scheduler: Scheduler,
    orchestrator: Arc<SessionOrchestrator>,
    reaper: Reaper,
    suspender: Suspender,
    wakeup_deliverer: WakeupDeliverer,
    schedule_runner: ScheduleRunner,
    digest_runner: DigestRunner,
    github_event_poller: GithubEventPoller,
    goal_file_gc: GoalFileGc,
    secret_delivery: Arc<SecretDeliverer>,
    pull_request_poller: PullRequestPoller,
    audit_sealer: AuditSealer,
    _blob_store: Arc<dyn BlobStore>,
}

impl Server {
    /// Returns a clone of the server's combined HTTP router.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// Binds the configured address and serves until `shutdown` is cancelled.
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), AppError> {
        let listener = TcpListener::bind(self.listen).await?;
        self.serve_on(listener, shutdown).await
    }

    /// Serves on an existing listener until `shutdown` is cancelled.
    pub async fn serve_on(
        self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> Result<(), AppError> {
        let scheduler_shutdown = shutdown.clone();
        let scheduler = self.scheduler;
        let scheduler_task = tokio::spawn(async move {
            scheduler.run(scheduler_shutdown).await;
        });
        let orchestrator_shutdown = shutdown.clone();
        let orchestrator = self.orchestrator;
        let orchestrator_task = tokio::spawn(async move {
            orchestrator.run(orchestrator_shutdown).await;
        });
        let reaper_shutdown = shutdown.clone();
        let reaper = self.reaper;
        let reaper_task = tokio::spawn(async move {
            reaper.run(reaper_shutdown).await;
        });
        let suspender_shutdown = shutdown.clone();
        let suspender = self.suspender;
        let suspender_task = tokio::spawn(async move {
            suspender.run(suspender_shutdown).await;
        });
        let wakeups_shutdown = shutdown.clone();
        let wakeups = self.wakeup_deliverer;
        let wakeups_task = tokio::spawn(async move {
            wakeups.run(wakeups_shutdown).await;
        });
        let schedules_shutdown = shutdown.clone();
        let schedule_runner = self.schedule_runner;
        let schedules_task = tokio::spawn(async move {
            schedule_runner.run(schedules_shutdown).await;
        });
        let digest_shutdown = shutdown.clone();
        let digest_runner = self.digest_runner;
        let digest_task = tokio::spawn(async move {
            digest_runner.run(digest_shutdown).await;
        });
        let github_events_shutdown = shutdown.clone();
        let github_event_poller = self.github_event_poller;
        let github_events_task = tokio::spawn(async move {
            github_event_poller.run(github_events_shutdown).await;
        });
        let gc_shutdown = shutdown.clone();
        let goal_file_gc = self.goal_file_gc;
        let gc_task = tokio::spawn(async move {
            goal_file_gc.run(gc_shutdown).await;
        });
        let refresh_shutdown = shutdown.clone();
        let secret_delivery = Arc::clone(&self.secret_delivery);
        let refresh_task = tokio::spawn(async move {
            secret_delivery
                .run_github_token_refresh(refresh_shutdown)
                .await;
        });
        let poller_shutdown = shutdown.clone();
        let pull_request_poller = self.pull_request_poller;
        let poller_task = tokio::spawn(async move {
            pull_request_poller.run(poller_shutdown).await;
        });
        let sealer_shutdown = shutdown.clone();
        let audit_sealer = self.audit_sealer;
        let sealer_task = tokio::spawn(async move {
            audit_sealer.run(sealer_shutdown).await;
        });
        let serve_shutdown = shutdown.clone();
        let serve = axum::serve(
            listener,
            self.router
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
        .await;
        shutdown.cancel();
        let _ = scheduler_task.await;
        let _ = orchestrator_task.await;
        let _ = reaper_task.await;
        let _ = suspender_task.await;
        let _ = wakeups_task.await;
        let _ = schedules_task.await;
        let _ = digest_task.await;
        let _ = github_events_task.await;
        let _ = gc_task.await;
        let _ = refresh_task.await;
        let _ = poller_task.await;
        let _ = sealer_task.await;
        serve.map_err(AppError::Io)
    }
}

enum BlobStoreChoice {
    File(PathBuf),
    S3(S3BlobStoreConfig),
}

fn parse_blob_store(
    value: &str,
    s3_region: Option<&str>,
    s3_endpoint: Option<&str>,
) -> Result<BlobStoreChoice, String> {
    if let Some(path) = value.strip_prefix("file://") {
        if path.is_empty() {
            return Err("file blob store path is empty".to_owned());
        }
        if !path.starts_with('/') {
            return Err("file blob store path must be absolute (file:///abs/path)".to_owned());
        }
        if path.contains('\0') {
            return Err("file blob store path contains a nul byte".to_owned());
        }
        return Ok(BlobStoreChoice::File(PathBuf::from(path)));
    }
    if let Some(rest) = value.strip_prefix("s3://") {
        let (bucket, prefix) = match rest.split_once('/') {
            Some((bucket, prefix)) => (bucket, Some(prefix)),
            None => (rest, None),
        };
        if bucket.is_empty() {
            return Err("s3 blob store url must include a bucket".to_owned());
        }
        if bucket.contains('?') || bucket.contains('#') || bucket.contains(char::is_whitespace) {
            return Err("s3 blob store url has an invalid bucket".to_owned());
        }
        let prefix = match prefix {
            Some(prefix) => {
                let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
                if prefix.is_empty() {
                    None
                } else {
                    validate_s3_prefix(prefix)?;
                    Some(prefix.to_owned())
                }
            }
            None => None,
        };
        let region = s3_region
            .map(str::trim)
            .filter(|region| !region.is_empty())
            .unwrap_or("us-east-1")
            .to_owned();
        let endpoint = s3_endpoint
            .map(str::trim)
            .filter(|endpoint| !endpoint.is_empty())
            .map(|endpoint| endpoint.trim_end_matches('/').to_owned());
        if let Some(endpoint) = &endpoint {
            let rest = endpoint
                .strip_prefix("http://")
                .or_else(|| endpoint.strip_prefix("https://"));
            if rest.is_none_or(str::is_empty) {
                return Err("s3 endpoint must be an http:// or https:// URL".to_owned());
            }
            if endpoint.chars().any(char::is_whitespace) {
                return Err("s3 endpoint contains whitespace".to_owned());
            }
        }
        return Ok(BlobStoreChoice::S3(S3BlobStoreConfig {
            bucket: bucket.to_owned(),
            prefix,
            region,
            endpoint,
        }));
    }
    Err("blob store must be file:///abs/path or s3://bucket/prefix".to_owned())
}

fn validate_s3_prefix(prefix: &str) -> Result<(), String> {
    if prefix.contains('\0')
        || prefix.contains('\\')
        || prefix
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err("s3 blob store prefix is invalid".to_owned());
    }
    Ok(())
}

fn build_blob_store(config: &ServerConfig) -> Result<Arc<dyn BlobStore>, AppError> {
    let Some(value) = config.blob_store.as_deref() else {
        return Ok(Arc::new(FsBlobStore::new(config.blob_dir.clone())));
    };
    match parse_blob_store(
        value,
        config.s3_region.as_deref(),
        config.s3_endpoint.as_deref(),
    )
    .map_err(AppError::InvalidBlobStore)?
    {
        BlobStoreChoice::File(dir) => Ok(Arc::new(FsBlobStore::new(dir))),
        BlobStoreChoice::S3(s3_config) => {
            let store = S3BlobStore::new(s3_config)
                .map_err(|error| AppError::InvalidBlobStore(error.to_string()))?;
            Ok(Arc::new(store))
        }
    }
}

/// Connects to the database and assembles every control-plane component.
pub async fn build(config: ServerConfig) -> Result<Server, AppError> {
    let secret_key =
        SecretKey::from_hex(&config.secret_key_hex).map_err(|_| AppError::InvalidSecretKey)?;
    let secret_bytes =
        hex::decode(&config.secret_key_hex).map_err(|_| AppError::InvalidSecretKey)?;
    if secret_bytes.len() != 32 {
        return Err(AppError::InvalidSecretKey);
    }
    let signer = Arc::new(TokenSigner::new(&secret_bytes)?);
    let blob_store = build_blob_store(&config)?;

    let db = Db::connect(&config.database_url, 10).await?;
    db.migrate().await?;

    let event_store: Arc<dyn EventStore> = Arc::new(PgEventStore::new(db.clone()));
    let event_bus: Arc<dyn EventBus> = Arc::new(PgEventBus::start(db.clone()).await?);
    let jobs: Arc<dyn JobQueue> = Arc::new(PgJobQueue::new(db.clone()));
    let ledger: Arc<dyn UsageLedger> = Arc::new(PgUsageLedger::new(db.clone()));
    let tenancy = Tenancy::new(db.clone());
    let providers = Providers::new(db.clone(), secret_key.clone());
    let secrets = Arc::new(Secrets::new(db.clone(), secret_key));
    let computers = Arc::new(Computers::new(db.clone()));
    let sessions = Arc::new(Sessions::new(db.clone()));
    let registry = Arc::new(PgNodeRegistry::new(db.clone()));
    let control_events = Arc::new(
        ControlEvents::new(
            Computers::new(db.clone()),
            Sessions::new(db.clone()),
            Arc::clone(&event_store),
            Arc::clone(&event_bus),
            config.node_loss_grace,
        )
        .with_signer(Arc::clone(&signer)),
    );
    let hub = NodeHub::new(
        registry.clone(),
        control_events.clone(),
        HubConfig {
            heartbeat_secs: config.heartbeat_secs,
            lease_secs: config.lease_secs,
        },
    );
    control_events.set_hub(hub.clone());
    let secret_delivery = Arc::new(SecretDeliverer::new(
        Arc::clone(&secrets),
        Arc::clone(&computers),
        Arc::clone(&sessions),
        hub.clone(),
        AuditLog::new(db.clone()),
    ));
    control_events.set_secret_delivery(Arc::clone(&secret_delivery));
    let scheduler = Scheduler::new(Computers::new(db.clone()), registry.clone(), hub.clone())
        .with_secret_delivery(Arc::clone(&secret_delivery));
    let reaper = Reaper::new(
        Computers::new(db.clone()),
        Sessions::new(db.clone()),
        Arc::clone(&event_store),
        Arc::clone(&event_bus),
        hub.clone(),
    );
    let gateway_url = format!("{}/gateway", config.public_url.trim_end_matches('/'));
    let orchestrator = Arc::new(
        SessionOrchestrator::new(
            Sessions::new(db.clone()),
            Computers::new(db.clone()),
            providers.clone(),
            Arc::clone(&registry),
            hub.clone(),
            Arc::clone(&jobs),
            Arc::clone(&event_store),
            Arc::clone(&event_bus),
            Arc::clone(&signer),
            OrchestratorConfig {
                gateway_url,
                workspace_dir: config.workspace_dir.clone(),
                default_egress: config.default_egress,
            },
        )
        .with_secret_delivery(Arc::clone(&secret_delivery)),
    );
    let suspender = Suspender::new(
        Computers::new(db.clone()),
        Sessions::new(db.clone()),
        hub.clone(),
        Arc::clone(&orchestrator),
    );
    let gateway_backend: Arc<dyn GatewayBackend> = Arc::new(PgGatewayBackend::new(
        db.clone(),
        providers.clone(),
        Sessions::new(db.clone()),
        Arc::clone(&ledger),
        Arc::clone(&event_store),
        Arc::clone(&event_bus),
    ));
    let gateway_state = GatewayState {
        backend: gateway_backend,
        signer: Arc::clone(&signer),
        http: upstream_http_client(config.allow_private_providers).map_err(AppError::HttpClient)?,
        allow_private_providers: config.allow_private_providers,
    };
    let wakeup_deliverer = WakeupDeliverer::new(db.clone());
    let authenticator: Arc<dyn Authenticator> = Arc::new(PgAuthenticator::new(db.clone()));
    let goal_file_gc = GoalFileGc::new(GoalFileStore::new(db.clone(), Arc::clone(&blob_store)));
    let audit_sealer = AuditSealer::new(AuditLog::new(db.clone()));
    let state = AppState {
        authenticator,
        db: db.clone(),
        audit: AuditLog::new(db.clone()),
        tenancy: Arc::new(tenancy),
        providers: Arc::new(providers),
        secrets,
        secret_delivery: Arc::clone(&secret_delivery),
        allow_private_providers: config.allow_private_providers,
        computers,
        sessions,
        login_tokens: Arc::new(LoginTokens::new(db)),
        login_limiter: LoginLimiter::default(),
        pools: registry,
        events: event_store,
        bus: event_bus,
        hub: hub.clone(),
        blob_store: Arc::clone(&blob_store),
        orchestrator: Arc::clone(&orchestrator),
        default_min_isolation: config.default_min_isolation,
        default_egress: config.default_egress,
        voice_dir: config.voice_dir,
        voice_dir_override: config.voice_dir_override,
        voice_manifest: crate::voice::pinned(),
    };
    let pull_request_poller = PullRequestPoller::new(
        state.github_store(),
        GoalPullRequestStore::new(state.db.clone()),
        state.audit.clone(),
    );
    let schedule_runner = ScheduleRunner::new(state.clone());
    let digest_runner = DigestRunner::new(state.clone());
    let github_event_poller = GithubEventPoller::new(state.clone());
    let memory_state = MemoryMcpState::new(state.clone(), Arc::clone(&signer));
    let goal_state = GoalMcpState::new(state.clone(), signer);
    let router = api_router(state).merge(node_router(hub)).nest(
        "/gateway",
        gateway_router(gateway_state)
            .merge(goal_router(goal_state))
            .merge(memory_router(memory_state)),
    );
    let web_source = WebSource::select(config.web_dir);
    let web_description = web_source
        .as_ref()
        .map_or_else(|| "disabled".to_owned(), WebSource::description);
    tracing::info!(web_ui = %web_description, "web ui source");
    let router = match web_source {
        Some(source) => web::attach(router, source),
        None => router,
    };
    Ok(Server {
        router,
        listen: config.listen,
        scheduler,
        orchestrator,
        reaper,
        suspender,
        wakeup_deliverer,
        schedule_runner,
        digest_runner,
        github_event_poller,
        goal_file_gc,
        secret_delivery,
        pull_request_poller,
        audit_sealer,
        _blob_store: blob_store,
    })
}

/// Creates the first admin, org, project, API key, pool and join token.
pub async fn bootstrap(
    db: &Db,
    admin_email: &str,
    org_slug: &str,
    project_slug: &str,
) -> Result<BootstrapOutput, AppError> {
    let tenancy = Tenancy::new(db.clone());
    let bootstrap = match tenancy.bootstrap(admin_email, org_slug, project_slug).await {
        Ok(value) => value,
        Err(StoreError::Conflict(message)) if message == "already bootstrapped" => {
            return Err(AppError::AlreadyBootstrapped);
        }
        Err(error) => return Err(AppError::Store(error)),
    };
    let cli_context = AuditContext {
        credential: Some(AuditCredential::Cli),
        ..AuditContext::default()
    };
    let keys = ApiKeys::new(db.clone());
    let (_, api_key) = keys
        .create_audited(
            bootstrap.org.id,
            Principal::User(bootstrap.user.id),
            "bootstrap",
            None,
            None,
            AuditActor::Cli,
            &cli_context,
        )
        .await?;
    let registry = PgNodeRegistry::new(db.clone());
    let pool = registry.create_pool(None, "default").await?;
    let join_token = registry
        .create_join_token_audited(
            pool,
            time::Duration::hours(24),
            AuditActor::Cli,
            &cli_context,
        )
        .await?;
    let audit = AuditLog::new(db.clone());
    crate::audit::record_now(
        &audit,
        Some(bootstrap.org.id),
        AuditActor::Cli,
        AuditAction::InstanceBootstrapped,
        &bootstrap.org.id.to_string(),
        serde_json::json!({
            "admin_email": admin_email,
            "org": bootstrap.org.slug,
            "project": bootstrap.project.slug,
        }),
        &cli_context,
    )
    .await?;
    Ok(BootstrapOutput {
        api_key,
        join_token,
        org_slug: bootstrap.org.slug,
        project_slug: bootstrap.project.slug,
    })
}

/// Issues a one-time join token for the named pool, scoped to `org_slug` when
/// given or to an instance-level pool otherwise.
pub async fn create_join_token(
    db: &Db,
    pool: &str,
    org_slug: Option<&str>,
    ttl: time::Duration,
) -> Result<String, AppError> {
    let org_id = match org_slug {
        Some(slug) => Some(
            Tenancy::new(db.clone())
                .get_org_by_slug(slug)
                .await?
                .ok_or_else(|| AppError::OrgNotFound(slug.to_owned()))?
                .id,
        ),
        None => None,
    };
    let pool_id = find_pool(db, org_id, pool).await?.ok_or_else(|| {
        let target = match org_slug {
            Some(slug) => format!("{pool} in org {slug}"),
            None => pool.to_owned(),
        };
        AppError::PoolNotFound(target)
    })?;
    let registry = PgNodeRegistry::new(db.clone());
    let cli_context = AuditContext {
        credential: Some(AuditCredential::Cli),
        ..AuditContext::default()
    };
    registry
        .create_join_token_audited(pool_id, ttl, AuditActor::Cli, &cli_context)
        .await
        .map_err(AppError::from)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        net::SocketAddr,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use axum::Router;
    use serde_json::{Value, json};
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        authz::Principal,
        compute::{Arch, BackendCapabilities, EgressDefault, EgressPolicy, IsolationLevel},
        ids::{ComputerId, SessionId},
        policy::Policy,
    };
    use sf_db::{
        Computers, Db, ModelPriceRow, NewSession, ProviderKind, Providers, SecretKey, Sessions,
        Tenancy, test_db,
    };
    use sf_gateway::token::TokenSigner;
    use sf_guest::SessionHost;
    use sf_node::link::{LinkConfig, LinkError, run};
    use sf_proto::node::Capacity;
    use time::OffsetDateTime;
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_util::sync::CancellationToken;

    use super::{
        AppError, BlobStoreChoice, ServerConfig, bootstrap, build, create_join_token,
        parse_blob_store,
    };
    use crate::{
        nodes::{NodeHello, NodeRegistry},
        pg::PgNodeRegistry,
    };

    const SECRET_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const WAIT_TIMEOUT: Duration = Duration::from_secs(20);
    const READ_TIMEOUT: Duration = Duration::from_secs(20);

    const OPENAI_JSON: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":250,"total_tokens":1250,"prompt_tokens_details":{"cached_tokens":400}}}"#;

    fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sf-server-app-{label}-{}",
            uuid::Uuid::now_v7().simple()
        ))
    }

    struct IdentityFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl IdentityFile {
        fn new(label: &str) -> Self {
            let dir = temp_path(label);
            std::fs::create_dir_all(&dir).expect("creates identity directory");
            let path = dir.join("identity.json");
            Self { dir, path }
        }
    }

    impl Drop for IdentityFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    struct RunningNode {
        shutdown: CancellationToken,
        task: JoinHandle<Result<(), LinkError>>,
    }

    impl RunningNode {
        async fn stop(self) {
            self.shutdown.cancel();
            match tokio::time::timeout(Duration::from_secs(5), self.task).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => panic!("node task failed: {error}"),
                Ok(Err(error)) => panic!("node task join failed: {error}"),
                Err(_) => panic!("node task did not stop in time"),
            }
        }
    }

    struct RunningServer {
        addr: SocketAddr,
        shutdown: CancellationToken,
        task: JoinHandle<Result<(), AppError>>,
    }

    impl RunningServer {
        async fn start(db: &Db, isolation: IsolationLevel) -> Self {
            Self::start_with_web(db, isolation, None).await
        }

        async fn start_with_web(
            db: &Db,
            isolation: IsolationLevel,
            web_dir: Option<PathBuf>,
        ) -> Self {
            Self::start_with_egress(db, isolation, web_dir, EgressDefault::Allow).await
        }

        /// Starts a test server whose fake backend runs the guest server on this
        /// host, so `workspace_dir` is the host temp dir.
        async fn start_with_egress(
            db: &Db,
            isolation: IsolationLevel,
            web_dir: Option<PathBuf>,
            default_egress: EgressDefault,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds test listener");
            let addr = listener.local_addr().expect("test listener address");
            let config = ServerConfig {
                database_url: test_database_url(db).await,
                listen: addr,
                public_url: format!("http://{addr}"),
                secret_key_hex: SECRET_HEX.to_owned(),
                blob_dir: temp_path("blobs"),
                blob_store: None,
                s3_region: None,
                s3_endpoint: None,
                heartbeat_secs: 1,
                lease_secs: 120,
                node_loss_grace: Duration::from_millis(200),
                default_min_isolation: isolation,
                default_egress,
                workspace_dir: std::env::temp_dir().to_string_lossy().into_owned(),
                web_dir,
                allow_private_providers: true,
                voice_dir: temp_path("voice"),
                voice_dir_override: false,
            };
            let server = build(config).await.expect("builds server");
            let shutdown = CancellationToken::new();
            let task_shutdown = shutdown.clone();
            let task = tokio::spawn(async move { server.serve_on(listener, task_shutdown).await });
            Self {
                addr,
                shutdown,
                task,
            }
        }

        async fn stop(self) {
            self.shutdown.cancel();
            match tokio::time::timeout(Duration::from_secs(5), self.task).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => panic!("server task failed: {error}"),
                Ok(Err(error)) => panic!("server task join failed: {error}"),
                Err(_) => panic!("server did not stop in time"),
            }
        }
    }

    async fn test_database_url(db: &Db) -> String {
        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(db.pool())
            .await
            .expect("reads current schema");
        let base = std::env::var("SF_TEST_DATABASE_URL").expect("test database url is set");
        let separator = if base.contains('?') { '&' } else { '?' };
        format!("{base}{separator}options%5Bsearch_path%5D={schema}")
    }

    fn find_on_path(program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(metadata) = candidate.metadata()
                        && metadata.permissions().mode() & 0o111 != 0
                    {
                        return Some(candidate);
                    }
                }
                #[cfg(not(unix))]
                {
                    return Some(candidate);
                }
            }
        }
        None
    }

    #[derive(Debug, Default)]
    struct SseMessage {
        id: Option<String>,
        event: Option<String>,
        data: Option<String>,
    }

    fn parse_sse_block(block: &str) -> SseMessage {
        let mut message = SseMessage::default();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("id: ") {
                message.id = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("event: ") {
                message.event = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("data: ") {
                match &mut message.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => message.data = Some(value.to_owned()),
                }
            }
        }
        message
    }

    struct SseReader {
        response: reqwest::Response,
        buffer: String,
    }

    impl SseReader {
        fn new(response: reqwest::Response) -> Self {
            Self {
                response,
                buffer: String::new(),
            }
        }

        async fn next(&mut self) -> Option<SseMessage> {
            loop {
                if let Some(position) = self.buffer.find("\n\n") {
                    let block = self.buffer[..position].to_owned();
                    self.buffer.drain(..position + 2);
                    if block.is_empty() || block.starts_with(':') {
                        continue;
                    }
                    return Some(parse_sse_block(&block));
                }
                let chunk = tokio::time::timeout(READ_TIMEOUT, self.response.chunk())
                    .await
                    .expect("sse chunk arrives before timeout")
                    .expect("sse chunk is ok");
                let bytes = chunk?;
                self.buffer
                    .push_str(std::str::from_utf8(&bytes).expect("sse chunk is utf8"));
            }
        }
    }

    async fn collect_until(reader: &mut SseReader, event_name: &str) -> Vec<SseMessage> {
        let mut messages = Vec::new();
        loop {
            let message = reader.next().await.expect("sse stream yields events");
            let done = message.event.as_deref() == Some(event_name);
            messages.push(message);
            if done {
                return messages;
            }
        }
    }

    async fn wait_for_field(
        client: &reqwest::Client,
        url: &str,
        token: &str,
        field: &str,
        expected: &str,
    ) {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            let response = client
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .expect("poll request succeeds");
            assert_eq!(response.status().as_u16(), 200);
            let value: Value = response.json().await.expect("poll response is json");
            if value[field].as_str() == Some(expected) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{field} did not become {expected}, last value was {value}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn mock_upstream() -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds mock upstream");
        let addr = listener.local_addr().expect("mock upstream address");
        let app = Router::new().fallback(|| async {
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                OPENAI_JSON,
            )
        });
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    async fn seed_test_model(db: &Db) {
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .get_org_by_slug("acme")
            .await
            .expect("gets org")
            .expect("org exists");
        let providers = Providers::new(
            db.clone(),
            SecretKey::from_hex(SECRET_HEX).expect("valid secret key"),
        );
        if providers
            .list(org.id)
            .await
            .expect("lists providers")
            .iter()
            .any(|provider| provider.name == "test")
        {
            return;
        }
        let id = providers
            .create(
                Some(org.id),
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
        providers
            .replace_provider_prices(
                id,
                ProviderKind::OpenAiCompatible,
                &[("model".to_owned(), price), ("other".to_owned(), price)],
            )
            .await
            .expect("stores test prices");
    }

    #[tokio::test]
    async fn whole_server_runs_session_through_node_and_streams_events() {
        let Some(db) = test_db().await else { return };
        let Some(python) = find_on_path("python3") else {
            return;
        };
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sf-guest/tests/fake_agent.py");
        let boot = bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        seed_test_model(&db).await;
        let server = RunningServer::start(&db, IsolationLevel::Container).await;
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();

        let response = client
            .post(format!("{base}/v1/projects/{}/sessions", boot.project_slug))
            .bearer_auth(&boot.api_key)
            .json(&json!({"model": "test/model", "prompt": "hello"}))
            .send()
            .await
            .expect("create request succeeds");
        assert_eq!(response.status().as_u16(), 201);
        let created: Value = response.json().await.expect("create response is json");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        let computer_id: ComputerId = created["computer_id"]
            .as_str()
            .expect("computer id is string")
            .parse()
            .expect("computer id parses");
        assert_eq!(created["status"], "starting");

        let stream_response = client
            .get(format!("{base}/v1/sessions/{session_id}/events/stream"))
            .bearer_auth(&boot.api_key)
            .send()
            .await
            .expect("stream request succeeds");
        assert_eq!(stream_response.status().as_u16(), 200);
        let mut reader = SseReader::new(stream_response);

        let host = Arc::new(SessionHost::with_agent_commands(BTreeMap::from([(
            "opencode".to_owned(),
            vec![
                python.to_string_lossy().into_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )])));
        let guest_host = Arc::clone(&host);
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let host = Arc::clone(&guest_host);
            tokio::spawn(async move {
                let _ = sf_guest::serve(stream, host).await;
            });
        });
        let backend: Arc<dyn ComputeBackend> =
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
        let identity = IdentityFile::new("node");
        let node_shutdown = CancellationToken::new();
        let node_config = LinkConfig {
            url: format!("ws://{}/v1/node/connect", server.addr),
            join_token: Some(boot.join_token.clone()),
            identity_path: identity.path.clone(),
            labels: BTreeMap::new(),
            capacity: Capacity {
                vcpus_total: 8,
                vcpus_free: 8,
                memory_mib_total: 16384,
                memory_mib_free: 16384,
                disk_gib_total: 100,
                disk_gib_free: 100,
            },
        };
        let node_task_shutdown = node_shutdown.clone();
        let node_task =
            tokio::spawn(async move { run(node_config, backend, node_task_shutdown).await });
        let node = RunningNode {
            shutdown: node_shutdown,
            task: node_task,
        };

        let first = collect_until(&mut reader, "run.completed").await;
        let stored_types: Vec<&str> = first
            .iter()
            .filter(|message| message.id.is_some())
            .map(|message| message.event.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            stored_types,
            vec![
                "session.started",
                "run.started",
                "message.completed",
                "message.completed",
                "run.completed",
            ]
        );
        let delta_index = first
            .iter()
            .position(|message| {
                message.event.as_deref() == Some("message.delta") && message.id.is_none()
            })
            .expect("a live message.delta is streamed");
        let completed_index = first
            .iter()
            .rposition(|message| message.event.as_deref() == Some("run.completed"))
            .expect("run completed");
        assert!(
            delta_index < completed_index,
            "delta arrived after run.completed"
        );
        let assistant_texts: Vec<String> = first
            .iter()
            .filter_map(|message| {
                if message.event.as_deref() != Some("message.completed") {
                    return None;
                }
                let data: Value = serde_json::from_str(message.data.as_deref()?).ok()?;
                (data["payload"]["role"] == "assistant")
                    .then(|| data["payload"]["text"].as_str().unwrap_or("").to_owned())
            })
            .collect();
        assert_eq!(assistant_texts, vec!["hello world".to_owned()]);
        let last_id = first
            .iter()
            .rev()
            .find_map(|message| message.id.clone())
            .expect("stored event has an id");
        drop(reader);

        let response = client
            .post(format!("{base}/v1/sessions/{session_id}/prompts"))
            .bearer_auth(&boot.api_key)
            .json(&json!({"text": "tool"}))
            .send()
            .await
            .expect("prompt request succeeds");
        assert_eq!(response.status().as_u16(), 202);
        let prompt_body: Value = response.json().await.expect("prompt response is json");
        assert!(prompt_body["run_id"].as_str().is_some());

        let resumed = client
            .get(format!("{base}/v1/sessions/{session_id}/events/stream"))
            .bearer_auth(&boot.api_key)
            .header("Last-Event-ID", &last_id)
            .send()
            .await
            .expect("resumed stream request succeeds");
        assert_eq!(resumed.status().as_u16(), 200);
        let mut reader = SseReader::new(resumed);
        let second = collect_until(&mut reader, "run.completed").await;
        assert!(
            second
                .iter()
                .any(|message| message.event.as_deref() == Some("tool.call"))
        );
        assert!(
            second
                .iter()
                .any(|message| message.event.as_deref() == Some("run.completed"))
        );
        drop(reader);

        wait_for_field(
            &client,
            &format!("{base}/v1/sessions/{session_id}"),
            &boot.api_key,
            "status",
            "idle",
        )
        .await;
        wait_for_field(
            &client,
            &format!("{base}/v1/computers/{computer_id}"),
            &boot.api_key,
            "state",
            "running",
        )
        .await;

        let response = client
            .get(format!("{base}/v1/sessions/{session_id}"))
            .send()
            .await
            .expect("unauthenticated request succeeds");
        assert_eq!(response.status().as_u16(), 401);
        let response = client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .expect("health request succeeds");
        assert_eq!(response.status().as_u16(), 200);

        drop(client);
        node.stop().await;
        drop(host);
        server.stop().await;
    }

    #[tokio::test]
    async fn gateway_is_mounted_and_meters_provider_calls() {
        let Some(db) = test_db().await else { return };
        let boot = bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        let server = RunningServer::start(&db, IsolationLevel::MicroVm).await;
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .get_org_by_slug(&boot.org_slug)
            .await
            .expect("gets org")
            .expect("org exists");
        let project = tenancy
            .get_project_by_slug(org.id, &boot.project_slug)
            .await
            .expect("gets project")
            .expect("project exists");
        let user = tenancy
            .get_user_by_email("admin@example.com")
            .await
            .expect("gets user")
            .expect("user exists");
        let upstream = mock_upstream().await;
        let providers = Providers::new(
            db.clone(),
            SecretKey::from_hex(SECRET_HEX).expect("valid secret key"),
        );
        providers
            .create(
                Some(org.id),
                "mock",
                ProviderKind::OpenAiCompatible,
                Some(&format!("{upstream}/v1")),
                "sk-mock",
            )
            .await
            .expect("creates provider");
        providers
            .set_price(
                ProviderKind::OpenAiCompatible,
                "gpt-test",
                ModelPriceRow {
                    input_micros_per_mtok: 3_000_000,
                    cached_input_micros_per_mtok: 300_000,
                    output_micros_per_mtok: 15_000_000,
                },
            )
            .await
            .expect("sets price");
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(NewSession {
                org_id: org.id,
                project_id: project.id,
                created_by: Principal::User(user.id),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "mock/gpt-test".to_owned(),
                policy: Policy::default(),
                title: "Gateway".to_owned(),
            })
            .await
            .expect("creates session");
        let secret_bytes = hex::decode(SECRET_HEX).expect("secret hex decodes");
        let signer = TokenSigner::new(&secret_bytes).expect("valid signer secret");
        let token = signer.mint(
            session.id,
            OffsetDateTime::now_utc() + time::Duration::minutes(5),
        );
        let client = reqwest::Client::new();
        let response = client
            .post(format!(
                "http://{}/gateway/openai/v1/chat/completions",
                server.addr
            ))
            .bearer_auth(&token)
            .json(&json!({
                "model": "mock/gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
            .expect("gateway request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        let body: Value = response.json().await.expect("gateway response is json");
        assert_eq!(body["choices"][0]["message"]["content"], "hi");
        let cost: i64 = sqlx::query_scalar("SELECT cost_micros FROM sessions WHERE id = $1")
            .bind(session.id.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads session cost");
        assert_eq!(cost, 5670);
        drop(client);
        server.stop().await;
    }

    #[tokio::test]
    async fn serves_web_ui_and_lists_projects_through_built_server() {
        let Some(db) = test_db().await else { return };
        let boot = bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        let web_dir = temp_path("web");
        std::fs::create_dir_all(web_dir.join("assets")).expect("creates web dir");
        std::fs::write(web_dir.join("index.html"), "<html>app</html>").expect("writes index");
        std::fs::write(web_dir.join("assets/app.js"), "console.log(1);").expect("writes asset");
        let server =
            RunningServer::start_with_web(&db, IsolationLevel::MicroVm, Some(web_dir.clone()))
                .await;
        let base = format!("http://{}", server.addr);
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/"))
            .send()
            .await
            .expect("index request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            response.text().await.expect("index body"),
            "<html>app</html>"
        );

        let response = client
            .get(format!("{base}/assets/app.js"))
            .send()
            .await
            .expect("asset request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );

        let response = client
            .get(format!("{base}/sessions/abc"))
            .send()
            .await
            .expect("spa route request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response.text().await.expect("spa route body"),
            "<html>app</html>"
        );

        let response = client
            .get(format!("{base}/%2e%2e%2fsecret"))
            .send()
            .await
            .expect("traversal request succeeds");
        assert_eq!(response.status().as_u16(), 404);

        let response = client
            .get(format!("{base}/v1/unknown"))
            .send()
            .await
            .expect("unknown api request succeeds");
        assert_eq!(response.status().as_u16(), 404);
        let body: Value = response.json().await.expect("api error is json");
        assert_eq!(
            body,
            json!({"error": {"code": "not_found", "message": "not found"}})
        );

        let response = client
            .get(format!("{base}/v1/projects"))
            .bearer_auth(&boot.api_key)
            .send()
            .await
            .expect("projects request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        let body: Value = response.json().await.expect("projects is json");
        assert_eq!(body["projects"].as_array().expect("array").len(), 1);
        assert_eq!(body["projects"][0]["slug"], "web");
        assert_eq!(body["projects"][0]["name"], "web");
        assert!(body["projects"][0]["id"].is_string());

        let response = client
            .get(format!("{base}/v1/projects"))
            .send()
            .await
            .expect("unauthenticated projects request succeeds");
        assert_eq!(response.status().as_u16(), 401);

        drop(client);
        server.stop().await;
        let _ = std::fs::remove_dir_all(&web_dir);
    }

    #[tokio::test]
    async fn bootstrap_twice_returns_already_bootstrapped() {
        let Some(db) = test_db().await else { return };
        bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        match bootstrap(&db, "other@example.com", "other", "api").await {
            Err(AppError::AlreadyBootstrapped) => {}
            Err(error) => panic!("unexpected error: {error}"),
            Ok(_) => panic!("second bootstrap succeeded"),
        }
    }

    #[test]
    fn blob_store_option_parses_file_and_s3_and_rejects_bad_values() {
        match parse_blob_store("file:///var/lib/sf/blobs", None, None).expect("file option") {
            BlobStoreChoice::File(path) => assert_eq!(path, PathBuf::from("/var/lib/sf/blobs")),
            BlobStoreChoice::S3(_) => panic!("expected file store"),
        }
        match parse_blob_store(
            "s3://bucket/prefix",
            Some("eu-west-1"),
            Some("http://127.0.0.1:9000/"),
        )
        .expect("s3 option")
        {
            BlobStoreChoice::S3(config) => {
                assert_eq!(config.bucket, "bucket");
                assert_eq!(config.prefix.as_deref(), Some("prefix"));
                assert_eq!(config.region, "eu-west-1");
                assert_eq!(config.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
            }
            BlobStoreChoice::File(_) => panic!("expected s3 store"),
        }
        match parse_blob_store("s3://bucket", None, None).expect("bucket only") {
            BlobStoreChoice::S3(config) => {
                assert_eq!(config.region, "us-east-1");
                assert!(config.prefix.is_none());
                assert!(config.endpoint.is_none());
            }
            BlobStoreChoice::File(_) => panic!("expected s3 store"),
        }
        for bad in [
            "",
            "blobs",
            "file://relative/path",
            "file://",
            "s3://",
            "s3://bucket/../escape",
            "s3://bucket/a//b",
            "http://example.com",
        ] {
            assert!(
                parse_blob_store(bad, None, None).is_err(),
                "should reject {bad:?}"
            );
        }
        assert!(parse_blob_store("s3://bucket", None, Some("ftp://example.com")).is_err());
        assert!(parse_blob_store("s3://bucket", None, Some("http://")).is_err());
    }

    #[tokio::test]
    async fn build_rejects_bad_blob_store() {
        let config = ServerConfig {
            database_url: "postgres:///unused".to_owned(),
            listen: "127.0.0.1:0".parse().expect("valid listen address"),
            public_url: "http://127.0.0.1".to_owned(),
            secret_key_hex: SECRET_HEX.to_owned(),
            blob_dir: temp_path("blobs"),
            blob_store: Some("not-a-store".to_owned()),
            s3_region: None,
            s3_endpoint: None,
            heartbeat_secs: 1,
            lease_secs: 120,
            node_loss_grace: Duration::from_millis(200),
            default_min_isolation: IsolationLevel::MicroVm,
            default_egress: EgressDefault::Deny,
            workspace_dir: "/workspace".to_owned(),
            web_dir: None,
            allow_private_providers: false,
            voice_dir: temp_path("voice"),
            voice_dir_override: false,
        };
        let error = match build(config).await {
            Ok(_) => panic!("bad blob store should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, AppError::InvalidBlobStore(_)));
        assert!(error.to_string().contains("file:///abs/path"));
    }

    #[tokio::test]
    async fn build_rejects_bad_secret_key() {
        let config = ServerConfig {
            database_url: "postgres:///unused".to_owned(),
            listen: "127.0.0.1:0".parse().expect("valid listen address"),
            public_url: "http://127.0.0.1".to_owned(),
            secret_key_hex: "not-hex".to_owned(),
            blob_dir: temp_path("blobs"),
            blob_store: None,
            s3_region: None,
            s3_endpoint: None,
            heartbeat_secs: 1,
            lease_secs: 120,
            node_loss_grace: Duration::from_millis(200),
            default_min_isolation: IsolationLevel::MicroVm,
            default_egress: EgressDefault::Deny,
            workspace_dir: "/workspace".to_owned(),
            web_dir: None,
            allow_private_providers: false,
            voice_dir: temp_path("voice"),
            voice_dir_override: false,
        };
        let error = match build(config).await {
            Ok(_) => panic!("bad secret key should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, AppError::InvalidSecretKey));
        assert!(error.to_string().contains("secret_key_hex"));
    }

    #[tokio::test]
    async fn session_and_computer_specs_use_configured_default_egress() {
        let Some(db) = test_db().await else { return };
        let boot = bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        seed_test_model(&db).await;
        let client = reqwest::Client::new();
        for default in [EgressDefault::Allow, EgressDefault::Deny] {
            let server =
                RunningServer::start_with_egress(&db, IsolationLevel::MicroVm, None, default).await;
            let base = format!("http://{}", server.addr);
            let expected = EgressPolicy {
                default,
                allow_hosts: Vec::new(),
                deny_hosts: Vec::new(),
            };

            let response = client
                .post(format!("{base}/v1/projects/{}/sessions", boot.project_slug))
                .bearer_auth(&boot.api_key)
                .json(&json!({"model": "test/model"}))
                .send()
                .await
                .expect("create session request succeeds");
            assert_eq!(response.status().as_u16(), 201);
            let session: Value = response.json().await.expect("session response is json");
            let computer_id: ComputerId = session["computer_id"]
                .as_str()
                .expect("computer id is string")
                .parse()
                .expect("computer id parses");
            let computer = Computers::new(db.clone())
                .get(computer_id)
                .await
                .expect("gets session computer")
                .expect("session computer exists");
            assert_eq!(computer.spec.egress, expected);

            let response = client
                .post(format!(
                    "{base}/v1/projects/{}/computers",
                    boot.project_slug
                ))
                .bearer_auth(&boot.api_key)
                .json(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1},
                }))
                .send()
                .await
                .expect("create computer request succeeds");
            assert_eq!(response.status().as_u16(), 201);
            let created: Value = response.json().await.expect("computer response is json");
            let computer_id: ComputerId = created["id"]
                .as_str()
                .expect("computer id is string")
                .parse()
                .expect("computer id parses");
            let computer = Computers::new(db.clone())
                .get(computer_id)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(computer.spec.egress, expected);

            server.stop().await;
        }
    }

    async fn mcp_tool_call(
        client: &reqwest::Client,
        base: &str,
        token: &str,
        name: &str,
        arguments: Value,
    ) -> Value {
        let response = client
            .post(format!("{base}/gateway/goal/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }))
            .send()
            .await
            .expect("mcp request succeeds");
        assert_eq!(response.status().as_u16(), 200);
        let body: Value = response.json().await.expect("mcp response is json");
        assert_eq!(body["result"]["isError"], false, "mcp response was {body}");
        body
    }

    #[tokio::test]
    async fn fake_provider_goal_tool_calls_create_task_and_start_agent() {
        let Some(db) = test_db().await else { return };
        let Some(node_bin) = find_on_path("node") else {
            return;
        };
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fake-provider.mjs");
        if !script.is_file() {
            return;
        }
        let probe = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds probe listener");
        let fake_port = probe.local_addr().expect("probe address").port();
        drop(probe);
        let mut fake = tokio::process::Command::new(node_bin)
            .arg(&script)
            .env("FAKE_PROVIDER_PORT", fake_port.to_string())
            .env("FAKE_PROVIDER_AGENT_MODEL", "fake/fake-model")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawns fake provider");
        let client = reqwest::Client::new();
        let fake_health = format!("http://127.0.0.1:{fake_port}/healthz");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(response) = client.get(&fake_health).send().await
                && response.status().is_success()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake provider did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let boot = bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        let server = RunningServer::start(&db, IsolationLevel::Container).await;
        let base = format!("http://{}", server.addr);

        let response = client
            .post(format!("{base}/v1/instance/providers"))
            .bearer_auth(&boot.api_key)
            .json(&json!({
                "name": "fake",
                "kind": "openai-compatible",
                "base_url": format!("http://127.0.0.1:{fake_port}/v1"),
                "api_key": "fake-key-not-real",
                "models": [{"model": "fake-model", "input": 1.0, "output": 2.0}],
            }))
            .send()
            .await
            .expect("provider request succeeds");
        assert_eq!(response.status().as_u16(), 201);
        let created: Value = response.json().await.expect("provider is json");
        let provider_id = created["id"].as_str().expect("provider id").to_owned();
        let org = Tenancy::new(db.clone())
            .get_org_by_slug(&boot.org_slug)
            .await
            .expect("reads org")
            .expect("org exists");
        let response = client
            .put(format!("{base}/v1/instance/providers/{provider_id}/access"))
            .bearer_auth(&boot.api_key)
            .json(&json!({
                "all_orgs": false,
                "orgs": [{"org_id": org.id.to_string(), "models": null}],
            }))
            .send()
            .await
            .expect("provider access request succeeds");
        assert_eq!(response.status().as_u16(), 200);

        let response = client
            .post(format!("{base}/v1/projects/{}/goals", boot.project_slug))
            .bearer_auth(&boot.api_key)
            .json(&json!({
                "name": "Fake provider goal",
                "visibility": "private",
                "orchestrator_model": "fake/fake-model",
            }))
            .send()
            .await
            .expect("goal request succeeds");
        assert_eq!(response.status().as_u16(), 201);
        let goal: Value = response.json().await.expect("goal is json");
        let goal_id = goal["id"].as_str().expect("goal id").to_owned();

        let response = client
            .post(format!("{base}/v1/goals/{goal_id}/messages"))
            .bearer_auth(&boot.api_key)
            .json(&json!({"text": "plan-goal"}))
            .send()
            .await
            .expect("message request succeeds");
        assert_eq!(response.status().as_u16(), 201);

        let agents: Value = client
            .get(format!("{base}/v1/goals/{goal_id}/agents"))
            .bearer_auth(&boot.api_key)
            .send()
            .await
            .expect("agents request succeeds")
            .json()
            .await
            .expect("agents is json");
        let orchestrator_id: SessionId = agents["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .find(|agent| agent["role"] == "orchestrator")
            .expect("orchestrator exists")["id"]
            .as_str()
            .expect("orchestrator id")
            .parse()
            .expect("orchestrator id parses");
        let secret_bytes = hex::decode(SECRET_HEX).expect("secret hex decodes");
        let signer = TokenSigner::new(&secret_bytes).expect("signer builds");
        let session_token = signer.mint(
            orchestrator_id,
            OffsetDateTime::now_utc() + time::Duration::minutes(5),
        );
        let tools = json!([
            {
                "type": "function",
                "function": {
                    "name": "goal_task_create",
                    "description": "Create a task",
                    "parameters": {"type": "object", "properties": {"title": {"type": "string"}}},
                },
            },
            {
                "type": "function",
                "function": {
                    "name": "goal_agent_start",
                    "description": "Start an agent",
                    "parameters": {"type": "object"},
                },
            },
        ]);
        let first: Value = client
            .post(format!("{base}/gateway/openai/v1/chat/completions"))
            .bearer_auth(&session_token)
            .json(&json!({
                "model": "fake/fake-model",
                "messages": [{"role": "user", "content": "plan-goal"}],
                "tools": tools,
                "stream": false,
            }))
            .send()
            .await
            .expect("first model request succeeds")
            .json()
            .await
            .expect("first model response is json");
        let first_calls = first["choices"][0]["message"]["tool_calls"]
            .as_array()
            .expect("first tool calls");
        assert_eq!(first_calls.len(), 1);
        assert_eq!(first_calls[0]["function"]["name"], "goal_task_create");
        let task_args: Value = serde_json::from_str(
            first_calls[0]["function"]["arguments"]
                .as_str()
                .expect("args"),
        )
        .expect("args json");
        let created = mcp_tool_call(&client, &base, &session_token, "task_create", task_args).await;
        let created_text = created["result"]["content"][0]["text"]
            .as_str()
            .expect("created text");
        assert!(created_text.contains("T-1"), "text was {created_text}");

        let second: Value = client
            .post(format!("{base}/gateway/openai/v1/chat/completions"))
            .bearer_auth(&session_token)
            .json(&json!({
                "model": "fake/fake-model",
                "messages": [
                    {"role": "user", "content": "plan-goal"},
                    {"role": "assistant", "content": null, "tool_calls": first_calls},
                    {"role": "tool", "tool_call_id": "call_goal_task_create", "content": created_text},
                ],
                "tools": tools,
                "stream": false,
            }))
            .send()
            .await
            .expect("second model request succeeds")
            .json()
            .await
            .expect("second model response is json");
        let second_calls = second["choices"][0]["message"]["tool_calls"]
            .as_array()
            .expect("second tool calls");
        assert_eq!(second_calls.len(), 1);
        assert_eq!(second_calls[0]["function"]["name"], "goal_agent_start");
        let agent_args: Value = serde_json::from_str(
            second_calls[0]["function"]["arguments"]
                .as_str()
                .expect("args"),
        )
        .expect("args json");
        let started =
            mcp_tool_call(&client, &base, &session_token, "agent_start", agent_args).await;
        let agent_session_id = started["result"]["content"][0]["text"]
            .as_str()
            .expect("agent id");

        let tasks: Value = client
            .get(format!("{base}/v1/goals/{goal_id}/tasks"))
            .bearer_auth(&boot.api_key)
            .send()
            .await
            .expect("tasks request succeeds")
            .json()
            .await
            .expect("tasks is json");
        let task = &tasks["tasks"][0];
        assert_eq!(task["number"], 1);
        assert_eq!(task["title"], "Add retry to uploader");
        assert_eq!(task["status"], "in_progress");
        assert_eq!(task["session_id"], agent_session_id);
        let agents: Value = client
            .get(format!("{base}/v1/goals/{goal_id}/agents"))
            .bearer_auth(&boot.api_key)
            .send()
            .await
            .expect("agents request succeeds")
            .json()
            .await
            .expect("agents is json");
        let agent = agents["agents"]
            .as_array()
            .expect("agents array")
            .iter()
            .find(|agent| agent["id"] == agent_session_id)
            .expect("started agent exists");
        assert_eq!(agent["role"], "agent");
        assert_eq!(agent["task_number"], 1);

        let _ = fake.kill().await;
        server.stop().await;
    }

    #[tokio::test]
    async fn created_join_token_registers_a_node_once_and_rejects_reuse() {
        let Some(db) = test_db().await else { return };
        bootstrap(&db, "admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        let token = create_join_token(&db, "default", None, time::Duration::hours(24))
            .await
            .expect("creates join token");
        let hello = NodeHello {
            agent_version: "1.0.0".to_owned(),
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
                vcpus_total: 4,
                vcpus_free: 4,
                memory_mib_total: 8192,
                memory_mib_free: 8192,
                disk_gib_total: 100,
                disk_gib_free: 100,
            },
            labels: BTreeMap::new(),
        };
        let registry = PgNodeRegistry::new(db.clone());
        let registered = registry
            .redeem_join_token(&token, [7_u8; 32], &hello)
            .await
            .expect("redeem runs")
            .expect("token registers a node");
        assert_eq!(registered.agent_version, "1.0.0");
        let reused = registry
            .redeem_join_token(&token, [8_u8; 32], &hello)
            .await
            .expect("redeem runs");
        assert_eq!(reused, None);
        assert_eq!(registry.list().await.expect("lists nodes").len(), 1);

        let error = create_join_token(&db, "missing", None, time::Duration::hours(24))
            .await
            .expect_err("unknown pool is rejected");
        assert!(matches!(error, AppError::PoolNotFound(_)));
        assert!(error.to_string().contains("pool"));
        assert!(error.to_string().contains("missing"));
    }
}
