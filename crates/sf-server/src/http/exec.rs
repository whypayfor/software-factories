//! WebSocket endpoint for exec and terminal access to computers.

use std::time::Duration;

use axum::{
    extract::{
        Path, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, header},
    response::Response,
};
use futures::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde::Deserialize;
use sf_core::{authz::Permission, compute::ComputerState, ids::ComputerId};
use sf_db::{AuditAction, AuditActor, AuditContext, ComputerRow};
use sf_proto::node::TunnelTarget;

use super::{
    AppState,
    auth::{Authenticated, RequestMeta, bearer_token},
    error::ApiError,
};
use crate::nodes::{HubError, TunnelEvent};

const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const UNAUTHORIZED_CLOSE: u16 = 4401;
const FORBIDDEN_CLOSE: u16 = 4403;
const NOT_FOUND_CLOSE: u16 = 4404;
const UNAVAILABLE_CLOSE: u16 = 4409;
const INTERNAL_CLOSE: u16 = 1011;
const MAX_CLOSE_REASON_BYTES: usize = 123;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Auth {
        token: String,
    },
    Start {
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        tty: Option<TtySize>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
}

#[derive(Deserialize)]
struct TtySize {
    cols: u16,
    rows: u16,
}

struct StartRequest {
    argv: Vec<String>,
    cwd: Option<String>,
    tty: Option<TtySize>,
}

