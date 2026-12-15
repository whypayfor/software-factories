//! End-to-end tests of the node hub against the node agent.

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sf_compute::{BackendError, BackendEvent, ComputeBackend, fake::FakeBackend};
use sf_core::{
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
        Retention, StopMode,
    },
    ids::{ComputerId, NodeId, PoolId, SessionId, SnapshotId},
    session::NewSessionEvent,
};
use sf_node::{
    identity::Identity,
    link::{LinkConfig, LinkError, run},
};
use sf_proto::node::{Capacity, Command, CommandOutcome, ComputerReport, ErrorCode};
use sf_server::nodes::{
    HubConfig, MemoryNodeRegistry, NodeEvents, NodeHub, NodeRecord, NodeRegistry, router,
};
use time::OffsetDateTime;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const JOIN_TOKEN: &str = "node-link-test-token";
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct RecordingEvents {
    computer_states: Mutex<Vec<(NodeId, ComputerReport)>>,
    offline: Mutex<Vec<NodeId>>,
}

impl RecordingEvents {
    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn recorded_computer_states(&self) -> Vec<(NodeId, ComputerReport)> {
        Self::lock(&self.computer_states).clone()
    }

    fn offline_nodes(&self) -> Vec<NodeId> {
        Self::lock(&self.offline).clone()
    }
}

#[async_trait]
impl NodeEvents for RecordingEvents {
    async fn computer_state(&self, node: NodeId, report: ComputerReport) {
        Self::lock(&self.computer_states).push((node, report));
    }

    async fn session_events(
        &self,
        _node: NodeId,
        _session: SessionId,
        _first_local_seq: u64,
        _events: Vec<NewSessionEvent>,
    ) -> Option<u64> {
        None
    }

    async fn session_live(&self, _node: NodeId, _session: SessionId, _event: NewSessionEvent) {}

    async fn node_offline(&self, node: NodeId) {
        Self::lock(&self.offline).push(node);
    }
}

struct TestEnv {
    hub: NodeHub,
    registry: Arc<MemoryNodeRegistry>,
    events: Arc<RecordingEvents>,
    url: String,
    server: JoinHandle<()>,
}

