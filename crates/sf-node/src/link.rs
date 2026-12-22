//! Node link to the control plane.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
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
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use crate::{
    dispatch::{CpuTimeReader, Dispatcher, NoCpuTimeReader, SuspendConfig},
    environment::NodeEnvironmentSource,
    guest::{GuestConnections, GuestUpdate},
    identity::Identity,
    tunnels::Tunnels,
};

const OUTGOING_CHANNEL_CAPACITY: usize = 256;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

type NodeWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[allow(clippy::large_enum_variant)]
pub(crate) enum LinkOutgoing {
    Message(NodeMessage),
    Binary(Bytes),
}

pub(crate) fn guest_update_to_message(update: GuestUpdate) -> Option<NodeMessage> {
    match update {
        GuestUpdate::SessionEvents {
            session_id,
            first_local_seq,
            events,
            ..
        } => Some(NodeMessage::SessionEvents {
            session_id,
            first_local_seq,
            events,
            environment: None,
        }),
        GuestUpdate::SessionLive { session_id, event } => {
            Some(NodeMessage::SessionLive { session_id, event })
        }
        GuestUpdate::SessionError {
            session_id,
            message,
        } => {
            tracing::warn!(
                session_id = %session_id,
                error = %message,
                "guest reported a session error"
            );
            Some(NodeMessage::SessionFailed {
                session_id,
                message,
            })
        }
    }
}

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
    run_with_environment(
        config,
        backend,
        shutdown,
        None,
        NodeEnvironmentSource::default(),
    )
    .await
}

/// Runs the node link with the node certificate authority certificate passed in memory.
pub async fn run_with_ca(
    config: LinkConfig,
    backend: Arc<dyn ComputeBackend>,
    shutdown: CancellationToken,
    ca_pem: Option<String>,
) -> Result<(), LinkError> {
    run_with_environment(
        config,
        backend,
        shutdown,
        ca_pem,
        NodeEnvironmentSource::default(),
    )
    .await
}

/// Runs the node link with the certificate authority and the sources for the
/// environment it reports when a session's agent starts.
pub async fn run_with_environment(
    config: LinkConfig,
    backend: Arc<dyn ComputeBackend>,
    shutdown: CancellationToken,
    ca_pem: Option<String>,
    environment: NodeEnvironmentSource,
) -> Result<(), LinkError> {
    run_with_suspend(
        config,
        backend,
        shutdown,
        ca_pem,
        environment,
        SuspendConfig::default(),
        Arc::new(NoCpuTimeReader),
    )
    .await
}

