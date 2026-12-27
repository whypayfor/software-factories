//! Control plane scheduling and ingestion of node reports.

pub mod goal_file_gc;
pub mod ingest;
pub mod orchestrator;
pub mod placement;
pub mod reaper;
pub mod scheduler;
pub mod sealer;
pub mod secrets;
pub mod suspend;
pub mod wake;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use sf_core::{
    authz::Principal,
    ids::{ApprovalId, ComputerId, JobId, NodeId, SessionId, UserId},
    session::{EventBody, NewSessionEvent, SessionStatus},
    store::{BusMessage, EventBus, EventStore, StoreResult},
};
use sf_db::{AuditContext, Db, Sessions};
use time::OffsetDateTime;
use tokio::time::Instant;
use tracing::warn;

pub(crate) const COMPUTER_RESTART_QUEUE: &str = "computer_restart";
pub(crate) const CRASHED_RUN_ERROR: &str =
    "computer stopped unexpectedly during this turn; changes made in the turn may be incomplete";
pub(crate) const NODE_OFFLINE_REASON: &str = "the computer's node is offline";
pub(crate) const RESTART_LIMIT_REASON: &str = "crashed 3 times within an hour";

static NODE_LOSS_DEADLINES: OnceLock<Mutex<HashMap<NodeId, Instant>>> = OnceLock::new();

fn node_loss_deadlines() -> &'static Mutex<HashMap<NodeId, Instant>> {
    NODE_LOSS_DEADLINES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Records when a disconnected node's loss grace period ends.
pub(crate) fn note_node_offline(node: NodeId, grace: Duration) {
    node_loss_deadlines()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(node, Instant::now() + grace);
}

/// Forgets a node's loss grace deadline after it reconnects.
pub(crate) fn note_node_connected(node: NodeId) {
    node_loss_deadlines()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&node);
}

/// Returns whether `node` is still inside its disconnect grace period.
pub(crate) fn node_within_loss_grace(node: NodeId) -> bool {
    node_loss_deadlines()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&node)
        .is_some_and(|deadline| *deadline > Instant::now())
}

/// One approval response awaiting recording after delivery to a node.
pub(crate) struct PendingApprovalResponse {
    session_id: SessionId,
    approval_id: ApprovalId,
    allowed: bool,
    decided_by: UserId,
    context: AuditContext,
    lock: tokio::sync::Mutex<()>,
    recorded: AtomicBool,
}

type PendingApprovalMap = HashMap<(SessionId, ApprovalId), Arc<PendingApprovalResponse>>;

static PENDING_APPROVALS: OnceLock<Mutex<PendingApprovalMap>> = OnceLock::new();

fn pending_approvals() -> &'static Mutex<PendingApprovalMap> {
    PENDING_APPROVALS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers an approval response before it is sent to the node.
pub(crate) fn begin_approval_response(
    session_id: SessionId,
    approval_id: ApprovalId,
    allowed: bool,
    decided_by: UserId,
    context: &AuditContext,
) -> Arc<PendingApprovalResponse> {
    let pending = Arc::new(PendingApprovalResponse {
        session_id,
        approval_id,
        allowed,
        decided_by,
        context: context.clone(),
        lock: tokio::sync::Mutex::new(()),
        recorded: AtomicBool::new(false),
    });
    pending_approvals()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((session_id, approval_id), Arc::clone(&pending));
    pending
}

/// Removes a finished or failed approval response from the pending set.
pub(crate) fn finish_approval_response(session_id: SessionId, approval_id: ApprovalId) {
    pending_approvals()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(session_id, approval_id));
}

/// Returns approval responses currently in flight for `session_id`.
pub(crate) fn pending_responses_for_session(
    session_id: SessionId,
) -> Vec<Arc<PendingApprovalResponse>> {
    pending_approvals()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .filter(|pending| pending.session_id == session_id)
        .cloned()
        .collect()
}

/// Records a delivered approval decision and appends its event at most once.
pub(crate) async fn record_approval_resolution(
    sessions: &Sessions,
    event_store: &dyn EventStore,
    event_bus: &dyn EventBus,
    pending: &PendingApprovalResponse,
) -> StoreResult<bool> {
    let _guard = pending.lock.lock().await;
    if pending.recorded.load(Ordering::Acquire) {
        return Ok(true);
    }
    let decided = sessions
        .decide_approval_audited(
            pending.approval_id,
            pending.allowed,
            pending.decided_by,
            &pending.context,
        )
        .await?;
    if decided {
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::ApprovalResolved {
                approval_id: pending.approval_id,
                allowed: pending.allowed,
                decided_by: Principal::User(pending.decided_by),
            },
        };
        let stored = event_store.append(pending.session_id, vec![event]).await?;
        if let Some(last) = stored.last() {
            event_bus
                .publish(
                    pending.session_id,
                    BusMessage::Appended { last_seq: last.seq },
                )
                .await?;
        }
        sessions
            .set_status_from(
                pending.session_id,
                SessionStatus::AwaitingApproval,
                SessionStatus::Running,
            )
            .await?;
    }
    pending.recorded.store(true, Ordering::Release);
    Ok(decided)
}

