//! Client side of the computer exec WebSocket protocol.

use std::{
    io::{IsTerminal, Write},
    os::fd::AsFd,
};

use futures::{SinkExt, StreamExt};
use nix::sys::termios::{SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr};
use serde::{Deserialize, Serialize};
use sf_core::ids::ComputerId;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::TcpStream,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::header},
};

use crate::client::Client;

const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_FORBIDDEN: u16 = 4403;
const CLOSE_NOT_FOUND: u16 = 4404;
const CLOSE_UNAVAILABLE: u16 = 4409;

/// A terminal size in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtySize {
    /// Terminal columns.
    pub cols: u16,
    /// Terminal rows.
    pub rows: u16,
}

/// How an exec tunnel ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelEnd {
    /// The remote process exited with this code.
    Exit(i32),
    /// The server refused the connection with a WebSocket close code.
    Refused {
        /// WebSocket close code sent by the server.
        code: u16,
        /// Human-readable reason for the close code.
        reason: &'static str,
    },
}

/// Errors from opening or using an exec tunnel.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// The configured API URL could not be parsed.
    #[error("invalid api url: {0}")]
    Url(String),
    /// The configured API URL scheme cannot be converted to a WebSocket scheme.
    #[error("unsupported api url scheme {0:?}")]
    Scheme(String),
    /// The WebSocket connection could not be established.
    #[error("failed to connect to exec tunnel: {0}")]
    Connect(String),
    /// Sending data on the tunnel failed.
    #[error("failed to send to exec tunnel: {0}")]
    Send(String),
    /// The tunnel failed while running the remote process.
    #[error("{0}")]
    Tunnel(String),
    /// Reading local input failed.
    #[error("failed to read input: {0}")]
    Input(std::io::Error),
    /// Writing local output failed.
    #[error("failed to write output: {0}")]
    Output(std::io::Error),
    /// Encoding a tunnel message failed.
    #[error("failed to encode tunnel message: {0}")]
    Json(#[from] serde_json::Error),
    /// A terminal operation failed.
    #[error("terminal error: {0}")]
    Terminal(String),
    /// An interactive shell needs a terminal on standard input.
    #[error("shell requires an interactive terminal")]
    NotTerminal,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage<'a> {
    Start {
        argv: &'a [String],
        cwd: Option<&'a str>,
        tty: Option<TtySize>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Exit { code: Option<i32> },
    Error { message: String },
}

/// Derives the exec WebSocket URL from an API base URL.
pub fn websocket_url(base_url: &str, computer: ComputerId) -> Result<String, ExecError> {
    let mut url =
        reqwest::Url::parse(base_url).map_err(|error| ExecError::Url(error.to_string()))?;
    let scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => return Err(ExecError::Scheme(other.to_owned())),
    };
    if url.set_scheme(scheme).is_err() {
        return Err(ExecError::Url("could not set websocket scheme".to_owned()));
    }
    let path = format!(
        "{}/v1/computers/{computer}/exec",
        url.path().trim_end_matches('/')
    );
    url.set_path(&path);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.to_string())
}

/// Runs a command without a terminal and returns how the tunnel ended.
pub async fn exec(
    client: &Client,
    computer: ComputerId,
    argv: &[String],
    cwd: Option<&str>,
    stdin: Option<Box<dyn AsyncRead + Unpin + Send>>,
    out: &mut dyn Write,
) -> Result<TunnelEnd, ExecError> {
    run_tunnel(
        client,
        computer,
        TunnelOptions {
            argv,
            cwd,
            tty: None,
            stdin,
            resizes: None,
        },
        out,
    )
    .await
}

