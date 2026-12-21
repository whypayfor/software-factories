//! WebSocket endpoint for the node link.

use std::{fmt::Write as _, time::Duration};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
    routing::get,
};
use futures::{SinkExt, StreamExt, stream::SplitSink};
use sf_core::ids::NodeId;
use sf_proto::{
    PROTOCOL_VERSION,
    node::{ControlMessage, NodeAuth, NodeMessage},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    hub::{LinkOutgoing, NodeEvents, NodeHub},
    registry::{NodeHello, NodeRegistry, sha256_bytes},
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds the router serving the node link endpoint.
pub fn router(hub: NodeHub) -> Router {
    Router::new()
        .route("/v1/node/connect", get(connect))
        .with_state(hub)
}

async fn connect(ws: WebSocketUpgrade, State(hub): State<NodeHub>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, hub))
}

async fn handle_socket(socket: WebSocket, hub: NodeHub) {
    let (mut sender, mut receiver) = socket.split();

    let first = tokio::time::timeout(HELLO_TIMEOUT, receiver.next()).await;
    let first_message = match first {
        Err(_) => {
            reject(&mut sender, "hello timeout").await;
            return;
        }
        Ok(None) | Ok(Some(Err(_))) => return,
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<NodeMessage>(text.as_str()) {
                Ok(message) => message,
                Err(_) => {
                    reject(&mut sender, "expected hello").await;
                    return;
                }
            }
        }
        Ok(Some(Ok(Message::Close(_)))) => return,
        Ok(Some(Ok(_))) => {
            reject(&mut sender, "expected hello").await;
            return;
        }
    };

    let (
        protocol_version,
        agent_version,
        auth,
        capabilities,
        capacity,
        labels,
        computers,
        goal_files,
    ) = match first_message {
        NodeMessage::Hello {
            protocol_version,
            agent_version,
            auth,
            capabilities,
            capacity,
            labels,
            computers,
            goal_files,
        } => (
            protocol_version,
            agent_version,
            auth,
            capabilities,
            capacity,
            labels,
            computers,
            goal_files,
        ),
        _ => {
            reject(&mut sender, "expected hello").await;
            return;
        }
    };
    if protocol_version != PROTOCOL_VERSION {
        reject(&mut sender, "unsupported protocol version").await;
        return;
    }

    let hello = NodeHello {
        agent_version,
        capabilities,
        capacity,
        labels,
    };
    let registry = hub.registry();
    let events = hub.events();
    let (record, secret) = match auth {
        NodeAuth::JoinToken { token } => {
            let personal = match registry.join_token_is_personal(&token).await {
                Ok(personal) => personal,
                Err(error) => {
                    warn!(error = %error, "failed to inspect node join token");
                    reject(&mut sender, "registration failed").await;
                    return;
                }
            };
            if personal {
                match registry.personal_nodes_enabled().await {
                    Ok(true) => {}
                    Ok(false) => {
                        reject(&mut sender, "personal nodes are disabled").await;
                        return;
                    }
                    Err(error) => {
                        warn!(error = %error, "failed to read personal nodes setting");
                        reject(&mut sender, "registration failed").await;
                        return;
                    }
                }
            }
            let secret = generate_secret();
            let secret_sha256 = sha256_bytes(&secret);
            match registry
                .redeem_join_token(&token, secret_sha256, &hello)
                .await
            {
                Ok(Some(record)) => {
                    events
                        .node_registered(record.node_id, record.pool_id, &record.agent_version)
                        .await;
                    (record, Some(secret))
                }
                Ok(None) => {
                    reject(&mut sender, "invalid credentials").await;
                    return;
                }
                Err(error) => {
                    warn!(error = %error, "failed to redeem node join token");
                    reject(&mut sender, "registration failed").await;
                    return;
                }
            }
        }
        NodeAuth::Credential { node_id, secret } => {
            let secret_sha256 = sha256_bytes(&secret);
            let record = match registry.authenticate(node_id, secret_sha256, &hello).await {
                Ok(Some(record)) => record,
                Ok(None) => {
                    reject(&mut sender, "invalid credentials").await;
                    return;
                }
                Err(error) => {
                    warn!(node_id = %node_id, error = %error, "failed to authenticate node");
                    reject(&mut sender, "registration failed").await;
                    return;
                }
            };
            if record.owner_user_id.is_some() {
                match registry.personal_nodes_enabled().await {
                    Ok(true) => {}
                    Ok(false) => {
                        reject(&mut sender, "personal nodes are disabled").await;
                        return;
                    }
                    Err(error) => {
                        warn!(node_id = %node_id, error = %error, "failed to read personal nodes setting");
                        reject(&mut sender, "registration failed").await;
                        return;
                    }
                }
            }
            (record, None)
        }
    };

    let node_id = record.node_id;
    let config = hub.config();
    let expected = events.computers_expected_on(node_id).await;
    let (connection_id, control_rx, cancel) = hub.connect(node_id);
    hub.set_goal_files(node_id, goal_files);
    let welcome = ControlMessage::Welcome {
        node_id,
        secret,
        heartbeat_secs: config.heartbeat_secs,
        lease_secs: config.lease_secs,
    };
    let welcome_text = match serde_json::to_string(&welcome) {
        Ok(text) => text,
        Err(error) => {
            warn!(node_id = %node_id, error = %error, "failed to serialize welcome");
            cleanup_connection(&hub, &registry, &events, node_id, connection_id, &cancel).await;
            return;
        }
    };
    if sender.send(Message::text(welcome_text)).await.is_err() {
        cleanup_connection(&hub, &registry, &events, node_id, connection_id, &cancel).await;
        return;
    }
    if let Err(error) = registry.set_online(node_id, true).await {
        warn!(node_id = %node_id, error = %error, "failed to mark node online");
    }
    events.node_connected(node_id).await;
    info!(node_id = %node_id, "node connected");

    let mut writer = tokio::spawn(run_writer(sender, control_rx, cancel.clone()));
    let reconcile_events = events.clone();
    tokio::spawn(async move {
        reconcile_events
            .reconcile_node(node_id, computers, expected)
            .await;
    });
    let lease = Duration::from_secs(u64::from(config.lease_secs));

    loop {
        let incoming = tokio::select! {
            _ = cancel.cancelled() => break,
            result = tokio::time::timeout(lease, receiver.next()) => result,
        };
        let message = match incoming {
            Err(_) => {
                info!(node_id = %node_id, "node connection lease expired");
                break;
            }
            Ok(None) => break,
            Ok(Some(Err(error))) => {
                debug!(node_id = %node_id, error = %error, "node connection read failed");
                break;
            }
            Ok(Some(Ok(message))) => message,
        };

        match message {
            Message::Text(text) => {
                let message = match serde_json::from_str::<NodeMessage>(text.as_str()) {
                    Ok(message) => message,
                    Err(error) => {
                        warn!(node_id = %node_id, error = %error, "invalid node message");
                        continue;
                    }
                };
                match message {
                    NodeMessage::Heartbeat { capacity } => {
                        if let Err(error) = registry.heartbeat(node_id, capacity).await {
                            warn!(node_id = %node_id, error = %error, "failed to record heartbeat");
                        }
                    }
                    NodeMessage::CommandResult { command_id, result } => {
                        hub.complete_command(node_id, connection_id, command_id, result);
                    }
                    NodeMessage::ComputerState(report) => {
                        events.computer_state(node_id, report).await;
                    }
                    NodeMessage::SessionEvents {
                        session_id,
                        first_local_seq,
                        events: session_events,
                        environment,
                    } => {
                        if let Some(local_seq) = events
                            .session_events_with_environment(
                                node_id,
                                session_id,
                                first_local_seq,
                                session_events,
                                environment,
                            )
                            .await
                        {
                            let ack = ControlMessage::EventsAck {
                                session_id,
                                local_seq,
                            };
                            if !hub.send_control(node_id, connection_id, ack).await {
                                break;
                            }
                        }
                    }
                    NodeMessage::SessionLive { session_id, event } => {
                        events.session_live(node_id, session_id, event).await;
                    }
                    NodeMessage::SessionFailed {
                        session_id,
                        message,
                    } => {
                        events.session_failed(node_id, session_id, message).await;
                    }
                    NodeMessage::SecretsUsed { computer_id, uses } => {
                        events.secrets_used(node_id, computer_id, uses).await;
                    }
                    NodeMessage::TunnelClosed { tunnel_id, error } => {
                        hub.tunnel_closed(node_id, connection_id, tunnel_id, error);
                    }
                    NodeMessage::TunnelExited { tunnel_id, code } => {
                        hub.tunnel_exited(node_id, connection_id, tunnel_id, code);
                    }
                    NodeMessage::Hello { .. } => {
                        debug!(node_id = %node_id, "ignoring hello after registration");
                    }
                }
            }
            Message::Binary(bytes) => {
                hub.tunnel_binary(node_id, connection_id, bytes.as_ref())
                    .await;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    cancel.cancel();
    let was_current = hub.disconnect(node_id, connection_id);
    if was_current {
        if let Err(error) = registry.set_online(node_id, false).await {
            warn!(node_id = %node_id, error = %error, "failed to mark node offline");
        }
        events.node_disconnected(node_id).await;
        events.node_offline(node_id).await;
        info!(node_id = %node_id, "node disconnected");
    }
    if tokio::time::timeout(Duration::from_secs(1), &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

async fn cleanup_connection(
    hub: &NodeHub,
    registry: &std::sync::Arc<dyn NodeRegistry>,
    events: &std::sync::Arc<dyn NodeEvents>,
    node_id: NodeId,
    connection_id: u64,
    cancel: &CancellationToken,
) {
    cancel.cancel();
    if hub.disconnect(node_id, connection_id) {
        if let Err(error) = registry.set_online(node_id, false).await {
            warn!(node_id = %node_id, error = %error, "failed to mark node offline");
        }
        events.node_offline(node_id).await;
    }
}

async fn run_writer(
    mut sender: SplitSink<WebSocket, Message>,
    mut rx: mpsc::Receiver<LinkOutgoing>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = sender.send(Message::Close(None)).await;
                break;
            }
            message = rx.recv() => {
                let Some(message) = message else {
                    let _ = sender.send(Message::Close(None)).await;
                    break;
                };
                match message {
                    LinkOutgoing::Message(message) => match serde_json::to_string(&message) {
                        Ok(text) => {
                            if sender.send(Message::text(text)).await.is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            warn!(error = %error, "failed to serialize control message");
                        }
                    },
                    LinkOutgoing::Binary(frame) => {
                        if sender.send(Message::Binary(frame.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

async fn reject(sender: &mut SplitSink<WebSocket, Message>, reason: &str) {
    let message = ControlMessage::Rejected {
        reason: reason.to_owned(),
    };
    if let Ok(text) = serde_json::to_string(&message) {
        let _ = sender.send(Message::text(text)).await;
    }
    let _ = sender.send(Message::Close(None)).await;
}

fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    let mut secret = String::with_capacity(64);
    for byte in bytes {
        write!(secret, "{byte:02x}").expect("writing to a string cannot fail");
    }
    secret
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        future::Future,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use futures::{SinkExt, StreamExt};
    use sf_core::{
        compute::{Arch, BackendCapabilities, ComputerState, IsolationLevel, StopMode},
        ids::{ComputerId, NodeId, PoolId, SessionId, UserId},
        session::{EventBody, NewSessionEvent},
    };
    use sf_proto::{
        PROTOCOL_VERSION,
        node::{
            Capacity, Command, CommandOutcome, ComputerReport, ControlMessage, ErrorCode, NodeAuth,
            NodeMessage,
        },
    };
    use time::OffsetDateTime;
    use tokio::net::TcpStream;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message as WsMessage};

    use super::router;
    use crate::nodes::{
        hub::{HubConfig, HubError, NodeEvents, NodeHub},
        registry::{MemoryNodeRegistry, NodeRegistry},
    };

    type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
    type RecordedSessionEvents = (NodeId, SessionId, u64, Vec<NewSessionEvent>);

    #[derive(Default)]
    struct RecordingEvents {
        computer_states: Mutex<Vec<(NodeId, ComputerReport)>>,
        session_events: Mutex<Vec<RecordedSessionEvents>>,
        session_failures: Mutex<Vec<(NodeId, SessionId, String)>>,
        offline: Mutex<Vec<NodeId>>,
        ack: Mutex<Option<u64>>,
    }

    impl RecordingEvents {
        fn set_ack(&self, ack: u64) {
            *self.ack.lock().expect("lock is not poisoned") = Some(ack);
        }

        fn offline_nodes(&self) -> Vec<NodeId> {
            self.offline.lock().expect("lock is not poisoned").clone()
        }

        fn recorded_computer_states(&self) -> Vec<(NodeId, ComputerReport)> {
            self.computer_states
                .lock()
                .expect("lock is not poisoned")
                .clone()
        }

        fn recorded_session_events(&self) -> Vec<RecordedSessionEvents> {
            self.session_events
                .lock()
                .expect("lock is not poisoned")
                .clone()
        }

        fn recorded_session_failures(&self) -> Vec<(NodeId, SessionId, String)> {
            self.session_failures
                .lock()
                .expect("lock is not poisoned")
                .clone()
        }
    }

    #[async_trait]
    impl NodeEvents for RecordingEvents {
        async fn computer_state(&self, node: NodeId, report: ComputerReport) {
            self.computer_states
                .lock()
                .expect("lock is not poisoned")
                .push((node, report));
        }

        async fn session_events(
            &self,
            node: NodeId,
            session: SessionId,
            first_local_seq: u64,
            events: Vec<NewSessionEvent>,
        ) -> Option<u64> {
            self.session_events
                .lock()
                .expect("lock is not poisoned")
                .push((node, session, first_local_seq, events));
            *self.ack.lock().expect("lock is not poisoned")
        }

        async fn session_live(&self, _node: NodeId, _session: SessionId, _event: NewSessionEvent) {}

        async fn session_failed(&self, node: NodeId, session: SessionId, message: String) {
            self.session_failures
                .lock()
                .expect("lock is not poisoned")
                .push((node, session, message));
        }

        async fn node_offline(&self, node: NodeId) {
            self.offline
                .lock()
                .expect("lock is not poisoned")
                .push(node);
        }
    }

    struct TestEnv {
        hub: NodeHub,
        registry: Arc<MemoryNodeRegistry>,
        events: Arc<RecordingEvents>,
        url: String,
    }

    async fn start_env(lease_secs: u32) -> TestEnv {
        let registry = Arc::new(MemoryNodeRegistry::default());
        let events = Arc::new(RecordingEvents::default());
        let hub = NodeHub::new(
            registry.clone(),
            events.clone(),
            HubConfig {
                heartbeat_secs: 1,
                lease_secs,
            },
        );
        let app = router(hub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener binds");
        let addr = listener.local_addr().expect("listener has an address");
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestEnv {
            hub,
            registry,
            events,
            url: format!("ws://{addr}/v1/node/connect"),
        }
    }

    fn capabilities() -> BackendCapabilities {
        BackendCapabilities {
            backend: "fake".into(),
            isolation: IsolationLevel::MicroVm,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: false,
            docker_in_guest: false,
        }
    }

    fn capacity(vcpus_free: u32) -> Capacity {
        Capacity {
            vcpus_total: 8,
            vcpus_free,
            memory_mib_total: 16384,
            memory_mib_free: 8192,
            disk_gib_total: 100,
            disk_gib_free: 80,
        }
    }

    fn hello(auth: NodeAuth, protocol_version: u32) -> NodeMessage {
        NodeMessage::Hello {
            protocol_version,
            agent_version: "0.1.0".into(),
            auth,
            capabilities: capabilities(),
            capacity: capacity(8),
            labels: BTreeMap::from([("region".to_owned(), "home".to_owned())]),
            computers: Vec::new(),
            goal_files: true,
        }
    }

    fn add_valid_token(env: &TestEnv) -> PoolId {
        let pool = PoolId::new();
        env.registry.add_join_token(
            "join-token",
            pool,
            OffsetDateTime::now_utc() + time::Duration::seconds(60),
        );
        pool
    }

    async fn connect(url: &str) -> Client {
        let (client, _response) = tokio_tungstenite::connect_async(url)
            .await
            .expect("websocket connects");
        client
    }

    async fn send_node(client: &mut Client, message: &NodeMessage) {
        let text = serde_json::to_string(message).expect("node message serializes");
        client
            .send(WsMessage::Text(text.into()))
            .await
            .expect("node message sends");
    }

    async fn recv_control(client: &mut Client) -> ControlMessage {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(2), client.next())
                .await
                .expect("control message arrives")
                .expect("websocket stays open")
                .expect("websocket message is valid");
            match message {
                WsMessage::Text(text) => {
                    return serde_json::from_str(text.as_str()).expect("control message is json");
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
    }

    async fn recv_rejected(client: &mut Client) -> String {
        match recv_control(client).await {
            ControlMessage::Rejected { reason } => reason,
            other => panic!("expected rejected, got {other:?}"),
        }
    }

    async fn expect_closed(client: &mut Client) {
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.next().await {
                    None | Some(Ok(WsMessage::Close(_))) | Some(Err(_)) => break,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await;
        assert!(result.is_ok(), "connection should close");
    }

    async fn join(env: &TestEnv, token: &str) -> (Client, NodeId, String) {
        let mut client = connect(&env.url).await;
        send_node(
            &mut client,
            &hello(
                NodeAuth::JoinToken {
                    token: token.to_owned(),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        match recv_control(&mut client).await {
            ControlMessage::Welcome {
                node_id,
                secret: Some(secret),
                ..
            } => (client, node_id, secret),
            other => panic!("expected welcome with secret, got {other:?}"),
        }
    }

    async fn wait_for<F>(mut condition: F)
    where
        F: FnMut() -> bool,
    {
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if condition() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(result.is_ok(), "condition was not met before timeout");
    }

    async fn wait_for_async<F, Fut>(mut condition: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if condition().await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(result.is_ok(), "condition was not met before timeout");
    }

    #[tokio::test]
    async fn join_with_valid_token_returns_welcome_and_lists_node_online() {
        let env = start_env(30).await;
        let pool = add_valid_token(&env);
        let (_client, node_id, secret) = join(&env, "join-token").await;
        assert_eq!(secret.len(), 64);
        assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));

        wait_for_async(|| async {
            env.registry
                .list()
                .await
                .expect("list succeeds")
                .iter()
                .any(|node| node.node_id == node_id && node.online)
        })
        .await;
        let nodes = env.registry.list().await.expect("list succeeds");
        assert_eq!(nodes.len(), 1);
        let node = &nodes[0];
        assert_eq!(node.node_id, node_id);
        assert_eq!(node.pool_id, pool);
        assert_eq!(node.agent_version, "0.1.0");
        assert_eq!(node.capabilities, capabilities());
        assert_eq!(node.capacity, capacity(8));
        assert_eq!(node.labels.get("region").map(String::as_str), Some("home"));
        assert!(env.hub.is_connected(node_id));
    }

    #[tokio::test]
    async fn join_token_cannot_be_used_twice() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (_first, node_id, _secret) = join(&env, "join-token").await;

        let mut second = connect(&env.url).await;
        send_node(
            &mut second,
            &hello(
                NodeAuth::JoinToken {
                    token: "join-token".into(),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        assert_eq!(recv_rejected(&mut second).await, "invalid credentials");
        expect_closed(&mut second).await;
        assert_eq!(env.registry.list().await.expect("list succeeds").len(), 1);
        assert!(env.hub.is_connected(node_id));
    }

    #[tokio::test]
    async fn expired_token_is_rejected() {
        let env = start_env(30).await;
        env.registry.add_join_token(
            "expired-token",
            PoolId::new(),
            OffsetDateTime::now_utc() - time::Duration::seconds(1),
        );
        let mut client = connect(&env.url).await;
        send_node(
            &mut client,
            &hello(
                NodeAuth::JoinToken {
                    token: "expired-token".into(),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        assert_eq!(recv_rejected(&mut client).await, "invalid credentials");
        expect_closed(&mut client).await;
        assert!(env.registry.list().await.expect("list succeeds").is_empty());
    }

    #[tokio::test]
    async fn reconnect_with_credential_works_and_returns_no_secret() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (first, node_id, secret) = join(&env, "join-token").await;
        drop(first);
        wait_for(|| env.events.offline_nodes().contains(&node_id)).await;

        let mut second = connect(&env.url).await;
        send_node(
            &mut second,
            &hello(
                NodeAuth::Credential {
                    node_id,
                    secret: secret.clone(),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        match recv_control(&mut second).await {
            ControlMessage::Welcome {
                node_id: welcomed,
                secret: None,
                ..
            } => assert_eq!(welcomed, node_id),
            other => panic!("expected welcome without secret, got {other:?}"),
        }
        wait_for_async(|| async {
            env.registry
                .list()
                .await
                .expect("list succeeds")
                .iter()
                .any(|node| node.node_id == node_id && node.online)
        })
        .await;
        assert_eq!(env.registry.list().await.expect("list succeeds").len(), 1);
    }

    #[tokio::test]
    async fn wrong_secret_is_rejected() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (_client, node_id, _secret) = join(&env, "join-token").await;

        let mut wrong = connect(&env.url).await;
        send_node(
            &mut wrong,
            &hello(
                NodeAuth::Credential {
                    node_id,
                    secret: "00".repeat(32),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        assert_eq!(recv_rejected(&mut wrong).await, "invalid credentials");
        expect_closed(&mut wrong).await;
        assert!(env.hub.is_connected(node_id));
    }

    #[tokio::test]
    async fn personal_node_is_refused_when_disabled() {
        let env = start_env(30).await;
        let pool = PoolId::new();
        let owner = UserId::new();
        env.registry.add_personal_join_token(
            "personal-token",
            pool,
            owner,
            OffsetDateTime::now_utc() + time::Duration::seconds(60),
        );
        env.registry.set_personal_nodes_enabled(false);
        let mut rejected = connect(&env.url).await;
        send_node(
            &mut rejected,
            &hello(
                NodeAuth::JoinToken {
                    token: "personal-token".into(),
                },
                PROTOCOL_VERSION,
            ),
        )
        .await;
        assert_eq!(
            recv_rejected(&mut rejected).await,
            "personal nodes are disabled"
        );
        expect_closed(&mut rejected).await;
        assert!(env.registry.list().await.expect("list succeeds").is_empty());

        env.registry.set_personal_nodes_enabled(true);
        let (first, node_id, secret) = join(&env, "personal-token").await;
        let nodes = env.registry.list().await.expect("list succeeds");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].owner_user_id, Some(owner));
        assert_eq!(nodes[0].pool_id, pool);
        drop(first);
        wait_for(|| env.events.offline_nodes().contains(&node_id)).await;

        env.registry.set_personal_nodes_enabled(false);
        let mut credential = connect(&env.url).await;
        send_node(
            &mut credential,
            &hello(NodeAuth::Credential { node_id, secret }, PROTOCOL_VERSION),
        )
        .await;
        assert_eq!(
            recv_rejected(&mut credential).await,
            "personal nodes are disabled"
        );
        expect_closed(&mut credential).await;
    }

    #[tokio::test]
    async fn wrong_protocol_version_is_rejected() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let mut client = connect(&env.url).await;
        send_node(
            &mut client,
            &hello(
                NodeAuth::JoinToken {
                    token: "join-token".into(),
                },
                PROTOCOL_VERSION + 1,
            ),
        )
        .await;
        assert!(!recv_rejected(&mut client).await.is_empty());
        expect_closed(&mut client).await;
        assert!(env.registry.list().await.expect("list succeeds").is_empty());
    }

    #[tokio::test]
    async fn send_command_round_trips_command_results() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;

        let command = Command::StopComputer {
            computer_id: ComputerId::new(),
            mode: StopMode::Suspend,
        };
        let hub = env.hub.clone();
        let first_command = command.clone();
        let task = tokio::spawn(async move {
            hub.send_command(node_id, first_command, Duration::from_secs(2))
                .await
        });
        let (first_id, received) = match recv_control(&mut client).await {
            ControlMessage::Command {
                command_id,
                command,
            } => (command_id, command),
            other => panic!("expected command, got {other:?}"),
        };
        assert_eq!(received, command);
        let first_outcome = CommandOutcome::Ok;
        send_node(
            &mut client,
            &NodeMessage::CommandResult {
                command_id: first_id,
                result: first_outcome.clone(),
            },
        )
        .await;
        assert_eq!(
            task.await
                .expect("task completes")
                .expect("command succeeds"),
            first_outcome
        );

        let second_command = Command::CancelRun {
            session_id: SessionId::new(),
        };
        let hub = env.hub.clone();
        let command_to_send = second_command.clone();
        let task = tokio::spawn(async move {
            hub.send_command(node_id, command_to_send, Duration::from_secs(2))
                .await
        });
        let (second_id, received) = match recv_control(&mut client).await {
            ControlMessage::Command {
                command_id,
                command,
            } => (command_id, command),
            other => panic!("expected command, got {other:?}"),
        };
        assert_eq!(second_id, first_id + 1);
        assert_eq!(received, second_command);
        let second_outcome = CommandOutcome::Error {
            code: ErrorCode::NotFound,
            message: "missing".into(),
        };
        send_node(
            &mut client,
            &NodeMessage::CommandResult {
                command_id: second_id,
                result: second_outcome.clone(),
            },
        )
        .await;
        assert_eq!(
            task.await
                .expect("task completes")
                .expect("command succeeds"),
            second_outcome
        );
    }

    #[tokio::test]
    async fn send_command_to_unknown_node_is_not_connected() {
        let env = start_env(30).await;
        let result = env
            .hub
            .send_command(
                NodeId::new(),
                Command::CancelRun {
                    session_id: SessionId::new(),
                },
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(result, Err(HubError::NotConnected));
    }

    #[tokio::test]
    async fn command_without_reply_times_out() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let command = Command::CancelRun {
            session_id: SessionId::new(),
        };
        let result = env
            .hub
            .send_command(node_id, command.clone(), Duration::from_millis(100))
            .await;
        assert_eq!(result, Err(HubError::Timeout));
        match recv_control(&mut client).await {
            ControlMessage::Command { command: sent, .. } => assert_eq!(sent, command),
            other => panic!("expected command, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dropping_socket_while_command_pending_disconnects_and_marks_offline() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let hub = env.hub.clone();
        let task = tokio::spawn(async move {
            hub.send_command(
                node_id,
                Command::CancelRun {
                    session_id: SessionId::new(),
                },
                Duration::from_secs(5),
            )
            .await
        });
        let _command = recv_control(&mut client).await;
        drop(client);

        assert_eq!(
            task.await.expect("task completes"),
            Err(HubError::Disconnected)
        );
        wait_for_async(|| async { !env.hub.is_connected(node_id) }).await;
        wait_for_async(|| async {
            env.registry
                .list()
                .await
                .expect("list succeeds")
                .iter()
                .any(|node| node.node_id == node_id && !node.online)
        })
        .await;
        wait_for(|| env.events.offline_nodes().contains(&node_id)).await;
    }

    #[tokio::test]
    async fn heartbeat_updates_capacity_in_registry() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let updated = Capacity {
            vcpus_free: 3,
            ..capacity(8)
        };
        send_node(&mut client, &NodeMessage::Heartbeat { capacity: updated }).await;
        wait_for_async(|| async {
            env.registry
                .list()
                .await
                .expect("list succeeds")
                .iter()
                .any(|node| {
                    node.node_id == node_id
                        && node.capacity == updated
                        && node.last_heartbeat_at.is_some()
                })
        })
        .await;
    }

    #[tokio::test]
    async fn session_events_reach_handler_and_ack_is_sent() {
        let env = start_env(30).await;
        add_valid_token(&env);
        env.events.set_ack(42);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let session_id = SessionId::new();
        let events = vec![NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::RunStarted,
        }];
        send_node(
            &mut client,
            &NodeMessage::SessionEvents {
                session_id,
                first_local_seq: 1,
                events: events.clone(),
                environment: None,
            },
        )
        .await;
        match recv_control(&mut client).await {
            ControlMessage::EventsAck {
                session_id: acked,
                local_seq,
            } => {
                assert_eq!(acked, session_id);
                assert_eq!(local_seq, 42);
            }
            other => panic!("expected events ack, got {other:?}"),
        }
        let recorded = env.events.recorded_session_events();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, node_id);
        assert_eq!(recorded[0].1, session_id);
        assert_eq!(recorded[0].2, 1);
        assert_eq!(recorded[0].3, events);
    }

    #[tokio::test]
    async fn session_failed_reaches_handler() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let session_id = SessionId::new();
        send_node(
            &mut client,
            &NodeMessage::SessionFailed {
                session_id,
                message: "failed to spawn agent".to_owned(),
            },
        )
        .await;
        wait_for(|| !env.events.recorded_session_failures().is_empty()).await;
        assert_eq!(
            env.events.recorded_session_failures(),
            vec![(node_id, session_id, "failed to spawn agent".to_owned())]
        );
    }

    #[tokio::test]
    async fn computer_state_reaches_handler() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        let report = ComputerReport {
            computer_id: ComputerId::new(),
            state: ComputerState::Running,
        };
        send_node(&mut client, &NodeMessage::ComputerState(report.clone())).await;
        wait_for(|| !env.events.recorded_computer_states().is_empty()).await;
        assert_eq!(
            env.events.recorded_computer_states(),
            vec![(node_id, report)]
        );
    }

    #[tokio::test]
    async fn silence_longer_than_lease_closes_connection() {
        let env = start_env(1).await;
        add_valid_token(&env);
        let (mut client, node_id, _secret) = join(&env, "join-token").await;
        expect_closed(&mut client).await;
        wait_for_async(|| async { !env.hub.is_connected(node_id) }).await;
        wait_for(|| env.events.offline_nodes().contains(&node_id)).await;
    }

    #[tokio::test]
    async fn second_connection_for_same_node_replaces_first() {
        let env = start_env(30).await;
        add_valid_token(&env);
        let (mut first, node_id, secret) = join(&env, "join-token").await;
        let hub = env.hub.clone();
        let task = tokio::spawn(async move {
            hub.send_command(
                node_id,
                Command::CancelRun {
                    session_id: SessionId::new(),
                },
                Duration::from_secs(5),
            )
            .await
        });
        let _command = recv_control(&mut first).await;

        let mut second = connect(&env.url).await;
        send_node(
            &mut second,
            &hello(NodeAuth::Credential { node_id, secret }, PROTOCOL_VERSION),
        )
        .await;
        match recv_control(&mut second).await {
            ControlMessage::Welcome {
                node_id: welcomed,
                secret: None,
                ..
            } => assert_eq!(welcomed, node_id),
            other => panic!("expected welcome without secret, got {other:?}"),
        }
        assert_eq!(
            task.await.expect("task completes"),
            Err(HubError::Disconnected)
        );
        expect_closed(&mut first).await;
        wait_for_async(|| async {
            env.registry
                .list()
                .await
                .expect("list succeeds")
                .iter()
                .any(|node| node.node_id == node_id && node.online)
        })
        .await;
        assert!(env.hub.is_connected(node_id));
    }
}