/// Upgrades to a WebSocket that runs a process inside a computer.
pub(super) async fn exec(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    meta: RequestMeta,
    headers: HeaderMap,
) -> Response {
    let header_token = if headers.contains_key(header::AUTHORIZATION) {
        Some(bearer_token(&headers).map(str::to_owned))
    } else {
        None
    };
    ws.on_upgrade(move |socket| handle_socket(socket, state, raw_id, header_token, meta))
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    raw_id: String,
    header_token: Option<Result<String, ApiError>>,
    meta: RequestMeta,
) {
    let (mut sender, mut receiver) = socket.split();

    let auth = match authenticate(&state, &mut receiver, header_token).await {
        Ok(auth) => auth,
        Err(code) => {
            close_with_code(&mut sender, code).await;
            return;
        }
    };

    let computer = match load_computer(&state, &auth.context, &raw_id).await {
        Ok(computer) => computer,
        Err(code) => {
            close_with_code(&mut sender, code).await;
            return;
        }
    };
    let audit_context = AuditContext {
        credential: auth.credential,
        client_ip: meta.ip.clone(),
        user_agent: meta.user_agent.clone(),
        session_id: None,
        computer_id: Some(computer.id),
    };
    if !auth
        .context
        .can(Permission::ComputersAttach, Some(computer.project_id))
    {
        let _ = crate::audit::record_denied(
            &state.audit,
            Some(computer.org_id),
            AuditActor::from_principal(auth.context.principal),
            AuditAction::ComputerExecOpened,
            &computer.id.to_string(),
            &audit_context,
            "computers.attach",
        )
        .await;
        close_with_code(&mut sender, FORBIDDEN_CLOSE).await;
        return;
    }
    if let Some(node) = computer.node_id
        && !state.hub.is_connected(node)
    {
        close_unavailable(&mut sender, crate::control::NODE_OFFLINE_REASON).await;
        return;
    }
    if computer.state != ComputerState::Running
        && let Err(error) = state
            .orchestrator
            .ensure_running(computer.id, crate::control::WakeTrigger::Tunnel)
            .await
    {
        let reason = match error {
            crate::control::OrchestratorError::NodeOffline
            | crate::control::OrchestratorError::Hub(HubError::NotConnected)
            | crate::control::OrchestratorError::Hub(HubError::Disconnected) => {
                crate::control::NODE_OFFLINE_REASON
            }
            crate::control::OrchestratorError::ResumeTimeout => {
                "timed out waiting for computer to resume"
            }
            _ => "computer is not running",
        };
        close_unavailable(&mut sender, reason).await;
        return;
    }
    let Some(node) = computer.node_id else {
        close_unavailable(&mut sender, "computer has no node").await;
        return;
    };
    if !state.hub.is_connected(node) {
        close_unavailable(&mut sender, crate::control::NODE_OFFLINE_REASON).await;
        return;
    }

    let start = match wait_for_start(&mut sender, &mut receiver).await {
        Ok(start) => start,
        Err(()) => return,
    };
    let is_terminal = start.tty.is_some();
    let argv_detail = truncate_argv(&start.argv);
    let target = match start.tty {
        Some(tty) => TunnelTarget::Terminal {
            argv: start.argv,
            cols: tty.cols,
            rows: tty.rows,
        },
        None => TunnelTarget::Exec {
            argv: start.argv,
            cwd: start.cwd,
        },
    };
    let mut tunnel = match state.hub.open_tunnel(node, computer.id, target).await {
        Ok(tunnel) => tunnel,
        Err(HubError::NotConnected | HubError::Disconnected) => {
            close_unavailable(&mut sender, crate::control::NODE_OFFLINE_REASON).await;
            return;
        }
        Err(error) => {
            let _ = crate::audit::record_failed(
                &state.audit,
                Some(computer.org_id),
                AuditActor::from_principal(auth.context.principal),
                if is_terminal {
                    AuditAction::ComputerTerminalOpened
                } else {
                    AuditAction::ComputerExecOpened
                },
                &computer.id.to_string(),
                &audit_context,
                "tunnel_failed",
            )
            .await;
            send_error(&mut sender, &error.to_string()).await;
            close_socket(&mut sender).await;
            return;
        }
    };
    if let Err(error) = state.computers.touch_activity(computer.id).await {
        tracing::warn!(
            computer_id = %computer.id,
            error = %error,
            "failed to record exec tunnel activity"
        );
    }
    let action = if is_terminal {
        AuditAction::ComputerTerminalOpened
    } else {
        AuditAction::ComputerExecOpened
    };
    if let Err(error) = crate::audit::record_now(
        &state.audit,
        Some(computer.org_id),
        AuditActor::from_principal(auth.context.principal),
        action,
        &computer.id.to_string(),
        serde_json::json!({"argv": argv_detail}),
        &audit_context,
    )
    .await
    {
        tracing::warn!(computer_id = %computer.id, error = %error, "failed to record exec audit event");
    }
    let handle = tunnel.handle();
    let send_timeout = state.hub.client_send_timeout();
    let mut delivered: u64 = 0;
    let mut close_reason: Option<String> = None;

    loop {
        tokio::select! {
            event = tunnel.recv() => {
                match event {
                    Some(TunnelEvent::Data(data)) => {
                        let len = data.len() as u64;
                        match tokio::time::timeout(
                            send_timeout,
                            sender.send(Message::Binary(data.into())),
                        )
                        .await
                        {
                            Ok(Ok(())) => {
                                delivered = delivered.saturating_add(len);
                                let _ = handle.ack(delivered).await;
                            }
                            Ok(Err(_)) => break,
                            Err(_) => {
                                handle.fail("client is not reading").await;
                                let _ = tokio::time::timeout(
                                    send_timeout,
                                    send_error(&mut sender, "client is not reading"),
                                )
                                .await;
                                close_reason = Some("client is not reading".to_owned());
                                break;
                            }
                        }
                    }
                    Some(TunnelEvent::Exited { code }) => {
                        let _ = tokio::time::timeout(
                            send_timeout,
                            send_exit(&mut sender, Some(code)),
                        )
                        .await;
                        break;
                    }
                    Some(TunnelEvent::Closed { error }) => {
                        match error {
                            Some(message) => {
                                let _ = tokio::time::timeout(
                                    send_timeout,
                                    send_error(&mut sender, &message),
                                )
                                .await;
                                close_reason = Some(message);
                            }
                            None => {
                                let _ = tokio::time::timeout(
                                    send_timeout,
                                    send_exit(&mut sender, None),
                                )
                                .await;
                            }
                        }
                        break;
                    }
                    None => {
                        let _ = tokio::time::timeout(
                            send_timeout,
                            send_error(&mut sender, "tunnel closed"),
                        )
                        .await;
                        close_reason = Some("tunnel closed".to_owned());
                        break;
                    }
                }
            }
            message = receiver.next() => {
                match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Err(error) = handle.send(bytes.to_vec()).await {
                            let message = error.to_string();
                            send_error(&mut sender, &message).await;
                            close_reason = Some(message);
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientMessage>(text.as_str()) {
                            Ok(ClientMessage::Resize { cols, rows }) => {
                                if is_terminal
                                    && let Err(error) = handle.resize(cols, rows).await
                                {
                                    let message = error.to_string();
                                    send_error(&mut sender, &message).await;
                                    close_reason = Some(message);
                                    break;
                                }
                            }
                            Ok(_) => {
                                send_error(&mut sender, "expected resize message").await;
                                close_reason = Some("expected resize message".to_owned());
                                break;
                            }
                            Err(_) => {
                                send_error(&mut sender, "invalid message").await;
                                close_reason = Some("invalid message".to_owned());
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }

    handle.close().await;
    if let Err(error) = state.computers.touch_activity(computer.id).await {
        tracing::warn!(
            computer_id = %computer.id,
            error = %error,
            "failed to record exec tunnel close activity"
        );
    }
    if let Some(reason) = close_reason {
        let _ =
            tokio::time::timeout(send_timeout, send_close_with_reason(&mut sender, &reason)).await;
    } else {
        let _ = tokio::time::timeout(send_timeout, sender.send(Message::Close(None))).await;
    }
}

async fn authenticate(
    state: &AppState,
    receiver: &mut SplitStream<WebSocket>,
    header_token: Option<Result<String, ApiError>>,
) -> Result<Authenticated, u16> {
    match header_token {
        Some(Ok(token)) => authenticate_token(state, &token).await,
        Some(Err(_)) => Err(UNAUTHORIZED_CLOSE),
        None => {
            let text = match tokio::time::timeout(AUTH_TIMEOUT, next_text(receiver)).await {
                Ok(Some(text)) => text,
                _ => return Err(UNAUTHORIZED_CLOSE),
            };
            let message: ClientMessage =
                serde_json::from_str(&text).map_err(|_| UNAUTHORIZED_CLOSE)?;
            match message {
                ClientMessage::Auth { token } => authenticate_token(state, &token).await,
                _ => Err(UNAUTHORIZED_CLOSE),
            }
        }
    }
}

async fn authenticate_token(state: &AppState, token: &str) -> Result<Authenticated, u16> {
    match state.authenticator.authenticate(token).await {
        Ok(Some(authenticated)) => Ok(authenticated),
        Ok(None) => Err(UNAUTHORIZED_CLOSE),
        Err(error) => {
            tracing::error!(error = %error, "failed to authenticate exec websocket");
            Err(INTERNAL_CLOSE)
        }
    }
}

async fn load_computer(
    state: &AppState,
    auth: &sf_core::authz::AuthContext,
    raw_id: &str,
) -> Result<ComputerRow, u16> {
    let Ok(id) = raw_id.parse::<ComputerId>() else {
        return Err(NOT_FOUND_CLOSE);
    };
    let row = match state.computers.get(id).await {
        Ok(Some(row)) => row,
        Ok(None) => return Err(NOT_FOUND_CLOSE),
        Err(error) => {
            tracing::error!(error = %error, "failed to load computer for exec");
            return Err(INTERNAL_CLOSE);
        }
    };
    if Some(row.org_id) != auth.org {
        return Err(NOT_FOUND_CLOSE);
    }
    Ok(row)
}

async fn next_text(receiver: &mut SplitStream<WebSocket>) -> Option<String> {
    loop {
        match receiver.next().await {
            Some(Ok(Message::Text(text))) => return Some(text.to_string()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => return None,
        }
    }
}

async fn wait_for_start(
    sender: &mut SplitSink<WebSocket, Message>,
    receiver: &mut SplitStream<WebSocket>,
) -> Result<StartRequest, ()> {
    loop {
        match receiver.next().await {
            Some(Ok(Message::Text(text))) => {
                return match serde_json::from_str::<ClientMessage>(text.as_str()) {
                    Ok(ClientMessage::Start { argv, cwd, tty }) if !argv.is_empty() => {
                        Ok(StartRequest { argv, cwd, tty })
                    }
                    Ok(ClientMessage::Start { .. }) => {
                        send_error(sender, "argv must not be empty").await;
                        close_socket(sender).await;
                        Err(())
                    }
                    _ => {
                        send_error(sender, "expected start message").await;
                        close_socket(sender).await;
                        Err(())
                    }
                };
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Binary(_))) => {
                send_error(sender, "expected start message").await;
                close_socket(sender).await;
                return Err(());
            }
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Err(()),
        }
    }
}

async fn send_exit(sender: &mut SplitSink<WebSocket, Message>, code: Option<i32>) {
    let text = serde_json::json!({"type": "exit", "code": code}).to_string();
    let _ = sender.send(Message::text(text)).await;
}

async fn send_error(sender: &mut SplitSink<WebSocket, Message>, message: &str) {
    let text = serde_json::json!({"type": "error", "message": message}).to_string();
    let _ = sender.send(Message::text(text)).await;
}

async fn close_socket(sender: &mut SplitSink<WebSocket, Message>) {
    let _ = sender.send(Message::Close(None)).await;
}

async fn send_close_with_reason(sender: &mut SplitSink<WebSocket, Message>, reason: &str) {
    let reason = truncate_close_reason(reason);
    let _ = sender
        .send(Message::Close(Some(CloseFrame {
            code: INTERNAL_CLOSE,
            reason: reason.into(),
        })))
        .await;
}

fn truncate_close_reason(reason: &str) -> String {
    let mut end = reason.len().min(MAX_CLOSE_REASON_BYTES);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_owned()
}

async fn close_with_code(sender: &mut SplitSink<WebSocket, Message>, code: u16) {
    let _ = sender
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        })))
        .await;
}

async fn close_unavailable(sender: &mut SplitSink<WebSocket, Message>, reason: &str) {
    let _ = sender
        .send(Message::Close(Some(CloseFrame {
            code: UNAVAILABLE_CLOSE,
            reason: reason.into(),
        })))
        .await;
}

fn truncate_argv(argv: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for arg in argv {
        let truncated: String = arg.chars().take(200).collect();
        result.push(truncated);
        let detail = serde_json::json!({"argv": result});
        let len = serde_json::to_vec(&detail).map_or(usize::MAX, |bytes| bytes.len());
        if len > 2048 {
            result.pop();
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use axum::http::{StatusCode, header};
    use serde_json::{Value, json};
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::ComputerState,
        ids::{ComputerId, NodeId},
    };
    use sf_proto::node::{Command, CommandOutcome};
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream,
        tungstenite::{Message as WsMessage, client::IntoClientRequest},
    };

    use super::*;
    use crate::{
        control::test_support::{
            IdentityFile, RunningNode, WAIT_TIMEOUT, spawn_node, test_spec, wait_until,
        },
        http::test_support::{RouteEnv, send_json, test_env},
        nodes::{NodeRegistry, router as node_router},
    };

    type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    struct TestNodeEnv {
        env: RouteEnv,
        node: Option<RunningNode>,
        backend: Arc<FakeBackend>,
        _identity: IdentityFile,
        servers: Vec<JoinHandle<()>>,
        api_addr: SocketAddr,
        node_id: NodeId,
    }

    impl Drop for TestNodeEnv {
        fn drop(&mut self) {
            for server in &self.servers {
                server.abort();
            }
        }
    }

    impl TestNodeEnv {
        async fn start() -> Option<Self> {
            Self::start_with_client_timeout(None).await
        }

        async fn start_with_client_timeout(client_send_timeout: Option<Duration>) -> Option<Self> {
            let mut env = test_env().await?;
            if let Some(timeout) = client_send_timeout {
                env.state.hub.set_client_send_timeout(timeout);
            }
            let pool = env
                .state
                .pools
                .create_pool(None, "default")
                .await
                .expect("creates pool");
            let join_token = env
                .state
                .pools
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let hub = env.state.hub.clone();

            let node_app = node_router(hub.clone());
            let node_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds node listener");
            let node_addr = node_listener.local_addr().expect("node address");
            let node_server = tokio::spawn(async move {
                let _ = axum::serve(node_listener, node_app).await;
            });

            let api_app = crate::http::router(env.state.clone());
            let api_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds api listener");
            let api_addr = api_listener.local_addr().expect("api address");
            let api_server = tokio::spawn(async move {
                let _ = axum::serve(api_listener, api_app).await;
            });

            let host = Arc::new(sf_guest::SessionHost::new());
            let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _ = sf_guest::serve(stream, host).await;
                });
            });
            let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
            let identity = IdentityFile::new("exec-ws");
            let node = spawn_node(
                format!("ws://{node_addr}/v1/node/connect"),
                &identity,
                Some(join_token),
                Arc::clone(&backend),
            );

            wait_until(
                || async {
                    env.state
                        .pools
                        .list()
                        .await
                        .expect("lists nodes")
                        .iter()
                        .any(|node| node.online && hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            let node_id = env
                .state
                .pools
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| node.online && hub.is_connected(node.node_id))
                .expect("online node")
                .node_id;

            Some(Self {
                env,
                node: Some(node),
                backend,
                _identity: identity,
                servers: vec![node_server, api_server],
                api_addr,
                node_id,
            })
        }

        async fn create_running_computer(&self) -> ComputerId {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&self.env.owner_key),
                Some(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            let id: ComputerId = created["id"]
                .as_str()
                .expect("id is string")
                .parse()
                .expect("id parses");
            assert!(
                self.env
                    .state
                    .computers
                    .assign_node(id, self.node_id)
                    .await
                    .expect("assigns node")
            );
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.node_id,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: test_spec(),
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            let computers = self.env.state.computers.clone();
            wait_until(
                || {
                    let computers = computers.clone();
                    async move {
                        computers
                            .get(id)
                            .await
                            .expect("computer loads")
                            .is_some_and(|row| row.state == ComputerState::Running)
                    }
                },
                WAIT_TIMEOUT,
            )
            .await;
            self.env
                .state
                .computers
                .set_state(id, &ComputerState::Running)
                .await
                .expect("sets running");
            id
        }

        async fn connect(&self, id: ComputerId, token: Option<&str>) -> Client {
            let url = format!("ws://{}/v1/computers/{id}/exec", self.api_addr);
            let mut request = url.into_client_request().expect("request builds");
            if let Some(token) = token {
                request.headers_mut().insert(
                    header::AUTHORIZATION,
                    format!("Bearer {token}")
                        .parse()
                        .expect("header value parses"),
                );
            }
            let (client, response) = tokio_tungstenite::connect_async(request)
                .await
                .expect("websocket connects");
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
            client
        }

        async fn suspend_computer(&self, id: ComputerId) {
            self.backend
                .stop(id, sf_core::compute::StopMode::Suspend)
                .await
                .expect("suspends backend computer");
            assert!(
                self.env
                    .state
                    .computers
                    .set_state(id, &ComputerState::Suspended)
                    .await
                    .expect("sets suspended")
            );
        }

        async fn stop_node(&mut self) {
            if let Some(node) = self.node.take() {
                node.stop().await.expect("node stops");
            }
        }
    }

    async fn send_text(client: &mut Client, value: &Value) {
        client
            .send(WsMessage::Text(value.to_string().into()))
            .await
            .expect("text message sends");
    }

    async fn send_binary(client: &mut Client, data: &[u8]) {
        client
            .send(WsMessage::Binary(data.to_vec().into()))
            .await
            .expect("binary message sends");
    }

    async fn recv_ws(client: &mut Client) -> WsMessage {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("message arrives")
                .expect("websocket stays open")
                .expect("message is valid");
            match message {
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                other => return other,
            }
        }
    }

    async fn start_exec(client: &mut Client, argv: &[&str]) {
        send_text(
            client,
            &json!({"type": "start", "argv": argv, "cwd": null, "tty": null}),
        )
        .await;
    }

    async fn collect_exec(client: &mut Client) -> (Vec<u8>, Option<i32>) {
        let mut output = Vec::new();
        let mut code = None;
        loop {
            match recv_ws(client).await {
                WsMessage::Binary(bytes) => output.extend_from_slice(&bytes),
                WsMessage::Text(text) => {
                    let value: Value =
                        serde_json::from_str(text.as_str()).expect("server text is json");
                    match value["type"].as_str() {
                        Some("exit") => {
                            code = value["code"].as_i64().map(|value| value as i32);
                        }
                        Some("error") => panic!("server sent an error: {value}"),
                        other => panic!("unexpected server message {other:?}: {value}"),
                    }
                }
                WsMessage::Close(Some(frame)) if u16::from(frame.code) != 1000 => {
                    panic!(
                        "server closed with code {}: {}",
                        u16::from(frame.code),
                        frame.reason
                    )
                }
                WsMessage::Close(_) => break,
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
        (output, code)
    }

    async fn expect_close_code(client: &mut Client, expected: u16) {
        match recv_ws(client).await {
            WsMessage::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), expected);
            }
            other => panic!("expected close code {expected}, got {other:?}"),
        }
    }

    async fn recv_error(client: &mut Client) -> String {
        loop {
            match recv_ws(client).await {
                WsMessage::Text(text) => {
                    let value: Value =
                        serde_json::from_str(text.as_str()).expect("server text is json");
                    if value["type"] == "error" {
                        return value["message"]
                            .as_str()
                            .expect("error message is string")
                            .to_owned();
                    }
                }
                WsMessage::Binary(_) => continue,
                WsMessage::Close(_) => panic!("closed before an error message"),
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
    }

    async fn recv_error_and_close(client: &mut Client) -> (Option<String>, u16, String) {
        let mut error = None;
        loop {
            match recv_ws(client).await {
                WsMessage::Text(text) => {
                    let value: Value =
                        serde_json::from_str(text.as_str()).expect("server text is json");
                    if value["type"] == "error" {
                        let message = value["message"]
                            .as_str()
                            .expect("error message is string")
                            .to_owned();
                        error.get_or_insert(message);
                    }
                }
                WsMessage::Binary(_) => continue,
                WsMessage::Close(Some(frame)) => {
                    return (error, u16::from(frame.code), frame.reason.to_string());
                }
                WsMessage::Close(None) => panic!("closed without a close frame reason"),
                other => panic!("unexpected websocket message: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn exec_returns_output_and_exit_code_over_websocket() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;

        start_exec(&mut client, &["sh", "-c", "printf hello; exit 7"]).await;
        let (output, code) = collect_exec(&mut client).await;
        assert_eq!(output, b"hello");
        assert_eq!(code, Some(7));
    }

    #[tokio::test]
    async fn stdin_reaches_process_over_websocket() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;

        start_exec(&mut client, &["cat"]).await;
        send_binary(&mut client, b"hello stdin\n").await;
        send_binary(&mut client, b"").await;
        let (output, code) = collect_exec(&mut client).await;
        assert_eq!(output, b"hello stdin\n");
        assert_eq!(code, Some(0));
    }

    #[tokio::test]
    async fn first_message_authentication_works_and_wrong_token_closes_with_4401() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;

        let mut wrong = env.connect(id, None).await;
        send_text(&mut wrong, &json!({"type": "auth", "token": "wrong"})).await;
        expect_close_code(&mut wrong, 4401).await;

        let mut client = env.connect(id, None).await;
        send_text(
            &mut client,
            &json!({"type": "auth", "token": env.env.owner_key}),
        )
        .await;
        start_exec(&mut client, &["sh", "-c", "printf first"]).await;
        let (output, code) = collect_exec(&mut client).await;
        assert_eq!(output, b"first");
        assert_eq!(code, Some(0));
    }

    #[tokio::test]
    async fn caller_without_permission_closes_with_4403() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;

        let mut client = env.connect(id, Some(&env.env.viewer_key)).await;
        expect_close_code(&mut client, 4403).await;
    }

    #[tokio::test]
    async fn node_disconnect_during_tunnel_produces_error_message() {
        let Some(mut env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;

        start_exec(&mut client, &["sh", "-c", "echo ready; cat"]).await;
        let mut output = Vec::new();
        while !output
            .windows(b"ready".len())
            .any(|window| window == b"ready")
        {
            match recv_ws(&mut client).await {
                WsMessage::Binary(bytes) => output.extend_from_slice(&bytes),
                other => panic!("expected output, got {other:?}"),
            }
        }
        env.stop_node().await;
        let message = recv_error(&mut client).await;
        assert!(!message.is_empty());
    }

    #[tokio::test]
    async fn unknown_and_unavailable_computers_close_with_4404_and_4409() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let mut unknown = env
            .connect(ComputerId::new(), Some(&env.env.owner_key))
            .await;
        expect_close_code(&mut unknown, 4404).await;

        let (status, created) = send_json(
            &env.env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.env.owner_key),
            Some(&json!({
                "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let pending: ComputerId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");
        let mut unavailable = env.connect(pending, Some(&env.env.owner_key)).await;
        expect_close_code(&mut unavailable, 4409).await;
    }

    #[tokio::test]
    async fn exec_on_offline_node_closes_with_node_offline() {
        let Some(mut env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        env.stop_node().await;
        wait_until(
            || async { !env.env.state.hub.is_connected(env.node_id) },
            WAIT_TIMEOUT,
        )
        .await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;
        let (error, code, reason) = recv_error_and_close(&mut client).await;
        assert_eq!(error, None);
        assert_eq!(code, 4409);
        assert_eq!(reason, crate::control::NODE_OFFLINE_REASON);
    }

    #[tokio::test]
    async fn exec_on_suspended_computer_wakes_it_and_succeeds() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        env.suspend_computer(id).await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;

        start_exec(&mut client, &["sh", "-c", "printf awake"]).await;
        let (output, code) = collect_exec(&mut client).await;
        assert_eq!(output, b"awake");
        assert_eq!(code, Some(0));
        let row = env
            .env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        assert!(row.last_activity_at.is_some());
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'computer.resumed' AND detail->>'trigger' = 'tunnel'",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);
    }

    #[tokio::test]
    async fn two_concurrent_tunnels_do_not_mix_output() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut first = env.connect(id, Some(&env.env.owner_key)).await;
        let mut second = env.connect(id, Some(&env.env.owner_key)).await;

        start_exec(&mut first, &["sh", "-c", "printf one"]).await;
        start_exec(&mut second, &["sh", "-c", "printf two"]).await;
        let (first_result, second_result) =
            tokio::join!(collect_exec(&mut first), collect_exec(&mut second));
        assert_eq!(first_result, (b"one".to_vec(), Some(0)));
        assert_eq!(second_result, (b"two".to_vec(), Some(0)));
    }

    #[tokio::test]
    async fn large_tunnel_output_is_complete_and_another_tunnel_stays_responsive() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut first = env.connect(id, Some(&env.env.owner_key)).await;
        start_exec(
            &mut first,
            &["sh", "-c", "yes 0123456789abcdef | head -c 67108864"],
        )
        .await;
        let received = Arc::new(AtomicUsize::new(0));
        let progress = Arc::clone(&received);
        let first_task = tokio::spawn(async move {
            let mut output = Vec::with_capacity(64 * 1024 * 1024);
            let mut code = None;
            loop {
                match recv_ws(&mut first).await {
                    WsMessage::Binary(bytes) => {
                        output.extend_from_slice(&bytes);
                        progress.store(output.len(), Ordering::Relaxed);
                    }
                    WsMessage::Text(text) => {
                        let value: Value =
                            serde_json::from_str(text.as_str()).expect("server text is json");
                        match value["type"].as_str() {
                            Some("exit") => {
                                code = value["code"].as_i64().map(|value| value as i32);
                            }
                            Some("error") => panic!("server sent an error: {value}"),
                            other => panic!("unexpected server message {other:?}: {value}"),
                        }
                    }
                    WsMessage::Close(_) => break,
                    other => panic!("unexpected websocket message: {other:?}"),
                }
            }
            (output, code)
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while received.load(Ordering::Relaxed) < 1024 * 1024 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first tunnel produced output");

        let mut second = env.connect(id, Some(&env.env.owner_key)).await;
        let started = Instant::now();
        start_exec(&mut second, &["sh", "-c", "printf pong"]).await;
        let (output, code) =
            tokio::time::timeout(Duration::from_secs(1), collect_exec(&mut second))
                .await
                .expect("second tunnel round trip within 1s");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(output, b"pong");
        assert_eq!(code, Some(0));

        let (first_output, first_code) = tokio::time::timeout(Duration::from_secs(60), first_task)
            .await
            .expect("first tunnel completes")
            .expect("first task does not panic");
        assert_eq!(first_code, Some(0));
        assert_eq!(first_output.len(), 64 * 1024 * 1024);
        let pattern = b"0123456789abcdef\n";
        for chunk in first_output.chunks(pattern.len()) {
            assert_eq!(chunk, &pattern[..chunk.len()]);
        }
    }

    #[tokio::test]
    async fn client_that_stops_reading_closes_with_reason_and_bounded_buffer() {
        let Some(env) =
            TestNodeEnv::start_with_client_timeout(Some(Duration::from_millis(500))).await
        else {
            return;
        };
        let id = env.create_running_computer().await;
        let mut client = env.connect(id, Some(&env.env.owner_key)).await;
        start_exec(&mut client, &["sh", "-c", "head -c 67108864 /dev/zero"]).await;
        wait_until(
            || async { env.env.state.hub.buffered_tunnel_bytes() > 0 },
            WAIT_TIMEOUT,
        )
        .await;
        wait_until(
            || async {
                assert!(
                    env.env.state.hub.buffered_tunnel_bytes() < 4 * 1024 * 1024,
                    "control plane buffered too much for a stalled client"
                );
                env.env.state.hub.open_tunnel_count(id) == 0
            },
            WAIT_TIMEOUT,
        )
        .await;
        let (error, code, reason) = recv_error_and_close(&mut client).await;
        assert_eq!(code, INTERNAL_CLOSE);
        assert_eq!(reason, "client is not reading");
        if let Some(message) = error {
            assert_eq!(message, "client is not reading");
        }
        assert!(env.env.state.hub.buffered_tunnel_bytes() < 4 * 1024 * 1024);
    }
}