/// Runs an interactive shell with a local terminal.
pub async fn shell(
    client: &Client,
    computer: ComputerId,
    argv: &[String],
    out: &mut dyn Write,
) -> Result<TunnelEnd, ExecError> {
    if !std::io::stdin().is_terminal() {
        return Err(ExecError::NotTerminal);
    }
    let initial_size = initial_terminal_size();
    let mut sigwinch = signal(SignalKind::window_change())
        .map_err(|error| ExecError::Terminal(error.to_string()))?;
    let mut sigint =
        signal(SignalKind::interrupt()).map_err(|error| ExecError::Terminal(error.to_string()))?;
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|error| ExecError::Terminal(error.to_string()))?;
    let mut sighup =
        signal(SignalKind::hangup()).map_err(|error| ExecError::Terminal(error.to_string()))?;
    let mut sigquit =
        signal(SignalKind::quit()).map_err(|error| ExecError::Terminal(error.to_string()))?;

    let _raw = RawMode::enter()?;
    let (resize_tx, resize_rx) = mpsc::channel(8);
    let stdin: Box<dyn AsyncRead + Unpin + Send> = Box::new(tokio::io::stdin());
    let tunnel = run_tunnel(
        client,
        computer,
        TunnelOptions {
            argv,
            cwd: None,
            tty: Some(initial_size),
            stdin: Some(stdin),
            resizes: Some(resize_rx),
        },
        out,
    );
    tokio::pin!(tunnel);
    loop {
        tokio::select! {
            result = &mut tunnel => return result,
            _ = sigwinch.recv() => {
                if let Some(size) = terminal_size() {
                    let _ = resize_tx.try_send(size);
                }
            }
            _ = sigint.recv() => return Ok(TunnelEnd::Exit(128 + SignalKind::interrupt().as_raw_value())),
            _ = sigterm.recv() => return Ok(TunnelEnd::Exit(128 + SignalKind::terminate().as_raw_value())),
            _ = sighup.recv() => return Ok(TunnelEnd::Exit(128 + SignalKind::hangup().as_raw_value())),
            _ = sigquit.recv() => return Ok(TunnelEnd::Exit(128 + SignalKind::quit().as_raw_value())),
        }
    }
}

struct TunnelOptions<'a> {
    argv: &'a [String],
    cwd: Option<&'a str>,
    tty: Option<TtySize>,
    stdin: Option<Box<dyn AsyncRead + Unpin + Send>>,
    resizes: Option<mpsc::Receiver<TtySize>>,
}

async fn run_tunnel(
    client: &Client,
    computer: ComputerId,
    options: TunnelOptions<'_>,
    out: &mut dyn Write,
) -> Result<TunnelEnd, ExecError> {
    let TunnelOptions {
        argv,
        cwd,
        tty,
        stdin,
        resizes,
    } = options;
    let socket = connect(client, computer).await?;
    let start = ClientMessage::Start { argv, cwd, tty };
    let start_text = serde_json::to_string(&start)?;
    let (mut sink, mut stream) = socket.split();
    let mut send_ok = sink.send(Message::text(start_text)).await.is_ok();

    let (stdin_tx, mut stdin_rx) = mpsc::channel(16);
    let mut stdin_active = false;
    let _stdin_task = match stdin {
        Some(reader) => {
            stdin_active = true;
            Some(AbortOnDrop(Some(tokio::spawn(read_stdin(
                reader, stdin_tx,
            )))))
        }
        None => {
            drop(stdin_tx);
            None
        }
    };
    let (mut resizes, mut resizes_active) = match resizes {
        Some(receiver) => (receiver, true),
        None => {
            let (sender, receiver) = mpsc::channel(1);
            drop(sender);
            (receiver, false)
        }
    };

    let exit_code = loop {
        tokio::select! {
            chunk = stdin_rx.recv(), if stdin_active && send_ok => {
                match chunk {
                    Some(Ok(bytes)) if bytes.is_empty() => {
                        stdin_active = false;
                        if sink.send(Message::binary(Vec::new())).await.is_err() {
                            send_ok = false;
                        }
                    }
                    Some(Ok(bytes)) => {
                        if sink.send(Message::binary(bytes)).await.is_err() {
                            send_ok = false;
                        }
                    }
                    Some(Err(error)) => return Err(ExecError::Input(error)),
                    None => stdin_active = false,
                }
            }
            resize = resizes.recv(), if resizes_active && send_ok => {
                match resize {
                    Some(size) => {
                        let text = serde_json::to_string(&ClientMessage::Resize {
                            cols: size.cols,
                            rows: size.rows,
                        })?;
                        if sink.send(Message::text(text)).await.is_err() {
                            send_ok = false;
                        }
                    }
                    None => resizes_active = false,
                }
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        out.write_all(&bytes).map_err(ExecError::Output)?;
                        out.flush().map_err(ExecError::Output)?;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let parsed: ServerMessage = serde_json::from_str(text.as_str())
                            .map_err(|error| ExecError::Tunnel(format!("invalid server message: {error}")))?;
                        match parsed {
                            ServerMessage::Exit { code } => break code,
                            ServerMessage::Error { message } => {
                                return Err(ExecError::Tunnel(message));
                            }
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(frame) = frame {
                            let code = u16::from(frame.code);
                            if let Some(reason) = refusal_reason(code) {
                                return Ok(TunnelEnd::Refused { code, reason });
                            }
                            return Err(ExecError::Tunnel(format!("connection closed with code {code}")));
                        }
                        return Err(ExecError::Tunnel(
                            "connection closed before process exited".to_owned(),
                        ));
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Err(error)) => return Err(ExecError::Tunnel(error.to_string())),
                    None => {
                        return Err(ExecError::Tunnel(
                            "connection closed before process exited".to_owned(),
                        ));
                    }
                }
            }
        }
    };

    match exit_code {
        Some(code) => Ok(TunnelEnd::Exit(code)),
        None => Err(ExecError::Tunnel(
            "tunnel closed without an exit code".to_owned(),
        )),
    }
}

