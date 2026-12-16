//! Gated end-to-end test of `sf-node` shutdown with real Firecracker microVMs.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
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
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{Instant, sleep},
};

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
}

async fn upgrade(ws: WebSocketUpgrade, State(state): State<ControlState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: ControlState) {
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

fn find_firecracker_using(state_dir: &Path) -> Option<i32> {
    let needle = state_dir.to_string_lossy().into_owned();
    let needle = needle.as_bytes();
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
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
            return Some(pid);
        }
    }
    None
}

#[tokio::test]
async fn sigterm_stops_node_and_kills_firecracker() {
    let Some(firecracker_bin) = std::env::var_os("SF_TEST_FC_BIN") else {
        return;
    };
    let Some(kernel_path) = std::env::var_os("SF_TEST_FC_KERNEL") else {
        return;
    };
    let Some(rootfs_path) = std::env::var_os("SF_TEST_FC_ROOTFS") else {
        return;
    };
    let rootfs_path = PathBuf::from(rootfs_path);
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
    let vms_dir = state.path.join("vms");
    tokio::time::timeout(TEST_TIMEOUT, async {
        let (message_tx, mut message_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let computer_id = ComputerId::new();
        let app = Router::new()
            .route("/ws", any(upgrade))
            .with_state(ControlState {
                computer_id,
                messages: message_tx,
            });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("test listener address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sf-node"));
        command
            .arg("--url")
            .arg(format!("ws://{addr}/ws"))
            .arg("--join-token")
            .arg(JOIN_TOKEN)
            .arg("--state-dir")
            .arg(&state.path)
            .arg("--backend")
            .arg("firecracker")
            .arg("--firecracker-bin")
            .arg(&firecracker_bin)
            .arg("--kernel")
            .arg(&kernel_path)
            .arg("--rootfs")
            .arg(&rootfs_path)
            .arg("--vcpus")
            .arg("2")
            .arg("--memory-mib")
            .arg("1024")
            .kill_on_drop(true);
        if let Some(agent_image) = &agent_image {
            command.arg("--agent-image").arg(agent_image);
        }
        let mut child = command.spawn().expect("spawn sf-node");
        let pid = child.id().expect("child pid");

        let mut got_result = false;
        let mut got_running = false;
        while !got_result || !got_running {
            let message = tokio::time::timeout(Duration::from_secs(60), message_rx.recv())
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
                    if report.computer_id == computer_id
                        && report.state == ComputerState::Running =>
                {
                    got_running = true;
                }
                _ => {}
            }
        }
        assert!(
            find_firecracker_using(&vms_dir).is_some(),
            "firecracker process should be running before SIGTERM"
        );

        kill(
            Pid::from_raw(i32::try_from(pid).expect("pid fits in i32")),
            Signal::SIGTERM,
        )
        .expect("send SIGTERM");
        let status = tokio::time::timeout(EXIT_TIMEOUT, child.wait())
            .await
            .expect("sf-node did not exit after SIGTERM")
            .expect("wait for sf-node");
        assert!(status.success(), "sf-node exited with {status}");

        let deadline = Instant::now() + Duration::from_secs(2);
        while find_firecracker_using(&vms_dir).is_some() && Instant::now() < deadline {
            sleep(Duration::from_millis(20)).await;
        }
        assert!(
            find_firecracker_using(&vms_dir).is_none(),
            "firecracker process survived sf-node SIGTERM"
        );
        server.abort();
    })
    .await
    .expect("test timed out");
}
