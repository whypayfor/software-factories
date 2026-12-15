//! Node link to the control plane.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures::{SinkExt, StreamExt, stream::BoxStream};
use sf_compute::{BackendEvent, ComputeBackend};
use sf_core::{compute::ComputerState, ids::ComputerId};
use sf_proto::{
    PROTOCOL_VERSION,
    node::{
        Capacity, Command, CommandOutcome, ComputerReport, ControlMessage, NodeAuth, NodeMessage,
    },
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use crate::{dispatch::Dispatcher, identity::Identity};

const OUTGOING_CHANNEL_CAPACITY: usize = 256;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const TUNNELS_UNSUPPORTED: &str = "tunnels are not supported by this node agent build";

type NodeWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type ComputerLocks = Mutex<HashMap<ComputerId, Arc<tokio::sync::Mutex<()>>>>;

/// Configuration for the node agent's control plane link.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    /// WebSocket URL of the control plane node link.
    pub url: String,
    /// One-time join token used when no saved identity exists.
    pub join_token: Option<String>,
    /// Path of the identity file written after the first registration.
    pub identity_path: PathBuf,
    /// Labels advertised to the scheduler.
    pub labels: BTreeMap<String, String>,
    /// Capacity advertised to the scheduler.
    pub capacity: Capacity,
}