async fn connect(
    client: &Client,
    computer: ComputerId,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ExecError> {
    let url = websocket_url(client.base_url(), computer)?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| ExecError::Connect(error.to_string()))?;
    let authorization = format!("Bearer {}", client.api_key());
    request.headers_mut().insert(
        header::AUTHORIZATION,
        authorization
            .parse()
            .map_err(|error: header::InvalidHeaderValue| ExecError::Connect(error.to_string()))?,
    );
    let (stream, _response) = connect_async(request)
        .await
        .map_err(|error| ExecError::Connect(error.to_string()))?;
    Ok(stream)
}

async fn read_stdin(
    mut reader: Box<dyn AsyncRead + Unpin + Send>,
    tx: mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
) {
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => {
                let _ = tx.send(Ok(Vec::new())).await;
                break;
            }
            Ok(n) => {
                if tx.send(Ok(buffer[..n].to_vec())).await.is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = tx.send(Err(error)).await;
                break;
            }
        }
    }
}

struct AbortOnDrop(Option<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn refusal_reason(code: u16) -> Option<&'static str> {
    match code {
        CLOSE_UNAUTHORIZED => Some("unauthorized"),
        CLOSE_FORBIDDEN => Some("forbidden"),
        CLOSE_NOT_FOUND => Some("computer not found"),
        CLOSE_UNAVAILABLE => Some("computer unavailable"),
        _ => None,
    }
}

struct RawMode {
    original: Termios,
}

impl RawMode {
    fn enter() -> Result<Self, ExecError> {
        let stdin = std::io::stdin();
        let original =
            tcgetattr(stdin.as_fd()).map_err(|error| ExecError::Terminal(error.to_string()))?;
        let mut raw = original.clone();
        cfmakeraw(&mut raw);
        tcsetattr(stdin.as_fd(), SetArg::TCSANOW, &raw)
            .map_err(|error| ExecError::Terminal(error.to_string()))?;
        Ok(Self { original })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let stdin = std::io::stdin();
        let _ = tcsetattr(stdin.as_fd(), SetArg::TCSANOW, &self.original);
    }
}

fn initial_terminal_size() -> TtySize {
    terminal_size()
        .or_else(|| {
            let cols = std::env::var("COLUMNS").ok()?.parse::<u16>().ok()?;
            let rows = std::env::var("LINES").ok()?.parse::<u16>().ok()?;
            (cols > 0 && rows > 0).then_some(TtySize { cols, rows })
        })
        .unwrap_or(TtySize { cols: 80, rows: 24 })
}