/// Queues at most one waiting restart job for `computer_id`.
pub(crate) async fn enqueue_computer_restart(db: &Db, computer_id: ComputerId) {
    let id = JobId::new();
    let payload = serde_json::json!({ "computer_id": computer_id });
    let result = async {
        let mut tx = db.pool().begin().await.map_err(|error| {
            warn!(
                computer_id = %computer_id,
                error = %error,
                "failed to begin computer restart job transaction"
            );
            error
        })?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!("{COMPUTER_RESTART_QUEUE}:{computer_id}"))
            .execute(&mut *tx)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO jobs (id, queue, payload, run_at)
             SELECT $1, $2, $3, now()
             WHERE NOT EXISTS (
                 SELECT 1 FROM jobs
                 WHERE queue = $2
                   AND payload->>'computer_id' = $4
                   AND (leased_until IS NULL OR leased_until <= now())
             )",
        )
        .bind(id.as_uuid())
        .bind(COMPUTER_RESTART_QUEUE)
        .bind(&payload)
        .bind(computer_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(inserted.rows_affected() > 0)
    }
    .await;
    match result {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(
                computer_id = %computer_id,
                "computer restart job is already queued"
            );
        }
        Err(error) => warn!(
            computer_id = %computer_id,
            error = %error,
            "failed to enqueue computer restart job"
        ),
    }
}

pub use goal_file_gc::GoalFileGc;
pub use orchestrator::{
    NewSessionRequest, OrchestratorConfig, OrchestratorError, SessionOrchestrator,
};
pub use reaper::Reaper;
pub use sealer::AuditSealer;
pub use secrets::SecretDeliverer;
pub use suspend::Suspender;
pub use wake::WakeTrigger;

#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        collections::BTreeMap,
        future::Future,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        authz::Principal,
        compute::{BootSource, ComputerSpec, EgressPolicy, IsolationLevel, Resources, Retention},
        ids::{OrgId, PoolId, ProjectId, UserId},
        policy::Policy,
        session::Session,
    };
    use sf_db::{ComputerRow, Computers, Db, NewComputer, NewSession, Sessions, Tenancy};
    use sf_node::link::{LinkConfig, LinkError, run};
    use sf_proto::node::Capacity;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

    pub(crate) async fn wait_until<F, Fut>(mut condition: F, timeout: Duration)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if condition().await {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "condition was not met within {timeout:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(crate) fn test_spec() -> ComputerSpec {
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
            retention: Retention::Ephemeral { ttl_secs: 60 },
            egress: EgressPolicy::default(),
            env: BTreeMap::new(),
            min_isolation: IsolationLevel::Container,
            arch: None,
            node_selector: BTreeMap::new(),
        }
    }

    pub(crate) async fn fixtures(db: &Db) -> (OrgId, ProjectId, UserId) {
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        (org.id, project.id, user.id)
    }

    pub(crate) async fn create_computer(
        db: &Db,
        pool: PoolId,
        org: OrgId,
        project: ProjectId,
        user: UserId,
        spec: ComputerSpec,
    ) -> ComputerRow {
        Computers::new(db.clone())
            .create(NewComputer {
                org_id: org,
                project_id: project,
                pool_id: pool,
                name: Some("dev".to_owned()),
                spec,
                created_by: Principal::User(user),
                requested_by: None,
            })
            .await
            .expect("creates computer")
    }

    pub(crate) async fn create_session(
        db: &Db,
        org: OrgId,
        project: ProjectId,
        user: UserId,
    ) -> Session {
        Sessions::new(db.clone())
            .create(NewSession {
                org_id: org,
                project_id: project,
                created_by: Principal::User(user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "anthropic/claude".to_owned(),
                policy: Policy::default(),
                title: "Test session".to_owned(),
            })
            .await
            .expect("creates session")
    }

    pub(crate) struct IdentityFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl IdentityFile {
        pub(crate) fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "sf-server-control-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("creates identity directory");
            let path = dir.join("identity.json");
            Self { dir, path }
        }

        fn path(&self) -> PathBuf {
            self.path.clone()
        }
    }

    impl Drop for IdentityFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) struct RunningNode {
        shutdown: CancellationToken,
        task: Option<JoinHandle<Result<(), LinkError>>>,
    }

    impl RunningNode {
        pub(crate) async fn stop(mut self) -> Result<(), LinkError> {
            self.shutdown.cancel();
            let Some(task) = self.task.take() else {
                return Ok(());
            };
            match tokio::time::timeout(Duration::from_secs(30), task).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => panic!("node task failed: {error}"),
                Err(_) => panic!("node task did not stop in time"),
            }
        }
    }

    impl Drop for RunningNode {
        fn drop(&mut self) {
            self.shutdown.cancel();
            if let Some(task) = &self.task {
                task.abort();
            }
        }
    }

    pub(crate) fn test_backend() -> Arc<FakeBackend> {
        let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
        Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
    }

    pub(crate) fn test_capacity() -> Capacity {
        Capacity {
            vcpus_total: 4,
            vcpus_free: 4,
            memory_mib_total: 8192,
            memory_mib_free: 8192,
            disk_gib_total: 100,
            disk_gib_free: 100,
        }
    }

    fn test_labels() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("region".to_owned(), "local".to_owned()),
            ("pool".to_owned(), "test".to_owned()),
        ])
    }

    pub(crate) fn spawn_node(
        url: String,
        identity: &IdentityFile,
        join_token: Option<String>,
        backend: Arc<FakeBackend>,
    ) -> RunningNode {
        let backend: Arc<dyn ComputeBackend> = backend;
        spawn_node_with_backend(url, identity, join_token, backend)
    }

    pub(crate) fn spawn_node_with_backend(
        url: String,
        identity: &IdentityFile,
        join_token: Option<String>,
        backend: Arc<dyn ComputeBackend>,
    ) -> RunningNode {
        let config = LinkConfig {
            url,
            join_token,
            identity_path: identity.path(),
            labels: test_labels(),
            capacity: test_capacity(),
        };
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move { run(config, backend, task_shutdown).await });
        RunningNode {
            shutdown,
            task: Some(task),
        }
    }
}
