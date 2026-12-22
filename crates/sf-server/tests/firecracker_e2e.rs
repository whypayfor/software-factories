//! End-to-end tests of the node agent with real Firecracker microVMs.

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    response::Response,
    routing::{any, get},
};
use futures::StreamExt;
use sf_compute::{ComputeBackend, GuestDial};
use sf_core::{
    authz::Principal,
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressDefault, EgressPolicy, IsolationLevel,
        Resources, Retention, StopMode,
    },
    ids::{ComputerId, GoalId, NodeId, PoolId, ProjectId, SessionId, UserId},
    policy::Policy,
    session::NewSessionEvent,
};
use sf_db::{
    AuditActor, AuditContext, Computers, Db, GoalStore, GoalVisibility, ModelPriceRow, NewComputer,
    NewGoal, NewSession, Placement, ProviderKind, Providers, SecretKey, Sessions, Tenancy, test_db,
};
use sf_firecracker::{FirecrackerBackend, FirecrackerConfig, ImageTools};
use sf_node::{
    ca::CertificateAuthority,
    egress::{EgressTarget, run_egress_with_goal_files},
    environment::NodeEnvironmentSource,
    goal_files::{ChunkCache, DEFAULT_GOAL_CACHE_BYTES, GoalFileRelay, GoalFileRelayConfig},
    link::{LinkConfig, LinkError, run_with_environment},
};
use sf_proto::{
    PROTOCOL_VERSION,
    codec::{Incoming, NodeSide},
    files::{
        FileKind, FileRange, FileSessionRequest, FileSessionResponse, decode_file_frame,
        encode_file_frame,
    },
    guest::{GuestRequest, GuestResponse},
    node::{
        Capacity, Command, CommandOutcome, ComputerReport, ControlMessage, NodeMessage,
        SecretInjection, SecretRule, TunnelTarget,
    },
};
use sf_server::{
    app::{self, ServerConfig},
    nodes::{
        HubConfig, MemoryNodeRegistry, NodeEvents, NodeHub, NodeRecord, NodeRegistry, Tunnel,
        TunnelEvent, TunnelHandle, router,
    },
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const JOIN_TOKEN: &str = "firecracker-e2e-token";
const CONTROL_SECRET_KEY_HEX: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const TEST_TIMEOUT: Duration = Duration::from_secs(90);

/// Busybox `wget` ignores `NO_PROXY`; the gateway listener is local, so `-Y off` disables the proxy.
const WGET_LOCAL_GATEWAY_HEALTHZ: [&str; 7] = [
    "wget",
    "-Y",
    "off",
    "-q",
    "-O",
    "-",
    "http://127.0.0.1:7080/healthz",
];

struct TempState {
    path: PathBuf,
}

impl TempState {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/sf-t-{}", uuid::Uuid::now_v7().simple()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp state dir");
        Self { path }
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        for pid in firecracker_processes_using(&self.path) {
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .status();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !firecracker_processes_using(&self.path).is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn firecracker_processes_using(state_dir: &std::path::Path) -> Vec<u32> {
    let needle = state_dir.to_string_lossy().into_owned();
    let needle = needle.as_bytes();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let path = entry.path();
        let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
            continue;
        };
        if comm.trim() != "firecracker" {
            continue;
        }
        let Ok(cmdline) = std::fs::read(path.join("cmdline")) else {
            continue;
        };
        if cmdline.windows(needle.len()).any(|window| window == needle) {
            pids.push(pid);
        }
    }
    pids
}

struct FcHarness {
    state: TempState,
    config: FirecrackerConfig,
}

fn agent_image_from_env_or_sibling(rootfs_path: &std::path::Path) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SF_TEST_FC_AGENT_IMAGE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let sibling = rootfs_path.parent()?.join("agent.ext4");
    sibling.is_file().then_some(sibling)
}

fn firecracker_harness() -> Option<FcHarness> {
    let firecracker_bin = std::env::var_os("SF_TEST_FC_BIN")?;
    let kernel_path = std::env::var_os("SF_TEST_FC_KERNEL")?;
    let rootfs_path = PathBuf::from(std::env::var_os("SF_TEST_FC_ROOTFS")?);
    let agent_image_path = agent_image_from_env_or_sibling(&rootfs_path);
    let state = TempState::new();
    let config = FirecrackerConfig {
        firecracker_bin: PathBuf::from(firecracker_bin),
        kernel_path: PathBuf::from(kernel_path),
        rootfs_path,
        agent_image_path,
        state_dir: state.path.join("vms"),
        resize2fs_bin: None,
        e2fsck_bin: None,
        free_page_reporting: true,
    };
    Some(FcHarness { state, config })
}

fn spec() -> ComputerSpec {
    ComputerSpec {
        boot: BootSource::Oci {
            reference: "local".to_owned(),
            digest: "sha256:0".to_owned(),
        },
        resources: Resources {
            vcpus: 1,
            memory_mib: 256,
            disk_gib: 2,
        },
        retention: Retention::Ephemeral { ttl_secs: 60 },
        egress: EgressPolicy::default(),
        env: BTreeMap::new(),
        min_isolation: IsolationLevel::MicroVm,
        arch: None,
        node_selector: BTreeMap::new(),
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

struct HubEnv {
    hub: NodeHub,
    registry: Arc<MemoryNodeRegistry>,
    events: Arc<RecordingEvents>,
    url: String,
    server: JoinHandle<()>,
}

impl HubEnv {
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
}

impl Drop for HubEnv {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct RunningNode {
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), LinkError>>,
    egress: JoinHandle<()>,
    goal_cache: ChunkCache,
}

impl RunningNode {
    fn goal_cache(&self) -> &ChunkCache {
        &self.goal_cache
    }

    async fn stop(self) -> Result<(), LinkError> {
        self.shutdown.cancel();
        let link_result = match tokio::time::timeout(Duration::from_secs(10), self.task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => panic!("node task failed: {error}"),
            Err(_) => panic!("node task did not stop in time"),
        };
        match tokio::time::timeout(Duration::from_secs(10), self.egress).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => panic!("egress task failed: {error}"),
            Err(_) => panic!("egress task did not stop in time"),
        }
        link_result
    }
}

struct RestartableNode {
    backend: Arc<FirecrackerBackend>,
    url: String,
    identity_path: PathBuf,
    join_token: String,
    ca: Arc<CertificateAuthority>,
    ca_pem: String,
    dial_slot: Arc<Mutex<Option<mpsc::Sender<GuestDial>>>>,
    link_shutdown: Option<CancellationToken>,
    link_task: Option<JoinHandle<Result<(), LinkError>>>,
    egress_shutdown: Option<CancellationToken>,
    egress_task: Option<JoinHandle<()>>,
    pump: JoinHandle<()>,
}

impl RestartableNode {
    fn start(
        url: String,
        identity_path: PathBuf,
        backend: Arc<FirecrackerBackend>,
        join_token: &str,
    ) -> Self {
        let state_dir = identity_path
            .parent()
            .expect("identity path has a parent")
            .to_path_buf();
        let ca = Arc::new(
            CertificateAuthority::load_or_create(&state_dir)
                .expect("create node certificate authority"),
        );
        let ca_pem = ca.cert_pem().to_owned();
        let dial_slot = Arc::new(Mutex::new(None::<mpsc::Sender<GuestDial>>));
        let slot = Arc::clone(&dial_slot);
        let mut dials = backend.guest_dials();
        let pump = tokio::spawn(async move {
            while let Some(dial) = dials.next().await {
                let sender = slot.lock().expect("dial slot").clone();
                if let Some(sender) = sender {
                    let _ = sender.send(dial).await;
                }
            }
        });
        let mut node = Self {
            backend,
            url,
            identity_path,
            join_token: join_token.to_owned(),
            ca,
            ca_pem,
            dial_slot,
            link_shutdown: None,
            link_task: None,
            egress_shutdown: None,
            egress_task: None,
            pump,
        };
        node.start_egress();
        node.start_link();
        node
    }

    fn start_egress(&mut self) {
        let egress_target = EgressTarget::parse(&self.url).expect("parse egress target");
        let (tx, rx) = mpsc::channel::<GuestDial>(64);
        *self.dial_slot.lock().expect("dial slot") = Some(tx);
        let dials = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|dial| (dial, rx))
        });
        let state_dir = self
            .identity_path
            .parent()
            .expect("identity path has a parent");
        let goal_config = GoalFileRelayConfig::from_control_url(
            &self.url,
            self.identity_path.clone(),
            state_dir.join("goal-cache"),
            DEFAULT_GOAL_CACHE_BYTES,
        )
        .expect("goal relay config");
        let relay = GoalFileRelay::new(goal_config).expect("goal relay");
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let ca = Arc::clone(&self.ca);
        let task = tokio::spawn(run_egress_with_goal_files(
            dials.boxed(),
            egress_target,
            ca,
            task_shutdown,
            Some(relay),
        ));
        self.egress_shutdown = Some(shutdown);
        self.egress_task = Some(task);
    }

    fn start_link(&mut self) {
        let config = LinkConfig {
            url: self.url.clone(),
            join_token: Some(self.join_token.clone()),
            identity_path: self.identity_path.clone(),
            labels: BTreeMap::new(),
            capacity: test_capacity(),
        };
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let backend: Arc<dyn ComputeBackend> = self.backend.clone();
        let ca_pem = Some(self.ca_pem.clone());
        let digest_backend = Arc::clone(&self.backend);
        let environment = NodeEnvironmentSource::new(
            Some(self.backend.kernel_path().to_path_buf()),
            Some(self.backend.rootfs_path().to_path_buf()),
            self.backend.agent_image_path().map(Path::to_path_buf),
        )
        .with_boot_digest_resolver(move |computer_id| {
            digest_backend.resolved_boot_digest(computer_id)
        });
        let task = tokio::spawn(async move {
            run_with_environment(config, backend, task_shutdown, ca_pem, environment)
                .await
                .map(|_| ())
        });
        self.link_shutdown = Some(shutdown);
        self.link_task = Some(task);
    }

    async fn stop_link(&mut self) {
        if let Some(shutdown) = self.link_shutdown.take() {
            shutdown.cancel();
        }
        if let Some(task) = self.link_task.take() {
            match tokio::time::timeout(Duration::from_secs(10), task).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => panic!("node link failed while stopping: {error}"),
                Ok(Err(error)) => panic!("node link task failed: {error}"),
                Err(_) => panic!("node link did not stop in time"),
            }
        }
    }

    async fn stop_egress(&mut self) {
        *self.dial_slot.lock().expect("dial slot") = None;
        if let Some(shutdown) = self.egress_shutdown.take() {
            shutdown.cancel();
        }
        if let Some(task) = self.egress_task.take() {
            match tokio::time::timeout(Duration::from_secs(10), task).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => panic!("egress task failed: {error}"),
                Err(_) => panic!("egress task did not stop in time"),
            }
        }
    }

    async fn stop(mut self) {
        self.stop_link().await;
        self.stop_egress().await;
        self.pump.abort();
    }
}

fn spawn_node(
    url: String,
    identity_path: PathBuf,
    backend: Arc<FirecrackerBackend>,
) -> RunningNode {
    spawn_node_with_token(url, identity_path, backend, JOIN_TOKEN)
}

