//! End-to-end tests of the node agent with real Firecracker microVMs.

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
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
use sf_compute::ComputeBackend;
use sf_core::{
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
        Retention, StopMode,
    },
    ids::{ComputerId, NodeId, PoolId, SessionId},
    session::NewSessionEvent,
};
use sf_firecracker::{FirecrackerBackend, FirecrackerConfig, ImageTools};
use sf_node::{
    ca::CertificateAuthority,
    egress::{EgressTarget, run_egress},
    link::{LinkConfig, LinkError, run_with_ca},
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
use sf_server::nodes::{
    HubConfig, MemoryNodeRegistry, NodeEvents, NodeHub, NodeRecord, NodeRegistry, Tunnel,
    TunnelEvent, TunnelHandle, router,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const JOIN_TOKEN: &str = "firecracker-e2e-token";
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
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let counter = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let seed = u64::from(std::process::id()) ^ (nanos as u64).rotate_left(32) ^ counter;
        let path = PathBuf::from(format!("/tmp/sf-t-{:08x}", seed as u32));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp state dir");
        Self { path }
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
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
}

impl RunningNode {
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

fn spawn_node(
    url: String,
    identity_path: PathBuf,
    backend: Arc<FirecrackerBackend>,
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
    let config = LinkConfig {
        url,
        join_token: Some(JOIN_TOKEN.to_owned()),
        identity_path,
        labels: BTreeMap::new(),
        capacity: test_capacity(),
    };
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let egress_shutdown = shutdown.clone();
    let backend: Arc<dyn ComputeBackend> = backend;
    let task =
        tokio::spawn(
            async move { run_with_ca(config, backend, task_shutdown, Some(ca_pem)).await },
        );
    let egress = tokio::spawn(run_egress(dials, egress_target, ca, egress_shutdown));
    RunningNode {
        shutdown,
        task,
        egress,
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
    let FcHarness { state, config } = harness;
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

        let session_id = SessionId::new();
        control.send(ControlMessage::Command {
            command_id: 2,
            command: Command::StartSession {
                computer_id,
                session_id,
                agent: "opencode".to_owned(),
                model: "test/model".to_owned(),
                gateway_url: "http://127.0.0.1:1".to_owned(),
                gateway_token: "test-token".to_owned(),
                gateway_api: sf_proto::GatewayApi::default(),
                cwd: "/workspace".to_owned(),
                instructions: "always verify changes before finishing.".to_owned(),
                goal_tools: false,
            },
        });
        loop {
            match control.next_message().await {
                NodeMessage::SessionEvents {
                    session_id: id,
                    events,
                    ..
                } if id == session_id => {
                    if events.iter().any(|event| {
                        matches!(
                            event.body,
                            sf_core::session::EventBody::SessionStarted { .. }
                        )
                    }) {
                        break;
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
        }

        raw_destroy(&mut control, 3, computer_id).await;
        node.stop().await.expect("node stops");
        drop(state);
    })
    .await
    .expect("test timed out");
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