impl TestEnv {
    async fn start() -> Self {
        let registry = Arc::new(MemoryNodeRegistry::default());
        let events = Arc::new(RecordingEvents::default());
        let hub = NodeHub::new(
            registry.clone(),
            events.clone(),
            HubConfig {
                heartbeat_secs: 1,
                lease_secs: 5,
            },
        );
        let app = router(hub.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("test listener address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        registry.add_join_token(
            JOIN_TOKEN,
            PoolId::new(),
            OffsetDateTime::now_utc() + time::Duration::seconds(60),
        );
        Self {
            hub,
            registry,
            events,
            url: format!("ws://{addr}/v1/node/connect"),
            server,
        }
    }

    async fn wait_online(&self) -> NodeRecord {
        wait_until(
            || async {
                self.registry
                    .list()
                    .await
                    .expect("list succeeds")
                    .iter()
                    .any(|node| node.online)
            },
            WAIT_TIMEOUT,
        )
        .await;
        self.registry
            .list()
            .await
            .expect("list succeeds")
            .into_iter()
            .find(|node| node.online)
            .expect("online node")
    }

    async fn wait_offline(&self, node_id: NodeId) {
        wait_until(
            || async {
                let listed = self.registry.list().await.expect("list succeeds");
                let offline = listed
                    .iter()
                    .any(|node| node.node_id == node_id && !node.online);
                offline
                    && !self.hub.is_connected(node_id)
                    && self.events.offline_nodes().contains(&node_id)
            },
            WAIT_TIMEOUT,
        )
        .await;
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct IdentityFile {
    dir: PathBuf,
    path: PathBuf,
}

impl IdentityFile {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-server-node-link-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create identity directory");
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
    async fn stop(self) -> Result<(), LinkError> {
        self.shutdown.cancel();
        self.wait_for_exit().await
    }

    async fn wait_for_exit(self) -> Result<(), LinkError> {
        match tokio::time::timeout(Duration::from_secs(5), self.task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => panic!("node task failed: {error}"),
            Err(_) => panic!("node task did not stop in time"),
        }
    }
}

fn test_capacity() -> Capacity {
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

fn test_backend() -> Arc<FakeBackend> {
    let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
    Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
}

fn test_spec() -> ComputerSpec {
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

fn spawn_node(
    env: &TestEnv,
    identity_path: PathBuf,
    join_token: Option<String>,
    backend: Arc<FakeBackend>,
) -> RunningNode {
    let config = LinkConfig {
        url: env.url.clone(),
        join_token,
        identity_path,
        labels: test_labels(),
        capacity: test_capacity(),
    };
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let backend: Arc<dyn ComputeBackend> = backend;
    let task = tokio::spawn(async move { run(config, backend, task_shutdown).await });
    RunningNode { shutdown, task }
}

async fn wait_until<F, Fut>(mut condition: F, timeout: Duration)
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

async fn wait_for_state(
    env: &TestEnv,
    node_id: NodeId,
    computer_id: ComputerId,
    expected: ComputerState,
) {
    wait_until(
        || async {
            env.events
                .recorded_computer_states()
                .iter()
                .any(|(node, report)| {
                    *node == node_id
                        && report.computer_id == computer_id
                        && report.state == expected
                })
        },
        WAIT_TIMEOUT,
    )
    .await;
}

async fn wait_for_state_count(env: &TestEnv, computer_id: ComputerId, count: usize) {
    wait_until(
        || async {
            env.events
                .recorded_computer_states()
                .iter()
                .filter(|(_, report)| report.computer_id == computer_id)
                .count()
                >= count
        },
        WAIT_TIMEOUT,
    )
    .await;
}

async fn wait_for_heartbeat(
    registry: &MemoryNodeRegistry,
    node_id: NodeId,
    after: Option<OffsetDateTime>,
) -> OffsetDateTime {
    wait_until(
        || async {
            registry
                .list()
                .await
                .expect("list succeeds")
                .into_iter()
                .find(|node| node.node_id == node_id)
                .and_then(|node| node.last_heartbeat_at)
                .is_some_and(|at| after.is_none_or(|previous| at > previous))
        },
        WAIT_TIMEOUT,
    )
    .await;
    registry
        .list()
        .await
        .expect("list succeeds")
        .into_iter()
        .find(|node| node.node_id == node_id)
        .and_then(|node| node.last_heartbeat_at)
        .expect("heartbeat recorded")
}

async fn within_timeout<F>(future: F)
where
    F: Future<Output = ()>,
{
    tokio::time::timeout(TEST_TIMEOUT, future)
        .await
        .expect("test timed out");
}

#[tokio::test]
async fn node_joins_and_registers_online() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("join");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );

        let record = env.wait_online().await;
        assert_eq!(record.capabilities, FakeBackend::default_capabilities());
        assert_eq!(record.labels, test_labels());
        assert!(env.hub.is_connected(record.node_id));

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn create_computer_round_trips_and_reports_running() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("create");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: test_spec(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("create command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        assert_eq!(
            backend.state(computer_id).await.expect("computer state"),
            ComputerState::Running
        );
        wait_for_state(&env, node_id, computer_id, ComputerState::Running).await;

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn lifecycle_commands_round_trip_and_report_states() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("lifecycle");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();

        let created = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: test_spec(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("create command succeeds");
        assert_eq!(created, CommandOutcome::Ok);
        wait_for_state(&env, node_id, computer_id, ComputerState::Running).await;

        let stopped = env
            .hub
            .send_command(
                node_id,
                Command::StopComputer {
                    computer_id,
                    mode: StopMode::Suspend,
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("stop command succeeds");
        assert_eq!(stopped, CommandOutcome::Ok);
        assert_eq!(
            backend.state(computer_id).await.expect("computer state"),
            ComputerState::Suspended
        );
        wait_for_state(&env, node_id, computer_id, ComputerState::Suspended).await;

        let started = env
            .hub
            .send_command(
                node_id,
                Command::StartComputer { computer_id },
                WAIT_TIMEOUT,
            )
            .await
            .expect("start command succeeds");
        assert_eq!(started, CommandOutcome::Ok);
        assert_eq!(
            backend.state(computer_id).await.expect("computer state"),
            ComputerState::Running
        );
        wait_for_state(&env, node_id, computer_id, ComputerState::Running).await;

        let snapshot_id = SnapshotId::new();
        let snapshotted = env
            .hub
            .send_command(
                node_id,
                Command::SnapshotComputer {
                    computer_id,
                    snapshot_id,
                    include_memory: true,
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("snapshot command succeeds");
        match snapshotted {
            CommandOutcome::Snapshot(info) => {
                assert_eq!(info.id, snapshot_id);
                assert!(info.has_memory);
                assert_eq!(info.backend, "fake");
            }
            other => panic!("expected snapshot outcome, got {other:?}"),
        }
        wait_for_state_count(&env, computer_id, 4).await;

        let destroyed = env
            .hub
            .send_command(
                node_id,
                Command::DestroyComputer { computer_id },
                WAIT_TIMEOUT,
            )
            .await
            .expect("destroy command succeeds");
        assert_eq!(destroyed, CommandOutcome::Ok);
        assert!(matches!(
            backend.state(computer_id).await,
            Err(BackendError::NotFound)
        ));
        wait_for_state_count(&env, computer_id, 5).await;
        let states = env.events.recorded_computer_states();
        let last = states
            .iter()
            .rev()
            .find(|(_, report)| report.computer_id == computer_id)
            .expect("computer report");
        assert_eq!(last.0, node_id);
        assert_eq!(last.1.state, ComputerState::Destroyed);

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn backend_error_crosses_the_link() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("backend-error");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;

        let outcome = env
            .hub
            .send_command(
                record.node_id,
                Command::StartComputer {
                    computer_id: ComputerId::new(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("start command completes");
        match outcome {
            CommandOutcome::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
            other => panic!("expected error outcome, got {other:?}"),
        }

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn injected_backend_event_reaches_node_events() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("inject-event");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();
        let failed = ComputerState::Failed {
            reason: "boom".to_owned(),
        };

        backend.inject_event(BackendEvent::StateChanged {
            id: computer_id,
            state: failed.clone(),
        });
        wait_for_state(&env, node_id, computer_id, failed).await;

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn heartbeats_advance_last_heartbeat_at() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("heartbeat");
        let backend = test_backend();
        let node = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;

        let first = wait_for_heartbeat(&env.registry, record.node_id, None).await;
        let second = wait_for_heartbeat(&env.registry, record.node_id, Some(first)).await;
        assert!(second > first);

        node.stop().await.expect("node stops");
    })
    .await;
}

#[tokio::test]
async fn node_reconnects_with_saved_identity_and_same_id() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let identity = IdentityFile::new("reconnect");
        let backend = test_backend();
        let first = spawn_node(
            &env,
            identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            Arc::clone(&backend),
        );
        let record = env.wait_online().await;
        let node_id = record.node_id;
        wait_until(
            || async {
                Identity::load(&identity.path)
                    .expect("identity loads")
                    .is_some()
            },
            WAIT_TIMEOUT,
        )
        .await;

        first.stop().await.expect("first node stops");
        env.wait_offline(node_id).await;

        let second = spawn_node(&env, identity.path.clone(), None, Arc::clone(&backend));
        let record = env.wait_online().await;
        assert_eq!(record.node_id, node_id);
        assert_eq!(env.registry.list().await.expect("list succeeds").len(), 1);
        assert!(env.hub.is_connected(node_id));

        let computer_id = ComputerId::new();
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: test_spec(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("command after reconnect succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        assert_eq!(
            backend.state(computer_id).await.expect("computer state"),
            ComputerState::Running
        );

        second.stop().await.expect("second node stops");
    })
    .await;
}

#[tokio::test]
async fn join_token_cannot_be_reused() {
    within_timeout(async {
        let env = TestEnv::start().await;
        let first_identity = IdentityFile::new("token-first");
        let second_identity = IdentityFile::new("token-second");
        let first = spawn_node(
            &env,
            first_identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            test_backend(),
        );
        let record = env.wait_online().await;

        let second = spawn_node(
            &env,
            second_identity.path.clone(),
            Some(JOIN_TOKEN.to_owned()),
            test_backend(),
        );
        let result = second.wait_for_exit().await;
        match result {
            Err(LinkError::Rejected(reason)) => assert_eq!(reason, "invalid credentials"),
            other => panic!("expected rejected link error, got {other:?}"),
        }
        assert!(env.hub.is_connected(record.node_id));
        assert_eq!(env.registry.list().await.expect("list succeeds").len(), 1);

        first.stop().await.expect("first node stops");
    })
    .await;
}