fn spawn_node_with_token(
    url: String,
    identity_path: PathBuf,
    backend: Arc<FirecrackerBackend>,
    join_token: &str,
) -> RunningNode {
    let egress_target = EgressTarget::parse(&url).expect("parse egress target");
    let dials = backend.guest_dials();
    let state_dir = identity_path
        .parent()
        .expect("identity path has a parent")
        .to_path_buf();
    let ca = Arc::new(
        CertificateAuthority::load_or_create(&state_dir)
            .expect("create node certificate authority"),
    );
    let ca_pem = ca.cert_pem().to_owned();
    let goal_config = GoalFileRelayConfig::from_control_url(
        &url,
        identity_path.clone(),
        state_dir.join("goal-cache"),
        DEFAULT_GOAL_CACHE_BYTES,
    )
    .expect("goal file relay config");
    let relay = GoalFileRelay::new(goal_config).expect("goal file relay");
    let goal_cache = relay.cache();
    let config = LinkConfig {
        url,
        join_token: Some(join_token.to_owned()),
        identity_path,
        labels: BTreeMap::new(),
        capacity: test_capacity(),
    };
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let egress_shutdown = shutdown.clone();
    let digest_backend = Arc::clone(&backend);
    let environment = NodeEnvironmentSource::new(
        Some(backend.kernel_path().to_path_buf()),
        Some(backend.rootfs_path().to_path_buf()),
        backend.agent_image_path().map(Path::to_path_buf),
    )
    .with_boot_digest_resolver(move |computer_id| digest_backend.resolved_boot_digest(computer_id));
    let backend: Arc<dyn ComputeBackend> = backend;
    let task = tokio::spawn(async move {
        run_with_environment(config, backend, task_shutdown, Some(ca_pem), environment).await
    });
    let egress = tokio::spawn(run_egress_with_goal_files(
        dials,
        egress_target,
        ca,
        egress_shutdown,
        Some(relay),
    ));
    RunningNode {
        shutdown,
        task,
        egress,
        goal_cache,
    }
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
    events: &RecordingEvents,
    computer_id: ComputerId,
    expected: ComputerState,
) {
    wait_until(
        || async {
            events
                .recorded_computer_states()
                .iter()
                .any(|(_, report)| report.computer_id == computer_id && report.state == expected)
        },
        WAIT_TIMEOUT,
    )
    .await;
}

type SocketFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type SocketHandler = Arc<dyn Fn(WebSocket, usize) -> SocketFuture + Send + Sync>;

#[derive(Clone)]
struct TestState {
    connections: Arc<AtomicU64>,
    handler: SocketHandler,
}

async fn upgrade(ws: WebSocketUpgrade, State(state): State<TestState>) -> Response {
    ws.on_upgrade(move |socket| async move {
        let index = state.connections.fetch_add(1, Ordering::Relaxed) as usize;
        (state.handler)(socket, index).await;
    })
}

async fn healthz() -> &'static str {
    "{\"status\":\"ok\"}"
}

fn large_body() -> Vec<u8> {
    (0..1024 * 1024).map(|index| (index % 251) as u8).collect()
}

async fn large_payload() -> Vec<u8> {
    large_body()
}

fn test_app<F, Fut>(handler: F) -> Router
where
    F: Fn(WebSocket, usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let state = TestState {
        connections: Arc::new(AtomicU64::new(0)),
        handler: Arc::new(move |socket, index| Box::pin(handler(socket, index))),
    };
    Router::new()
        .route("/ws", any(upgrade))
        .route("/healthz", get(healthz))
        .route("/large", get(large_payload))
        .with_state(state)
}

struct TestServer {
    url: String,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(app: Router) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("test listener address");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TestServer {
        url: format!("ws://{addr}/ws"),
        task,
    }
}