/// Why the node link stopped with an error.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// No saved identity and no join token were available.
    #[error("no node credentials: provide a join token or an existing identity")]
    NoCredentials,
    /// The control plane refused the node.
    #[error("control plane rejected node: {0}")]
    Rejected(String),
    /// Loading or saving the node identity failed.
    #[error(transparent)]
    Identity(#[from] crate::identity::IdentityError),
    /// Encoding a protocol message failed.
    #[error("failed to encode node message: {0}")]
    Json(#[from] serde_json::Error),
}

/// Runs the node link until `shutdown` is cancelled.
pub async fn run(
    config: LinkConfig,
    backend: Arc<dyn ComputeBackend>,
    shutdown: CancellationToken,
) -> Result<(), LinkError> {
    let mut identity = Identity::load(&config.identity_path)?;
    let dispatcher = Arc::new(Dispatcher::new(Arc::clone(&backend)));
    let mut backend_events = backend.events();
    let mut events_open = true;
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if shutdown.is_cancelled() {
            return Ok(());
        }

        let auth = match &identity {
            Some(identity) => NodeAuth::Credential {
                node_id: identity.node_id,
                secret: identity.secret.clone(),
            },
            None => match &config.join_token {
                Some(token) => NodeAuth::JoinToken {
                    token: token.clone(),
                },
                None => return Err(LinkError::NoCredentials),
            },
        };
        let hello = NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            auth,
            capabilities: backend.capabilities().clone(),
            capacity: config.capacity,
            labels: config.labels.clone(),
            computers: Vec::new(),
        };

        let connect = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            result = connect_async(&config.url) => result,
        };
        let websocket = match connect {
            Ok((websocket, _response)) => websocket,
            Err(error) => {
                tracing::warn!(url = %config.url, error = %error, "node link connection failed");
                if wait_or_shutdown(jittered(backoff), &shutdown).await {
                    return Ok(());
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        let end = run_connection(
            websocket,
            &config,
            &backend,
            &dispatcher,
            &mut identity,
            hello,
            &mut backend_events,
            &mut events_open,
            &shutdown,
            &mut backoff,
        )
        .await?;

        match end {
            ConnectionEnd::Shutdown => return Ok(()),
            ConnectionEnd::Rejected(reason) => return Err(LinkError::Rejected(reason)),
            ConnectionEnd::Disconnected => {
                if wait_or_shutdown(jittered(backoff), &shutdown).await {
                    return Ok(());
                }
                backoff = next_backoff(backoff);
            }
        }
    }
}

enum ConnectionEnd {
    Shutdown,
    Rejected(String),
    Disconnected,
}

#[allow(clippy::too_many_arguments)]
async fn run_connection(
    websocket: NodeWebSocket,
    config: &LinkConfig,
    backend: &Arc<dyn ComputeBackend>,
    dispatcher: &Arc<Dispatcher>,
    identity: &mut Option<Identity>,
    hello: NodeMessage,
    backend_events: &mut BoxStream<'static, BackendEvent>,
    events_open: &mut bool,
    shutdown: &CancellationToken,
    backoff: &mut Duration,
) -> Result<ConnectionEnd, LinkError> {
    let (mut sink, mut stream) = websocket.split();
    let hello_text = serde_json::to_string(&hello)?;
    if sink.send(Message::text(hello_text)).await.is_err() {
        return Ok(ConnectionEnd::Disconnected);
    }

    let (node_id, heartbeat_secs) = loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                let _ = sink.close().await;
                return Ok(ConnectionEnd::Shutdown);
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let control: ControlMessage = match serde_json::from_str(text.as_str()) {
                            Ok(control) => control,
                            Err(error) => {
                                tracing::warn!(error = %error, "invalid control message from control plane");
                                return Ok(ConnectionEnd::Disconnected);
                            }
                        };
                        match control {
                            ControlMessage::Welcome { node_id, secret, heartbeat_secs, .. } => {
                                if let Some(secret) = secret {
                                    let saved = Identity { node_id, secret };
                                    saved.save(&config.identity_path)?;
                                    *identity = Some(saved);
                                }
                                break (node_id, heartbeat_secs);
                            }
                            ControlMessage::Rejected { reason } => {
                                let _ = sink.close().await;
                                return Ok(ConnectionEnd::Rejected(reason));
                            }
                            _ => {
                                tracing::warn!("unexpected control message before welcome");
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        return Ok(ConnectionEnd::Disconnected);
                    }
                    Some(Err(error)) => {
                        tracing::warn!(error = %error, "node link read failed during handshake");
                        return Ok(ConnectionEnd::Disconnected);
                    }
                }
            }
        }
    };

    tracing::info!(node_id = %node_id, "node link connected");
    *backoff = INITIAL_BACKOFF;

    let (out_tx, mut out_rx) = mpsc::channel::<NodeMessage>(OUTGOING_CHANNEL_CAPACITY);
    let writer_shutdown = shutdown.clone();
    let writer: JoinHandle<()> = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_shutdown.cancelled() => break,
                message = out_rx.recv() => {
                    let Some(message) = message else {
                        break;
                    };
                    let text = match serde_json::to_string(&message) {
                        Ok(text) => text,
                        Err(error) => {
                            tracing::error!(error = %error, "failed to encode node message");
                            continue;
                        }
                    };
                    if let Err(error) = sink.send(Message::text(text)).await {
                        tracing::warn!(error = %error, "failed to send node message");
                        break;
                    }
                }
            }
        }
        if let Err(error) = sink.close().await {
            tracing::debug!(error = %error, "node link close failed");
        }
    });

    let heartbeat_period = Duration::from_secs(u64::from(heartbeat_secs.max(1)));
    let mut heartbeat =
        tokio::time::interval_at(Instant::now() + heartbeat_period, heartbeat_period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let locks: ComputerLocks = Mutex::new(HashMap::new());
    let mut tasks = JoinSet::new();

    let end = loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                break ConnectionEnd::Shutdown;
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let control: ControlMessage = match serde_json::from_str(text.as_str()) {
                            Ok(control) => control,
                            Err(error) => {
                                tracing::warn!(error = %error, "invalid control message from control plane");
                                continue;
                            }
                        };
                        match control {
                            ControlMessage::Command { command_id, command } => {
                                let backend = Arc::clone(backend);
                                let dispatcher = Arc::clone(dispatcher);
                                let out_tx = out_tx.clone();
                                let lock = command_computer_id(&command)
                                    .map(|id| computer_lock(&locks, id));
                                tasks.spawn(async move {
                                    let _guard = match lock {
                                        Some(lock) => Some(lock.lock_owned().await),
                                        None => None,
                                    };
                                    let outcome = dispatcher.handle(command_id, command.clone()).await;
                                    if out_tx
                                        .send(NodeMessage::CommandResult {
                                            command_id,
                                            result: outcome.clone(),
                                        })
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    if !outcome_is_success(&outcome) {
                                        return;
                                    }
                                    let Some(computer_id) = lifecycle_computer_id(&command) else {
                                        return;
                                    };
                                    let state = if matches!(command, Command::DestroyComputer { .. }) {
                                        Ok(ComputerState::Destroyed)
                                    } else {
                                        backend.state(computer_id).await
                                    };
                                    if let Ok(state) = state {
                                        let _ = out_tx
                                            .send(NodeMessage::ComputerState(ComputerReport {
                                                computer_id,
                                                state,
                                            }))
                                            .await;
                                    }
                                });
                            }
                            ControlMessage::OpenTunnel { tunnel_id, .. } => {
                                let closed = NodeMessage::TunnelClosed {
                                    tunnel_id,
                                    error: Some(TUNNELS_UNSUPPORTED.to_owned()),
                                };
                                if out_tx.send(closed).await.is_err() {
                                    break ConnectionEnd::Disconnected;
                                }
                            }
                            ControlMessage::EventsAck { .. }
                            | ControlMessage::ResizeTunnel { .. }
                            | ControlMessage::CloseTunnel { .. } => {}
                            ControlMessage::Welcome { .. } | ControlMessage::Rejected { .. } => {
                                tracing::warn!("unexpected control message after welcome");
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        break ConnectionEnd::Disconnected;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(error = %error, "node link read failed");
                        break ConnectionEnd::Disconnected;
                    }
                }
            }
            event = backend_events.next(), if *events_open => {
                match event {
                    Some(BackendEvent::StateChanged { id, state }) => {
                        let report = NodeMessage::ComputerState(ComputerReport {
                            computer_id: id,
                            state,
                        });
                        if out_tx.send(report).await.is_err() {
                            break ConnectionEnd::Disconnected;
                        }
                    }
                    None => *events_open = false,
                }
            }
            _ = heartbeat.tick() => {
                let message = NodeMessage::Heartbeat {
                    capacity: config.capacity,
                };
                if out_tx.send(message).await.is_err() {
                    break ConnectionEnd::Disconnected;
                }
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result
                    && error.is_panic()
                {
                    tracing::error!("command task panicked");
                }
            }
        }
    };

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}

    match end {
        ConnectionEnd::Shutdown => {
            let _ = writer.await;
        }
        ConnectionEnd::Rejected(reason) => {
            let _ = writer.await;
            return Ok(ConnectionEnd::Rejected(reason));
        }
        ConnectionEnd::Disconnected => {
            writer.abort();
            let _ = writer.await;
        }
    }

    Ok(end)
}