fn terminal_size() -> Option<TtySize> {
    let output = std::process::Command::new("stty")
        .arg("size")
        .stdin(std::process::Stdio::inherit())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut parts = text.split_whitespace();
    let rows: u16 = parts.next()?.parse().ok()?;
    let cols: u16 = parts.next()?.parse().ok()?;
    (rows > 0 && cols > 0).then_some(TtySize { cols, rows })
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use axum::{
        Router,
        extract::{
            State,
            ws::{CloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade},
        },
        http::{HeaderMap, header},
        response::Response,
        routing::get,
    };
    use serde_json::{Value, json};
    use tokio::{net::TcpListener, sync::oneshot};

    use super::*;
    use crate::{client::Client, commands::computers_exec};

    type Handler =
        Arc<dyn Fn(WebSocket, HeaderMap) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    #[derive(Clone)]
    struct WsState {
        handler: Handler,
    }

    async fn upgrade(
        ws: WebSocketUpgrade,
        State(state): State<WsState>,
        headers: HeaderMap,
    ) -> Response {
        let handler = Arc::clone(&state.handler);
        ws.on_upgrade(move |socket| async move { handler(socket, headers).await })
    }

    async fn start_server<F, Fut>(handler: F) -> String
    where
        F: Fn(WebSocket, HeaderMap) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let handler: Handler = Arc::new(move |socket, headers| Box::pin(handler(socket, headers)));
        let app = Router::new()
            .route("/v1/computers/{id}/exec", get(upgrade))
            .with_state(WsState { handler });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds listener");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    async fn recv_start(socket: &mut WebSocket) -> Value {
        loop {
            match socket.recv().await.expect("message").expect("ok") {
                AxumMessage::Text(text) => {
                    let value: Value = serde_json::from_str(text.as_str()).expect("json");
                    if value["type"] == "start" {
                        return value;
                    }
                }
                AxumMessage::Ping(_) | AxumMessage::Pong(_) => continue,
                other => panic!("expected start, got {other:?}"),
            }
        }
    }

    async fn close_with(socket: &mut WebSocket, code: u16) {
        socket
            .send(AxumMessage::Close(Some(CloseFrame {
                code,
                reason: "".into(),
            })))
            .await
            .expect("close sends");
    }

    #[tokio::test]
    async fn exec_prints_output_and_returns_exit_code() {
        let (done_tx, done_rx) = oneshot::channel();
        let done_tx = Arc::new(Mutex::new(Some(done_tx)));
        let recorded = Arc::new(Mutex::new(None::<Value>));
        let recorded_handler = Arc::clone(&recorded);
        let base = start_server(move |mut socket, headers| {
            let done_tx = Arc::clone(&done_tx);
            let recorded = Arc::clone(&recorded_handler);
            async move {
                assert_eq!(
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok()),
                    Some("Bearer key")
                );
                let start = recv_start(&mut socket).await;
                *recorded.lock().expect("recorded lock") = Some(start);
                socket
                    .send(AxumMessage::Binary(b"hel".to_vec().into()))
                    .await
                    .expect("sends output");
                socket
                    .send(AxumMessage::Binary(b"lo".to_vec().into()))
                    .await
                    .expect("sends output");
                socket
                    .send(AxumMessage::text(
                        json!({"type": "exit", "code": 7}).to_string(),
                    ))
                    .await
                    .expect("sends exit");
                let _ = socket.send(AxumMessage::Close(None)).await;
                if let Some(tx) = done_tx.lock().expect("done lock").take() {
                    let _ = tx.send(());
                }
            }
        })
        .await;
        let client = Client::new(base, "key");
        let id = ComputerId::new();
        let argv = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "printf hello; exit 7".to_owned(),
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = computers_exec(
            &client,
            id,
            &argv,
            Some("/workspace"),
            None,
            &mut out,
            &mut err,
        )
        .await
        .expect("exec succeeds");
        assert_eq!(code, 7);
        assert_eq!(out, b"hello");
        assert!(err.is_empty());
        done_rx.await.expect("handler finished");
        let start = recorded
            .lock()
            .expect("recorded lock")
            .clone()
            .expect("start recorded");
        assert_eq!(
            start,
            json!({
                "type": "start",
                "argv": argv,
                "cwd": "/workspace",
                "tty": null,
            })
        );
    }

    #[tokio::test]
    async fn exec_forwards_stdin_until_eof() {
        let base = start_server(|mut socket, _headers| async move {
            let _start = recv_start(&mut socket).await;
            let mut input = Vec::new();
            loop {
                match socket.recv().await.expect("message").expect("ok") {
                    AxumMessage::Binary(bytes) => {
                        if bytes.is_empty() {
                            break;
                        }
                        input.extend_from_slice(&bytes);
                    }
                    AxumMessage::Ping(_) | AxumMessage::Pong(_) => {}
                    other => panic!("unexpected message {other:?}"),
                }
            }
            socket
                .send(AxumMessage::Binary(input.into()))
                .await
                .expect("sends echoed input");
            socket
                .send(AxumMessage::text(
                    json!({"type": "exit", "code": 0}).to_string(),
                ))
                .await
                .expect("sends exit");
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = computers_exec(
            &client,
            ComputerId::new(),
            &["cat".to_owned()],
            None,
            Some(Box::new(&b"hello stdin\n"[..])),
            &mut out,
            &mut err,
        )
        .await
        .expect("exec succeeds");
        assert_eq!(code, 0);
        assert_eq!(out, b"hello stdin\n");
        assert!(err.is_empty());
    }

    #[tokio::test]
    async fn close_4403_maps_to_exit_code_two_with_message() {
        let base = start_server(|mut socket, _headers| async move {
            close_with(&mut socket, 4403).await;
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = computers_exec(
            &client,
            ComputerId::new(),
            &["true".to_owned()],
            None,
            None,
            &mut out,
            &mut err,
        )
        .await
        .expect("refusal returns an exit code");
        assert_eq!(code, 2);
        assert!(out.is_empty());
        let message = String::from_utf8(err).expect("utf8");
        assert!(message.contains("forbidden"), "message was {message:?}");
        assert!(message.contains("4403"), "message was {message:?}");
    }

    #[tokio::test]
    async fn server_error_message_fails_tunnel() {
        let base = start_server(|mut socket, _headers| async move {
            let _start = recv_start(&mut socket).await;
            socket
                .send(AxumMessage::text(
                    json!({"type": "error", "message": "spawn failed"}).to_string(),
                ))
                .await
                .expect("sends error");
        })
        .await;
        let client = Client::new(base, "key");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let error = computers_exec(
            &client,
            ComputerId::new(),
            &["true".to_owned()],
            None,
            None,
            &mut out,
            &mut err,
        )
        .await
        .expect_err("tunnel failure");
        assert!(
            error.to_string().contains("spawn failed"),
            "error was {error}"
        );
    }

    #[tokio::test]
    async fn terminal_start_and_resize_messages_reach_the_server() {
        let base = start_server(|mut socket, _headers| async move {
            let start = recv_start(&mut socket).await;
            assert_eq!(start["tty"], json!({"cols": 80, "rows": 24}));
            loop {
                match socket.recv().await.expect("message").expect("ok") {
                    AxumMessage::Text(text) => {
                        let value: Value = serde_json::from_str(text.as_str()).expect("json");
                        assert_eq!(value, json!({"type": "resize", "cols": 120, "rows": 40}));
                        break;
                    }
                    AxumMessage::Ping(_) | AxumMessage::Pong(_) => continue,
                    other => panic!("unexpected message {other:?}"),
                }
            }
            socket
                .send(AxumMessage::text(
                    json!({"type": "exit", "code": 0}).to_string(),
                ))
                .await
                .expect("sends exit");
        })
        .await;
        let client = Client::new(base, "key");
        let (resize_tx, resize_rx) = mpsc::channel(1);
        resize_tx
            .send(TtySize {
                cols: 120,
                rows: 40,
            })
            .await
            .expect("sends resize");
        let mut out = Vec::new();
        let result = run_tunnel(
            &client,
            ComputerId::new(),
            TunnelOptions {
                argv: &["bash".to_owned(), "-l".to_owned()],
                cwd: None,
                tty: Some(TtySize { cols: 80, rows: 24 }),
                stdin: None,
                resizes: Some(resize_rx),
            },
            &mut out,
        )
        .await
        .expect("tunnel ends");
        assert_eq!(result, TunnelEnd::Exit(0));
    }

    #[test]
    fn websocket_url_derives_ws_and_wss_and_preserves_path_and_port() {
        let id = ComputerId::new();
        assert_eq!(
            websocket_url("http://127.0.0.1:8080", id).expect("url"),
            format!("ws://127.0.0.1:8080/v1/computers/{id}/exec")
        );
        assert_eq!(
            websocket_url("https://example.test:8443/prefix/", id).expect("url"),
            format!("wss://example.test:8443/prefix/v1/computers/{id}/exec")
        );
        assert_eq!(
            websocket_url("http://example.test:9000/a/b", id).expect("url"),
            format!("ws://example.test:9000/a/b/v1/computers/{id}/exec")
        );
    }

    #[test]
    fn refusal_close_codes_map_to_reasons() {
        assert_eq!(refusal_reason(4401), Some("unauthorized"));
        assert_eq!(refusal_reason(4403), Some("forbidden"));
        assert_eq!(refusal_reason(4404), Some("computer not found"));
        assert_eq!(refusal_reason(4409), Some("computer unavailable"));
        assert_eq!(refusal_reason(1000), None);
    }
}