async fn recv_node(socket: &mut WebSocket) -> NodeMessage {
    loop {
        match socket.recv().await {
            Some(Ok(WsMessage::Text(text))) => {
                return serde_json::from_str(text.as_str()).expect("node message json");
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => panic!("websocket error: {error}"),
            None => panic!("websocket closed before node message"),
        }
    }
}

async fn send_control(socket: &mut WebSocket, message: ControlMessage) {
    let text = serde_json::to_string(&message).expect("serialize control message");
    socket
        .send(WsMessage::Text(text.into()))
        .await
        .expect("send control message");
}

enum ControlAction {
    Send(ControlMessage),
    SendBinary(Vec<u8>),
}

struct RawControl {
    actions: mpsc::UnboundedSender<ControlAction>,
    messages: mpsc::UnboundedReceiver<NodeMessage>,
    binary: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl RawControl {
    fn send(&self, message: ControlMessage) {
        let _ = self.actions.send(ControlAction::Send(message));
    }

    fn send_binary(&self, tunnel_id: u64, payload: &[u8]) {
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&tunnel_id.to_be_bytes());
        frame.extend_from_slice(payload);
        let _ = self.actions.send(ControlAction::SendBinary(frame));
    }

    async fn next_message(&mut self) -> NodeMessage {
        tokio::time::timeout(COMMAND_TIMEOUT, self.messages.recv())
            .await
            .expect("node message timeout")
            .expect("node message channel")
    }

    async fn next_binary(&mut self) -> (u64, Vec<u8>) {
        let frame = tokio::time::timeout(COMMAND_TIMEOUT, self.binary.recv())
            .await
            .expect("binary frame timeout")
            .expect("binary frame channel");
        split_frame(&frame)
    }
}

fn split_frame(frame: &[u8]) -> (u64, Vec<u8>) {
    let (id_bytes, payload) = frame
        .split_at_checked(8)
        .expect("binary frame has tunnel id");
    let mut id = [0u8; 8];
    id.copy_from_slice(id_bytes);
    (u64::from_be_bytes(id), payload.to_vec())
}

async fn start_raw_control() -> (TestServer, RawControl) {
    let (action_tx, action_rx) = mpsc::unbounded_channel::<ControlAction>();
    let action_rx = Arc::new(Mutex::new(Some(action_rx)));
    let (message_tx, message_rx) = mpsc::unbounded_channel::<NodeMessage>();
    let (binary_tx, binary_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let app = test_app(move |mut socket, _index| {
        let action_rx = Arc::clone(&action_rx);
        let message_tx = message_tx.clone();
        let binary_tx = binary_tx.clone();
        async move {
            let hello = recv_node(&mut socket).await;
            let _ = message_tx.send(hello);
            send_control(
                &mut socket,
                ControlMessage::Welcome {
                    node_id: NodeId::new(),
                    secret: None,
                    heartbeat_secs: 60,
                    lease_secs: 120,
                },
            )
            .await;
            let actions = action_rx.lock().expect("action mutex").take();
            let Some(mut actions) = actions else {
                while socket.recv().await.is_some() {}
                return;
            };
            loop {
                tokio::select! {
                    action = actions.recv() => {
                        match action {
                            Some(ControlAction::Send(message)) => {
                                send_control(&mut socket, message).await;
                            }
                            Some(ControlAction::SendBinary(bytes)) => {
                                socket
                                    .send(WsMessage::Binary(bytes.into()))
                                    .await
                                    .expect("send binary frame");
                            }
                            None => return,
                        }
                    }
                    incoming = socket.recv() => {
                        match incoming {
                            Some(Ok(WsMessage::Text(text))) => {
                                if let Ok(message) =
                                    serde_json::from_str::<NodeMessage>(text.as_str())
                                {
                                    let _ = message_tx.send(message);
                                }
                            }
                            Some(Ok(WsMessage::Binary(bytes))) => {
                                let _ = binary_tx.send(bytes.to_vec());
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => return,
                        }
                    }
                }
            }
        }
    });
    let server = serve(app).await;
    (
        server,
        RawControl {
            actions: action_tx,
            messages: message_rx,
            binary: binary_rx,
        },
    )
}

async fn raw_create_running(control: &mut RawControl, command_id: u64, computer_id: ComputerId) {
    raw_create_running_with_spec(control, command_id, computer_id, spec()).await;
}

async fn raw_create_running_with_spec(
    control: &mut RawControl,
    command_id: u64,
    computer_id: ComputerId,
    spec: ComputerSpec,
) {
    control.send(ControlMessage::Command {
        command_id,
        command: Command::CreateComputer { computer_id, spec },
    });
    let mut got_result = false;
    let mut got_running = false;
    while !got_result || !got_running {
        match control.next_message().await {
            NodeMessage::CommandResult {
                command_id: id,
                result,
            } if id == command_id => {
                assert_eq!(result, CommandOutcome::Ok);
                got_result = true;
            }
            NodeMessage::ComputerState(report)
                if report.computer_id == computer_id && report.state == ComputerState::Running =>
            {
                got_running = true;
            }
            _ => {}
        }
    }
}

async fn raw_destroy(control: &mut RawControl, command_id: u64, computer_id: ComputerId) {
    control.send(ControlMessage::Command {
        command_id,
        command: Command::DestroyComputer { computer_id },
    });
    loop {
        if let NodeMessage::CommandResult {
            command_id: id,
            result,
        } = control.next_message().await
            && id == command_id
        {
            assert_eq!(result, CommandOutcome::Ok);
            return;
        }
    }
}

async fn hub_exec(
    env: &HubEnv,
    node_id: NodeId,
    computer_id: ComputerId,
    argv: &[&str],
) -> (Vec<u8>, i32) {
    let mut tunnel = env
        .hub
        .open_tunnel(
            node_id,
            computer_id,
            TunnelTarget::Exec {
                argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
                cwd: None,
            },
        )
        .await
        .expect("open tunnel");
    let handle = tunnel.handle();
    let mut output = Vec::new();
    let mut delivered = 0u64;
    let mut exit_code = None;
    loop {
        match tunnel.recv().await.expect("tunnel event") {
            TunnelEvent::Data(data) => {
                output.extend_from_slice(&data);
                delivered += data.len() as u64;
                let _ = handle.ack(delivered).await;
            }
            TunnelEvent::Exited { code } => exit_code = Some(code),
            TunnelEvent::Closed { error } => {
                assert_eq!(error, None, "tunnel closed with error");
                break;
            }
        }
    }
    (output, exit_code.expect("tunnel exited"))
}

async fn raw_exec(
    control: &mut RawControl,
    tunnel_id: u64,
    computer_id: ComputerId,
    argv: &[&str],
) -> (Vec<u8>, i32) {
    control.send(ControlMessage::OpenTunnel {
        tunnel_id,
        computer_id,
        target: TunnelTarget::Exec {
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
        },
    });
    let mut output = Vec::new();
    let mut exit_code = None;
    loop {
        tokio::select! {
            frame = control.binary.recv() => {
                let frame = frame.expect("binary channel closed before exec finished");
                let (id, payload) = split_frame(&frame);
                if id == tunnel_id {
                    output.extend_from_slice(&payload);
                }
            }
            message = control.messages.recv() => {
                match message.expect("message channel closed before exec finished") {
                    NodeMessage::TunnelExited { tunnel_id: id, code } if id == tunnel_id => {
                        exit_code = Some(code);
                    }
                    NodeMessage::TunnelClosed { tunnel_id: id, error } if id == tunnel_id => {
                        assert_eq!(error, None, "tunnel closed with error");
                        while let Ok(frame) = control.binary.try_recv() {
                            let (frame_id, payload) = split_frame(&frame);
                            if frame_id == tunnel_id {
                                output.extend_from_slice(&payload);
                            }
                        }
                        return (output, exit_code.expect("tunnel exited before closing"));
                    }
                    _ => {}
                }
            }
        }
    }
}

struct ControlEnv {
    db: Db,
    api_key: String,
    join_token: String,
    org: sf_core::ids::OrgId,
    project: ProjectId,
    user: UserId,
    pool: PoolId,
    http_url: String,
    node_url: String,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
    _temp: TempState,
}

impl Drop for ControlEnv {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

async fn start_control() -> Option<ControlEnv> {
    let base_url = std::env::var("SF_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.is_empty())?;
    let temp = TempState::new();
    let schema = format!("sf_fc_goal_{}", uuid::Uuid::now_v7().simple());
    let admin = sqlx::PgPool::connect(&base_url)
        .await
        .expect("connect admin test db");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .expect("create test schema");
    admin.close().await;
    let separator = if base_url.contains('?') { '&' } else { '?' };
    let database_url = format!("{base_url}{separator}options=-csearch_path%3D{schema}");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind control listener");
    let addr = listener.local_addr().expect("control listener address");
    let secret_hex = CONTROL_SECRET_KEY_HEX;
    let config = ServerConfig {
        database_url: database_url.clone(),
        listen: addr,
        public_url: format!("http://{addr}"),
        secret_key_hex: secret_hex.to_owned(),
        blob_dir: temp.path.join("blobs"),
        blob_store: None,
        s3_region: None,
        s3_endpoint: None,
        heartbeat_secs: 1,
        lease_secs: 120,
        node_loss_grace: Duration::from_secs(30),
        default_min_isolation: IsolationLevel::MicroVm,
        default_egress: EgressDefault::Allow,
        workspace_dir: "/workspace".to_owned(),
        web_dir: None,
        allow_private_providers: false,
        voice_dir: temp.path.join("voice"),
        voice_dir_override: false,
    };
    let server = app::build(config).await.expect("build control server");
    let shutdown = CancellationToken::new();
    let serve_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        let _ = server.serve_on(listener, serve_shutdown).await;
    });
    let db = Db::connect(&database_url, 5)
        .await
        .expect("connect test schema");
    let boot = app::bootstrap(&db, "admin@example.com", "acme", "web")
        .await
        .expect("bootstrap control plane");
    let tenancy = Tenancy::new(db.clone());
    let org = tenancy
        .get_org_by_slug(&boot.org_slug)
        .await
        .expect("org query")
        .expect("org exists");
    let project = tenancy
        .get_project_by_slug(org.id, &boot.project_slug)
        .await
        .expect("project query")
        .expect("project exists");
    let user = tenancy
        .get_user_by_email("admin@example.com")
        .await
        .expect("user query")
        .expect("user exists");
    let pool: uuid::Uuid = sqlx::query_scalar("SELECT id FROM pools ORDER BY created_at LIMIT 1")
        .fetch_one(db.pool())
        .await
        .expect("default pool");
    let providers = Providers::new(
        db.clone(),
        SecretKey::from_hex(secret_hex).expect("valid test secret key"),
    );
    let provider_id = providers
        .create(
            Some(org.id),
            "test",
            ProviderKind::OpenAiCompatible,
            Some("http://127.0.0.1:1/v1"),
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
            provider_id,
            ProviderKind::OpenAiCompatible,
            &[("model".to_owned(), price)],
        )
        .await
        .expect("stores test prices");
    Some(ControlEnv {
        db,
        api_key: boot.api_key,
        join_token: boot.join_token,
        org: org.id,
        project: project.id,
        user: user.id,
        pool: PoolId::from_uuid(pool),
        http_url: format!("http://{addr}"),
        node_url: format!("ws://{addr}/v1/node/connect"),
        shutdown,
        task,
        _temp: temp,
    })
}

struct FakeProvider {
    child: tokio::process::Child,
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn spawn_fake_provider() -> Option<(FakeProvider, u16)> {
    spawn_fake_provider_with_log(None).await
}

async fn spawn_fake_provider_with_log(log_path: Option<&Path>) -> Option<(FakeProvider, u16)> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/e2e/fake-provider.mjs");
    if !script.is_file() {
        return None;
    }
    let probe = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let port = probe.local_addr().ok()?.port();
    drop(probe);
    let mut command = tokio::process::Command::new("node");
    command
        .arg(&script)
        .env("FAKE_PROVIDER_PORT", port.to_string())
        .env("FAKE_PROVIDER_AGENT_MODEL", "test/model")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(log_path) = log_path {
        command.env("FAKE_PROVIDER_LOG", log_path);
    }
    let child = command.spawn().ok()?;
    let client = reqwest::Client::new();
    let health = format!("http://127.0.0.1:{port}/healthz");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(response) = client.get(&health).send().await
            && response.status().is_success()
        {
            return Some((FakeProvider { child }, port));
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct SpawnedNode {
    child: tokio::process::Child,
}

impl Drop for SpawnedNode {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn sf_node_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.parent()?.join("sf-node");
    candidate.is_file().then_some(candidate)
}

fn spawn_node_process(
    binary: &Path,
    control: &ControlEnv,
    config: &FirecrackerConfig,
    state_dir: &Path,
) -> SpawnedNode {
    spawn_node_process_with_args(binary, control, config, state_dir, &[])
}

fn spawn_node_process_with_args(
    binary: &Path,
    control: &ControlEnv,
    config: &FirecrackerConfig,
    state_dir: &Path,
    extra_args: &[&str],
) -> SpawnedNode {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--url")
        .arg(&control.node_url)
        .arg("--join-token")
        .arg(&control.join_token)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--backend")
        .arg("firecracker")
        .arg("--firecracker-bin")
        .arg(&config.firecracker_bin)
        .arg("--kernel")
        .arg(&config.kernel_path)
        .arg("--rootfs")
        .arg(&config.rootfs_path)
        .arg("--vcpus")
        .arg("4")
        .arg("--memory-mib")
        .arg("4096")
        .arg("--disk-gib")
        .arg("50")
        .kill_on_drop(true);
    if let Some(agent_image) = &config.agent_image_path {
        command.arg("--agent-image").arg(agent_image);
    }
    if let Some(guest_bin) = config
        .rootfs_path
        .parent()
        .map(|dir| dir.join("sf-guest"))
        .filter(|path| path.is_file())
    {
        command.arg("--guest-bin").arg(guest_bin);
    }
    command.args(extra_args);
    SpawnedNode {
        child: command.spawn().expect("spawn sf-node"),
    }
}

impl SpawnedNode {
    async fn terminate(mut self) {
        let pid = self.child.id().expect("node child has pid");
        let status = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .expect("send SIGTERM to sf-node");
        assert!(status.success(), "kill command failed: {status}");
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("sf-node did not exit after SIGTERM")
            .expect("wait for sf-node");
        assert!(status.success(), "sf-node exited with {status}");
    }
}

async fn wait_node_online(env: &ControlEnv) {
    wait_until(
        || async {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM nodes WHERE status = 'online'")
                    .fetch_one(env.db.pool())
                    .await
                    .expect("counts online nodes");
            count > 0
        },
        Duration::from_secs(60),
    )
    .await;
}

async fn wait_no_node_online(env: &ControlEnv) {
    wait_until(
        || async {
            let count: i64 =
                sqlx::query_scalar("SELECT count(*) FROM nodes WHERE status = 'online'")
                    .fetch_one(env.db.pool())
                    .await
                    .expect("counts online nodes");
            count == 0
        },
        Duration::from_secs(60),
    )
    .await;
}

async fn session_status(env: &ControlEnv, session: SessionId) -> String {
    sqlx::query_scalar("SELECT status FROM sessions WHERE id = $1")
        .bind(session.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads session status")
}

async fn session_event_types(env: &ControlEnv, session: SessionId) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT body->>'type' FROM session_events WHERE session_id = $1 ORDER BY seq",
    )
    .bind(session.as_uuid())
    .fetch_all(env.db.pool())
    .await
    .expect("reads session event types")
}

fn goal_computer_spec() -> ComputerSpec {
    ComputerSpec {
        boot: BootSource::Oci {
            reference: "local".to_owned(),
            digest: "sha256:0".to_owned(),
        },
        resources: Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: 4,
        },
        retention: Retention::Ephemeral { ttl_secs: 3600 },
        egress: EgressPolicy::default(),
        env: BTreeMap::new(),
        min_isolation: IsolationLevel::MicroVm,
        arch: None,
        node_selector: BTreeMap::new(),
    }
}

async fn create_goal_computer(env: &ControlEnv, goal: Option<GoalId>) -> ComputerId {
    let spec = goal_computer_spec();
    let computer = Computers::new(env.db.clone())
        .create(NewComputer {
            org_id: env.org,
            project_id: env.project,
            pool_id: env.pool,
            name: None,
            spec,
            created_by: Principal::User(env.user),
            requested_by: None,
        })
        .await
        .expect("create computer");
    if let Some(goal) = goal {
        sqlx::query("UPDATE computers SET goal_id = $2 WHERE id = $1")
            .bind(computer.id.as_uuid())
            .bind(goal.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("assign goal to computer");
    }
    computer.id
}

async fn create_goal(env: &ControlEnv, name: &str) -> GoalId {
    let goal = GoalStore::new(env.db.clone())
        .create_audited(
            env.org,
            AuditActor::System,
            env.user,
            NewGoal {
                project_id: env.project,
                name: name.to_owned(),
                visibility: GoalVisibility::Private,
                minion_id: None,
                image: None,
                default_placement: Placement::Fresh,
                max_agents: 5,
                max_cost_micros: None,
                max_run_cost_micros: None,
                orchestrator_model: None,
            },
            &AuditContext::default(),
        )
        .await
        .expect("create goal");
    goal.id
}

async fn wait_computer_running(env: &ControlEnv, computer: ComputerId) {
    wait_until(
        || async {
            let state: Option<String> =
                sqlx::query_scalar("SELECT state FROM computers WHERE id = $1")
                    .bind(computer.as_uuid())
                    .fetch_optional(env.db.pool())
                    .await
                    .expect("query computer state");
            state.as_deref() == Some("running")
        },
        Duration::from_secs(60),
    )
    .await;
}

async fn guest_exec(
    backend: &FirecrackerBackend,
    computer: ComputerId,
    argv: &[&str],
) -> (Vec<u8>, Vec<u8>, i32) {
    let stream = backend
        .connect_guest(computer)
        .await
        .expect("connect guest");
    let mut link = NodeSide::new(stream);
    link.send(&GuestRequest::Hello {
        protocol_version: PROTOCOL_VERSION,
    })
    .await
    .expect("send hello");
    assert!(matches!(
        link.recv().await.expect("recv hello"),
        Some(Incoming::Message(GuestResponse::Hello { .. }))
    ));
    link.send(&GuestRequest::Exec {
        stream_id: 2,
        argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        env: BTreeMap::new(),
        cwd: None,
        pty: None,
    })
    .await
    .expect("send exec");
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        match link.recv().await.expect("recv exec") {
            Some(Incoming::Data { stream_id: 2, data }) if !data.is_empty() => {
                stdout.extend_from_slice(&data);
            }
            Some(Incoming::Data { stream_id: 3, data }) if !data.is_empty() => {
                stderr.extend_from_slice(&data);
            }
            Some(Incoming::Message(GuestResponse::Exited { stream_id: 2, code })) => {
                return (stdout, stderr, code);
            }
            Some(Incoming::Message(GuestResponse::StreamError { stream_id, message })) => {
                panic!("guest stream {stream_id} failed: {message}");
            }
            Some(Incoming::Data { .. }) => {}
            Some(_) => {}
            None => panic!("guest connection closed before exec exited"),
        }
    }
}

async fn wait_goal_mounted(backend: &FirecrackerBackend, computer: ComputerId) {
    wait_until(
        || async {
            let (_, _, code) = guest_exec(
                backend,
                computer,
                &["sh", "-c", "grep -q ' /goal ' /proc/mounts"],
            )
            .await;
            code == 0
        },
        Duration::from_secs(60),
    )
    .await;
}

async fn guest_script(
    backend: &FirecrackerBackend,
    computer: ComputerId,
    script: &str,
) -> (String, String, i32) {
    let (stdout, stderr, code) = guest_exec(backend, computer, &["sh", "-c", script]).await;
    (
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
        code,
    )
}

#[tokio::test]
async fn goal_files_mount_visibility_consistency_and_errors_in_microvms() {
    let Some(control) = start_control().await else {
        return;
    };
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        let goal = create_goal(&control, "Goal files").await;
        let first = create_goal_computer(&control, Some(goal)).await;
        let second = create_goal_computer(&control, Some(goal)).await;
        let plain = create_goal_computer(&control, None).await;

        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/goals/{goal}/agents", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"model": "test/model"}))
            .send()
            .await
            .expect("start goal agent request");
        assert_eq!(response.status(), 201, "agent start refused");
        let agent: serde_json::Value = response.json().await.expect("agent json");
        let agent_session: SessionId = agent["id"]
            .as_str()
            .expect("agent id")
            .parse()
            .expect("agent session id parses");
        let instructions: String =
            sqlx::query_scalar("SELECT instructions FROM sessions WHERE id = $1")
                .bind(agent_session.as_uuid())
                .fetch_one(control.db.pool())
                .await
                .expect("session instructions");
        assert!(
            instructions.contains("git checkout must not live in `/goal`"),
            "instructions missing goal rule: {instructions}"
        );
        let extra_computer: Option<uuid::Uuid> =
            sqlx::query_scalar("SELECT computer_id FROM sessions WHERE id = $1")
                .bind(agent_session.as_uuid())
                .fetch_one(control.db.pool())
                .await
                .expect("session computer");
        if let Some(computer) = extra_computer {
            sqlx::query(
                "UPDATE computers SET state = 'destroyed', destroyed_at = now() WHERE id = $1",
            )
            .bind(computer)
            .execute(control.db.pool())
            .await
            .expect("retire extra goal agent computer");
        }
        sqlx::query("DELETE FROM jobs WHERE payload->>'session_id' = $1")
            .bind(agent_session.to_string())
            .execute(control.db.pool())
            .await
            .expect("drop extra goal agent job");
        sqlx::query("UPDATE sessions SET status = 'cancelled' WHERE id = $1")
            .bind(agent_session.as_uuid())
            .execute(control.db.pool())
            .await
            .expect("cancel extra goal agent");

        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let node = spawn_node_with_token(
            control.node_url.clone(),
            identity_path,
            Arc::clone(&backend),
            &control.join_token,
        );
        wait_computer_running(&control, first).await;
        wait_computer_running(&control, second).await;
        wait_computer_running(&control, plain).await;
        wait_goal_mounted(&backend, first).await;
        wait_goal_mounted(&backend, second).await;

        let (output, stderr, code) = guest_script(
            &backend,
            plain,
            "if grep -q ' /goal ' /proc/mounts; then echo mounted; else echo absent; fi",
        )
        .await;
        assert_eq!(code, 0, "plain probe failed: {stderr}");
        assert_eq!(output.trim(), "absent", "plain computer had /goal mount");

        let (_, stderr, code) =
            guest_script(&backend, first, "printf 'hello goal' > /goal/hello.txt").await;
        assert_eq!(code, 0, "write failed: {stderr}");
        let (output, stderr, code) =
            guest_script(&backend, second, "cat /goal/hello.txt").await;
        assert_eq!(code, 0, "read failed: {stderr}");
        assert_eq!(output, "hello goal");

        let (_, stderr, code) =
            guest_script(&backend, first, "printf old > /goal/vis.txt").await;
        assert_eq!(code, 0, "initial vis write failed: {stderr}");
        let background_backend = Arc::clone(&backend);
        let background = tokio::spawn(async move {
            let script = "import os, time\nfd = os.open('/goal/vis.txt', os.O_WRONLY | os.O_APPEND)\nos.write(fd, b'new')\nopen('/tmp/vis-ready', 'w').close()\ntime.sleep(4)\nos.close(fd)";
            guest_exec(&background_backend, first, &["python3", "-c", script]).await
        });
        wait_until(
            || async {
                let (_, _, code) =
                    guest_script(&backend, first, "test -e /tmp/vis-ready").await;
                code == 0
            },
            Duration::from_secs(10),
        )
        .await;
        let (output, _, code) = guest_script(&backend, second, "cat /goal/vis.txt").await;
        assert_eq!(code, 0);
        assert_eq!(output, "old", "uncommitted append leaked before close");
        let (_, stderr, code) = background.await.expect("append task");
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        assert_eq!(code, 0, "append close failed: {stderr}");
        let (output, _, code) = guest_script(&backend, second, "cat /goal/vis.txt").await;
        assert_eq!(code, 0);
        assert_eq!(output, "oldnew");
        let (_, stderr, code) =
            guest_script(&backend, first, "printf replaced > /goal/vis.txt").await;
        assert_eq!(code, 0, "truncate write failed: {stderr}");
        let (output, _, code) = guest_script(&backend, second, "cat /goal/vis.txt").await;
        assert_eq!(code, 0);
        assert_eq!(output, "replaced");

        let claim_script = "import os,sys\ntry:\n    fd = os.open('/goal/claim', os.O_CREAT | os.O_EXCL | os.O_WRONLY)\n    os.close(fd)\n    sys.exit(0)\nexcept FileExistsError:\n    sys.exit(1)";
        let first_backend = Arc::clone(&backend);
        let second_backend = Arc::clone(&backend);
        let (left, right) = tokio::join!(
            async move {
                guest_exec(&first_backend, first, &["python3", "-c", claim_script])
                    .await
                    .2
            },
            async move {
                guest_exec(&second_backend, second, &["python3", "-c", claim_script])
                    .await
                    .2
            },
        );
        assert_eq!(
            [left, right].iter().filter(|code| **code == 0).count(),
            1,
            "O_EXCL create did not let exactly one writer win: {left}, {right}"
        );

        let (_, stderr, code) = guest_script(
            &backend,
            first,
            "mkdir -p /goal/dir && printf a > /goal/dir/a && printf b > /goal/dir/b",
        )
        .await;
        assert_eq!(code, 0, "mkdir files failed: {stderr}");
        let (_, stderr, code) =
            guest_script(&backend, first, "mv /goal/dir /goal/moved").await;
        assert_eq!(code, 0, "mv failed: {stderr}");
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let (_, stderr, code) = guest_script(
            &backend,
            second,
            "test ! -e /goal/dir && test \"$(cat /goal/moved/a)$(cat /goal/moved/b)\" = ab",
        )
        .await;
        assert_eq!(code, 0, "renamed directory not seen whole: {stderr}");

        let before_fetch = node.goal_cache().fetch_count();
        let (_, stderr, code) = guest_script(
            &backend,
            first,
            "dd if=/dev/zero of=/goal/big bs=1048576 count=20 2>/dev/null",
        )
        .await;
        assert_eq!(code, 0, "20 MiB write failed: {stderr}");
        let expected_hash = hex::encode(Sha256::digest([0_u8; 4096]));
        let (output, stderr, code) = guest_script(
            &backend,
            second,
            "dd if=/goal/big bs=4096 count=1 2>/dev/null | sha256sum",
        )
        .await;
        assert_eq!(code, 0, "head read failed: {stderr}");
        assert!(
            output.starts_with(&expected_hash),
            "unexpected head hash: {output}"
        );
        assert_eq!(
            node.goal_cache().fetch_count() - before_fetch,
            1,
            "reading 4 KiB should fetch exactly one 8 MiB chunk"
        );

        let (_, stderr, code) =
            guest_script(&backend, first, "printf tail >> /goal/big").await;
        assert_eq!(code, 0, "append failed: {stderr}");
        let (output, stderr, code) = guest_script(
            &backend,
            second,
            "printf '%s|%s' \"$(wc -c < /goal/big)\" \"$(tail -c 4 /goal/big)\"",
        )
        .await;
        assert_eq!(code, 0, "append verify failed: {stderr}");
        assert_eq!(output, "20971524|tail");

        let (_, stderr, code) = guest_script(
            &backend,
            first,
            "printf XY | dd of=/goal/big bs=1 seek=1048576 conv=notrunc 2>/dev/null",
        )
        .await;
        assert_eq!(code, 0, "in-place overwrite failed: {stderr}");
        let (output, stderr, code) = guest_script(
            &backend,
            second,
            "dd if=/goal/big bs=1 skip=1048576 count=2 2>/dev/null",
        )
        .await;
        assert_eq!(code, 0, "in-place verify failed: {stderr}");
        assert_eq!(output, "XY");

        let used_entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM goal_files WHERE goal_id = $1 AND path <> '/'",
        )
        .bind(goal.as_uuid())
        .fetch_one(control.db.pool())
        .await
        .expect("count entries");
        sqlx::query("UPDATE goals SET quota_entries = $2 WHERE id = $1")
            .bind(goal.as_uuid())
            .bind(used_entries)
            .execute(control.db.pool())
            .await
            .expect("set entry quota");
        let quota_script = "import errno, os\ntry:\n    fd = os.open('/goal/over', os.O_CREAT | os.O_EXCL | os.O_WRONLY)\n    os.close(fd)\n    print('created')\nexcept OSError as error:\n    if error.errno == errno.EDQUOT:\n        print('edquot')\n    else:\n        print(error.errno)\n        raise SystemExit(1)";
        let (output, stderr, code) = guest_exec(
            &backend,
            first,
            &["python3", "-c", quota_script],
        )
        .await;
        assert_eq!(
            code,
            0,
            "quota check failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output).trim(), "edquot");

        let (_, stderr, code) = guest_script(&backend, first, "ln -s target /goal/link").await;
        assert_ne!(code, 0, "symlink unexpectedly succeeded");
        assert!(
            stderr.to_ascii_lowercase().contains("not supported"),
            "symlink error was {stderr:?}"
        );
        let flock_script = "import errno, fcntl, os\nfd = os.open('/goal/hello.txt', os.O_RDONLY)\ntry:\n    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)\n    print('locked')\nexcept OSError as error:\n    if error.errno in (errno.ENOTSUP, errno.EOPNOTSUPP):\n        print('enotsup')\n    else:\n        print(error.errno)\n        raise SystemExit(1)\nfinally:\n    os.close(fd)";
        let (output, stderr, code) = guest_exec(
            &backend,
            first,
            &["python3", "-c", flock_script],
        )
        .await;
        assert_eq!(
            code,
            0,
            "flock check failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output).trim(), "enotsup");

        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn goal_files_survive_node_restart_during_close_in_microvms() {
    let Some(control) = start_control().await else {
        return;
    };
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        let goal = create_goal(&control, "Goal restart").await;
        let computer = create_goal_computer(&control, Some(goal)).await;
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let mut node = RestartableNode::start(
            control.node_url.clone(),
            identity_path,
            Arc::clone(&backend),
            &control.join_token,
        );
        wait_computer_running(&control, computer).await;
        wait_goal_mounted(&backend, computer).await;

        let background_backend = Arc::clone(&backend);
        let background = tokio::spawn(async move {
            guest_script(
                &background_backend,
                computer,
                "exec 3>/goal/restart.txt; dd if=/dev/zero bs=1048576 count=1 >&3 2>/dev/null; touch /tmp/restart-ready; sleep 2; exec 3>&-",
            )
            .await
        });
        wait_until(
            || async {
                let (_, _, code) =
                    guest_script(&backend, computer, "test -e /tmp/restart-ready").await;
                code == 0
            },
            Duration::from_secs(10),
        )
        .await;

        node.stop_link().await;
        node.stop_egress().await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        node.start_egress();
        node.start_link();

        let (stdout, stderr, code) = tokio::time::timeout(Duration::from_secs(20), background)
            .await
            .expect("close did not finish after node restart")
            .expect("background command task");
        assert_eq!(
            code, 0,
            "close during node restart failed: stdout={stdout} stderr={stderr}"
        );

        let response = reqwest::Client::new()
            .get(format!(
                "{}/v1/goals/{goal}/files/content?path=%2Frestart.txt",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .send()
            .await
            .expect("download goal file");
        assert_eq!(response.status(), 200, "restarted file missing");
        let bytes = response.bytes().await.expect("file body");
        assert_eq!(bytes.len(), 1024 * 1024, "restarted file was partial");
        assert!(bytes.iter().all(|byte| *byte == 0));

        node.stop().await;
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn goal_files_throughput_in_microvms() {
    if std::env::var("SF_TEST_FC_THROUGHPUT").as_deref() != Ok("1") {
        return;
    }
    let Some(control) = start_control().await else {
        return;
    };
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        let goal = create_goal(&control, "Goal throughput").await;
        let computer = create_goal_computer(&control, Some(goal)).await;
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let node = spawn_node_with_token(
            control.node_url.clone(),
            identity_path,
            Arc::clone(&backend),
            &control.join_token,
        );
        wait_computer_running(&control, computer).await;
        wait_goal_mounted(&backend, computer).await;

        let write_start = std::time::Instant::now();
        let (_, stderr, code) = guest_script(
            &backend,
            computer,
            "dd if=/dev/zero of=/goal/sequential.bin bs=1048576 count=256 2>/dev/null",
        )
        .await;
        let write_elapsed = write_start.elapsed();
        assert_eq!(code, 0, "sequential write failed: {stderr}");

        let read_start = std::time::Instant::now();
        let (_, stderr, code) = guest_script(
            &backend,
            computer,
            "dd if=/goal/sequential.bin of=/dev/null bs=1048576 2>/dev/null",
        )
        .await;
        let read_elapsed = read_start.elapsed();
        assert_eq!(code, 0, "sequential read failed: {stderr}");

        let create_script = "import os\nos.makedirs('/goal/many', exist_ok=True)\nfor index in range(500):\n    with open(f'/goal/many/f{index}', 'wb') as handle:\n        handle.write(b'x' * 4096)";
        let create_start = std::time::Instant::now();
        let (_, stderr, code) = guest_exec(
            &backend,
            computer,
            &["python3", "-c", create_script],
        )
        .await;
        let create_elapsed = create_start.elapsed();
        assert_eq!(
            code,
            0,
            "small file create failed: {}",
            String::from_utf8_lossy(&stderr)
        );

        let read_files_script = "import os\nfor index in range(500):\n    with open(f'/goal/many/f{index}', 'rb') as handle:\n        assert len(handle.read()) == 4096";
        let read_files_start = std::time::Instant::now();
        let (_, stderr, code) = guest_exec(
            &backend,
            computer,
            &["python3", "-c", read_files_script],
        )
        .await;
        let read_files_elapsed = read_files_start.elapsed();
        assert_eq!(
            code,
            0,
            "small file read failed: {}",
            String::from_utf8_lossy(&stderr)
        );

        let mib = 256.0_f64;
        eprintln!(
            "THROUGHPUT sequential_write_256_mib {:.3}s {:.1} MiB/s",
            write_elapsed.as_secs_f64(),
            mib / write_elapsed.as_secs_f64()
        );
        eprintln!(
            "THROUGHPUT sequential_read_256_mib {:.3}s {:.1} MiB/s",
            read_elapsed.as_secs_f64(),
            mib / read_elapsed.as_secs_f64()
        );
        eprintln!(
            "THROUGHPUT create_500_4k {:.3}s {:.1} files/s",
            create_elapsed.as_secs_f64(),
            500.0 / create_elapsed.as_secs_f64()
        );
        eprintln!(
            "THROUGHPUT read_500_4k {:.3}s {:.1} files/s",
            read_files_elapsed.as_secs_f64(),
            500.0 / read_files_elapsed.as_secs_f64()
        );

        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn create_and_destroy_computer_through_hub() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let env = HubEnv::start().await;
        let node = spawn_node(env.url.clone(), identity_path, backend);
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: spec(),
                },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("create command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Running).await;

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::DestroyComputer { computer_id },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("destroy command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Destroyed).await;

        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn exec_tunnel_returns_output_and_exit_code_through_microvm() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend);
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        raw_create_running(&mut control, 1, computer_id).await;

        control.send(ControlMessage::OpenTunnel {
            tunnel_id: 1,
            computer_id,
            target: TunnelTarget::Exec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo hello from $(uname -s); exit 7".into(),
                ],
                cwd: None,
            },
        });
        let mut output = Vec::new();
        while output.len() < b"hello from Linux\n".len() {
            let (id, payload) = control.next_binary().await;
            assert_eq!(id, 1);
            output.extend_from_slice(&payload);
        }
        assert_eq!(output, b"hello from Linux\n");

        match control.next_message().await {
            NodeMessage::TunnelExited {
                tunnel_id: 1,
                code: 7,
            } => {}
            other => panic!("expected TunnelExited with code 7, got {other:?}"),
        }
        match control.next_message().await {
            NodeMessage::TunnelClosed {
                tunnel_id: 1,
                error: None,
            } => {}
            other => panic!("expected TunnelClosed without error, got {other:?}"),
        }

        raw_destroy(&mut control, 2, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

/// Checks the terminal runs a shell, then drains output already in flight before closing.
#[tokio::test]
async fn terminal_tunnel_runs_shell_and_close_stops_output() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend);
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        raw_create_running(&mut control, 1, computer_id).await;

        control.send(ControlMessage::OpenTunnel {
            tunnel_id: 3,
            computer_id,
            target: TunnelTarget::Terminal {
                argv: vec!["sh".into()],
                cols: 80,
                rows: 24,
            },
        });
        control.send_binary(3, b"echo $((6*7))\n");
        let mut output = Vec::new();
        while !output.windows(2).any(|window| window == b"42") {
            let (id, payload) = control.next_binary().await;
            assert_eq!(id, 3);
            output.extend_from_slice(&payload);
        }

        loop {
            match tokio::time::timeout(Duration::from_millis(200), control.binary.recv()).await {
                Ok(Some(frame)) => {
                    let (id, _) = split_frame(&frame);
                    assert_eq!(id, 3);
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        control.send(ControlMessage::CloseTunnel { tunnel_id: 3 });
        let quiet = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                tokio::select! {
                    frame = control.binary.recv() => {
                        match frame {
                            Some(frame) => {
                                let (id, _) = split_frame(&frame);
                                if id == 3 {
                                    panic!("received a binary frame for a closed tunnel");
                                }
                            }
                            None => break,
                        }
                    }
                    message = control.messages.recv() => {
                        match message {
                            Some(NodeMessage::TunnelExited { tunnel_id: 3, .. })
                            | Some(NodeMessage::TunnelClosed { tunnel_id: 3, .. }) => {
                                panic!("received a tunnel message for a closed tunnel");
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                }
            }
        })
        .await;
        assert!(
            quiet.is_err(),
            "expected no further frames for the closed tunnel"
        );

        raw_destroy(&mut control, 2, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn open_tunnel_after_kill_returns_error() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend);
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        raw_create_running(&mut control, 1, computer_id).await;

        control.send(ControlMessage::Command {
            command_id: 2,
            command: Command::StopComputer {
                computer_id,
                mode: StopMode::Kill,
            },
        });
        let mut got_result = false;
        let mut got_stopped = false;
        while !got_result || !got_stopped {
            match control.next_message().await {
                NodeMessage::CommandResult {
                    command_id: 2,
                    result,
                } => {
                    assert_eq!(result, CommandOutcome::Ok);
                    got_result = true;
                }
                NodeMessage::ComputerState(report)
                    if report.computer_id == computer_id
                        && report.state == ComputerState::Stopped =>
                {
                    got_stopped = true;
                }
                _ => {}
            }
        }

        control.send(ControlMessage::OpenTunnel {
            tunnel_id: 4,
            computer_id,
            target: TunnelTarget::Exec {
                argv: vec!["true".into()],
                cwd: None,
            },
        });
        match control.next_message().await {
            NodeMessage::TunnelClosed {
                tunnel_id: 4,
                error: Some(error),
            } => assert!(!error.is_empty()),
            other => panic!("expected TunnelClosed with an error, got {other:?}"),
        }

        raw_destroy(&mut control, 3, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn computer_environment_applies_to_exec_and_terminal_tunnels() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend.clone());
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        let mut request = spec();
        request.env = BTreeMap::from([
            ("GREETING".to_owned(), "hola".to_owned()),
            ("PATH_EXTRA".to_owned(), "x".to_owned()),
            (
                "HTTP_PROXY".to_owned(),
                "http://computer-proxy:1".to_owned(),
            ),
        ]);
        raw_create_running_with_spec(&mut control, 1, computer_id, request).await;

        let (output, code) = raw_exec(
            &mut control,
            10,
            computer_id,
            &[
                "sh",
                "-c",
                "printf '%s|%s|%s' \"$GREETING\" \"$PATH_EXTRA\" \"$HTTP_PROXY\"",
            ],
        )
        .await;
        assert_eq!(code, 0, "exec failed: {}", String::from_utf8_lossy(&output));
        assert_eq!(
            String::from_utf8(output).expect("exec output is utf-8"),
            "hola|x|http://127.0.0.1:3128"
        );

        control.send(ControlMessage::OpenTunnel {
            tunnel_id: 11,
            computer_id,
            target: TunnelTarget::Terminal {
                argv: vec!["sh".into()],
                cols: 80,
                rows: 24,
            },
        });
        control.send_binary(11, b"echo $GREETING\n");
        let mut terminal_output = Vec::new();
        while !terminal_output.windows(4).any(|window| window == b"hola") {
            let (id, payload) = control.next_binary().await;
            assert_eq!(id, 11);
            terminal_output.extend_from_slice(&payload);
        }
        control.send(ControlMessage::CloseTunnel { tunnel_id: 11 });

        let stream = backend
            .connect_guest(computer_id)
            .await
            .expect("connect guest directly");
        let mut link = NodeSide::new(stream);
        link.send(&GuestRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await
        .expect("send hello");
        assert!(matches!(
            link.recv().await.expect("recv hello"),
            Some(Incoming::Message(GuestResponse::Hello { .. }))
        ));
        link.send(&GuestRequest::Exec {
            stream_id: 2,
            argv: vec!["sh".into(), "-c".into(), "printf '%s' \"$GREETING\"".into()],
            env: BTreeMap::from([("GREETING".to_owned(), "adios".to_owned())]),
            cwd: None,
            pty: None,
        })
        .await
        .expect("send request exec");
        let mut request_output = Vec::new();
        loop {
            match link.recv().await.expect("recv request exec") {
                Some(Incoming::Data { stream_id: 2, data }) if !data.is_empty() => {
                    request_output.extend_from_slice(&data)
                }
                Some(Incoming::Message(GuestResponse::Exited { stream_id: 2, code })) => {
                    assert_eq!(code, 0);
                    break;
                }
                Some(Incoming::Message(GuestResponse::StreamError { stream_id, message })) => {
                    panic!("stream {stream_id} failed: {message}")
                }
                Some(_) => {}
                None => panic!("guest connection closed before request exec exited"),
            }
        }
        assert_eq!(request_output, b"adios");

        raw_destroy(&mut control, 2, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn development_image_starts_a_session_with_agent_from_agent_image() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    if harness.config.agent_image_path.is_none() {
        return;
    }
    let Some(db) = test_db().await else {
        return;
    };
    let FcHarness { state, config } = harness;
    let kernel_path = config.kernel_path.clone();
    let rootfs_path = config.rootfs_path.clone();
    let agent_image_path = config
        .agent_image_path
        .clone()
        .expect("agent image configured");
    tokio::time::timeout(Duration::from_secs(120), async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend);
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        let mut session_spec = spec();
        session_spec.resources = sf_core::compute::Resources {
            vcpus: 2,
            memory_mib: 512,
            disk_gib: 2,
        };
        raw_create_running_with_spec(&mut control, 1, computer_id, session_spec).await;

        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("fc-manifest", "FC Manifest")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("fc-manifest@example.test", "FC", false)
            .await
            .expect("creates user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(NewSession {
                org_id: org.id,
                project_id: project.id,
                created_by: Principal::User(user.id),
                requested_by: None,
                instructions: "always verify changes before finishing.".to_owned(),
                agent: "opencode".to_owned(),
                model: "test/model".to_owned(),
                policy: Policy::default(),
                title: "Firecracker manifest".to_owned(),
            })
            .await
            .expect("creates session");
        let session_id = session.id;
        control.send(ControlMessage::Command {
            command_id: 2,
            command: Command::StartSession {
                computer_id,
                session_id,
                agent: "opencode".to_owned(),
                model: "test/model".to_owned(),
                gateway_url: "http://127.0.0.1:1".to_owned(),
                gateway_token: "test-token".to_owned(),
                goal_file_token: None,
                gateway_api: sf_proto::GatewayApi::default(),
                cwd: "/workspace".to_owned(),
                instructions: "always verify changes before finishing.".to_owned(),
                goal_tools: false,
                memory_tools: false,
                resume: false,
                next_local_seq: 0,
            },
        });
        let environment = loop {
            match control.next_message().await {
                NodeMessage::SessionEvents {
                    session_id: id,
                    events,
                    environment,
                    ..
                } if id == session_id => {
                    if events.iter().any(|event| {
                        matches!(
                            event.body,
                            sf_core::session::EventBody::SessionStarted { .. }
                        )
                    }) {
                        break environment.expect("node reports session environment");
                    }
                }
                NodeMessage::CommandResult {
                    command_id: 2,
                    result,
                } => {
                    assert_eq!(result, CommandOutcome::Ok);
                }
                _ => {}
            }
        };
        let expected_kernel = file_sha256(&kernel_path);
        let expected_rootfs = file_sha256(&rootfs_path);
        let expected_agent_image = file_sha256(&agent_image_path);
        assert_eq!(
            environment.kernel_sha256.as_deref(),
            Some(expected_kernel.as_str())
        );
        assert_eq!(
            environment.rootfs_sha256.as_deref(),
            Some(expected_rootfs.as_str())
        );
        assert_eq!(
            environment.agent_image_sha256.as_deref(),
            Some(expected_agent_image.as_str())
        );
        assert!(
            environment
                .guest_agent_version
                .as_deref()
                .is_some_and(|version| !version.is_empty())
        );
        let resolved = serde_json::json!({
            "node_id": environment.node_id.map(|id| id.to_string()),
            "node_agent_version": environment.node_agent_version,
            "kernel_sha256": environment.kernel_sha256,
            "rootfs_sha256": environment.rootfs_sha256,
            "agent_image_sha256": environment.agent_image_sha256,
            "boot_digest": environment.boot_digest,
            "guest_agent_version": environment.guest_agent_version,
            "acp_agent_name": environment.acp_agent_name,
            "acp_agent_version": environment.acp_agent_version,
        });
        sessions
            .resolve_manifest(session_id, resolved)
            .await
            .expect("resolves manifest");
        let manifest = sessions
            .manifest(session_id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        let resolved = manifest.resolved.expect("manifest resolved");
        assert_eq!(resolved["kernel_sha256"], expected_kernel);
        assert_eq!(resolved["rootfs_sha256"], expected_rootfs);
        assert_eq!(resolved["agent_image_sha256"], expected_agent_image);
        assert!(
            resolved["kernel_sha256"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(
            resolved["rootfs_sha256"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(
            resolved["agent_image_sha256"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(manifest.sha256.is_some());

        raw_destroy(&mut control, 3, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

fn file_sha256(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("reads file for sha256");
    hex::encode(Sha256::digest(&bytes))
}

#[tokio::test]
async fn gateway_relay_reaches_control_plane_from_microvm() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(TEST_TIMEOUT, async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let (server, mut control) = start_raw_control().await;
        let node = spawn_node(server.url.clone(), identity_path, backend);
        assert!(matches!(
            control.next_message().await,
            NodeMessage::Hello { .. }
        ));
        let computer_id = ComputerId::new();
        raw_create_running(&mut control, 1, computer_id).await;

        let (output, code) = raw_exec(
            &mut control,
            10,
            computer_id,
            &WGET_LOCAL_GATEWAY_HEALTHZ,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(output, b"{\"status\":\"ok\"}");

        let (output, code) = raw_exec(
            &mut control,
            11,
            computer_id,
            &WGET_LOCAL_GATEWAY_HEALTHZ,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(output, b"{\"status\":\"ok\"}");

        let expected = large_body();
        let expected_len = expected.len();
        let expected_sha = hex::encode(Sha256::digest(&expected));
        let (output, code) = raw_exec(
            &mut control,
            12,
            computer_id,
            &[
                "sh",
                "-c",
                "wget -Y off -q -O /tmp/large http://127.0.0.1:7080/large && wc -c < /tmp/large && sha256sum /tmp/large",
            ],
        )
        .await;
        assert_eq!(
            code,
            0,
            "large download failed: {}",
            String::from_utf8_lossy(&output)
        );
        let text = String::from_utf8(output).expect("large output is utf-8");
        let mut lines = text.lines();
        let length = lines
            .next()
            .expect("length line")
            .trim()
            .parse::<usize>()
            .expect("length is a number");
        assert_eq!(length, expected_len);
        let hash = lines.next().expect("hash line");
        assert!(hash.starts_with(&expected_sha), "hash mismatch: {hash}");

        raw_destroy(&mut control, 2, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn large_exec_tunnel_matches_sha256_inside_microvm() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(240), async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let env = HubEnv::start().await;
        let node = spawn_node(env.url.clone(), identity_path, backend);
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: spec(),
                },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("create command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Running).await;

        for iteration in 0..5 {
            let (hash_output, code) = hub_exec(
                &env,
                node_id,
                computer_id,
                &[
                    "sh",
                    "-c",
                    "head -c 33554432 /dev/urandom > /tmp/tunnel-data.bin && sha256sum /tmp/tunnel-data.bin",
                ],
            )
            .await;
            assert_eq!(
                code,
                0,
                "iteration {iteration} hash failed: {}",
                String::from_utf8_lossy(&hash_output)
            );
            let hash_text = String::from_utf8(hash_output).expect("hash output is utf-8");
            let expected = hash_text
                .split_whitespace()
                .next()
                .expect("hash output has a digest")
                .to_owned();
            let (data, code) =
                hub_exec(&env, node_id, computer_id, &["cat", "/tmp/tunnel-data.bin"]).await;
            assert_eq!(
                code,
                0,
                "iteration {iteration} cat failed: {}",
                String::from_utf8_lossy(&data[..data.len().min(256)])
            );
            assert_eq!(data.len(), 33554432, "iteration {iteration} length");
            let actual = hex::encode(Sha256::digest(&data));
            assert_eq!(actual, expected, "iteration {iteration} sha256 mismatch");
        }

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::DestroyComputer { computer_id },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("destroy command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Destroyed).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

async fn open_files_tunnel(
    env: &HubEnv,
    node_id: NodeId,
    computer_id: ComputerId,
) -> (Tunnel, TunnelHandle) {
    let tunnel = env
        .hub
        .open_tunnel(node_id, computer_id, TunnelTarget::Files)
        .await
        .expect("open files tunnel");
    let handle = tunnel.handle();
    (tunnel, handle)
}

async fn read_file_response_frame(
    tunnel: &mut Tunnel,
    handle: &TunnelHandle,
    buffer: &mut Vec<u8>,
    delivered: &mut u64,
) -> (FileSessionResponse, usize) {
    loop {
        if let Some((response, consumed)) =
            decode_file_frame::<FileSessionResponse>(buffer).expect("decode file response")
        {
            return (response, consumed);
        }
        match tunnel.recv().await.expect("tunnel event") {
            TunnelEvent::Data(data) => {
                buffer.extend_from_slice(&data);
                *delivered = delivered.saturating_add(data.len() as u64);
                let _ = handle.ack(*delivered).await;
            }
            TunnelEvent::Closed { error } => {
                panic!("file tunnel closed before response: {error:?}");
            }
            TunnelEvent::Exited { code } => panic!("file tunnel exited with {code}"),
        }
    }
}

async fn files_request(
    env: &HubEnv,
    node_id: NodeId,
    computer_id: ComputerId,
    request: &FileSessionRequest,
    body: &[u8],
) -> (FileSessionResponse, Vec<u8>) {
    let (mut tunnel, handle) = open_files_tunnel(env, node_id, computer_id).await;
    handle
        .send(encode_file_frame(request).expect("encode file request"))
        .await
        .expect("send file request");
    for chunk in body.chunks(16 * 1024) {
        handle
            .send(chunk.to_vec())
            .await
            .expect("send file body chunk");
    }
    handle.send(Vec::new()).await.expect("send file body eof");
    let mut buffer = Vec::new();
    let mut delivered = 0u64;
    let (response, consumed) =
        read_file_response_frame(&mut tunnel, &handle, &mut buffer, &mut delivered).await;
    let leftover = buffer[consumed..].to_vec();
    handle.close().await;
    (response, leftover)
}

async fn files_read(
    env: &HubEnv,
    node_id: NodeId,
    computer_id: ComputerId,
    path: &str,
    range: Option<FileRange>,
) -> (u64, u64, Vec<u8>) {
    let (mut tunnel, handle) = open_files_tunnel(env, node_id, computer_id).await;
    let request = FileSessionRequest::Read {
        path: path.to_owned(),
        range,
    };
    handle
        .send(encode_file_frame(&request).expect("encode read request"))
        .await
        .expect("send read request");
    handle.send(Vec::new()).await.expect("send read eof");
    let mut buffer = Vec::new();
    let mut delivered = 0u64;
    let (header, consumed) =
        read_file_response_frame(&mut tunnel, &handle, &mut buffer, &mut delivered).await;
    let FileSessionResponse::Read {
        size,
        mode,
        offset,
        length,
    } = header
    else {
        panic!("expected read header, got {header:?}");
    };
    let mut data = buffer[consumed..].to_vec();
    while (data.len() as u64) < length {
        match tunnel.recv().await.expect("tunnel event") {
            TunnelEvent::Data(chunk) => {
                data.extend_from_slice(&chunk);
                delivered = delivered.saturating_add(chunk.len() as u64);
                let _ = handle.ack(delivered).await;
            }
            TunnelEvent::Closed { error } => {
                panic!("file stream closed before all bytes arrived: {error:?}");
            }
            TunnelEvent::Exited { code } => panic!("file tunnel exited with {code}"),
        }
    }
    data.truncate(usize::try_from(length).expect("length fits in usize"));
    handle.close().await;
    let _ = (offset, mode);
    (size, length, data)
}

fn oci_backend(config: FirecrackerConfig) -> Option<Arc<FirecrackerBackend>> {
    let guest_bin = config.rootfs_path.parent()?.join("sf-guest");
    if !guest_bin.is_file() {
        return None;
    }
    let tools = ImageTools {
        guest_bin: Some(guest_bin),
        crane_bin: None,
        mke2fs_bin: None,
    };
    Some(Arc::new(
        FirecrackerBackend::new_with_oci(config, tools).expect("create oci firecracker backend"),
    ))
}

#[tokio::test]
async fn files_upload_list_and_ranged_read_in_microvm() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let env = HubEnv::start().await;
        let node = spawn_node(env.url.clone(), identity_path, backend);
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: spec(),
                },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("create command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Running).await;

        let (listing, _) = files_request(
            &env,
            node_id,
            computer_id,
            &FileSessionRequest::List {
                path: "/etc".to_owned(),
            },
            &[],
        )
        .await;
        let FileSessionResponse::List { entries, .. } = listing else {
            panic!("expected list response, got {listing:?}");
        };
        assert!(
            entries
                .iter()
                .any(|entry| entry.name == "passwd" && entry.kind == FileKind::File),
            "listing /etc did not contain passwd as a file"
        );

        let mut random = vec![0u8; 64 * 1024 * 1024];
        rand::fill(&mut random);
        let (uploaded, _) = files_request(
            &env,
            node_id,
            computer_id,
            &FileSessionRequest::Write {
                path: "/workspace/random.bin".to_owned(),
                mode: 0o644,
            },
            &random,
        )
        .await;
        assert_eq!(
            uploaded,
            FileSessionResponse::Write {
                size: random.len() as u64
            }
        );
        let (size, length, read_back) =
            files_read(&env, node_id, computer_id, "/workspace/random.bin", None).await;
        assert_eq!(size, random.len() as u64);
        assert_eq!(length, random.len() as u64);
        assert_eq!(read_back, random);

        let contents: Vec<u8> = (0..1000).map(|index| (index % 251) as u8).collect();
        let (uploaded, _) = files_request(
            &env,
            node_id,
            computer_id,
            &FileSessionRequest::Write {
                path: "/workspace/range.bin".to_owned(),
                mode: 0o600,
            },
            &contents,
        )
        .await;
        assert_eq!(
            uploaded,
            FileSessionResponse::Write {
                size: contents.len() as u64
            }
        );
        let (size, length, ranged) = files_read(
            &env,
            node_id,
            computer_id,
            "/workspace/range.bin",
            Some(FileRange {
                start: Some(100),
                end: Some(199),
            }),
        )
        .await;
        assert_eq!(size, contents.len() as u64);
        assert_eq!(length, 100);
        assert_eq!(ranged, contents[100..=199]);

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::DestroyComputer { computer_id },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("destroy command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Destroyed).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn uploaded_file_in_non_root_oci_image_is_owned_by_image_user() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    let Some(backend) = oci_backend(config) else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(300), async move {
        let identity_path = state.path.join("identity.json");
        let env = HubEnv::start().await;
        let node = spawn_node(env.url.clone(), identity_path, backend);
        let record = env.wait_online().await;
        let node_id = record.node_id;
        let computer_id = ComputerId::new();
        let mut request = spec();
        request.boot = BootSource::Oci {
            reference: "docker.io/curlimages/curl:8.11.1".to_owned(),
            digest: String::new(),
        };
        request.resources = Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: 2,
        };
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id,
                    spec: request,
                },
                Duration::from_secs(120),
            )
            .await
            .expect("create command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Running).await;

        let contents = b"owned by the image user\n";
        let (uploaded, _) = files_request(
            &env,
            node_id,
            computer_id,
            &FileSessionRequest::Write {
                path: "/home/curl_user/uploaded.txt".to_owned(),
                mode: 0o644,
            },
            contents,
        )
        .await;
        assert_eq!(
            uploaded,
            FileSessionResponse::Write {
                size: contents.len() as u64
            }
        );
        let (output, code) = hub_exec(
            &env,
            node_id,
            computer_id,
            &["stat", "-c", "%u", "/home/curl_user/uploaded.txt"],
        )
        .await;
        assert_eq!(code, 0, "stat failed: {}", String::from_utf8_lossy(&output));
        assert_eq!(String::from_utf8_lossy(&output).trim(), "100");

        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::DestroyComputer { computer_id },
                COMMAND_TIMEOUT,
            )
            .await
            .expect("destroy command succeeds");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_for_state(&env.events, computer_id, ComputerState::Destroyed).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

async fn run_secret_injection_microvm_check(
    state_path: &std::path::Path,
    backend: Arc<FirecrackerBackend>,
    computer_spec: ComputerSpec,
    marker: &str,
    httpbin_command: &[&str],
    example_command: &[&str],
    expect_issuer_in_example_output: bool,
) {
    let identity_path = state_path.join("identity.json");
    let (server, mut control) = start_raw_control().await;
    let node = spawn_node(server.url.clone(), identity_path, backend);
    assert!(matches!(
        control.next_message().await,
        NodeMessage::Hello { .. }
    ));
    let computer_id = ComputerId::new();
    raw_create_running_with_spec(&mut control, 1, computer_id, computer_spec).await;
    control.send(ControlMessage::SetComputerSecrets {
        computer_id,
        rules: vec![SecretRule {
            name: "marker".to_owned(),
            hosts: vec!["httpbin.org".to_owned()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: marker.to_owned(),
        }],
    });
    let (output, code) = raw_exec(&mut control, 1, computer_id, httpbin_command).await;
    let output_text = String::from_utf8_lossy(&output);
    assert_eq!(code, 0, "httpbin command failed: {output_text}");
    assert!(
        output_text.contains(marker),
        "httpbin response did not echo the marker: {output_text}"
    );

    let check = format!(
        "env; cat /.sf/* 2>/dev/null; grep -r {marker} /.sf /tmp /root /etc 2>/dev/null; cat /proc/1/environ"
    );
    let (leak, _) = raw_exec(&mut control, 2, computer_id, &["sh", "-c", &check]).await;
    let leak_text = String::from_utf8_lossy(&leak);
    assert!(
        !leak_text.contains(marker),
        "marker leaked into the computer: {leak_text}"
    );

    let (example, code) = raw_exec(&mut control, 3, computer_id, example_command).await;
    let example_text = String::from_utf8_lossy(&example);
    assert_eq!(code, 0, "example.com command failed: {example_text}");
    assert!(
        !example_text.contains("Software Factories Node CA"),
        "example.com used the node ca: {example_text}"
    );
    if expect_issuer_in_example_output {
        assert!(
            example_text.to_ascii_lowercase().contains("issuer:"),
            "curl verbose output did not include the certificate issuer: {example_text}"
        );
    }

    let (uses, _) = raw_exec(
        &mut control,
        4,
        computer_id,
        &["sh", "-c", "test -f /.sf/ca.pem && echo present"],
    )
    .await;
    assert_eq!(String::from_utf8_lossy(&uses).trim(), "present");

    raw_destroy(&mut control, 2, computer_id).await;
    node.stop().await.expect("node stops");
    drop(server);
}

fn secret_test_spec() -> ComputerSpec {
    let mut request = spec();
    request.egress = EgressPolicy {
        default: sf_core::compute::EgressDefault::Allow,
        allow_hosts: Vec::new(),
        deny_hosts: Vec::new(),
    };
    request.resources = Resources {
        vcpus: 1,
        memory_mib: 512,
        disk_gib: 2,
    };
    request
}

#[tokio::test]
async fn secret_injection_reaches_httpbin_without_entering_development_computer() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let marker = "sf-marker-dev-175-a1b2c3d4";
        run_secret_injection_microvm_check(
            &state.path,
            backend,
            secret_test_spec(),
            marker,
            &["curl", "-sS", "https://httpbin.org/headers"],
            &["sh", "-c", "curl -sv https://example.com -o /dev/null 2>&1"],
            true,
        )
        .await;
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn secret_injection_reaches_httpbin_without_entering_python_computer() {
    if std::env::var("SF_TEST_FC_OCI").as_deref() != Ok("1") {
        return;
    }
    let Some(harness) = firecracker_harness() else {
        return;
    };
    let FcHarness { state, config } = harness;
    let Some(backend) = oci_backend(config) else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(300), async move {
        let mut request = secret_test_spec();
        request.boot = BootSource::Oci {
            reference: "docker.io/library/python:3.12-slim".to_owned(),
            digest: String::new(),
        };
        let marker = "sf-marker-python-175-e5f6a7b8";
        run_secret_injection_microvm_check(
            &state.path,
            backend,
            request,
            marker,
            &[
                "python3",
                "-c",
                "import urllib.request; print(urllib.request.urlopen('https://httpbin.org/headers').read().decode())",
            ],
            &[
                "python3",
                "-c",
                "import urllib.request; print(urllib.request.urlopen('https://example.com').status)",
            ],
            false,
        )
        .await;
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn guest_resumes_opencode_session_in_microvm_after_computer_restart() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    if harness.config.agent_image_path.is_none() {
        return;
    }
    let Some((_provider, provider_port)) = spawn_fake_provider().await else {
        return;
    };
    let Some(control) = start_control().await else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        sqlx::query("UPDATE providers SET base_url = $1 WHERE name = 'test'")
            .bind(format!("http://127.0.0.1:{provider_port}/v1"))
            .execute(control.db.pool())
            .await
            .expect("points test provider at fake provider");
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let node = RestartableNode::start(
            control.node_url.clone(),
            identity_path,
            Arc::clone(&backend),
            &control.join_token,
        );
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/projects/web/computers", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "resources": {"vcpus": 2, "memory_mib": 512, "disk_gib": 2},
                "ttl_secs": 3600,
            }))
            .send()
            .await
            .expect("creates computer");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("computer json");
        let computer: ComputerId = created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses");
        wait_computer_running(&control, computer).await;

        let response = client
            .post(format!("{}/v1/projects/web/sessions", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "model": "test/model",
                "computer_id": computer.to_string(),
            }))
            .send()
            .await
            .expect("creates session");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("session json");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("session id parses");
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types.iter().any(|kind| kind == "session.started")
            },
            Duration::from_secs(180),
        )
        .await;

        let response = client
            .post(format!(
                "{}/v1/sessions/{session_id}/prompts",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"text": "hello"}))
            .send()
            .await
            .expect("sends first prompt");
        assert_eq!(response.status().as_u16(), 202);
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        >= 1
            },
            Duration::from_secs(180),
        )
        .await;

        backend
            .stop(computer, StopMode::Shutdown)
            .await
            .expect("stops computer");
        assert_eq!(
            backend.state(computer).await.expect("reads state"),
            ComputerState::Stopped
        );
        backend.start(computer).await.expect("starts computer");
        assert_eq!(
            backend.state(computer).await.expect("reads state"),
            ComputerState::Running
        );

        let stream = backend
            .connect_guest(computer)
            .await
            .expect("connects to restarted guest");
        let mut link = NodeSide::new(stream);
        link.send(&GuestRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await
        .expect("sends hello");
        assert!(matches!(
            link.recv().await.expect("receives hello"),
            Some(Incoming::Message(GuestResponse::Hello { .. }))
        ));
        let signer = sf_gateway::token::TokenSigner::new(
            &hex::decode(CONTROL_SECRET_KEY_HEX).expect("decodes secret key"),
        )
        .expect("builds token signer");
        let token = signer.mint(
            session_id,
            OffsetDateTime::now_utc() + time::Duration::hours(1),
        );
        link.send(&GuestRequest::SessionStart {
            session_id,
            agent: "opencode".to_owned(),
            model: "test/model".to_owned(),
            gateway_url: format!("{}/gateway", control.http_url),
            gateway_token: token,
            goal_file_token: None,
            gateway_api: sf_proto::GatewayApi::default(),
            cwd: "/workspace".to_owned(),
            instructions: String::new(),
            goal_tools: false,
            memory_tools: false,
            resume: true,
            next_local_seq: 1,
        })
        .await
        .expect("sends resume session start");
        let first_local_seq = loop {
            match link.recv().await.expect("receives session start") {
                Some(Incoming::Message(GuestResponse::SessionEvents {
                    session_id: id,
                    first_local_seq,
                    events,
                    ..
                })) if id == session_id => {
                    if events.iter().any(|event| {
                        matches!(
                            event.body,
                            sf_core::session::EventBody::SessionStarted { .. }
                        )
                    }) {
                        break first_local_seq;
                    }
                }
                Some(Incoming::Message(GuestResponse::SessionError {
                    session_id: id,
                    message,
                })) if id == session_id => panic!("session resume failed: {message}"),
                Some(Incoming::Data { .. }) | Some(Incoming::Message(_)) => {}
                None => panic!("guest closed before session resumed"),
            }
        };
        assert_eq!(first_local_seq, 1);

        let run_id = sf_core::ids::RunId::new();
        link.send(&GuestRequest::SessionPrompt {
            session_id,
            run_id,
            text: "second".to_owned(),
        })
        .await
        .expect("sends second prompt");
        let mut completed = false;
        while !completed {
            match link.recv().await.expect("receives second prompt events") {
                Some(Incoming::Message(GuestResponse::SessionEvents {
                    session_id: id,
                    events,
                    ..
                })) if id == session_id => {
                    for event in events {
                        if event.run_id != Some(run_id) {
                            continue;
                        }
                        match event.body {
                            sf_core::session::EventBody::RunCompleted { .. } => {
                                completed = true;
                            }
                            sf_core::session::EventBody::RunFailed { error } => {
                                panic!("second prompt failed: {error}");
                            }
                            _ => {}
                        }
                    }
                }
                Some(Incoming::Message(GuestResponse::SessionError {
                    session_id: id,
                    message,
                })) if id == session_id => panic!("second prompt failed: {message}"),
                Some(Incoming::Data { .. }) | Some(Incoming::Message(_)) => {}
                None => panic!("guest closed before second prompt completed"),
            }
        }

        node.stop().await;
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn node_restart_reattaches_running_session_in_microvm() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    if harness.config.agent_image_path.is_none() {
        return;
    }
    let Some(binary) = sf_node_binary() else {
        eprintln!("sf-node binary not built; skipping node restart reattach test");
        return;
    };
    let Some((_provider, provider_port)) = spawn_fake_provider().await else {
        return;
    };
    let Some(control) = start_control().await else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        sqlx::query("UPDATE providers SET base_url = $1 WHERE name = 'test'")
            .bind(format!("http://127.0.0.1:{provider_port}/v1"))
            .execute(control.db.pool())
            .await
            .expect("points test provider at fake provider");
        let node_state_dir = state.path.join("node");
        let first = spawn_node_process(&binary, &control, &config, &node_state_dir);
        wait_node_online(&control).await;

        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/projects/web/sessions", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "model": "test/model",
                "prompt": "hello",
                "resources": {"vcpus": 2, "memory_mib": 512, "disk_gib": 2},
            }))
            .send()
            .await
            .expect("creates session");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("session json");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("session id parses");

        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types.iter().any(|kind| kind == "session.started")
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        >= 1
            },
            Duration::from_secs(180),
        )
        .await;
        assert!(
            !firecracker_processes_using(&node_state_dir).is_empty(),
            "firecracker should be running before the node stops"
        );

        first.terminate().await;
        wait_no_node_online(&control).await;
        assert!(
            !firecracker_processes_using(&node_state_dir).is_empty(),
            "firecracker should survive stopping the node without --stop-computers-on-exit"
        );

        let second = spawn_node_process(&binary, &control, &config, &node_state_dir);
        wait_node_online(&control).await;

        let response = client
            .post(format!(
                "{}/v1/sessions/{session_id}/prompts",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"text": "second"}))
            .send()
            .await
            .expect("sends second prompt");
        assert_eq!(response.status().as_u16(), 202);

        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        >= 2
            },
            Duration::from_secs(180),
        )
        .await;

        let seqs: Vec<i64> =
            sqlx::query_scalar("SELECT seq FROM session_events WHERE session_id = $1 ORDER BY seq")
                .bind(session_id.as_uuid())
                .fetch_all(control.db.pool())
                .await
                .expect("reads event seqs");
        assert!(!seqs.is_empty(), "session has no stored events");
        for (index, seq) in seqs.iter().enumerate() {
            let expected = i64::try_from(index).expect("index fits i64") + 1;
            assert_eq!(*seq, expected, "non-contiguous event seqs: {seqs:?}");
        }
        let unique: std::collections::BTreeSet<i64> = seqs.iter().copied().collect();
        assert_eq!(unique.len(), seqs.len(), "duplicate event seqs: {seqs:?}");
        let types = session_event_types(&control, session_id).await;
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "run.completed")
                .count(),
            2
        );

        second.terminate().await;
        drop(state);
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn killed_microvm_restarts_and_resumes_session_for_second_prompt() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    if harness.config.agent_image_path.is_none() {
        return;
    }
    let Some((_provider, provider_port)) = spawn_fake_provider().await else {
        return;
    };
    let Some(control) = start_control().await else {
        return;
    };
    let FcHarness { state, config } = harness;
    tokio::time::timeout(Duration::from_secs(300), async move {
        sqlx::query("UPDATE providers SET base_url = $1 WHERE name = 'test'")
            .bind(format!("http://127.0.0.1:{provider_port}/v1"))
            .execute(control.db.pool())
            .await
            .expect("points test provider at fake provider");
        let identity_path = state.path.join("identity.json");
        let backend =
            Arc::new(FirecrackerBackend::new(config).expect("create firecracker backend"));
        let node = spawn_node_with_token(
            control.node_url.clone(),
            identity_path,
            Arc::clone(&backend),
            &control.join_token,
        );
        wait_node_online(&control).await;

        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/projects/web/sessions", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "model": "test/model",
                "prompt": "hello",
                "resources": {"vcpus": 2, "memory_mib": 512, "disk_gib": 2},
            }))
            .send()
            .await
            .expect("creates session");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("session json");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("session id parses");

        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types.iter().any(|kind| kind == "session.started")
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        >= 1
            },
            Duration::from_secs(180),
        )
        .await;

        let pids = firecracker_processes_using(&state.path);
        assert_eq!(pids.len(), 1, "expected one firecracker process: {pids:?}");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pids[0].to_string())
            .status()
            .expect("kills firecracker");
        assert!(status.success(), "kill -9 failed: {status}");

        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types.iter().any(|kind| kind == "session.resumed")
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "session.started")
                        .count()
                        >= 2
            },
            Duration::from_secs(180),
        )
        .await;

        let response = client
            .post(format!(
                "{}/v1/sessions/{session_id}/prompts",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"text": "second"}))
            .send()
            .await
            .expect("sends second prompt");
        assert_eq!(response.status().as_u16(), 202);
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        >= 2
            },
            Duration::from_secs(180),
        )
        .await;

        let seqs: Vec<i64> =
            sqlx::query_scalar("SELECT seq FROM session_events WHERE session_id = $1 ORDER BY seq")
                .bind(session_id.as_uuid())
                .fetch_all(control.db.pool())
                .await
                .expect("reads event seqs");
        assert!(!seqs.is_empty(), "session has no stored events");
        for (index, seq) in seqs.iter().enumerate() {
            let expected = i64::try_from(index).expect("index fits i64") + 1;
            assert_eq!(*seq, expected, "non-contiguous event seqs: {seqs:?}");
        }
        let unique: std::collections::BTreeSet<i64> = seqs.iter().copied().collect();
        assert_eq!(unique.len(), seqs.len(), "duplicate event seqs: {seqs:?}");
        let types = session_event_types(&control, session_id).await;
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "session.resumed")
                .count(),
            1
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "run.failed")
                .count(),
            0
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "run.completed")
                .count(),
            2
        );

        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
}