fn command_computer_id(command: &Command) -> Option<ComputerId> {
    match command {
        Command::CreateComputer { computer_id, .. }
        | Command::StartComputer { computer_id }
        | Command::StopComputer { computer_id, .. }
        | Command::DestroyComputer { computer_id }
        | Command::SnapshotComputer { computer_id, .. }
        | Command::StartSession { computer_id, .. } => Some(*computer_id),
        Command::Prompt { .. } | Command::CancelRun { .. } | Command::RespondApproval { .. } => {
            None
        }
    }
}

fn lifecycle_computer_id(command: &Command) -> Option<ComputerId> {
    match command {
        Command::CreateComputer { computer_id, .. }
        | Command::StartComputer { computer_id }
        | Command::StopComputer { computer_id, .. }
        | Command::DestroyComputer { computer_id }
        | Command::SnapshotComputer { computer_id, .. } => Some(*computer_id),
        _ => None,
    }
}

fn outcome_is_success(outcome: &CommandOutcome) -> bool {
    matches!(outcome, CommandOutcome::Ok | CommandOutcome::Snapshot(_))
}

fn computer_lock(locks: &ComputerLocks, id: ComputerId) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = locks.lock().expect("computer locks mutex poisoned");
    Arc::clone(
        locks
            .entry(id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn next_backoff(current: Duration) -> Duration {
    let next = current.saturating_mul(2);
    if next > MAX_BACKOFF {
        MAX_BACKOFF
    } else {
        next
    }
}

fn jittered(delay: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    let base_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    let max_jitter_ms = base_ms / 5;
    let jitter_ms = if max_jitter_ms == 0 {
        0
    } else {
        u64::from(nanos) % (max_jitter_ms + 1)
    };
    delay + Duration::from_millis(jitter_ms)
}

async fn wait_or_shutdown(delay: Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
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
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{
            BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
            Retention,
        },
        ids::{ComputerId, NodeId},
    };
    use sf_proto::node::{
        Command, CommandOutcome, ComputerReport, ControlMessage, NodeAuth, NodeMessage,
    };
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::*;

    type SocketFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
    type SocketHandler = Arc<dyn Fn(WebSocket, usize) -> SocketFuture + Send + Sync>;

    #[derive(Clone)]
    struct TestState {
        connections: Arc<AtomicUsize>,
        handler: SocketHandler,
    }

    async fn upgrade(ws: WebSocketUpgrade, State(state): State<TestState>) -> Response {
        ws.on_upgrade(move |socket| async move {
            let index = state.connections.fetch_add(1, Ordering::SeqCst);
            (state.handler)(socket, index).await;
        })
    }

    fn test_app<F, Fut>(handler: F) -> Router
    where
        F: Fn(WebSocket, usize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let state = TestState {
            connections: Arc::new(AtomicUsize::new(0)),
            handler: Arc::new(move |socket, index| Box::pin(handler(socket, index))),
        };
        Router::new().route("/ws", any(upgrade)).with_state(state)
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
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

    fn temp_identity_path(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-node-link-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("identity.json")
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

    fn test_backend() -> Arc<dyn ComputeBackend> {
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
            env: Default::default(),
            min_isolation: IsolationLevel::Container,
            arch: None,
            node_selector: Default::default(),
        }
    }

    fn test_config(url: String, identity_path: PathBuf, join_token: Option<String>) -> LinkConfig {
        LinkConfig {
            url,
            join_token,
            identity_path,
            labels: BTreeMap::new(),
            capacity: test_capacity(),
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

    async fn forward_node_messages(
        socket: &mut WebSocket,
        tx: &mpsc::UnboundedSender<NodeMessage>,
    ) {
        loop {
            match socket.recv().await {
                Some(Ok(WsMessage::Text(text))) => {
                    if let Ok(message) = serde_json::from_str::<NodeMessage>(text.as_str())
                        && tx.send(message).is_err()
                    {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            }
        }
    }

    async fn keep_alive(socket: &mut WebSocket) {
        while socket.recv().await.is_some() {}
    }

    fn hello_auth(message: NodeMessage) -> NodeAuth {
        match message {
            NodeMessage::Hello { auth, .. } => auth,
            other => panic!("expected hello, got {other:?}"),
        }
    }

    async fn wait_for_identity(path: &PathBuf) -> Identity {
        for _ in 0..200 {
            if let Some(identity) = Identity::load(path).expect("load identity") {
                return identity;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("identity was not saved");
    }

    async fn wait_run_ok(handle: JoinHandle<Result<(), LinkError>>) {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("run timed out")
            .expect("run task")
            .expect("run returned ok");
    }

    #[tokio::test]
    async fn first_connect_joins_with_token_and_second_uses_credential() {
        let node_id = NodeId::new();
        let secret = "node-secret".to_owned();
        let (hello_tx, mut hello_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let secret_for_handler = secret.clone();
        let app = test_app(move |mut socket, index| {
            let hello_tx = hello_tx.clone();
            let secret = secret_for_handler.clone();
            async move {
                let hello = recv_node(&mut socket).await;
                let _ = hello_tx.send(hello);
                send_control(
                    &mut socket,
                    ControlMessage::Welcome {
                        node_id,
                        secret: (index == 0).then_some(secret),
                        heartbeat_secs: 60,
                        lease_secs: 120,
                    },
                )
                .await;
                keep_alive(&mut socket).await;
            }
        });
        let server = serve(app).await;
        let identity_path = temp_identity_path("join-then-credential");

        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                identity_path.clone(),
                Some("join-me".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));
        let hello = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("hello timeout")
            .expect("hello channel");
        assert_eq!(
            hello_auth(hello),
            NodeAuth::JoinToken {
                token: "join-me".to_owned()
            }
        );
        assert_eq!(
            wait_for_identity(&identity_path).await,
            Identity {
                node_id,
                secret: secret.clone(),
            }
        );
        shutdown.cancel();
        wait_run_ok(handle).await;

        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(server.url.clone(), identity_path.clone(), None),
            test_backend(),
            shutdown.clone(),
        ));
        let hello = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("hello timeout")
            .expect("hello channel");
        assert_eq!(hello_auth(hello), NodeAuth::Credential { node_id, secret });
        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn command_gets_result_and_computer_state() {
        let computer_id = ComputerId::new();
        let (message_tx, mut message_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let app = test_app(move |mut socket, _index| {
            let message_tx = message_tx.clone();
            async move {
                let _hello = recv_node(&mut socket).await;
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
                        command_id: 7,
                        command: Command::CreateComputer {
                            computer_id,
                            spec: test_spec(),
                        },
                    },
                )
                .await;
                forward_node_messages(&mut socket, &message_tx).await;
            }
        });
        let server = serve(app).await;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                temp_identity_path("command"),
                Some("join".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));

        let mut result = None;
        let mut state = None;
        while result.is_none() || state.is_none() {
            let message = tokio::time::timeout(Duration::from_secs(5), message_rx.recv())
                .await
                .expect("message timeout")
                .expect("message channel");
            match message {
                NodeMessage::CommandResult {
                    command_id: id,
                    result: outcome,
                } => {
                    assert_eq!(id, 7);
                    result = Some(outcome);
                }
                NodeMessage::ComputerState(report) => {
                    assert_eq!(report.computer_id, computer_id);
                    state = Some(report.state);
                }
                _ => {}
            }
        }
        assert_eq!(result, Some(CommandOutcome::Ok));
        assert_eq!(state, Some(ComputerState::Running));
        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn heartbeat_arrives_when_interval_is_one_second() {
        let (message_tx, mut message_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let app = test_app(move |mut socket, _index| {
            let message_tx = message_tx.clone();
            async move {
                let _hello = recv_node(&mut socket).await;
                send_control(
                    &mut socket,
                    ControlMessage::Welcome {
                        node_id: NodeId::new(),
                        secret: None,
                        heartbeat_secs: 1,
                        lease_secs: 120,
                    },
                )
                .await;
                forward_node_messages(&mut socket, &message_tx).await;
            }
        });
        let server = serve(app).await;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                temp_identity_path("heartbeat"),
                Some("join".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));

        let heartbeat = loop {
            let message = tokio::time::timeout(Duration::from_secs(4), message_rx.recv())
                .await
                .expect("heartbeat timeout")
                .expect("message channel");
            if let NodeMessage::Heartbeat { capacity } = message {
                break capacity;
            }
        };
        assert_eq!(heartbeat, test_capacity());
        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn rejected_ends_run_with_error() {
        let app = test_app(move |mut socket, _index| async move {
            let _hello = recv_node(&mut socket).await;
            send_control(
                &mut socket,
                ControlMessage::Rejected {
                    reason: "join token expired".to_owned(),
                },
            )
            .await;
            keep_alive(&mut socket).await;
        });
        let server = serve(app).await;

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run(
                test_config(
                    server.url.clone(),
                    temp_identity_path("rejected"),
                    Some("join".to_owned()),
                ),
                test_backend(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("run timed out");

        match result {
            Err(LinkError::Rejected(reason)) => assert_eq!(reason, "join token expired"),
            other => panic!("expected rejected error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn reconnects_and_sends_hello_after_connection_drop() {
        let (hello_tx, mut hello_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let app = test_app(move |mut socket, index| {
            let hello_tx = hello_tx.clone();
            async move {
                let hello = recv_node(&mut socket).await;
                let _ = hello_tx.send(hello);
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
                if index == 0 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    return;
                }
                keep_alive(&mut socket).await;
            }
        });
        let server = serve(app).await;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                temp_identity_path("reconnect"),
                Some("join".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));

        let first = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("first hello timeout")
            .expect("hello channel");
        assert!(matches!(first, NodeMessage::Hello { .. }));
        let second = tokio::time::timeout(Duration::from_secs(6), hello_rx.recv())
            .await
            .expect("second hello timeout")
            .expect("hello channel");
        assert!(matches!(second, NodeMessage::Hello { .. }));

        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn cancelling_shutdown_returns_ok() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run(
                test_config(
                    "ws://127.0.0.1:1/ws".to_owned(),
                    temp_identity_path("shutdown"),
                    Some("join".to_owned()),
                ),
                test_backend(),
                shutdown,
            ),
        )
        .await
        .expect("run timed out");
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn missing_credentials_returns_no_credentials() {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run(
                test_config(
                    "ws://127.0.0.1:1/ws".to_owned(),
                    temp_identity_path("no-credentials"),
                    None,
                ),
                test_backend(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("run timed out");
        assert!(matches!(result, Err(LinkError::NoCredentials)));
    }

    #[test]
    fn computer_report_state_is_available_for_link_messages() {
        let report = ComputerReport {
            computer_id: ComputerId::new(),
            state: ComputerState::Destroyed,
        };
        let json = serde_json::to_value(NodeMessage::ComputerState(report)).expect("serializes");
        assert_eq!(json["type"], "computer_state");
        assert_eq!(json["state"], "destroyed");
    }
}
