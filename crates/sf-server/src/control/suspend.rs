//! Suspender: suspends idle persistent computers to memory snapshots.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use futures::future::join_all;
use sf_core::{
    compute::{Retention, StopMode},
    ids::{ComputerId, NodeId, OrgId},
    session::SessionStatus,
    store::StoreResult,
};
use sf_db::{Computers, Sessions};
use sf_proto::node::{Command, CommandOutcome, ErrorCode};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::nodes::NodeHub;

use super::{SessionOrchestrator, WakeTrigger};

const SUSPEND_TIMEOUT: Duration = Duration::from_secs(150);
const SUSPEND_INTERVAL: Duration = Duration::from_secs(5);

struct SuspendCandidate {
    computer_id: ComputerId,
    org_id: OrgId,
    node_id: NodeId,
    idle_suspend_secs: u64,
    idle_secs: i64,
}

/// Suspends persistent computers that have been idle for their configured limit.
pub struct Suspender {
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    hub: NodeHub,
    orchestrator: Arc<SessionOrchestrator>,
    retry_after: Mutex<HashMap<ComputerId, Instant>>,
}

impl Suspender {
    /// Creates a suspender from storage handles, the node hub and the orchestrator.
    pub fn new(
        computers: Computers,
        sessions: Sessions,
        hub: NodeHub,
        orchestrator: Arc<SessionOrchestrator>,
    ) -> Self {
        Self {
            computers: Arc::new(computers),
            sessions: Arc::new(sessions),
            hub,
            orchestrator,
            retry_after: Mutex::new(HashMap::new()),
        }
    }

    /// Suspends every eligible computer and returns how many were suspended.
    pub async fn run_once(&self) -> StoreResult<usize> {
        let now = OffsetDateTime::now_utc();
        let nodes = self.hub.registry().list().await?;
        let computers = self.computers.list_running_persistent().await?;
        let mut candidates = Vec::new();

        for computer in computers {
            let Retention::Persistent { idle_suspend_secs } = computer.spec.retention else {
                continue;
            };
            let Some(node_id) = computer.node_id else {
                continue;
            };
            let Some(node) = nodes.iter().find(|node| node.node_id == node_id) else {
                continue;
            };
            if !self.hub.is_connected(node_id) || !node.capabilities.memory_snapshot {
                continue;
            }
            if !self.retry_allowed(computer.id) {
                continue;
            }
            if self.hub.open_tunnel_count(computer.id) > 0 {
                continue;
            }
            let sessions = self.sessions.list_on_computer(computer.id).await?;
            let session_ids: Vec<_> = sessions.iter().map(|session| session.id).collect();
            if self
                .sessions
                .has_queued_suspend_job(computer.id, &session_ids)
                .await?
            {
                continue;
            }
            let limit =
                time::Duration::seconds(i64::try_from(idle_suspend_secs).unwrap_or(i64::MAX));
            let mut live_session = false;
            let mut latest_idle: Option<OffsetDateTime> = None;
            let mut all_idle = true;
            for session in &sessions {
                if session.status.is_terminal() {
                    continue;
                }
                live_session = true;
                if session.status != SessionStatus::Idle {
                    all_idle = false;
                    break;
                }
                let Some(idle_since) = self.sessions.idle_since(session.id).await? else {
                    all_idle = false;
                    break;
                };
                if now - idle_since <= limit {
                    all_idle = false;
                    break;
                }
                if latest_idle.is_none_or(|latest| idle_since > latest) {
                    latest_idle = Some(idle_since);
                }
            }
            if !all_idle {
                continue;
            }
            let idle_from = if live_session {
                let Some(latest) = latest_idle else {
                    continue;
                };
                latest
            } else {
                let started = computer.started_at.unwrap_or(computer.created_at);
                let last_activity = computer
                    .last_activity_at
                    .map_or(started, |activity| activity.max(started));
                if now - last_activity <= limit {
                    continue;
                }
                last_activity
            };
            candidates.push(SuspendCandidate {
                computer_id: computer.id,
                org_id: computer.org_id,
                node_id,
                idle_suspend_secs,
                idle_secs: (now - idle_from).whole_seconds().max(0),
            });
        }

        if candidates.is_empty() {
            return Ok(0);
        }
        let results = join_all(
            candidates
                .iter()
                .map(|candidate| self.suspend_computer(candidate)),
        )
        .await;
        let mut suspended = 0;
        for result in results {
            if result? {
                suspended += 1;
            }
        }
        Ok(suspended)
    }

