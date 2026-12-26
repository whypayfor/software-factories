//! Gated end-to-end test of `sf-node` shutdown with real Firecracker microVMs.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    response::Response,
    routing::any,
};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use sf_core::{
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources, Retention,
    },
    ids::{ComputerId, NodeId},
};
use sf_proto::node::{Command, CommandOutcome, ControlMessage, NodeMessage};
use tokio::{net::TcpListener, sync::mpsc, time::sleep};

const JOIN_TOKEN: &str = "shutdown-test-token";
const TEST_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

struct TempState {
    path: PathBuf,
}

impl TempState {
    fn new() -> Self {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
        let counter = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("sf-t-{:x}-{counter:x}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp state dir");
        Self { path }
    }
}

fn firecracker_processes_using(state_dir: &Path) -> Vec<i32> {
    let needle = state_dir.to_string_lossy().into_owned();
    let needle = needle.as_bytes();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    let self_pid = i32::try_from(std::process::id()).ok();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 || Some(pid) == self_pid {
            continue;
        }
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
        if !needle.is_empty() && cmdline.windows(needle.len()).any(|window| window == needle) {
            pids.push(pid);
        }
    }
    pids
}

impl Drop for TempState {
    fn drop(&mut self) {
        for pid in firecracker_processes_using(&self.path) {
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !firecracker_processes_using(&self.path).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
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

#[derive(Clone)]
struct ControlState {
    computer_id: ComputerId,
    messages: mpsc::UnboundedSender<NodeMessage>,
    connections: Arc<AtomicUsize>,
}

async fn upgrade(ws: WebSocketUpgrade, State(state): State<ControlState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: ControlState) {
    let connection = state.connections.fetch_add(1, Ordering::SeqCst);
    loop {
        match socket.recv().await {
            Some(Ok(WsMessage::Text(text))) => {
                if let Ok(message) = serde_json::from_str::<NodeMessage>(text.as_str()) {
                    let is_hello = matches!(message, NodeMessage::Hello { .. });
                    let _ = state.messages.send(message);
                    if is_hello {
                        break;
                    }
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => return,
        }
    }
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
    if connection == 0 {
        send_control(
            &mut socket,
            ControlMessage::Command {
                command_id: 1,
                command: Command::CreateComputer {
                    computer_id: state.computer_id,
                    spec: spec(),
                },
            },
        )
        .await;
    }
    loop {
        match socket.recv().await {
            Some(Ok(WsMessage::Text(text))) => {
                if let Ok(message) = serde_json::from_str::<NodeMessage>(text.as_str()) {
                    let _ = state.messages.send(message);
                }
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => break,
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

struct NodeRun {
    child: tokio::process::Child,
}

impl NodeRun {
    async fn terminate(self) {
        let pid = self.child.id().expect("child pid");
        kill(
            Pid::from_raw(i32::try_from(pid).expect("pid fits in i32")),
            Signal::SIGTERM,
        )
        .expect("send SIGTERM");
        let mut child = self.child;
        let status = tokio::time::timeout(EXIT_TIMEOUT, child.wait())
            .await
            .expect("sf-node did not exit after SIGTERM")
            .expect("wait for sf-node");
        assert!(status.success(), "sf-node exited with {status}");
    }
}

struct Harness {
    state: TempState,
    firecracker_bin: PathBuf,
    kernel_path: PathBuf,
    rootfs_path: PathBuf,
    agent_image: Option<PathBuf>,
    addr: SocketAddr,
    server: tokio::task::JoinHandle<()>,
    control: ControlState,
    message_rx: mpsc::UnboundedReceiver<NodeMessage>,
}

impl Harness {
    async fn start() -> Option<Self> {
        let firecracker_bin = PathBuf::from(std::env::var_os("SF_TEST_FC_BIN")?);
        let kernel_path = PathBuf::from(std::env::var_os("SF_TEST_FC_KERNEL")?);
        let rootfs_path = PathBuf::from(std::env::var_os("SF_TEST_FC_ROOTFS")?);
        let agent_image = std::env::var_os("SF_TEST_FC_AGENT_IMAGE")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                rootfs_path
                    .parent()
                    .map(|parent| parent.join("agent.ext4"))
                    .filter(|path| path.is_file())
            });
        let state = TempState::new();
        let (message_tx, message_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let control = ControlState {
            computer_id: ComputerId::new(),
            messages: message_tx,
            connections: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/ws", any(upgrade))
            .with_state(control.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("test listener address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Some(Self {
            state,
            firecracker_bin,
            kernel_path,
            rootfs_path,
            agent_image,
            addr,
            server,
            control,
            message_rx,
        })
    }

    fn vms_dir(&self) -> PathBuf {
        self.state.path.join("vms")
    }

    fn spawn_node(&self, stop_computers_on_exit: bool) -> NodeRun {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sf-node"));
        command
            .arg("--url")
            .arg(format!("ws://{}/ws", self.addr))
            .arg("--join-token")
            .arg(JOIN_TOKEN)
            .arg("--state-dir")
            .arg(&self.state.path)
            .arg("--backend")
            .arg("firecracker")
            .arg("--firecracker-bin")
            .arg(&self.firecracker_bin)
            .arg("--kernel")
            .arg(&self.kernel_path)
            .arg("--rootfs")
            .arg(&self.rootfs_path)
            .arg("--vcpus")
            .arg("2")
            .arg("--memory-mib")
            .arg("1024")
            .kill_on_drop(true);
        if stop_computers_on_exit {
            command.arg("--stop-computers-on-exit");
        }
        if let Some(agent_image) = &self.agent_image {
            command.arg("--agent-image").arg(agent_image);
        }
        NodeRun {
            child: command.spawn().expect("spawn sf-node"),
        }
    }

    async fn wait_for_first_run(&mut self) {
        let mut got_result = false;
        let mut got_running = false;
        while !got_result || !got_running {
            let message = tokio::time::timeout(Duration::from_secs(60), self.message_rx.recv())
                .await
                .expect("node message timeout")
                .expect("node message channel");
            match message {
                NodeMessage::CommandResult {
                    command_id: 1,
                    result,
                } => {
                    assert_eq!(result, CommandOutcome::Ok);
                    got_result = true;
                }
                NodeMessage::ComputerState(report)
                    if report.computer_id == self.control.computer_id
                        && report.state == ComputerState::Running =>
                {
                    got_running = true;
                }
                _ => {}
            }
        }
    }

    async fn wait_for_adopted_hello(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for adopted hello");
            let message = tokio::time::timeout(remaining, self.message_rx.recv())
                .await
                .expect("node message timeout")
                .expect("node message channel");
            if let NodeMessage::Hello { computers, .. } = message {
                assert_eq!(computers.len(), 1, "adopted computers were {computers:?}");
                assert_eq!(computers[0].computer_id, self.control.computer_id);
                assert_eq!(computers[0].state, ComputerState::Running);
                return;
            }
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn wait_until_firecracker_gone(vms_dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !firecracker_processes_using(vms_dir).is_empty() && Instant::now() < deadline {
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn sigterm_with_stop_computers_on_exit_stops_firecracker() {
    let Some(mut harness) = Harness::start().await else {
        return;
    };
    tokio::time::timeout(TEST_TIMEOUT, async {
        let node = harness.spawn_node(true);
        harness.wait_for_first_run().await;
        let vms_dir = harness.vms_dir();
        assert!(
            !firecracker_processes_using(&vms_dir).is_empty(),
            "firecracker process should be running before SIGTERM"
        );
        node.terminate().await;
        wait_until_firecracker_gone(&vms_dir).await;
        assert!(
            firecracker_processes_using(&vms_dir).is_empty(),
            "firecracker process survived sf-node SIGTERM with --stop-computers-on-exit"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test]
async fn sigterm_without_flag_keeps_firecracker_for_next_run_to_adopt() {
    let Some(mut harness) = Harness::start().await else {
        return;
    };
    tokio::time::timeout(TEST_TIMEOUT, async {
        let node = harness.spawn_node(false);
        harness.wait_for_first_run().await;
        let vms_dir = harness.vms_dir();
        assert!(
            !firecracker_processes_using(&vms_dir).is_empty(),
            "firecracker process should be running before SIGTERM"
        );
        node.terminate().await;
        sleep(Duration::from_millis(100)).await;
        assert!(
            !firecracker_processes_using(&vms_dir).is_empty(),
            "firecracker process exited with sf-node without --stop-computers-on-exit"
        );
        let second = harness.spawn_node(false);
        harness.wait_for_adopted_hello().await;
        assert!(
            !firecracker_processes_using(&vms_dir).is_empty(),
            "second node should adopt the running firecracker process"
        );
        second.terminate().await;
    })
    .await
    .expect("test timed out");
}