fn message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part.get("text").and_then(serde_json::Value::as_str))
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn fake_provider_messages_for_prompt(
    log_path: &Path,
    prompt: &str,
) -> Option<Vec<serde_json::Value>> {
    let text = std::fs::read_to_string(log_path).ok()?;
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(messages) = entry
            .get("body")
            .and_then(|body| body.get("messages"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let title_request = messages.iter().any(|message| {
            message.get("role").and_then(serde_json::Value::as_str) == Some("system")
                && message
                    .get("content")
                    .map(message_text)
                    .is_some_and(|text| text.contains("You name conversations"))
        });
        if title_request {
            continue;
        }
        let last_user = messages
            .iter()
            .rev()
            .find(|message| message.get("role").and_then(serde_json::Value::as_str) == Some("user"))
            .and_then(|message| message.get("content"))
            .map(message_text)
            .unwrap_or_default();
        if last_user == prompt {
            return Some(messages.clone());
        }
    }
    None
}

#[tokio::test]
async fn persistent_computer_suspends_when_idle_and_resumes_for_second_prompt() {
    let Some(harness) = firecracker_harness() else {
        return;
    };
    if harness.config.agent_image_path.is_none() {
        return;
    }
    let Some(binary) = sf_node_binary() else {
        eprintln!("sf-node binary not built; skipping suspended computer test");
        return;
    };
    let Some(control) = start_control().await else {
        return;
    };
    let FcHarness { state, config } = harness;
    let fake_log = state.path.join("fake-provider.jsonl");
    let Some((_provider, provider_port)) = spawn_fake_provider_with_log(Some(&fake_log)).await
    else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(300), async move {
        sqlx::query("UPDATE providers SET base_url = $1 WHERE name = 'test'")
            .bind(format!("http://127.0.0.1:{provider_port}/v1"))
            .execute(control.db.pool())
            .await
            .expect("points test provider at fake provider");
        let node_state_dir = state.path.join("node");
        let node = spawn_node_process_with_args(
            &binary,
            &control,
            &config,
            &node_state_dir,
            &["--suspend-busy-window-secs", "1"],
        );
        wait_node_online(&control).await;

        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/projects/web/computers", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "persistent": true,
                "resources": {"vcpus": 2, "memory_mib": 512, "disk_gib": 2},
            }))
            .send()
            .await
            .expect("creates persistent computer");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("computer json");
        assert_eq!(created["persistent"], true);
        let computer: ComputerId = created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses");
        sqlx::query(
            "UPDATE computers
             SET spec = jsonb_set(spec, '{retention,idle_suspend_secs}', to_jsonb($2::bigint))
             WHERE id = $1",
        )
        .bind(computer.as_uuid())
        .bind(2_i64)
        .execute(control.db.pool())
        .await
        .expect("shortens idle suspend limit");
        wait_computer_running(&control, computer).await;

        let response = client
            .post(format!("{}/v1/projects/web/sessions", control.http_url))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({
                "model": "test/model",
                "computer_id": computer.to_string(),
            }))
            .send()
            .await
            .expect("creates session");
        assert_eq!(response.status().as_u16(), 201);
        let created: serde_json::Value = response.json().await.expect("session json");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("session id parses");
        assert_eq!(created["computer_id"], computer.to_string());
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types.iter().any(|kind| kind == "session.started")
            },
            Duration::from_secs(180),
        )
        .await;

        let first_prompt = "first turn marker first-271";
        let response = client
            .post(format!(
                "{}/v1/sessions/{session_id}/prompts",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"text": first_prompt}))
            .send()
            .await
            .expect("sends first prompt");
        assert_eq!(response.status().as_u16(), 202);
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        == 1
            },
            Duration::from_secs(180),
        )
        .await;

        wait_until(
            || async {
                let state: Option<String> =
                    sqlx::query_scalar("SELECT state FROM computers WHERE id = $1")
                        .bind(computer.as_uuid())
                        .fetch_optional(control.db.pool())
                        .await
                        .expect("reads computer state");
                state.as_deref() == Some("suspended")
            },
            Duration::from_secs(180),
        )
        .await;
        let (state_name, suspended_at): (String, Option<OffsetDateTime>) =
            sqlx::query_as("SELECT state, suspended_at FROM computers WHERE id = $1")
                .bind(computer.as_uuid())
                .fetch_one(control.db.pool())
                .await
                .expect("reads suspended computer");
        assert_eq!(state_name, "suspended");
        assert!(suspended_at.is_some(), "suspended_at was not set");
        let pids = firecracker_processes_using(&state.path);
        assert!(
            pids.is_empty(),
            "firecracker process still alive after suspend: {pids:?}"
        );
        let suspended_audits: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'computer.suspended' ORDER BY id ASC",
        )
        .fetch_all(control.db.pool())
        .await
        .expect("reads suspended audits");
        assert_eq!(suspended_audits.len(), 1);
        assert_eq!(suspended_audits[0].0, computer.to_string());
        assert!(suspended_audits[0].1["idle_secs"].is_i64());
        assert!(suspended_audits[0].1["duration_ms"].is_u64());

        let second_prompt = "reply: second-reply-271";
        let response = client
            .post(format!(
                "{}/v1/sessions/{session_id}/prompts",
                control.http_url
            ))
            .bearer_auth(&control.api_key)
            .json(&serde_json::json!({"text": second_prompt}))
            .send()
            .await
            .expect("sends second prompt");
        assert_eq!(response.status().as_u16(), 202);
        wait_until(
            || async {
                let types = session_event_types(&control, session_id).await;
                session_status(&control, session_id).await == "idle"
                    && types
                        .iter()
                        .filter(|kind| kind.as_str() == "run.completed")
                        .count()
                        == 2
            },
            Duration::from_secs(180),
        )
        .await;

        let state_name: String = sqlx::query_scalar("SELECT state FROM computers WHERE id = $1")
            .bind(computer.as_uuid())
            .fetch_one(control.db.pool())
            .await
            .expect("reads computer state");
        assert_eq!(state_name, "running");
        let pids = firecracker_processes_using(&state.path);
        assert_eq!(
            pids.len(),
            1,
            "expected one firecracker process after resume: {pids:?}"
        );

        let seqs: Vec<i64> =
            sqlx::query_scalar("SELECT seq FROM session_events WHERE session_id = $1 ORDER BY seq")
                .bind(session_id.as_uuid())
                .fetch_all(control.db.pool())
                .await
                .expect("reads event seqs");
        assert!(!seqs.is_empty(), "session has no stored events");
        for (index, seq) in seqs.iter().enumerate() {
            let expected = i64::try_from(index).expect("index fits i64") + 1;
            assert_eq!(*seq, expected, "non-contiguous event seqs: {seqs:?}");
        }
        let unique: std::collections::BTreeSet<i64> = seqs.iter().copied().collect();
        assert_eq!(unique.len(), seqs.len(), "duplicate event seqs: {seqs:?}");
        let types = session_event_types(&control, session_id).await;
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "session.resumed")
                .count(),
            0,
            "resuming from a snapshot recorded session.resumed: {types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "session.started")
                .count(),
            1,
            "resuming from a snapshot restarted the agent: {types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "run.completed")
                .count(),
            2
        );
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == "run.failed")
                .count(),
            0
        );
        let assistant_texts: Vec<String> = sqlx::query_scalar(
            "SELECT body->'payload'->>'text' FROM session_events
             WHERE session_id = $1
               AND body->>'type' = 'message.completed'
               AND body->'payload'->>'role' = 'assistant'
             ORDER BY seq",
        )
        .bind(session_id.as_uuid())
        .fetch_all(control.db.pool())
        .await
        .expect("reads assistant texts");
        assert_eq!(
            assistant_texts,
            vec![
                "Hello from the fake provider.".to_owned(),
                "second-reply-271".to_owned()
            ]
        );

        let history = fake_provider_messages_for_prompt(&fake_log, second_prompt)
            .expect("fake provider recorded the second prompt");
        let history = serde_json::to_string(&history).expect("serializes provider history");
        assert!(
            history.contains(first_prompt),
            "second provider request lost the first user turn: {history}"
        );
        assert!(
            history.contains("Hello from the fake provider."),
            "second provider request lost the first assistant turn: {history}"
        );

        let resumed_audits: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'computer.resumed' ORDER BY id ASC",
        )
        .fetch_all(control.db.pool())
        .await
        .expect("reads resumed audits");
        assert_eq!(resumed_audits.len(), 1);
        assert_eq!(resumed_audits[0].0, computer.to_string());
        assert_eq!(resumed_audits[0].1["trigger"], "prompt");
        assert!(resumed_audits[0].1["duration_ms"].is_u64());

        node.terminate().await;
        drop(state);
    })
    .await
    .expect("test timed out");
}