    /// Suspends idle persistent computers every 5 seconds until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(0) => {}
                Ok(count) => info!(count, "suspended idle computers"),
                Err(error) => warn!(error = %error, "suspend pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(SUSPEND_INTERVAL) => {}
            }
        }
    }

    fn retry_allowed(&self, computer_id: ComputerId) -> bool {
        let mut retry_after = self
            .retry_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match retry_after.get(&computer_id) {
            Some(until) if *until > Instant::now() => false,
            Some(_) => {
                retry_after.remove(&computer_id);
                true
            }
            None => true,
        }
    }

    fn set_retry_after(&self, computer_id: ComputerId, duration: Duration) {
        self.retry_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(computer_id, Instant::now() + duration);
    }

    fn clear_retry_after(&self, computer_id: ComputerId) {
        self.retry_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&computer_id);
    }

    async fn suspend_computer(&self, candidate: &SuspendCandidate) -> StoreResult<bool> {
        let started = Instant::now();
        let outcome = self
            .hub
            .send_command(
                candidate.node_id,
                Command::StopComputer {
                    computer_id: candidate.computer_id,
                    mode: StopMode::Suspend,
                },
                SUSPEND_TIMEOUT,
            )
            .await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Ok(CommandOutcome::Ok) => {
                self.clear_retry_after(candidate.computer_id);
                let recorded = self
                    .computers
                    .set_suspended(
                        candidate.computer_id,
                        serde_json::json!({
                            "idle_secs": candidate.idle_secs,
                            "duration_ms": duration_ms,
                        }),
                    )
                    .await?;
                if recorded {
                    info!(
                        computer_id = %candidate.computer_id,
                        org_id = %candidate.org_id,
                        node_id = %candidate.node_id,
                        idle_secs = candidate.idle_secs,
                        duration_ms,
                        "computer suspended"
                    );
                }
                self.wake_if_demand(candidate).await?;
                Ok(true)
            }
            Ok(CommandOutcome::Error {
                code: ErrorCode::InvalidState,
                message,
            }) if message == "computer busy"
                || message == "not enough disk to suspend computer" =>
            {
                let backoff =
                    Duration::from_millis(candidate.idle_suspend_secs.saturating_mul(500));
                self.set_retry_after(candidate.computer_id, backoff);
                debug!(
                    computer_id = %candidate.computer_id,
                    node_id = %candidate.node_id,
                    message = %message,
                    "computer could not be suspended; backing off"
                );
                Ok(false)
            }
            Ok(CommandOutcome::Error { code, message }) => {
                let backoff =
                    Duration::from_millis(candidate.idle_suspend_secs.saturating_mul(500));
                self.set_retry_after(candidate.computer_id, backoff);
                warn!(
                    computer_id = %candidate.computer_id,
                    node_id = %candidate.node_id,
                    code = ?code,
                    message = %message,
                    "node refused to suspend computer"
                );
                Ok(false)
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.clear_retry_after(candidate.computer_id);
                warn!(
                    computer_id = %candidate.computer_id,
                    node_id = %candidate.node_id,
                    "unexpected snapshot outcome from suspend"
                );
                Ok(false)
            }
            Err(error) => {
                self.clear_retry_after(candidate.computer_id);
                warn!(
                    computer_id = %candidate.computer_id,
                    node_id = %candidate.node_id,
                    error = %error,
                    "failed to send suspend command to node"
                );
                Ok(false)
            }
        }
    }

    async fn wake_if_demand(&self, candidate: &SuspendCandidate) -> StoreResult<()> {
        let sessions = self
            .sessions
            .list_on_computer(candidate.computer_id)
            .await?;
        let session_ids: Vec<_> = sessions.iter().map(|session| session.id).collect();
        let queued = self
            .sessions
            .has_queued_suspend_job(candidate.computer_id, &session_ids)
            .await?;
        let tunnels = self.hub.open_tunnel_count(candidate.computer_id);
        let trigger = if queued {
            WakeTrigger::Prompt
        } else if tunnels > 0 {
            WakeTrigger::Tunnel
        } else {
            return Ok(());
        };
        if let Err(error) = self
            .orchestrator
            .ensure_running(candidate.computer_id, trigger)
            .await
        {
            warn!(
                computer_id = %candidate.computer_id,
                trigger = trigger.as_str(),
                error = %error,
                "failed to wake computer after suspend race"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::Future,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use sf_compute::{
        BackendEvent, BackendResult, ComputeBackend, GuestDial, GuestStream, fake::FakeBackend,
    };
    use sf_core::{
        authz::Principal,
        compute::{
            BackendCapabilities, ComputerSpec, ComputerState, EgressDefault, IsolationLevel,
            Retention, SnapshotInfo, StopMode,
        },
        ids::{ComputerId, NodeId, OrgId, PoolId, ProjectId, SessionId, SnapshotId, UserId},
        memory::MemoryEventBus,
        policy::Policy,
        session::{EventBody, SessionEvent, SessionStatus},
        store::{EventBus, EventStore, JobQueue},
    };
    use sf_db::{
        AuditContext, AuditLog, Computers, Db, GoalStore, GoalVisibility, NewGoal, PgEventStore,
        PgJobQueue, Placement, Providers, SecretKey, Secrets, Sessions, insert_test_pool, test_db,
    };
    use sf_gateway::token::TokenSigner;
    use sf_guest::SessionHost;
    use sf_proto::node::{Command, CommandOutcome, ControlMessage, ErrorCode, TunnelTarget};
    use time::OffsetDateTime;
    use tokio::{
        net::TcpListener,
        sync::{Notify, mpsc},
        task::JoinHandle,
    };

    use super::Suspender;
    use crate::{
        control::{
            NewSessionRequest, OrchestratorConfig, Reaper, SecretDeliverer,
            ingest::ControlEvents,
            scheduler::Scheduler,
            test_support::{
                IdentityFile, WAIT_TIMEOUT, create_computer, create_session, fixtures, spawn_node,
                spawn_node_with_backend, test_spec, wait_until,
            },
        },
        nodes::{HubConfig, NodeHub, NodeRegistry, hub::LinkOutgoing, router},
        pg::PgNodeRegistry,
    };

    const GATEWAY_URL: &str = "http://gateway.test";
    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    const PROVIDER_KEY_HEX: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct Server {
        task: JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct TestEnv {
        db: Db,
        sessions: Sessions,
        computers: Computers,
        hub: NodeHub,
        registry: Arc<dyn NodeRegistry>,
        scheduler: Scheduler,
        orchestrator: Arc<crate::control::SessionOrchestrator>,
        store: Arc<PgEventStore>,
        event_bus: Arc<dyn EventBus>,
        jobs: Arc<PgJobQueue>,
        join_token: Option<String>,
        url: String,
        identity: IdentityFile,
        _server: Server,
    }

    impl TestEnv {
        async fn start(db: Db, pool_org: Option<OrgId>) -> Self {
            let pg_registry = Arc::new(PgNodeRegistry::new(db.clone()));
            let join_token = if let Some(org) = pool_org {
                let pool = pg_registry
                    .create_pool(Some(org), "default")
                    .await
                    .expect("creates pool");
                Some(
                    pg_registry
                        .create_join_token(pool, time::Duration::minutes(5))
                        .await
                        .expect("creates join token"),
                )
            } else {
                None
            };
            let registry: Arc<dyn NodeRegistry> = pg_registry.clone();
            let computers = Computers::new(db.clone());
            let sessions = Sessions::new(db.clone());
            let store = Arc::new(PgEventStore::new(db.clone()));
            let jobs = Arc::new(PgJobQueue::new(db.clone()));
            let bus = MemoryEventBus::default();
            let event_store: Arc<dyn EventStore> = store.clone();
            let event_bus: Arc<dyn EventBus> = Arc::new(bus);
            let events = Arc::new(ControlEvents::new(
                Computers::new(db.clone()),
                Sessions::new(db.clone()),
                event_store.clone(),
                event_bus.clone(),
                Duration::from_millis(200),
            ));
            let hub = NodeHub::new(
                registry.clone(),
                events.clone(),
                HubConfig {
                    heartbeat_secs: 1,
                    lease_secs: 120,
                },
            );
            events.set_hub(hub.clone());
            let app = router(hub.clone());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds test listener");
            let addr = listener.local_addr().expect("test listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let signer = Arc::new(TokenSigner::new(SECRET).expect("valid secret"));
            let providers = Providers::new(
                db.clone(),
                SecretKey::from_hex(PROVIDER_KEY_HEX).expect("valid provider key"),
            );
            let secrets = Arc::new(Secrets::new(
                db.clone(),
                SecretKey::from_hex(PROVIDER_KEY_HEX).expect("valid secret key"),
            ));
            let secret_delivery = Arc::new(SecretDeliverer::new(
                Arc::clone(&secrets),
                Arc::new(Computers::new(db.clone())),
                Arc::new(Sessions::new(db.clone())),
                hub.clone(),
                AuditLog::new(db.clone()),
            ));
            events.set_secret_delivery(Arc::clone(&secret_delivery));
            let jobs_dyn: Arc<dyn sf_core::store::JobQueue> = jobs.clone();
            let orchestrator = Arc::new(
                crate::control::SessionOrchestrator::new(
                    Sessions::new(db.clone()),
                    Computers::new(db.clone()),
                    providers,
                    Arc::clone(&pg_registry),
                    hub.clone(),
                    jobs_dyn,
                    event_store,
                    Arc::clone(&event_bus),
                    Arc::clone(&signer),
                    OrchestratorConfig {
                        gateway_url: GATEWAY_URL.to_owned(),
                        workspace_dir: std::env::temp_dir().to_string_lossy().into_owned(),
                        default_egress: EgressDefault::Deny,
                    },
                )
                .with_secret_delivery(Arc::clone(&secret_delivery)),
            );
            let scheduler =
                Scheduler::new(Computers::new(db.clone()), registry.clone(), hub.clone());
            Self {
                db,
                sessions,
                computers,
                hub,
                registry,
                scheduler,
                orchestrator,
                store,
                event_bus,
                jobs,
                join_token,
                url: format!("ws://{addr}/v1/node/connect"),
                identity: IdentityFile::new("suspend"),
                _server: Server { task },
            }
        }

        fn suspender(&self) -> Suspender {
            Suspender::new(
                Computers::new(self.db.clone()),
                Sessions::new(self.db.clone()),
                self.hub.clone(),
                Arc::clone(&self.orchestrator),
            )
        }

        fn reaper(&self) -> Reaper {
            Reaper::new(
                Computers::new(self.db.clone()),
                Sessions::new(self.db.clone()),
                self.store.clone(),
                Arc::clone(&self.event_bus),
                self.hub.clone(),
            )
        }

        fn spawn_node(
            &self,
            backend: Arc<FakeBackend>,
        ) -> crate::control::test_support::RunningNode {
            spawn_node(
                self.url.clone(),
                &self.identity,
                self.join_token.clone(),
                backend,
            )
        }

        fn spawn_node_with_backend(
            &self,
            backend: Arc<dyn ComputeBackend>,
        ) -> crate::control::test_support::RunningNode {
            spawn_node_with_backend(
                self.url.clone(),
                &self.identity,
                self.join_token.clone(),
                backend,
            )
        }

        async fn wait_node_online(&self) -> NodeId {
            wait_until(
                || async {
                    let listed = self.registry.list().await.expect("lists nodes");
                    listed
                        .iter()
                        .any(|node| node.online && self.hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            self.registry
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| node.online && self.hub.is_connected(node.node_id))
                .expect("online node")
                .node_id
        }

        async fn manual_node(
            &self,
            memory_snapshot: bool,
        ) -> (NodeId, PoolId, u64, mpsc::Receiver<LinkOutgoing>) {
            let pool = insert_test_pool(&self.db, None).await;
            let node_id = NodeId::new();
            let capabilities = serde_json::to_value(BackendCapabilities {
                backend: "fake".to_owned(),
                isolation: IsolationLevel::Container,
                arch: sf_core::compute::Arch::X86_64,
                disk_snapshot: true,
                memory_snapshot,
                pause: true,
                fork: false,
                docker_in_guest: false,
            })
            .expect("serializes capabilities");
            let capacity = serde_json::json!({
                "vcpus_total": 4,
                "vcpus_free": 4,
                "memory_mib_total": 8192,
                "memory_mib_free": 8192,
                "disk_gib_total": 100,
                "disk_gib_free": 100,
            });
            sqlx::query(
                "INSERT INTO nodes
                 (id, pool_id, secret_sha256, agent_version, capabilities, capacity, status)
                 VALUES ($1, $2, $3, $4, $5, $6, 'online')",
            )
            .bind(node_id.as_uuid())
            .bind(pool.as_uuid())
            .bind(Vec::<u8>::new())
            .bind("test")
            .bind(capabilities)
            .bind(capacity)
            .execute(self.db.pool())
            .await
            .expect("inserts node");
            let (connection_id, rx, _cancel) = self.hub.connect(node_id);
            (node_id, pool, connection_id, rx)
        }

        async fn running_computer(
            &self,
            node_id: NodeId,
            pool: PoolId,
            org: OrgId,
            project: ProjectId,
            user: UserId,
            spec: ComputerSpec,
        ) -> ComputerId {
            let computer = create_computer(&self.db, pool, org, project, user, spec).await;
            assert!(
                self.computers
                    .assign_node(computer.id, node_id)
                    .await
                    .expect("assigns node")
            );
            assert!(
                self.computers
                    .set_state(computer.id, &ComputerState::Running)
                    .await
                    .expect("sets running")
            );
            computer.id
        }

        async fn real_running_computer(
            &self,
            node_id: NodeId,
            pool: PoolId,
            org: OrgId,
            project: ProjectId,
            user: UserId,
            spec: ComputerSpec,
        ) -> ComputerId {
            let computer = create_computer(&self.db, pool, org, project, user, spec.clone()).await;
            assert!(
                self.computers
                    .assign_node(computer.id, node_id)
                    .await
                    .expect("assigns node")
            );
            let outcome = self
                .hub
                .send_command(
                    node_id,
                    Command::CreateComputer {
                        computer_id: computer.id,
                        spec,
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command completes");
            assert_eq!(outcome, CommandOutcome::Ok);
            let computers = Computers::new(self.db.clone());
            let id = computer.id;
            wait_until(
                || async {
                    computers
                        .get(id)
                        .await
                        .expect("gets computer")
                        .is_some_and(|row| row.state == ComputerState::Running)
                },
                WAIT_TIMEOUT,
            )
            .await;
            computer.id
        }

        async fn idle_session(
            &self,
            org: OrgId,
            project: ProjectId,
            user: UserId,
            computer: ComputerId,
            idle_since: Option<OffsetDateTime>,
        ) -> SessionId {
            let session = create_session(&self.db, org, project, user).await;
            assert!(
                self.sessions
                    .attach_computer(session.id, computer)
                    .await
                    .expect("attaches computer")
            );
            assert!(
                self.sessions
                    .set_status(session.id, SessionStatus::Idle)
                    .await
                    .expect("marks idle")
            );
            if let Some(at) = idle_since {
                sqlx::query("UPDATE sessions SET idle_since = $2 WHERE id = $1")
                    .bind(session.id.as_uuid())
                    .bind(at)
                    .execute(self.db.pool())
                    .await
                    .expect("sets idle_since");
            }
            session.id
        }

        async fn set_started_at(&self, computer: ComputerId, at: OffsetDateTime) {
            sqlx::query("UPDATE computers SET started_at = $2 WHERE id = $1")
                .bind(computer.as_uuid())
                .bind(at)
                .execute(self.db.pool())
                .await
                .expect("sets started_at");
        }

        async fn set_last_activity(&self, computer: ComputerId, at: Option<OffsetDateTime>) {
            sqlx::query("UPDATE computers SET last_activity_at = $2 WHERE id = $1")
                .bind(computer.as_uuid())
                .bind(at)
                .execute(self.db.pool())
                .await
                .expect("sets last_activity_at");
        }

        async fn events(&self, session: SessionId) -> Vec<SessionEvent> {
            self.store
                .read(session, 0, 1000)
                .await
                .expect("reads events")
        }

        async fn status(&self, session: SessionId) -> SessionStatus {
            self.sessions
                .get(session)
                .await
                .expect("gets session")
                .expect("session exists")
                .status
        }

        async fn drive_until<F, Fut>(&self, mut condition: F)
        where
            F: FnMut() -> Fut,
            Fut: Future<Output = bool>,
        {
            let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
            loop {
                self.scheduler.run_once().await.expect("scheduler runs");
                self.orchestrator
                    .run_once()
                    .await
                    .expect("orchestrator runs");
                if condition().await {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "condition was not met within {WAIT_TIMEOUT:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    fn persistent_spec(idle_suspend_secs: u64) -> ComputerSpec {
        let mut spec = test_spec();
        spec.retention = Retention::Persistent { idle_suspend_secs };
        spec
    }

    async fn next_command(rx: &mut mpsc::Receiver<LinkOutgoing>) -> (u64, Command) {
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            if let LinkOutgoing::Message(ControlMessage::Command {
                command_id,
                command,
            }) = outgoing
            {
                return (command_id, command);
            }
        }
    }

    async fn count_audits(db: &Db, action: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
            .bind(action)
            .fetch_one(db.pool())
            .await
            .expect("counts audit events")
    }

    async fn suspended_audit(db: &Db) -> Option<(String, serde_json::Value)> {
        let row: Option<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'computer.suspended'
             ORDER BY id ASC LIMIT 1",
        )
        .fetch_optional(db.pool())
        .await
        .expect("reads suspended audit");
        row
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

    fn session_host() -> Option<Arc<SessionHost>> {
        let python = find_on_path("python3")?;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sf-guest/tests/fake_agent.py");
        let argv = vec![
            python.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
        ];
        Some(Arc::new(SessionHost::with_agent_commands(BTreeMap::from(
            [("opencode".to_owned(), argv)],
        ))))
    }

    fn real_guest_backend(host: Arc<SessionHost>) -> Arc<FakeBackend> {
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                let _ = sf_guest::serve(stream, host).await;
            });
        });
        Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
    }

    fn test_policy() -> Policy {
        Policy {
            min_isolation: Some(IsolationLevel::Container),
            ..Policy::default()
        }
    }

    fn request(
        org: OrgId,
        project: ProjectId,
        user: UserId,
        computer_id: Option<ComputerId>,
    ) -> NewSessionRequest {
        NewSessionRequest {
            org_id: org,
            project_id: project,
            created_by: Principal::User(user),
            requested_by: None,
            instructions: String::new(),
            boot: None,
            egress: None,
            agent: "opencode".to_owned(),
            model: "test/model".to_owned(),
            title: "Test session".to_owned(),
            policy: test_policy(),
            resources: sf_core::compute::Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: 1,
            },
            prompt: None,
            end_when_idle: false,
            computer_id,
            cwd: None,
        }
    }

    struct DelayedSuspendBackend {
        inner: Arc<FakeBackend>,
        block_next: AtomicBool,
        started: Notify,
        release: Notify,
    }

    impl DelayedSuspendBackend {
        fn new(inner: Arc<FakeBackend>) -> Self {
            Self {
                inner,
                block_next: AtomicBool::new(false),
                started: Notify::new(),
                release: Notify::new(),
            }
        }

        fn block_next_suspend(&self) {
            self.block_next.store(true, Ordering::SeqCst);
        }

        async fn wait_started(&self) {
            self.started.notified().await;
        }

        fn release(&self) {
            self.release.notify_one();
        }
    }

    #[async_trait]
    impl ComputeBackend for DelayedSuspendBackend {
        fn capabilities(&self) -> &BackendCapabilities {
            self.inner.capabilities()
        }

        async fn create(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()> {
            self.inner.create(id, spec).await
        }

        async fn start(&self, id: ComputerId) -> BackendResult<()> {
            self.inner.start(id).await
        }

        async fn stop(&self, id: ComputerId, mode: StopMode) -> BackendResult<()> {
            if mode == StopMode::Suspend && self.block_next.swap(false, Ordering::SeqCst) {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.inner.stop(id, mode).await
        }

        async fn destroy(&self, id: ComputerId) -> BackendResult<()> {
            self.inner.destroy(id).await
        }

        async fn state(&self, id: ComputerId) -> BackendResult<ComputerState> {
            self.inner.state(id).await
        }

        async fn snapshot(
            &self,
            id: ComputerId,
            snapshot: SnapshotId,
            include_memory: bool,
        ) -> BackendResult<SnapshotInfo> {
            self.inner.snapshot(id, snapshot, include_memory).await
        }

        async fn delete_snapshot(&self, snapshot: SnapshotId) -> BackendResult<()> {
            self.inner.delete_snapshot(snapshot).await
        }

        async fn connect_guest(&self, id: ComputerId) -> BackendResult<Box<dyn GuestStream>> {
            self.inner.connect_guest(id).await
        }

        fn events(&self) -> BoxStream<'static, BackendEvent> {
            self.inner.events()
        }

        fn guest_dials(&self) -> BoxStream<'static, GuestDial> {
            self.inner.guest_dials()
        }
    }

    #[tokio::test]
    async fn idle_persistent_computer_is_suspended_once_with_audit() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        let session = env
            .idle_session(
                org,
                project,
                user,
                computer,
                Some(now - time::Duration::seconds(120)),
            )
            .await;

        let suspender = Arc::new(env.suspender());
        let run = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        let (command_id, command) = next_command(&mut rx).await;
        assert_eq!(
            command,
            Command::StopComputer {
                computer_id: computer,
                mode: StopMode::Suspend,
            }
        );
        env.hub
            .complete_command(node_id, connection_id, command_id, CommandOutcome::Ok);
        assert_eq!(run.await.expect("suspend task joins").expect("runs"), 1);

        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Suspended);
        assert!(row.suspended_at.is_some());
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 1);
        let (target, detail) = suspended_audit(&env.db).await.expect("suspended audit");
        assert_eq!(target, computer.to_string());
        assert_eq!(detail["idle_secs"], serde_json::json!(120));
        assert!(detail["duration_ms"].is_u64());

        assert_eq!(suspender.run_once().await.expect("runs again"), 0);
        let no_second = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
        assert!(no_second.is_err(), "node received a second suspend command");
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 1);
        assert_eq!(
            env.sessions
                .get(session)
                .await
                .expect("gets session")
                .expect("session exists")
                .status,
            SessionStatus::Idle
        );
    }

    #[tokio::test]
    async fn running_and_awaiting_approval_sessions_are_not_idle() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        for status in [SessionStatus::Running, SessionStatus::AwaitingApproval] {
            let computer = env
                .running_computer(node_id, pool, org, project, user, persistent_spec(60))
                .await;
            let session = create_session(&env.db, org, project, user).await;
            assert!(
                env.sessions
                    .attach_computer(session.id, computer)
                    .await
                    .expect("attaches computer")
            );
            assert!(
                env.sessions
                    .set_status(session.id, status)
                    .await
                    .expect("sets status")
            );
            sqlx::query(
                "UPDATE sessions SET idle_since = now() - interval '120 seconds' WHERE id = $1",
            )
            .bind(session.id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("sets stale idle_since");
        }

        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        assert!(rx.try_recv().is_err());
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 0);
    }

    #[tokio::test]
    async fn idle_session_younger_than_limit_is_not_suspended() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        env.idle_session(
            org,
            project,
            user,
            computer,
            Some(now - time::Duration::seconds(30)),
        )
        .await;

        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        assert!(rx.try_recv().is_err());
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 0);
    }

    #[tokio::test]
    async fn queued_start_prompt_or_restart_job_prevents_suspend() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        let session = env
            .idle_session(
                org,
                project,
                user,
                computer,
                Some(now - time::Duration::seconds(120)),
            )
            .await;
        let suspender = env.suspender();

        for (queue, payload) in [
            ("session_prompt", serde_json::json!({"session_id": session})),
            ("session_start", serde_json::json!({"session_id": session})),
            (
                "computer_restart",
                serde_json::json!({"computer_id": computer}),
            ),
        ] {
            sqlx::query("DELETE FROM jobs")
                .execute(env.db.pool())
                .await
                .expect("clears jobs");
            env.jobs
                .enqueue(queue, payload, None)
                .await
                .expect("enqueues job");
            assert_eq!(
                suspender.run_once().await.expect("runs"),
                0,
                "{queue} job did not block suspend"
            );
            assert!(rx.try_recv().is_err(), "{queue} sent a command");
        }
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 0);
    }

    #[tokio::test]
    async fn open_tunnel_prevents_suspend_until_closed() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        env.idle_session(
            org,
            project,
            user,
            computer,
            Some(now - time::Duration::seconds(120)),
        )
        .await;
        let tunnel = env
            .hub
            .open_tunnel(
                node_id,
                computer,
                TunnelTarget::Exec {
                    argv: vec!["true".to_owned()],
                    cwd: None,
                },
            )
            .await
            .expect("opens tunnel");
        assert_eq!(env.hub.open_tunnel_count(computer), 1);
        while rx.try_recv().is_ok() {}

        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        while let Ok(outgoing) = rx.try_recv() {
            if let LinkOutgoing::Message(ControlMessage::Command {
                command: Command::StopComputer { .. },
                ..
            }) = outgoing
            {
                panic!("suspended while tunnel was open");
            }
        }

        tunnel.handle().close().await;
        assert_eq!(env.hub.open_tunnel_count(computer), 0);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
    }

    #[tokio::test]
    async fn ephemeral_computer_and_node_without_memory_snapshot_are_not_suspended() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        let (plain_node, plain_pool, _plain_connection, mut plain_rx) =
            env.manual_node(false).await;
        let now = OffsetDateTime::now_utc();

        let ephemeral = env
            .running_computer(node_id, pool, org, project, user, test_spec())
            .await;
        env.idle_session(
            org,
            project,
            user,
            ephemeral,
            Some(now - time::Duration::seconds(120)),
        )
        .await;

        let persistent = env
            .running_computer(
                plain_node,
                plain_pool,
                org,
                project,
                user,
                persistent_spec(60),
            )
            .await;
        env.idle_session(
            org,
            project,
            user,
            persistent,
            Some(now - time::Duration::seconds(120)),
        )
        .await;

        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        assert!(rx.try_recv().is_err());
        assert!(plain_rx.try_recv().is_err());
        for computer in [ephemeral, persistent] {
            let row = env
                .computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Running);
        }
    }

    #[tokio::test]
    async fn computer_without_sessions_waits_for_activity_and_tunnel_limit() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        env.set_started_at(computer, now - time::Duration::seconds(120))
            .await;
        env.set_last_activity(computer, Some(now - time::Duration::seconds(10)))
            .await;
        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        assert!(rx.try_recv().is_err());

        env.set_last_activity(computer, Some(now - time::Duration::seconds(120)))
            .await;
        let tunnel = env
            .hub
            .open_tunnel(
                node_id,
                computer,
                TunnelTarget::Exec {
                    argv: vec!["true".to_owned()],
                    cwd: None,
                },
            )
            .await
            .expect("opens tunnel");
        while rx.try_recv().is_ok() {}
        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        while let Ok(outgoing) = rx.try_recv() {
            if let LinkOutgoing::Message(ControlMessage::Command {
                command: Command::StopComputer { .. },
                ..
            }) = outgoing
            {
                panic!("suspended while tunnel was open");
            }
        }
        tunnel.handle().close().await;
        while rx.try_recv().is_ok() {}

        let suspender = Arc::new(env.suspender());
        let run = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        let (command_id, command) = next_command(&mut rx).await;
        assert_eq!(
            command,
            Command::StopComputer {
                computer_id: computer,
                mode: StopMode::Suspend,
            }
        );
        env.hub
            .complete_command(node_id, connection_id, command_id, CommandOutcome::Ok);
        assert_eq!(run.await.expect("task joins").expect("runs"), 1);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Suspended);
    }

    #[tokio::test]
    async fn no_session_computer_waits_for_limit_since_start() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, mut rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let now = OffsetDateTime::now_utc();
        env.set_started_at(computer, now - time::Duration::seconds(5))
            .await;
        assert_eq!(env.suspender().run_once().await.expect("runs"), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn busy_or_no_disk_backs_off_half_the_limit_and_audits_nothing() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, connection_id, mut rx) = env.manual_node(true).await;
        let now = OffsetDateTime::now_utc();
        let first = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(1))
            .await;
        let second = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(1))
            .await;
        for computer in [first, second] {
            env.idle_session(
                org,
                project,
                user,
                computer,
                Some(now - time::Duration::seconds(10)),
            )
            .await;
        }
        let suspender = Arc::new(env.suspender());
        let run = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        let mut messages = BTreeMap::new();
        for _ in 0..2 {
            let (command_id, command) = next_command(&mut rx).await;
            let Command::StopComputer { computer_id, mode } = command else {
                panic!("unexpected command {command:?}");
            };
            assert_eq!(mode, StopMode::Suspend);
            messages.insert(computer_id, command_id);
        }
        let busy_id = messages.remove(&first).expect("first command");
        env.hub.complete_command(
            node_id,
            connection_id,
            busy_id,
            CommandOutcome::Error {
                code: ErrorCode::InvalidState,
                message: "computer busy".to_owned(),
            },
        );
        let disk_id = messages.remove(&second).expect("second command");
        env.hub.complete_command(
            node_id,
            connection_id,
            disk_id,
            CommandOutcome::Error {
                code: ErrorCode::InvalidState,
                message: "not enough disk to suspend computer".to_owned(),
            },
        );
        assert_eq!(run.await.expect("task joins").expect("runs"), 0);
        for computer in [first, second] {
            let row = env
                .computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Running);
            assert!(row.suspended_at.is_none());
        }
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 0);

        assert_eq!(suspender.run_once().await.expect("retries immediately"), 0);
        let no_attempt = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
        assert!(no_attempt.is_err(), "retried before half the limit");

        tokio::time::sleep(Duration::from_millis(600)).await;
        let retry = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        let mut messages = BTreeMap::new();
        for _ in 0..2 {
            let (command_id, command) = next_command(&mut rx).await;
            let Command::StopComputer { computer_id, mode } = command else {
                panic!("unexpected command {command:?}");
            };
            assert_eq!(mode, StopMode::Suspend);
            messages.insert(computer_id, command_id);
        }
        for command_id in messages.into_values() {
            env.hub
                .complete_command(node_id, connection_id, command_id, CommandOutcome::Ok);
        }
        assert_eq!(retry.await.expect("task joins").expect("runs"), 2);
        for computer in [first, second] {
            let row = env
                .computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Suspended);
            assert!(row.suspended_at.is_some());
        }
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 2);
    }

    #[tokio::test]
    async fn slow_suspend_on_one_node_does_not_delay_another_computer() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (first_node, first_pool, first_connection, mut first_rx) = env.manual_node(true).await;
        let (second_node, second_pool, second_connection, mut second_rx) =
            env.manual_node(true).await;
        let now = OffsetDateTime::now_utc();
        let first = env
            .running_computer(
                first_node,
                first_pool,
                org,
                project,
                user,
                persistent_spec(60),
            )
            .await;
        let second = env
            .running_computer(
                second_node,
                second_pool,
                org,
                project,
                user,
                persistent_spec(60),
            )
            .await;
        for computer in [first, second] {
            env.idle_session(
                org,
                project,
                user,
                computer,
                Some(now - time::Duration::seconds(120)),
            )
            .await;
        }
        let suspender = Arc::new(env.suspender());
        let run = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        let (first_command_id, first_command) = next_command(&mut first_rx).await;
        assert_eq!(
            first_command,
            Command::StopComputer {
                computer_id: first,
                mode: StopMode::Suspend,
            }
        );
        let (second_command_id, second_command) =
            tokio::time::timeout(Duration::from_secs(2), next_command(&mut second_rx))
                .await
                .expect("second computer command was delayed by first");
        assert_eq!(
            second_command,
            Command::StopComputer {
                computer_id: second,
                mode: StopMode::Suspend,
            }
        );
        env.hub.complete_command(
            second_node,
            second_connection,
            second_command_id,
            CommandOutcome::Ok,
        );
        wait_until(
            || async {
                env.computers
                    .get(second)
                    .await
                    .expect("gets second")
                    .is_some_and(|row| row.state == ComputerState::Suspended)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert!(!run.is_finished());
        env.hub.complete_command(
            first_node,
            first_connection,
            first_command_id,
            CommandOutcome::Ok,
        );
        assert_eq!(run.await.expect("task joins").expect("runs"), 2);
        for computer in [first, second] {
            let row = env
                .computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Suspended);
        }
    }

    #[tokio::test]
    async fn prompt_after_suspend_resumes_and_completes_without_session_resumed() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = env
            .real_running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let session = env
            .orchestrator
            .create(request(org, project, user, Some(computer)))
            .await
            .expect("creates session")
            .id;
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionStarted { .. }))
        })
        .await;
        sqlx::query(
            "UPDATE sessions SET idle_since = now() - interval '120 seconds' WHERE id = $1",
        )
        .bind(session.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("ages idle_since");

        assert_eq!(env.suspender().run_once().await.expect("suspends"), 1);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Suspended);
        assert!(row.suspended_at.is_some());
        assert_eq!(
            backend.state(computer).await.expect("backend state"),
            ComputerState::Suspended
        );
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 1);

        env.orchestrator
            .prompt(session, "count")
            .await
            .expect("enqueues prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: sf_core::session::Role::Assistant,
                            channel: sf_core::session::Channel::Text,
                            text,
                        } if text == "prompts: 1"
                    )
                })
        })
        .await;
        let events = env.events(session).await;
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.body, EventBody::SessionResumed { .. })),
            "resuming from a memory snapshot must not record session.resumed"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: sf_core::session::Role::User,
                            channel: sf_core::session::Channel::Text,
                            text,
                        } if text == "count"
                    )
                })
                .count(),
            1
        );
        let resumed: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'computer.resumed'
             ORDER BY id ASC",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads resumed audits");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, computer.to_string());
        assert_eq!(resumed[0].1["trigger"], "prompt");
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn prompt_arriving_during_suspend_is_delivered_once_after_wake() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let delayed = Arc::new(DelayedSuspendBackend::new(Arc::clone(&backend)));
        let delayed_dyn: Arc<dyn ComputeBackend> = delayed.clone();
        let node = env.spawn_node_with_backend(delayed_dyn);
        let node_id = env.wait_node_online().await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = env
            .real_running_computer(node_id, pool, org, project, user, persistent_spec(60))
            .await;
        let session = env
            .orchestrator
            .create(request(org, project, user, Some(computer)))
            .await
            .expect("creates session")
            .id;
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionStarted { .. }))
        })
        .await;
        sqlx::query(
            "UPDATE sessions SET idle_since = now() - interval '120 seconds' WHERE id = $1",
        )
        .bind(session.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("ages idle_since");

        delayed.block_next_suspend();
        let suspender = Arc::new(env.suspender());
        let suspend_task = {
            let suspender = Arc::clone(&suspender);
            tokio::spawn(async move { suspender.run_once().await })
        };
        tokio::time::timeout(WAIT_TIMEOUT, delayed.wait_started())
            .await
            .expect("suspend command reached node");

        env.orchestrator
            .prompt(session, "hello")
            .await
            .expect("enqueues prompt");
        let prompt_orchestrator = Arc::clone(&env.orchestrator);
        let first_prompt = tokio::spawn(async move { prompt_orchestrator.run_once().await });
        wait_until(
            || async {
                sqlx::query_scalar::<_, Option<i32>>(
                    "SELECT attempts FROM jobs WHERE queue = 'session_prompt' LIMIT 1",
                )
                .fetch_optional(env.db.pool())
                .await
                .expect("reads prompt attempts")
                .flatten()
                .is_some()
            },
            WAIT_TIMEOUT,
        )
        .await;

        delayed.release();
        assert_eq!(
            suspend_task
                .await
                .expect("suspend task joins")
                .expect("suspends"),
            1
        );
        let _ = first_prompt.await.expect("first prompt task joins");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: sf_core::session::Role::Assistant,
                            channel: sf_core::session::Channel::Text,
                            text,
                        } if text == "hello world"
                    )
                })
        })
        .await;
        let events = env.events(session).await;
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: sf_core::session::Role::User,
                            channel: sf_core::session::Channel::Text,
                            text,
                        } if text == "hello"
                    )
                })
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: sf_core::session::Role::Assistant,
                            channel: sf_core::session::Channel::Text,
                            text,
                        } if text == "hello world"
                    )
                })
                .count(),
            1
        );
        assert_eq!(count_audits(&env.db, "computer.suspended").await, 1);
        assert_eq!(count_audits(&env.db, "computer.resumed").await, 1);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn suspended_goal_computer_still_ends_idle_agents_at_thirty_minutes() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db, None).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (node_id, pool, _connection_id, _rx) = env.manual_node(true).await;
        let computer = env
            .running_computer(node_id, pool, org, project, user, persistent_spec(1800))
            .await;
        let goal = GoalStore::new(env.db.clone())
            .create_audited(
                org,
                sf_db::AuditActor::System,
                user,
                NewGoal {
                    project_id: project,
                    name: "Shared goal".to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    default_placement: Placement::Shared,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                    orchestrator_model: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates goal");
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer)
                .await
                .expect("attaches computer")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("marks idle")
        );
        sqlx::query(
            "UPDATE sessions
             SET goal_id = $2, goal_role = 'agent',
                 idle_since = now() - interval '31 minutes'
             WHERE id = $1",
        )
        .bind(session.id.as_uuid())
        .bind(goal.id.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("makes idle goal agent");
        assert!(
            env.computers
                .set_suspended(
                    computer,
                    serde_json::json!({"idle_secs": 1800, "duration_ms": 1})
                )
                .await
                .expect("suspends computer")
        );

        assert_eq!(env.reaper().run_once().await.expect("reaps"), 0);
        let session_row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Completed);
        let events = env.events(session.id).await;
        assert!(matches!(
            events.last().expect("session ended").body,
            EventBody::SessionEnded {
                status: SessionStatus::Completed,
                reason: Some(ref reason),
            } if reason == "idle for 30 minutes"
        ));
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Suspended);
    }
}