/// Runs the node link with suspend checking settings and host CPU readings.
pub async fn run_with_suspend(
    config: LinkConfig,
    backend: Arc<dyn ComputeBackend>,
    shutdown: CancellationToken,
    ca_pem: Option<String>,
    environment: NodeEnvironmentSource,
    suspend: SuspendConfig,
    cpu_time: Arc<dyn CpuTimeReader>,
) -> Result<(), LinkError> {
    let mut identity = Identity::load(&config.identity_path)?;
    let (updates_tx, mut updates_rx) = mpsc::channel::<GuestUpdate>(OUTGOING_CHANNEL_CAPACITY);
    let guests = Arc::new(GuestConnections::new(Arc::clone(&backend), updates_tx));
    if let Some(ca_pem) = ca_pem {
        guests.set_ca(ca_pem);
    }
    let dispatcher = Arc::new(Dispatcher::with_capacity_inventory_and_suspend(
        Arc::clone(&backend),
        Arc::clone(&guests),
        config.capacity,
        Some(config.identity_path.with_file_name("computers.json")),
        suspend,
        cpu_time,
    ));
    let sampler_shutdown = CancellationToken::new();
    let sampler = tokio::spawn(Arc::clone(&dispatcher).run_cpu_sampler(sampler_shutdown.clone()));
    let _sampler_guard = TaskAbortGuard {
        shutdown: sampler_shutdown,
        handle: sampler,
    };
    let mut backend_events = backend.events();
    let mut events_open = true;
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if shutdown.is_cancelled() {
            dispatcher.flush_inventory();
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
            agent_version: crate::VERSION.to_owned(),
            auth,
            capabilities: backend.capabilities().clone(),
            capacity: dispatcher.capacity(),
            labels: config.labels.clone(),
            computers: dispatcher.computer_reports().await,
            goal_files: true,
        };

        let connect = tokio::select! {
            _ = shutdown.cancelled() => {
                dispatcher.flush_inventory();
                return Ok(());
            }
            result = connect_async(&config.url) => result,
        };
        let websocket = match connect {
            Ok((websocket, _response)) => websocket,
            Err(error) => {
                tracing::warn!(url = %config.url, error = %error, "node link connection failed");
                if wait_or_shutdown(jittered(backoff), &shutdown).await {
                    dispatcher.flush_inventory();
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
            &guests,
            &dispatcher,
            &environment,
            &mut identity,
            hello,
            &mut backend_events,
            &mut events_open,
            &mut updates_rx,
            &shutdown,
            &mut backoff,
        )
        .await?;

        match end {
            ConnectionEnd::Shutdown => {
                dispatcher.flush_inventory();
                return Ok(());
            }
            ConnectionEnd::Rejected(reason) => return Err(LinkError::Rejected(reason)),
            ConnectionEnd::Disconnected => {
                if wait_or_shutdown(jittered(backoff), &shutdown).await {
                    dispatcher.flush_inventory();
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

struct TaskAbortGuard {
    shutdown: CancellationToken,
    handle: JoinHandle<()>,
}

impl Drop for TaskAbortGuard {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.handle.abort();
    }
}

#[allow(clippy::too_many_arguments)]
/// Runs the link connection; received commands run detached so they survive a
/// dropped connection and a retry after reconnect finds their outcome.
async fn run_connection(
    websocket: NodeWebSocket,
    config: &LinkConfig,
    backend: &Arc<dyn ComputeBackend>,
    guests: &Arc<GuestConnections>,
    dispatcher: &Arc<Dispatcher>,
    environment: &NodeEnvironmentSource,
    identity: &mut Option<Identity>,
    hello: NodeMessage,
    backend_events: &mut BoxStream<'static, BackendEvent>,
    events_open: &mut bool,
    updates_rx: &mut mpsc::Receiver<GuestUpdate>,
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

    let (out_tx, mut out_rx) = mpsc::channel::<LinkOutgoing>(OUTGOING_CHANNEL_CAPACITY);
    let (writer_stop_tx, mut writer_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let writer: JoinHandle<()> = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut writer_stop_rx => {
                    while let Ok(outgoing) = out_rx.try_recv() {
                        if !send_outgoing(&mut sink, outgoing).await {
                            break;
                        }
                    }
                    break;
                }
                outgoing = out_rx.recv() => {
                    let Some(outgoing) = outgoing else {
                        break;
                    };
                    if !send_outgoing(&mut sink, outgoing).await {
                        break;
                    }
                }
            }
        }
        if let Err(error) = sink.close().await {
            tracing::debug!(error = %error, "node link close failed");
        }
    });

    let tunnels = Tunnels::new(Arc::clone(guests), out_tx.clone());
    let heartbeat_period = Duration::from_secs(u64::from(heartbeat_secs.max(1)));
    let mut heartbeat =
        tokio::time::interval_at(Instant::now() + heartbeat_period, heartbeat_period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut secrets_tick = tokio::time::interval(Duration::from_secs(1));
    secrets_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let (prepared_tx, mut prepared_rx) = mpsc::channel::<NodeMessage>(1);
    let mut preparing_environment = false;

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
                                tokio::spawn(async move {
                                    let outcome = dispatcher.handle(command_id, command.clone()).await;
                                    if out_tx
                                        .send(LinkOutgoing::Message(NodeMessage::CommandResult {
                                            command_id,
                                            result: outcome.clone(),
                                        }))
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    for (computer_id, uses) in
                                        dispatcher.take_final_secret_uses()
                                    {
                                        if out_tx
                                            .send(LinkOutgoing::Message(NodeMessage::SecretsUsed {
                                                computer_id,
                                                uses,
                                            }))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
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
                                            .send(LinkOutgoing::Message(NodeMessage::ComputerState(
                                                ComputerReport {
                                                    computer_id,
                                                    state,
                                                },
                                            )))
                                            .await;
                                    }
                                });
                            }
                            ControlMessage::OpenTunnel {
                                tunnel_id,
                                computer_id,
                                target,
                            } => {
                                tunnels.open(tunnel_id, computer_id, target).await;
                            }
                            ControlMessage::ResizeTunnel {
                                tunnel_id,
                                cols,
                                rows,
                            } => {
                                tunnels.resize(tunnel_id, cols, rows).await;
                            }
                            ControlMessage::CloseTunnel { tunnel_id } => {
                                tunnels.close(tunnel_id).await;
                            }
                            ControlMessage::TunnelAck {
                                tunnel_id,
                                acked_bytes,
                            } => {
                                tunnels.ack(tunnel_id, acked_bytes);
                            }
                            ControlMessage::SetComputerSecrets { computer_id, rules } => {
                                let count = rules.len();
                                if dispatcher.holds(computer_id) {
                                    crate::secrets::default_secret_store()
                                        .set_rules(computer_id, rules);
                                    tracing::debug!(
                                        computer_id = %computer_id,
                                        secrets = count,
                                        "updated computer secret rules"
                                    );
                                } else {
                                    tracing::warn!(
                                        computer_id = %computer_id,
                                        secrets = count,
                                        "ignoring secret rules for a computer the node does not hold"
                                    );
                                }
                            }
                            ControlMessage::EventsAck {
                                session_id,
                                local_seq,
                            } => {
                                if let Err(error) = dispatcher.events_ack(session_id, local_seq).await {
                                    tracing::warn!(
                                        session_id = %session_id,
                                        error = %error,
                                        "failed to forward events ack to guest"
                                    );
                                }
                            }
                            ControlMessage::Welcome { .. } | ControlMessage::Rejected { .. } => {
                                tracing::warn!("unexpected control message after welcome");
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        tunnels.binary(&bytes).await;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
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
                        if out_tx.send(LinkOutgoing::Message(report)).await.is_err() {
                            break ConnectionEnd::Disconnected;
                        }
                    }
                    None => *events_open = false,
                }
            }
            prepared = prepared_rx.recv(), if preparing_environment => {
                preparing_environment = false;
                if let Some(message) = prepared
                    && out_tx
                        .send(LinkOutgoing::Message(message))
                        .await
                        .is_err()
                {
                    break ConnectionEnd::Disconnected;
                }
            }
            Some(update) = updates_rx.recv(), if !preparing_environment => {
                match update {
                    GuestUpdate::SessionEvents {
                        session_id,
                        first_local_seq,
                        events,
                        acp_agent,
                    } if events.iter().any(|event| {
                        matches!(event.body, sf_core::session::EventBody::SessionStarted { .. })
                    }) => {
                        let computer_id = dispatcher.session_computer(session_id);
                        let guest_version =
                            computer_id.and_then(|id| guests.guest_agent_version(id));
                        let fallback_boot_digest =
                            computer_id.and_then(|id| dispatcher.boot_digest(id));
                        let environment = environment.clone();
                        let prepared_tx = prepared_tx.clone();
                        tokio::spawn(async move {
                            let report = tokio::task::spawn_blocking(move || {
                                let mut report = environment.environment(
                                    node_id,
                                    computer_id,
                                    guest_version,
                                    acp_agent.as_ref(),
                                );
                                if report.boot_digest.is_none() {
                                    report.boot_digest = fallback_boot_digest;
                                }
                                report
                            })
                            .await
                            .ok();
                            let _ = prepared_tx
                                .send(NodeMessage::SessionEvents {
                                    session_id,
                                    first_local_seq,
                                    events,
                                    environment: report,
                                })
                                .await;
                        });
                        preparing_environment = true;
                    }
                    other => {
                        if let Some(message) = guest_update_to_message(other)
                            && out_tx
                                .send(LinkOutgoing::Message(message))
                                .await
                                .is_err()
                        {
                            break ConnectionEnd::Disconnected;
                        }
                    }
                }
            }
            _ = heartbeat.tick() => {
                let message = NodeMessage::Heartbeat {
                    capacity: dispatcher.capacity(),
                };
                if out_tx.send(LinkOutgoing::Message(message)).await.is_err() {
                    break ConnectionEnd::Disconnected;
                }
            }
            _ = secrets_tick.tick() => {
                let mut disconnected = false;
                for (computer_id, uses) in dispatcher.take_final_secret_uses() {
                    if out_tx
                        .send(LinkOutgoing::Message(NodeMessage::SecretsUsed {
                            computer_id,
                            uses,
                        }))
                        .await
                        .is_err()
                    {
                        disconnected = true;
                        break;
                    }
                }
                if !disconnected {
                    let due = crate::secrets::default_secret_store()
                        .take_due_uses(std::time::Instant::now());
                    for (computer_id, uses) in due {
                        if out_tx
                            .send(LinkOutgoing::Message(NodeMessage::SecretsUsed {
                                computer_id,
                                uses,
                            }))
                            .await
                            .is_err()
                        {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if disconnected {
                    break ConnectionEnd::Disconnected;
                }
            }
        }
    };

    tunnels.close_all().await;
    drop(tunnels);

    match end {
        ConnectionEnd::Shutdown => {
            let mut closed = false;
            for (computer_id, uses) in dispatcher.take_final_secret_uses() {
                if out_tx
                    .send(LinkOutgoing::Message(NodeMessage::SecretsUsed {
                        computer_id,
                        uses,
                    }))
                    .await
                    .is_err()
                {
                    closed = true;
                    break;
                }
            }
            if !closed {
                let shepherded = crate::secrets::default_secret_store()
                    .take_uses_matching(|computer_id| dispatcher.holds(computer_id));
                for (computer_id, uses) in shepherded {
                    if out_tx
                        .send(LinkOutgoing::Message(NodeMessage::SecretsUsed {
                            computer_id,
                            uses,
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            dispatcher.flush_inventory();
            let _ = writer_stop_tx.send(());
            let _ = writer.await;
        }
        ConnectionEnd::Rejected(reason) => {
            let _ = writer_stop_tx.send(());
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

async fn send_outgoing(
    sink: &mut futures::stream::SplitSink<NodeWebSocket, Message>,
    outgoing: LinkOutgoing,
) -> bool {
    let message = match outgoing {
        LinkOutgoing::Message(message) => {
            let text = match serde_json::to_string(&message) {
                Ok(text) => text,
                Err(error) => {
                    tracing::error!(error = %error, "failed to encode node message");
                    return true;
                }
            };
            Message::text(text)
        }
        LinkOutgoing::Binary(bytes) => Message::binary(bytes),
    };
    match sink.send(message).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(error = %error, "failed to send node message");
            false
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
            Arc, Mutex as StdMutex,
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
    use bytes::Bytes;
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{
            BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
            Retention, StopMode,
        },
        ids::{ComputerId, NodeId, RunId, SessionId},
    };
    use sf_proto::{
        PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
        node::{
            Command, CommandOutcome, ComputerReport, ControlMessage, ErrorCode, NodeAuth,
            NodeMessage, SecretInjection, SecretRule, SecretUse, TunnelTarget,
        },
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
    async fn heartbeat_reports_reduced_capacity_after_create() {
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
                        heartbeat_secs: 1,
                        lease_secs: 120,
                    },
                )
                .await;
                send_control(
                    &mut socket,
                    ControlMessage::Command {
                        command_id: 1,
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
                temp_identity_path("heartbeat-capacity"),
                Some("join".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));

        let reduced = Capacity {
            vcpus_total: 4,
            vcpus_free: 3,
            memory_mib_total: 8192,
            memory_mib_free: 7680,
            disk_gib_total: 100,
            disk_gib_free: 99,
        };
        let mut created = false;
        let mut heartbeat = None;
        while !created || heartbeat.is_none() {
            let message = tokio::time::timeout(Duration::from_secs(5), message_rx.recv())
                .await
                .expect("message timeout")
                .expect("message channel");
            match message {
                NodeMessage::CommandResult {
                    command_id: 1,
                    result,
                } => {
                    assert_eq!(result, CommandOutcome::Ok);
                    created = true;
                }
                NodeMessage::Heartbeat { capacity } if capacity == reduced => {
                    heartbeat = Some(capacity);
                }
                _ => {}
            }
        }
        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn hello_after_reconnect_reports_reduced_capacity() {
        let computer_id = ComputerId::new();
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
                    send_control(
                        &mut socket,
                        ControlMessage::Command {
                            command_id: 1,
                            command: Command::CreateComputer {
                                computer_id,
                                spec: test_spec(),
                            },
                        },
                    )
                    .await;
                    loop {
                        match socket.recv().await {
                            Some(Ok(WsMessage::Text(text))) => {
                                if let Ok(NodeMessage::CommandResult {
                                    command_id: 1,
                                    result: CommandOutcome::Ok,
                                }) = serde_json::from_str::<NodeMessage>(text.as_str())
                                {
                                    return;
                                }
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => return,
                        }
                    }
                }
                keep_alive(&mut socket).await;
            }
        });
        let server = serve(app).await;
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                temp_identity_path("hello-capacity"),
                Some("join".to_owned()),
            ),
            test_backend(),
            shutdown.clone(),
        ));

        let first = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("first hello timeout")
            .expect("hello channel");
        match first {
            NodeMessage::Hello {
                capacity,
                computers,
                ..
            } => {
                assert_eq!(capacity, test_capacity());
                assert!(computers.is_empty());
            }
            other => panic!("expected hello, got {other:?}"),
        }
        let second = tokio::time::timeout(Duration::from_secs(6), hello_rx.recv())
            .await
            .expect("second hello timeout")
            .expect("hello channel");
        match second {
            NodeMessage::Hello {
                capacity,
                computers,
                ..
            } => {
                assert_eq!(
                    capacity,
                    Capacity {
                        vcpus_total: 4,
                        vcpus_free: 3,
                        memory_mib_total: 8192,
                        memory_mib_free: 7680,
                        disk_gib_total: 100,
                        disk_gib_free: 99,
                    }
                );
                assert_eq!(
                    computers,
                    vec![ComputerReport {
                        computer_id,
                        state: ComputerState::Running,
                    }]
                );
            }
            other => panic!("expected hello, got {other:?}"),
        }

        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn hello_after_node_restart_lists_backend_computers() {
        let computer_id = ComputerId::new();
        let node_id = NodeId::new();
        let (hello_tx, mut hello_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let (created_tx, mut created_rx) = mpsc::unbounded_channel::<()>();
        let app = test_app(move |mut socket, index| {
            let hello_tx = hello_tx.clone();
            let created_tx = created_tx.clone();
            async move {
                let hello = recv_node(&mut socket).await;
                let _ = hello_tx.send(hello);
                send_control(
                    &mut socket,
                    ControlMessage::Welcome {
                        node_id,
                        secret: (index == 0).then(|| "node-secret".to_owned()),
                        heartbeat_secs: 60,
                        lease_secs: 120,
                    },
                )
                .await;
                if index == 0 {
                    send_control(
                        &mut socket,
                        ControlMessage::Command {
                            command_id: 1,
                            command: Command::CreateComputer {
                                computer_id,
                                spec: test_spec(),
                            },
                        },
                    )
                    .await;
                    loop {
                        match socket.recv().await {
                            Some(Ok(WsMessage::Text(text))) => {
                                if let Ok(NodeMessage::CommandResult {
                                    command_id: 1,
                                    result,
                                }) = serde_json::from_str::<NodeMessage>(text.as_str())
                                {
                                    assert_eq!(result, CommandOutcome::Ok);
                                    let _ = created_tx.send(());
                                    break;
                                }
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => return,
                        }
                    }
                }
                keep_alive(&mut socket).await;
            }
        });
        let server = serve(app).await;
        let identity_path = temp_identity_path("node-restart");
        let backend = test_backend();

        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                identity_path.clone(),
                Some("join".to_owned()),
            ),
            Arc::clone(&backend),
            shutdown.clone(),
        ));
        let first = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("first hello timeout")
            .expect("hello channel");
        match first {
            NodeMessage::Hello { computers, .. } => assert!(computers.is_empty()),
            other => panic!("expected hello, got {other:?}"),
        }
        tokio::time::timeout(Duration::from_secs(5), created_rx.recv())
            .await
            .expect("create timeout")
            .expect("created channel");
        shutdown.cancel();
        wait_run_ok(handle).await;

        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(server.url.clone(), identity_path.clone(), None),
            Arc::clone(&backend),
            shutdown.clone(),
        ));
        let second = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("second hello timeout")
            .expect("hello channel");
        match second {
            NodeMessage::Hello { computers, .. } => assert_eq!(
                computers,
                vec![ComputerReport {
                    computer_id,
                    state: ComputerState::Running,
                }]
            ),
            other => panic!("expected hello, got {other:?}"),
        }
        shutdown.cancel();
        wait_run_ok(handle).await;
    }

    #[tokio::test]
    async fn hello_after_node_restart_lists_crashed_computer() {
        let computer_id = ComputerId::new();
        let node_id = NodeId::new();
        let (hello_tx, mut hello_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let (created_tx, mut created_rx) = mpsc::unbounded_channel::<()>();
        let app = test_app(move |mut socket, index| {
            let hello_tx = hello_tx.clone();
            let created_tx = created_tx.clone();
            async move {
                let hello = recv_node(&mut socket).await;
                let _ = hello_tx.send(hello);
                send_control(
                    &mut socket,
                    ControlMessage::Welcome {
                        node_id,
                        secret: (index == 0).then(|| "node-secret".to_owned()),
                        heartbeat_secs: 60,
                        lease_secs: 120,
                    },
                )
                .await;
                if index == 0 {
                    send_control(
                        &mut socket,
                        ControlMessage::Command {
                            command_id: 1,
                            command: Command::CreateComputer {
                                computer_id,
                                spec: test_spec(),
                            },
                        },
                    )
                    .await;
                    loop {
                        match socket.recv().await {
                            Some(Ok(WsMessage::Text(text))) => {
                                if let Ok(NodeMessage::CommandResult {
                                    command_id: 1,
                                    result,
                                }) = serde_json::from_str::<NodeMessage>(text.as_str())
                                {
                                    assert_eq!(result, CommandOutcome::Ok);
                                    let _ = created_tx.send(());
                                    break;
                                }
                            }
                            Some(Ok(_)) => {}
                            Some(Err(_)) | None => return,
                        }
                    }
                }
                keep_alive(&mut socket).await;
            }
        });
        let server = serve(app).await;
        let identity_path = temp_identity_path("crashed-restart");
        let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
        let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
        let backend_dyn: Arc<dyn ComputeBackend> = backend.clone();

        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                identity_path.clone(),
                Some("join".to_owned()),
            ),
            Arc::clone(&backend_dyn),
            shutdown.clone(),
        ));
        let first = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("first hello timeout")
            .expect("hello channel");
        assert!(matches!(first, NodeMessage::Hello { .. }));
        tokio::time::timeout(Duration::from_secs(5), created_rx.recv())
            .await
            .expect("create timeout")
            .expect("created channel");
        shutdown.cancel();
        wait_run_ok(handle).await;

        let crashed = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        backend.crash(computer_id, "firecracker exited unexpectedly");
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(server.url.clone(), identity_path.clone(), None),
            Arc::clone(&backend_dyn),
            shutdown.clone(),
        ));
        let second = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("second hello timeout")
            .expect("hello channel");
        match second {
            NodeMessage::Hello { computers, .. } => assert_eq!(
                computers,
                vec![ComputerReport {
                    computer_id,
                    state: crashed,
                }]
            ),
            other => panic!("expected hello, got {other:?}"),
        }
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

    enum ControlAction {
        Send(ControlMessage),
        SendBinary(Vec<u8>),
        Drop,
    }

    struct ControlHandle {
        actions: mpsc::UnboundedSender<ControlAction>,
        messages: mpsc::UnboundedReceiver<NodeMessage>,
        binary: mpsc::UnboundedReceiver<Bytes>,
    }

    impl ControlHandle {
        fn send(&self, message: ControlMessage) {
            let _ = self.actions.send(ControlAction::Send(message));
        }

        fn send_binary(&self, tunnel_id: u64, payload: &[u8]) {
            let mut frame = Vec::with_capacity(8 + payload.len());
            frame.extend_from_slice(&tunnel_id.to_be_bytes());
            frame.extend_from_slice(payload);
            let _ = self.actions.send(ControlAction::SendBinary(frame));
        }

        fn drop_connection(&self) {
            let _ = self.actions.send(ControlAction::Drop);
        }

        async fn next_message(&mut self) -> NodeMessage {
            tokio::time::timeout(Duration::from_secs(10), self.messages.recv())
                .await
                .expect("node message timeout")
                .expect("node message channel")
        }

        async fn next_binary(&mut self) -> (u64, Vec<u8>) {
            let frame = tokio::time::timeout(Duration::from_secs(10), self.binary.recv())
                .await
                .expect("binary frame timeout")
                .expect("binary frame channel");
            let (id_bytes, payload) = frame
                .split_at_checked(8)
                .expect("binary frame has tunnel id");
            let mut id = [0u8; 8];
            id.copy_from_slice(id_bytes);
            (u64::from_be_bytes(id), payload.to_vec())
        }
    }

    async fn start_control_plane() -> (TestServer, ControlHandle) {
        let (action_tx, action_rx) = mpsc::unbounded_channel::<ControlAction>();
        let action_rx = Arc::new(StdMutex::new(Some(action_rx)));
        let (message_tx, message_rx) = mpsc::unbounded_channel::<NodeMessage>();
        let (binary_tx, binary_rx) = mpsc::unbounded_channel::<Bytes>();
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
                    keep_alive(&mut socket).await;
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
                                Some(ControlAction::Drop) | None => {
                                    let _ = socket.send(WsMessage::Close(None)).await;
                                    return;
                                }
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
                                    let _ = binary_tx.send(bytes);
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
            ControlHandle {
                actions: action_tx,
                messages: message_rx,
                binary: binary_rx,
            },
        )
    }

    fn serving_backend() -> Arc<FakeBackend> {
        let host = Arc::new(sf_guest::SessionHost::new());
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                let _ = sf_guest::serve(stream, host).await;
            });
        });
        Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
    }

    fn recording_backend() -> (Arc<FakeBackend>, mpsc::UnboundedReceiver<GuestRequest>) {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let request_tx = request_tx.clone();
            tokio::spawn(async move {
                let mut guest = GuestSide::new(stream);
                loop {
                    match guest.recv().await {
                        Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                            guest
                                .send(&GuestResponse::Hello {
                                    protocol_version: PROTOCOL_VERSION,
                                    agent_version: "test".to_owned(),
                                    goal_files: true,
                                })
                                .await
                                .expect("send hello");
                        }
                        Ok(Some(Incoming::Message(request))) => {
                            let _ = request_tx.send(request);
                        }
                        Ok(Some(Incoming::Data { .. })) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            });
        });
        (
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest)),
            request_rx,
        )
    }

    async fn create_running_computer(backend: &FakeBackend) -> ComputerId {
        let id = ComputerId::new();
        backend.create(id, test_spec()).await.expect("create");
        backend.start(id).await.expect("start");
        id
    }

    async fn create_computer_via_control(
        control: &mut ControlHandle,
        command_id: u64,
        computer_id: ComputerId,
    ) {
        control.send(ControlMessage::Command {
            command_id,
            command: Command::CreateComputer {
                computer_id,
                spec: test_spec(),
            },
        });
        loop {
            match control.next_message().await {
                NodeMessage::CommandResult {
                    command_id: id,
                    result,
                } if id == command_id => {
                    assert_eq!(result, CommandOutcome::Ok);
                    return;
                }
                _ => {}
            }
        }
    }

    fn spawn_node(
        server: &TestServer,
        backend: Arc<dyn ComputeBackend>,
        name: &str,
    ) -> (CancellationToken, JoinHandle<Result<(), LinkError>>) {
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(run(
            test_config(
                server.url.clone(),
                temp_identity_path(name),
                Some("join".to_owned()),
            ),
            backend,
            shutdown.clone(),
        ));
        (shutdown, handle)
    }

    async fn wait_for_output(
        control: &mut ControlHandle,
        tunnel_id: u64,
        output: &mut Vec<u8>,
        needle: &[u8],
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !output.windows(needle.len()).any(|window| window == needle) {
                let (id, payload) = control.next_binary().await;
                assert_eq!(id, tunnel_id);
                output.extend_from_slice(&payload);
            }
        })
        .await
        .expect("output timeout");
    }

    async fn wait_for_tunnel_closed(control: &mut ControlHandle, tunnel_id: u64) -> Option<String> {
        loop {
            match control.next_message().await {
                NodeMessage::TunnelClosed {
                    tunnel_id: id,
                    error,
                } if id == tunnel_id => return error,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn exec_tunnel_relays_output_and_exit() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-exec");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 1,
                computer_id,
                target: TunnelTarget::Exec {
                    argv: vec!["sh".into(), "-c".into(), "echo hi; exit 4".into()],
                    cwd: None,
                },
            });
            let mut exited = None;
            let mut closed = None;
            while exited.is_none() || closed.is_none() {
                match control.next_message().await {
                    NodeMessage::TunnelExited { tunnel_id: 1, code } => {
                        exited = Some(code);
                    }
                    NodeMessage::TunnelClosed {
                        tunnel_id: 1,
                        error,
                    } => {
                        closed = Some(error);
                    }
                    _ => {}
                }
            }
            assert_eq!(exited, Some(4));
            assert_eq!(closed, Some(None));
            let mut output = Vec::new();
            while let Ok(frame) = control.binary.try_recv() {
                let (id_bytes, payload) = frame.split_at_checked(8).expect("tunnel frame");
                let mut id = [0u8; 8];
                id.copy_from_slice(id_bytes);
                if u64::from_be_bytes(id) == 1 {
                    output.extend_from_slice(payload);
                }
            }
            assert_eq!(output, b"hi\n");
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn terminal_tunnel_echoes_input_and_survives_resize() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-terminal");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 2,
                computer_id,
                target: TunnelTarget::Terminal {
                    argv: vec!["cat".into()],
                    cols: 80,
                    rows: 24,
                },
            });
            control.send_binary(2, b"hello\n");
            let mut output = Vec::new();
            wait_for_output(&mut control, 2, &mut output, b"hello").await;
            control.send(ControlMessage::ResizeTunnel {
                tunnel_id: 2,
                cols: 120,
                rows: 40,
            });
            control.send_binary(2, b"world\n");
            wait_for_output(&mut control, 2, &mut output, b"world").await;
            assert!(
                !matches!(
                    control.messages.try_recv(),
                    Ok(NodeMessage::TunnelClosed { tunnel_id: 2, .. })
                        | Ok(NodeMessage::TunnelExited { tunnel_id: 2, .. })
                ),
                "resize must not close the terminal"
            );
            control.send(ControlMessage::CloseTunnel { tunnel_id: 2 });
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn port_tunnel_round_trips_bytes_and_closes_on_guest_eof() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind echo server");
            let port = listener.local_addr().expect("local addr").port();
            let echo = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 1024];
                loop {
                    let n = socket.read(&mut buf).await.expect("read");
                    if n == 0 {
                        break;
                    }
                    socket.write_all(&buf[..n]).await.expect("write");
                }
            });
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-port");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 3,
                computer_id,
                target: TunnelTarget::Port { port },
            });
            control.send_binary(3, b"ping");
            let mut output = Vec::new();
            wait_for_output(&mut control, 3, &mut output, b"ping").await;
            assert_eq!(output, b"ping");
            control.send_binary(3, b"");
            let closed = wait_for_tunnel_closed(&mut control, 3).await;
            assert_eq!(closed, None);
            echo.await.expect("echo server task");
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn close_tunnel_kills_running_process() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-close");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 4,
                computer_id,
                target: TunnelTarget::Exec {
                    argv: vec!["sh".into(), "-c".into(), "echo $$; exec sleep 60".into()],
                    cwd: None,
                },
            });
            let mut output = Vec::new();
            wait_for_output(&mut control, 4, &mut output, b"\n").await;
            let pid: u32 = String::from_utf8_lossy(&output)
                .trim()
                .parse()
                .expect("pid");
            assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
            control.send(ControlMessage::CloseTunnel { tunnel_id: 4 });
            tokio::time::timeout(Duration::from_secs(5), async {
                while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("process was not killed");
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn open_tunnel_for_missing_or_stopped_computer_returns_error() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let stopped_id = ComputerId::new();
            backend
                .create(stopped_id, test_spec())
                .await
                .expect("create stopped");
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-missing");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 5,
                computer_id: ComputerId::new(),
                target: TunnelTarget::Exec {
                    argv: vec!["true".into()],
                    cwd: None,
                },
            });
            let error = wait_for_tunnel_closed(&mut control, 5).await;
            assert!(error.is_some_and(|message| !message.is_empty()));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 6,
                computer_id: stopped_id,
                target: TunnelTarget::Exec {
                    argv: vec!["true".into()],
                    cwd: None,
                },
            });
            let error = wait_for_tunnel_closed(&mut control, 6).await;
            assert!(error.is_some_and(|message| !message.is_empty()));
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn two_tunnels_on_one_computer_do_not_mix_bytes() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-two");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            for tunnel_id in [7u64, 8u64] {
                control.send(ControlMessage::OpenTunnel {
                    tunnel_id,
                    computer_id,
                    target: TunnelTarget::Exec {
                        argv: vec!["cat".into()],
                        cwd: None,
                    },
                });
            }
            control.send_binary(7, b"alpha\n");
            control.send_binary(8, b"bravo\n");
            let mut output_7 = Vec::new();
            let mut output_8 = Vec::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !String::from_utf8_lossy(&output_7).contains("alpha")
                    || !String::from_utf8_lossy(&output_8).contains("bravo")
                {
                    let (id, payload) = control.next_binary().await;
                    match id {
                        7 => output_7.extend_from_slice(&payload),
                        8 => output_8.extend_from_slice(&payload),
                        other => panic!("unexpected tunnel id {other}"),
                    }
                }
            })
            .await
            .expect("tunnel output timeout");
            assert_eq!(output_7, b"alpha\n");
            assert_eq!(output_8, b"bravo\n");
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn tunnel_reading_pauses_above_window_and_resumes_on_ack() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-window");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 20,
                computer_id,
                target: TunnelTarget::Exec {
                    argv: vec!["sh".into(), "-c".into(), "head -c 4194304 /dev/zero".into()],
                    cwd: None,
                },
            });
            control.send(ControlMessage::TunnelAck {
                tunnel_id: 20,
                acked_bytes: 0,
            });
            let mut received: u64 = 0;
            tokio::time::timeout(Duration::from_secs(5), async {
                while received < crate::tunnels::TUNNEL_WINDOW_BYTES {
                    let (id, payload) = control.next_binary().await;
                    assert_eq!(id, 20);
                    received += payload.len() as u64;
                }
            })
            .await
            .expect("reaches the window");
            loop {
                match tokio::time::timeout(Duration::from_millis(300), control.binary.recv()).await
                {
                    Ok(Some(frame)) => {
                        let (id_bytes, payload) =
                            frame.split_at_checked(8).expect("tunnel frame has id");
                        let mut id = [0u8; 8];
                        id.copy_from_slice(id_bytes);
                        assert_eq!(u64::from_be_bytes(id), 20);
                        received += payload.len() as u64;
                    }
                    Ok(None) => panic!("binary channel closed"),
                    Err(_) => break,
                }
            }
            assert!(received >= crate::tunnels::TUNNEL_WINDOW_BYTES);
            assert!(
                received <= crate::tunnels::TUNNEL_WINDOW_BYTES + 64 * 1024,
                "node sent {received} bytes without an acknowledgement"
            );
            control.send(ControlMessage::TunnelAck {
                tunnel_id: 20,
                acked_bytes: received,
            });
            let (id, payload) = tokio::time::timeout(Duration::from_secs(2), control.next_binary())
                .await
                .expect("resumes after acknowledgement");
            assert_eq!(id, 20);
            assert!(!payload.is_empty());
            control.send(ControlMessage::CloseTunnel { tunnel_id: 20 });
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn tunnel_without_acknowledgements_falls_back_without_flow_control() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-legacy");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 21,
                computer_id,
                target: TunnelTarget::Exec {
                    argv: vec!["sh".into(), "-c".into(), "head -c 2097152 /dev/zero".into()],
                    cwd: None,
                },
            });
            let mut received: u64 = 0;
            while received < 2 * 1024 * 1024 {
                let (id, payload) = control.next_binary().await;
                assert_eq!(id, 21);
                received += payload.len() as u64;
            }
            assert_eq!(received, 2 * 1024 * 1024);
            control.send(ControlMessage::CloseTunnel { tunnel_id: 21 });
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn dropping_control_connection_kills_tunnel_processes() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "tunnel-drop");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            control.send(ControlMessage::OpenTunnel {
                tunnel_id: 9,
                computer_id,
                target: TunnelTarget::Exec {
                    argv: vec!["sh".into(), "-c".into(), "echo $$; exec sleep 60".into()],
                    cwd: None,
                },
            });
            let mut output = Vec::new();
            wait_for_output(&mut control, 9, &mut output, b"\n").await;
            let pid: u32 = String::from_utf8_lossy(&output)
                .trim()
                .parse()
                .expect("pid");
            assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
            control.drop_connection();
            tokio::time::timeout(Duration::from_secs(5), async {
                while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("process was not killed when the connection dropped");
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn start_session_reaches_guest_and_unknown_prompt_is_not_found() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (backend, mut requests) = recording_backend();
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "session-start");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            let session_id = SessionId::new();
            control.send(ControlMessage::Command {
                command_id: 1,
                command: Command::StartSession {
                    computer_id,
                    session_id,
                    agent: "opencode".to_owned(),
                    model: "openai/gpt".to_owned(),
                    gateway_url: "http://gateway".to_owned(),
                    gateway_token: "token".to_owned(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/workspace".to_owned(),
                    instructions: "node-link-instructions-188".to_owned(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: false,
                    next_local_seq: 0,
                },
            });
            loop {
                if let NodeMessage::CommandResult {
                    command_id: 1,
                    result,
                } = control.next_message().await
                {
                    assert_eq!(result, CommandOutcome::Ok);
                    break;
                }
            }
            let request = tokio::time::timeout(Duration::from_secs(5), requests.recv())
                .await
                .expect("request timeout")
                .expect("request channel");
            assert_eq!(
                request,
                GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".to_owned(),
                    model: "openai/gpt".to_owned(),
                    gateway_url: "http://gateway".to_owned(),
                    gateway_token: "token".to_owned(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/workspace".to_owned(),
                    instructions: "node-link-instructions-188".to_owned(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: false,
                    next_local_seq: 0,
                }
            );
            control.send(ControlMessage::Command {
                command_id: 2,
                command: Command::Prompt {
                    session_id: SessionId::new(),
                    run_id: RunId::new(),
                    text: "hello".to_owned(),
                },
            });
            loop {
                if let NodeMessage::CommandResult {
                    command_id: 2,
                    result,
                } = control.next_message().await
                {
                    match result {
                        CommandOutcome::Error { code, .. } => {
                            assert_eq!(code, ErrorCode::NotFound);
                        }
                        other => panic!("expected not found, got {other:?}"),
                    }
                    break;
                }
            }
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_events_are_forwarded_and_ack_reaches_guest() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
            let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
                let ack_tx = ack_tx.clone();
                tokio::spawn(async move {
                    let mut guest = GuestSide::new(stream);
                    loop {
                        match guest.recv().await {
                            Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                                guest
                                    .send(&GuestResponse::Hello {
                                        protocol_version: PROTOCOL_VERSION,
                                        agent_version: "test".to_owned(),
                                        goal_files: true,
                                    })
                                    .await
                                    .expect("send hello");
                            }
                            Ok(Some(Incoming::Message(GuestRequest::SessionStart {
                                session_id,
                                ..
                            }))) => {
                                let event: sf_core::session::NewSessionEvent =
                                    serde_json::from_value(serde_json::json!({
                                        "ts": "1970-01-01T00:00:00Z",
                                        "type": "run.started"
                                    }))
                                    .expect("event json");
                                guest
                                    .send(&GuestResponse::SessionEvents {
                                        session_id,
                                        first_local_seq: 3,
                                        events: vec![event],
                                        acp_agent: None,
                                    })
                                    .await
                                    .expect("send events");
                            }
                            Ok(Some(Incoming::Message(GuestRequest::EventsAck {
                                session_id,
                                local_seq,
                            }))) => {
                                let _ = ack_tx.send((session_id, local_seq));
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                });
            });
            let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
            let computer_id = create_running_computer(&backend).await;
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "session-events");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            let session_id = SessionId::new();
            control.send(ControlMessage::Command {
                command_id: 1,
                command: Command::StartSession {
                    computer_id,
                    session_id,
                    agent: "opencode".to_owned(),
                    model: "openai/gpt".to_owned(),
                    gateway_url: "http://gateway".to_owned(),
                    gateway_token: "token".to_owned(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/workspace".to_owned(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: false,
                    next_local_seq: 0,
                },
            });
            let mut saw_result = false;
            let mut events = None;
            while !saw_result || events.is_none() {
                match control.next_message().await {
                    NodeMessage::CommandResult {
                        command_id: 1,
                        result,
                    } => {
                        assert_eq!(result, CommandOutcome::Ok);
                        saw_result = true;
                    }
                    NodeMessage::SessionEvents {
                        session_id: id,
                        first_local_seq,
                        events: session_events,
                        ..
                    } => {
                        assert_eq!(id, session_id);
                        events = Some((first_local_seq, session_events));
                    }
                    _ => {}
                }
            }
            let (first_local_seq, session_events) = events.expect("session events");
            assert_eq!(first_local_seq, 3);
            assert_eq!(session_events.len(), 1);
            control.send(ControlMessage::EventsAck {
                session_id,
                local_seq: 3,
            });
            let ack = tokio::time::timeout(Duration::from_secs(5), ack_rx.recv())
                .await
                .expect("ack timeout")
                .expect("ack channel");
            assert_eq!(ack, (session_id, 3));
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    fn test_secret_rule(name: &str, host: &str, value: &str) -> SecretRule {
        SecretRule {
            name: name.to_owned(),
            hosts: vec![host.to_owned()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: value.to_owned(),
        }
    }

    async fn wait_for_secret_rule(computer_id: ComputerId, host: &str, present: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let found = crate::secrets::default_secret_store()
                    .matching_rule(computer_id, host)
                    .is_some();
                if found == present {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("secret rule state timeout");
    }

    #[tokio::test]
    async fn set_computer_secrets_replaces_rules_and_destroy_reports_final_uses() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = ComputerId::new();
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "secrets-destroy");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            create_computer_via_control(&mut control, 10, computer_id).await;
            control.send(ControlMessage::SetComputerSecrets {
                computer_id,
                rules: vec![test_secret_rule("first", "one.test", "value-one")],
            });
            wait_for_secret_rule(computer_id, "one.test", true).await;
            control.send(ControlMessage::SetComputerSecrets {
                computer_id,
                rules: vec![test_secret_rule("second", "two.test", "value-two")],
            });
            wait_for_secret_rule(computer_id, "one.test", false).await;
            wait_for_secret_rule(computer_id, "two.test", true).await;
            crate::secrets::default_secret_store().record_use(computer_id, "second", "two.test");
            control.send(ControlMessage::Command {
                command_id: 11,
                command: Command::DestroyComputer { computer_id },
            });
            let mut result = None;
            let mut uses = None;
            while result.is_none() || uses.is_none() {
                match control.next_message().await {
                    NodeMessage::CommandResult {
                        command_id: 11,
                        result: outcome,
                    } => result = Some(outcome),
                    NodeMessage::SecretsUsed {
                        computer_id: id,
                        uses: reported,
                    } if id == computer_id => uses = Some(reported),
                    _ => {}
                }
            }
            assert_eq!(result, Some(CommandOutcome::Ok));
            assert_eq!(
                uses,
                Some(vec![SecretUse {
                    name: "second".to_owned(),
                    host: "two.test".to_owned(),
                    count: 1,
                }])
            );
            assert!(
                crate::secrets::default_secret_store()
                    .rules(computer_id)
                    .is_empty()
            );
            assert!(!crate::secrets::default_secret_store().contains(computer_id));
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn set_computer_secrets_after_destroy_leaves_no_entry() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = ComputerId::new();
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "secrets-after-destroy");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            create_computer_via_control(&mut control, 10, computer_id).await;
            control.send(ControlMessage::Command {
                command_id: 11,
                command: Command::DestroyComputer { computer_id },
            });
            loop {
                if let NodeMessage::CommandResult {
                    command_id: 11,
                    result,
                } = control.next_message().await
                {
                    assert_eq!(result, CommandOutcome::Ok);
                    break;
                }
            }
            assert!(!crate::secrets::default_secret_store().contains(computer_id));
            control.send(ControlMessage::SetComputerSecrets {
                computer_id,
                rules: vec![test_secret_rule("late", "late.test", "late-value")],
            });
            control.send(ControlMessage::Command {
                command_id: 12,
                command: Command::StartComputer { computer_id },
            });
            loop {
                if let NodeMessage::CommandResult {
                    command_id: 12,
                    result,
                } = control.next_message().await
                {
                    assert!(matches!(result, CommandOutcome::Error { .. }));
                    break;
                }
            }
            assert!(!crate::secrets::default_secret_store().contains(computer_id));
            assert!(
                crate::secrets::default_secret_store()
                    .matching_rule(computer_id, "late.test")
                    .is_none()
            );
            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }

    async fn wait_command_and_state(
        control: &mut ControlHandle,
        command_id: u64,
        computer_id: ComputerId,
    ) -> (CommandOutcome, Option<ComputerState>) {
        let mut result = None;
        let mut state = None;
        while result.is_none() || state.is_none() {
            match control.next_message().await {
                NodeMessage::CommandResult {
                    command_id: id,
                    result: outcome,
                } if id == command_id => {
                    result = Some(outcome);
                    state = None;
                }
                NodeMessage::ComputerState(report)
                    if result.is_some() && report.computer_id == computer_id =>
                {
                    state = Some(report.state);
                }
                _ => {}
            }
        }
        (result.expect("result"), state)
    }

    #[tokio::test]
    async fn suspend_drops_secrets_and_accepts_rules_while_suspended() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let backend = serving_backend();
            let computer_id = ComputerId::new();
            let (server, mut control) = start_control_plane().await;
            let (shutdown, node) = spawn_node(&server, backend, "secrets-suspend");
            assert!(matches!(
                control.next_message().await,
                NodeMessage::Hello { .. }
            ));
            create_computer_via_control(&mut control, 10, computer_id).await;
            control.send(ControlMessage::SetComputerSecrets {
                computer_id,
                rules: vec![test_secret_rule("before", "bound.test", "bound-value")],
            });
            wait_for_secret_rule(computer_id, "bound.test", true).await;

            control.send(ControlMessage::Command {
                command_id: 11,
                command: Command::StopComputer {
                    computer_id,
                    mode: StopMode::Suspend,
                },
            });
            let (result, state) = wait_command_and_state(&mut control, 11, computer_id).await;
            assert_eq!(result, CommandOutcome::Ok);
            assert_eq!(state, Some(ComputerState::Suspended));
            wait_for_secret_rule(computer_id, "bound.test", false).await;
            assert!(!crate::secrets::default_secret_store().contains(computer_id));
            assert!(
                crate::egress::default_egress_policies()
                    .get(computer_id)
                    .is_some()
            );

            control.send(ControlMessage::SetComputerSecrets {
                computer_id,
                rules: vec![test_secret_rule(
                    "while-suspended",
                    "later.test",
                    "later-value",
                )],
            });
            wait_for_secret_rule(computer_id, "later.test", true).await;
            control.send(ControlMessage::Command {
                command_id: 12,
                command: Command::StartComputer { computer_id },
            });
            let (result, state) = wait_command_and_state(&mut control, 12, computer_id).await;
            assert_eq!(result, CommandOutcome::Ok);
            assert_eq!(state, Some(ComputerState::Running));
            assert!(
                crate::secrets::default_secret_store()
                    .matching_rule(computer_id, "later.test")
                    .is_some()
            );

            shutdown.cancel();
            wait_run_ok(node).await;
        })
        .await
        .expect("test timed out");
    }
}
