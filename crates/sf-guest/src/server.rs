//! Stream server for the guest link.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use bytes::Bytes;
use sf_core::ids::SessionId;
use sf_proto::PROTOCOL_VERSION;
use sf_proto::codec::{CodecError, GuestSide, Incoming};
use sf_proto::guest::{GuestRequest, GuestResponse, TerminalSize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::exec;
use crate::files;
use crate::sessions::{SessionHost, SessionStart};
use crate::tcp;

const OUTGOING_CAPACITY: usize = 256;
const STREAM_INPUT_CAPACITY: usize = 16;
const DONE_CAPACITY: usize = 64;

/// Why serving a guest connection failed.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Reading from or writing to the link failed.
    #[error(transparent)]
    Codec(#[from] CodecError),
    /// The task that writes to the link stopped unexpectedly.
    #[error("writer task failed: {0}")]
    Writer(String),
}

pub(crate) enum Outgoing {
    Message(GuestResponse),
    Data { stream_id: u32, data: Bytes },
}

#[derive(Clone)]
pub(crate) struct Outbox {
    tx: Arc<mpsc::Sender<Outgoing>>,
}

impl Outbox {
    pub(crate) fn downgrade(&self) -> WeakOutbox {
        WeakOutbox {
            tx: Arc::downgrade(&self.tx),
        }
    }

    pub(crate) async fn send_message(&self, message: GuestResponse) -> Result<(), ()> {
        self.tx
            .send(Outgoing::Message(message))
            .await
            .map_err(|_| ())
    }

    pub(crate) async fn send_data(&self, stream_id: u32, data: Bytes) -> Result<(), ()> {
        self.tx
            .send(Outgoing::Data { stream_id, data })
            .await
            .map_err(|_| ())
    }

    pub(crate) async fn send_empty(&self, stream_id: u32) -> Result<(), ()> {
        self.send_data(stream_id, Bytes::new()).await
    }

    pub(crate) async fn send_error(
        &self,
        stream_id: u32,
        message: impl Into<String>,
    ) -> Result<(), ()> {
        self.send_message(GuestResponse::StreamError {
            stream_id,
            message: message.into(),
        })
        .await
    }
}

#[derive(Clone)]
pub(crate) struct WeakOutbox {
    tx: Weak<mpsc::Sender<Outgoing>>,
}

impl WeakOutbox {
    pub(crate) async fn send_message(&self, message: GuestResponse) -> Result<(), ()> {
        let Some(tx) = self.tx.upgrade() else {
            return Err(());
        };
        tx.send(Outgoing::Message(message)).await.map_err(|_| ())
    }
}

pub(crate) enum StreamInput {
    Data(Bytes),
    Resize(TerminalSize),
}

struct StreamEntry {
    secondary: Option<u32>,
    input: Option<mpsc::Sender<StreamInput>>,
    pid: Option<u32>,
    is_pty: bool,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Streams {
    entries: HashMap<u32, StreamEntry>,
    used: HashSet<u32>,
}

impl Streams {
    fn reserve(&mut self, stream_id: u32, secondary: Option<u32>) -> Result<(), String> {
        self.prune_finished();
        if self.used.contains(&stream_id) || secondary.is_some_and(|id| self.used.contains(&id)) {
            return Err(format!("stream id {stream_id} is already in use"));
        }
        self.used.insert(stream_id);
        if let Some(id) = secondary {
            self.used.insert(id);
        }
        Ok(())
    }

    fn release(&mut self, stream_id: u32, secondary: Option<u32>) {
        self.used.remove(&stream_id);
        if let Some(id) = secondary {
            self.used.remove(&id);
        }
    }

    fn insert(&mut self, stream_id: u32, entry: StreamEntry) {
        self.entries.insert(stream_id, entry);
    }

    fn remove(&mut self, stream_id: u32) {
        let _ = self.remove_entry(stream_id);
    }

    fn remove_entry(&mut self, stream_id: u32) -> Option<StreamEntry> {
        let entry = self.entries.remove(&stream_id)?;
        self.used.remove(&stream_id);
        if let Some(id) = entry.secondary {
            self.used.remove(&id);
        }
        Some(entry)
    }

    fn prune_finished(&mut self) {
        let finished: Vec<u32> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.task.is_finished())
            .map(|(stream_id, _)| *stream_id)
            .collect();
        for stream_id in finished {
            self.remove(stream_id);
        }
    }
}

enum RequestOutcome {
    Continue,
    Close,
    SendFailed,
}

/// Serves the guest protocol on one connected stream.
pub async fn serve<S>(stream: S, host: Arc<SessionHost>) -> Result<(), ServeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sink, mut reader) = GuestSide::new(stream).split();
    let (out_tx, mut out_rx) = mpsc::channel::<Outgoing>(OUTGOING_CAPACITY);
    let outbox = Outbox {
        tx: Arc::new(out_tx),
    };
    let writer = tokio::spawn(async move {
        let mut sink = sink;
        while let Some(item) = out_rx.recv().await {
            match item {
                Outgoing::Message(message) => sink.send(&message).await?,
                Outgoing::Data { stream_id, data } => sink.send_data(stream_id, data).await?,
            }
        }
        Ok::<(), CodecError>(())
    });

    let (done_tx, mut done_rx) = mpsc::channel::<u32>(DONE_CAPACITY);
    let mut streams = Streams::default();
    let mut read_result: Result<(), CodecError> = Ok(());

    loop {
        tokio::select! {
            incoming = reader.recv() => {
                match incoming {
                    Ok(Some(Incoming::Message(request))) => {
                        match handle_request(request, &mut streams, &outbox, &done_tx, &host).await {
                            RequestOutcome::Continue => {}
                            RequestOutcome::Close | RequestOutcome::SendFailed => break,
                        }
                    }
                    Ok(Some(Incoming::Data { stream_id, data })) => {
                        if matches!(
                            route_data(&mut streams, &outbox, stream_id, data).await,
                            RequestOutcome::SendFailed
                        ) {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        read_result = Err(error);
                        break;
                    }
                }
            }
            Some(finished) = done_rx.recv() => {
                streams.remove(finished);
            }
        }
    }

    shutdown_streams(&mut streams).await;
    drop(outbox);
    let write_result = match writer.await {
        Ok(result) => result,
        Err(error) => return Err(ServeError::Writer(error.to_string())),
    };
    match read_result {
        Err(error) => Err(ServeError::Codec(error)),
        Ok(()) => write_result.map_err(ServeError::Codec),
    }
}

async fn handle_request(
    request: GuestRequest,
    streams: &mut Streams,
    outbox: &Outbox,
    done_tx: &mpsc::Sender<u32>,
    host: &SessionHost,
) -> RequestOutcome {
    match request {
        GuestRequest::Hello { protocol_version } => {
            let reply = GuestResponse::Hello {
                protocol_version: PROTOCOL_VERSION,
                agent_version: crate::VERSION.to_string(),
                goal_files: true,
            };
            if outbox.send_message(reply).await.is_err() {
                return RequestOutcome::SendFailed;
            }
            if protocol_version == PROTOCOL_VERSION {
                RequestOutcome::Continue
            } else {
                RequestOutcome::Close
            }
        }
        GuestRequest::Exec {
            stream_id,
            argv,
            env,
            cwd,
            pty,
        } => {
            if stream_id % 2 != 0 {
                return send_stream_error(outbox, stream_id, "stream id must be even").await;
            }
            let (env, cwd, user) = host.prepare_exec(env, cwd);
            let is_pty = pty.is_some();
            let secondary = if is_pty { None } else { Some(stream_id + 1) };
            if let Err(message) = streams.reserve(stream_id, secondary) {
                return send_stream_error(outbox, stream_id, message).await;
            }
            let (input_tx, input_rx) = mpsc::channel(STREAM_INPUT_CAPACITY);
            match exec::spawn_exec(exec::ExecSpec {
                stream_id,
                argv,
                env,
                cwd,
                user,
                pty,
                input_rx,
                outbox: outbox.clone(),
                done_tx: done_tx.clone(),
            }) {
                Ok(handle) => {
                    streams.insert(
                        stream_id,
                        StreamEntry {
                            secondary,
                            input: Some(input_tx),
                            pid: handle.pid,
                            is_pty,
                            task: handle.task,
                        },
                    );
                    RequestOutcome::Continue
                }
                Err(message) => {
                    streams.release(stream_id, secondary);
                    send_stream_error(outbox, stream_id, message).await
                }
            }
        }
        GuestRequest::Resize { stream_id, size } => {
            let Some(entry) = streams.entries.get(&stream_id) else {
                return send_stream_error(outbox, stream_id, "unknown stream id").await;
            };
            if !entry.is_pty {
                return send_stream_error(outbox, stream_id, "stream is not a terminal").await;
            }
            let Some(input) = entry.input.clone() else {
                return send_stream_error(outbox, stream_id, "stream has no terminal").await;
            };
            if input.send(StreamInput::Resize(size)).await.is_err() {
                return send_stream_error(outbox, stream_id, "stream is not running").await;
            }
            RequestOutcome::Continue
        }
        GuestRequest::Signal { stream_id, signal } => {
            let Some(entry) = streams.entries.get(&stream_id) else {
                return send_stream_error(outbox, stream_id, "unknown stream id").await;
            };
            match exec::send_signal(entry.pid, signal) {
                Ok(()) => RequestOutcome::Continue,
                Err(message) => send_stream_error(outbox, stream_id, message).await,
            }
        }
        GuestRequest::WriteFile {
            stream_id,
            path,
            mode,
        } => {
            if let Err(message) = streams.reserve(stream_id, None) {
                return send_stream_error(outbox, stream_id, message).await;
            }
            let (input_tx, input_rx) = mpsc::channel(STREAM_INPUT_CAPACITY);
            let task = files::spawn_write_file(
                stream_id,
                path,
                mode,
                input_rx,
                outbox.clone(),
                done_tx.clone(),
            );
            streams.insert(
                stream_id,
                StreamEntry {
                    secondary: None,
                    input: Some(input_tx),
                    pid: None,
                    is_pty: false,
                    task,
                },
            );
            RequestOutcome::Continue
        }
        GuestRequest::ReadFile { stream_id, path } => {
            if let Err(message) = streams.reserve(stream_id, None) {
                return send_stream_error(outbox, stream_id, message).await;
            }
            let task = files::spawn_read_file(stream_id, path, outbox.clone(), done_tx.clone());
            streams.insert(
                stream_id,
                StreamEntry {
                    secondary: None,
                    input: None,
                    pid: None,
                    is_pty: false,
                    task,
                },
            );
            RequestOutcome::Continue
        }
        GuestRequest::FileSession { stream_id } => {
            if let Err(message) = streams.reserve(stream_id, None) {
                return send_stream_error(outbox, stream_id, message).await;
            }
            let (input_tx, input_rx) = mpsc::channel(STREAM_INPUT_CAPACITY);
            let task = files::spawn_file_session(
                stream_id,
                host.default_user(),
                input_rx,
                outbox.clone(),
                done_tx.clone(),
            );
            streams.insert(
                stream_id,
                StreamEntry {
                    secondary: None,
                    input: Some(input_tx),
                    pid: None,
                    is_pty: false,
                    task,
                },
            );
            RequestOutcome::Continue
        }
        GuestRequest::CloseStream { stream_id } => {
            if let Some(entry) = streams.remove_entry(stream_id) {
                drop(entry.input);
                entry.task.abort();
            }
            RequestOutcome::Continue
        }
        GuestRequest::TcpConnect { stream_id, port } => {
            if let Err(message) = streams.reserve(stream_id, None) {
                return send_stream_error(outbox, stream_id, message).await;
            }
            let (input_tx, input_rx) = mpsc::channel(STREAM_INPUT_CAPACITY);
            let task =
                tcp::spawn_tcp_connect(stream_id, port, input_rx, outbox.clone(), done_tx.clone());
            streams.insert(
                stream_id,
                StreamEntry {
                    secondary: None,
                    input: Some(input_tx),
                    pid: None,
                    is_pty: false,
                    task,
                },
            );
            RequestOutcome::Continue
        }
        GuestRequest::SessionStart {
            session_id,
            agent,
            model,
            gateway_url,
            gateway_token,
            goal_file_token,
            gateway_api,
            cwd,
            instructions,
            goal_tools,
            memory_tools,
            resume,
            next_local_seq,
        } => {
            let start = SessionStart {
                session_id,
                agent,
                model,
                gateway_url,
                gateway_token,
                goal_file_token,
                gateway_api,
                cwd,
                instructions,
                goal_tools,
                memory_tools,
                resume,
                next_local_seq,
            };
            match host.start(start, outbox).await {
                Ok(()) => RequestOutcome::Continue,
                Err(message) => send_session_error(outbox, session_id, message).await,
            }
        }
        GuestRequest::MountGoalFiles { path } => {
            if let Err(error) = host.mount_goal_files(&path).await {
                tracing::warn!(path = %path, error = %error, "failed to mount goal files");
            }
            RequestOutcome::Continue
        }
        GuestRequest::SessionAttach { session_id } => match host.attach(session_id, outbox).await {
            Ok(()) => RequestOutcome::Continue,
            Err(message) => send_session_error(outbox, session_id, message).await,
        },
        GuestRequest::SessionPrompt {
            session_id,
            run_id,
            text,
        } => match host.prompt(session_id, run_id, text).await {
            Ok(()) => RequestOutcome::Continue,
            Err(message) => send_session_error(outbox, session_id, message).await,
        },
        GuestRequest::SessionCancel { session_id } => match host.cancel(session_id).await {
            Ok(()) => RequestOutcome::Continue,
            Err(message) => send_session_error(outbox, session_id, message).await,
        },
        GuestRequest::ApprovalRespond {
            session_id,
            approval_id,
            allowed,
        } => match host
            .approval_respond(session_id, approval_id, allowed)
            .await
        {
            Ok(()) => RequestOutcome::Continue,
            Err(message) => send_session_error(outbox, session_id, message).await,
        },
        GuestRequest::EventsAck {
            session_id,
            local_seq,
        } => {
            host.events_ack(session_id, local_seq).await;
            RequestOutcome::Continue
        }
    }
}

async fn send_session_error(
    outbox: &Outbox,
    session_id: SessionId,
    message: String,
) -> RequestOutcome {
    let reply = GuestResponse::SessionError {
        session_id,
        message,
    };
    if outbox.send_message(reply).await.is_err() {
        RequestOutcome::SendFailed
    } else {
        RequestOutcome::Continue
    }
}

async fn route_data(
    streams: &mut Streams,
    outbox: &Outbox,
    stream_id: u32,
    data: Bytes,
) -> RequestOutcome {
    if let Some(entry) = streams.entries.get(&stream_id) {
        let Some(input) = entry.input.clone() else {
            return send_stream_error(outbox, stream_id, "stream is read-only").await;
        };
        if input.send(StreamInput::Data(data)).await.is_err() {
            return send_stream_error(outbox, stream_id, "stream is not accepting data").await;
        }
        return RequestOutcome::Continue;
    }
    if streams.used.contains(&stream_id) {
        return send_stream_error(outbox, stream_id, "stream is not an input stream").await;
    }
    send_stream_error(outbox, stream_id, "unknown stream id").await
}

async fn send_stream_error(
    outbox: &Outbox,
    stream_id: u32,
    message: impl Into<String>,
) -> RequestOutcome {
    match outbox.send_error(stream_id, message).await {
        Ok(()) => RequestOutcome::Continue,
        Err(()) => RequestOutcome::SendFailed,
    }
}

async fn shutdown_streams(streams: &mut Streams) {
    let entries: Vec<StreamEntry> = streams.entries.drain().map(|(_, entry)| entry).collect();
    streams.used.clear();
    let mut handles = Vec::with_capacity(entries.len());
    for entry in entries {
        let StreamEntry {
            input, pid, task, ..
        } = entry;
        if !task.is_finished()
            && let Some(pid) = pid
            && let Ok(pid) = i32::try_from(pid)
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let had_input = input.is_some();
        drop(input);
        if !had_input {
            task.abort();
        }
        handles.push(task);
    }
    for handle in handles {
        let _ = handle.await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    use bytes::Bytes;
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use sf_core::ids::{ApprovalId, RunId, SessionId};
    use sf_core::session::{
        Channel, EventBody, NewSessionEvent, Role, SessionStatus, StopReason, ToolKind, ToolStatus,
    };
    use sf_proto::PROTOCOL_VERSION;
    use sf_proto::codec::{Incoming, MAX_DATA_CHUNK, NodeSide};
    use sf_proto::guest::{GuestRequest, GuestResponse, TerminalSize};
    use tokio::io::DuplexStream;
    use tokio::task::JoinHandle;

    use super::{ServeError, serve};
    use crate::sessions::{SessionHost, SessionHostOptions};

    const TEST_TIMEOUT: Duration = Duration::from_secs(30);
    const PROXY_ENV_VARS: [&str; 8] = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "http_proxy",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ];
    const PRINT_PROXY_ENV: &str = r#"printf '%s\n' "${HTTP_PROXY-unset}" "${HTTPS_PROXY-unset}" "${http_proxy-unset}" "${https_proxy-unset}" "${ALL_PROXY-unset}" "${all_proxy-unset}" "${NO_PROXY-unset}" "${no_proxy-unset}""#;

    fn enter_without_proxy_env(test_name: &str) -> bool {
        if std::env::var_os("SF_TEST_PROXY_ENV_CLEAN").is_some() {
            return true;
        }
        let exe = std::env::current_exe().expect("current test executable");
        let mut command = std::process::Command::new(exe);
        command
            .arg("--exact")
            .arg(test_name)
            .env("SF_TEST_PROXY_ENV_CLEAN", "1");
        for name in PROXY_ENV_VARS {
            command.env_remove(name);
        }
        let output = command.output().expect("run child test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child test {test_name} failed:\n{stdout}\n{stderr}"
        );
        false
    }

    type TestNode = NodeSide<DuplexStream>;
    type ServerTask = JoinHandle<Result<(), ServeError>>;

    static TEST_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn start_guest_with_host(host: Arc<SessionHost>) -> (TestNode, ServerTask) {
        let (node_io, guest_io) = tokio::io::duplex(MAX_DATA_CHUNK * 8);
        let server = tokio::spawn(serve(guest_io, host));
        (NodeSide::new(node_io), server)
    }

    fn start_guest() -> (TestNode, ServerTask) {
        start_guest_with_host(Arc::new(SessionHost::new()))
    }

    async fn finish_guest(node: TestNode, server: ServerTask) {
        drop(node);
        server
            .await
            .expect("serve task panicked")
            .expect("serve returned an error");
    }

    fn exec_request(stream_id: u32, argv: &[&str]) -> GuestRequest {
        GuestRequest::Exec {
            stream_id,
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            env: BTreeMap::new(),
            cwd: None,
            pty: None,
        }
    }

    async fn recv_data(node: &mut TestNode) -> (u32, Bytes) {
        match node.recv().await.expect("recv") {
            Some(Incoming::Data { stream_id, data }) => (stream_id, data),
            Some(Incoming::Message(message)) => panic!("expected data, got {message:?}"),
            None => panic!("connection closed while waiting for data"),
        }
    }

    async fn recv_message(node: &mut TestNode) -> GuestResponse {
        match node.recv().await.expect("recv") {
            Some(Incoming::Message(message)) => message,
            Some(Incoming::Data { stream_id, data }) => {
                panic!(
                    "expected message, got {} bytes on stream {stream_id}",
                    data.len()
                )
            }
            None => panic!("connection closed while waiting for a message"),
        }
    }

    async fn recv_until_empty(node: &mut TestNode, stream_id: u32) -> Vec<u8> {
        let mut received = Vec::new();
        loop {
            let (id, data) = recv_data(node).await;
            assert_eq!(id, stream_id);
            if data.is_empty() {
                return received;
            }
            assert!(data.len() <= MAX_DATA_CHUNK);
            received.extend_from_slice(&data);
        }
    }

    struct ExecResult {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        stdout_closed: bool,
        stderr_closed: bool,
        code: i32,
    }

    async fn wait_for_exit(node: &mut TestNode, stream_id: u32) -> ExecResult {
        let mut result = ExecResult {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_closed: false,
            stderr_closed: false,
            code: 0,
        };
        loop {
            match node.recv().await.expect("recv") {
                Some(Incoming::Data {
                    stream_id: id,
                    data,
                }) => {
                    assert!(data.len() <= MAX_DATA_CHUNK);
                    if id == stream_id {
                        if data.is_empty() {
                            result.stdout_closed = true;
                        } else {
                            result.stdout.extend_from_slice(&data);
                        }
                    } else if id == stream_id + 1 {
                        if data.is_empty() {
                            result.stderr_closed = true;
                        } else {
                            result.stderr.extend_from_slice(&data);
                        }
                    } else {
                        panic!("unexpected data on stream {id}");
                    }
                }
                Some(Incoming::Message(GuestResponse::Exited {
                    stream_id: id,
                    code,
                })) => {
                    assert_eq!(id, stream_id);
                    result.code = code;
                    return result;
                }
                Some(Incoming::Message(GuestResponse::StreamError { stream_id, message })) => {
                    panic!("unexpected stream error on {stream_id}: {message}");
                }
                Some(Incoming::Message(message)) => panic!("unexpected message {message:?}"),
                None => panic!("connection closed before process exited"),
            }
        }
    }

    #[tokio::test]
    async fn hello_replies_with_protocol_version() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await
            .expect("send hello");
            match recv_message(&mut node).await {
                GuestResponse::Hello {
                    protocol_version,
                    agent_version,
                    ..
                } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    assert_eq!(agent_version, crate::VERSION);
                }
                other => panic!("expected hello, got {other:?}"),
            }
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn hello_with_different_version_replies_then_closes() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION + 1,
            })
            .await
            .expect("send hello");
            match recv_message(&mut node).await {
                GuestResponse::Hello {
                    protocol_version, ..
                } => assert_eq!(protocol_version, PROTOCOL_VERSION),
                other => panic!("expected hello, got {other:?}"),
            }
            assert!(node.recv().await.expect("recv eof").is_none());
            server
                .await
                .expect("serve task panicked")
                .expect("serve returned an error");
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_sends_stdout_stderr_and_exit_code() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(
                2,
                &["sh", "-c", "echo out; echo err >&2; exit 3"],
            ))
            .await
            .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.stdout, b"out\n");
            assert_eq!(result.stderr, b"err\n");
            assert!(result.stdout_closed);
            assert!(result.stderr_closed);
            assert_eq!(result.code, 3);
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_with_egress_proxy_sets_proxy_environment() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::with_options(SessionHostOptions {
                agent_commands: BTreeMap::new(),
                gateway_override: None,
                egress_proxy: Some("127.0.0.1:3128".to_string()),
                defaults: Default::default(),
                agent_image: Default::default(),
            }));
            let (mut node, server) = start_guest_with_host(host);
            node.send(&exec_request(2, &["sh", "-c", PRINT_PROXY_ENV]))
                .await
                .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 0);
            let expected = [
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "127.0.0.1,localhost",
                "127.0.0.1,localhost",
            ];
            let expected = expected.join("\n") + "\n";
            assert_eq!(
                String::from_utf8(result.stdout).expect("stdout is utf-8"),
                expected
            );
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_request_env_overrides_egress_proxy_environment() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::with_options(SessionHostOptions {
                agent_commands: BTreeMap::new(),
                gateway_override: None,
                egress_proxy: Some("127.0.0.1:3128".to_string()),
                defaults: Default::default(),
                agent_image: Default::default(),
            }));
            let (mut node, server) = start_guest_with_host(host);
            let mut env = BTreeMap::new();
            env.insert(
                "HTTP_PROXY".to_string(),
                "http://request-proxy:9000".to_string(),
            );
            env.insert("no_proxy".to_string(), "internal.example".to_string());
            node.send(&GuestRequest::Exec {
                stream_id: 2,
                argv: vec!["sh".into(), "-c".into(), PRINT_PROXY_ENV.into()],
                env,
                cwd: None,
                pty: None,
            })
            .await
            .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 0);
            let expected = [
                "http://request-proxy:9000",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "http://127.0.0.1:3128",
                "127.0.0.1,localhost",
                "internal.example",
            ];
            let expected = expected.join("\n") + "\n";
            assert_eq!(
                String::from_utf8(result.stdout).expect("stdout is utf-8"),
                expected
            );
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_without_egress_proxy_does_not_add_proxy_environment() {
        if !enter_without_proxy_env(
            "server::tests::exec_without_egress_proxy_does_not_add_proxy_environment",
        ) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["sh", "-c", PRINT_PROXY_ENV]))
                .await
                .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 0);
            assert_eq!(
                String::from_utf8(result.stdout).expect("stdout is utf-8"),
                "unset\n".repeat(PROXY_ENV_VARS.len())
            );
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_cat_echoes_stdin_and_exits_after_empty_frame() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["cat"]))
                .await
                .expect("send exec");
            node.send_data(2, Bytes::from_static(b"hello\n"))
                .await
                .expect("send stdin");

            let mut echoed = Vec::new();
            while echoed.len() < 6 {
                let (id, data) = recv_data(&mut node).await;
                assert_eq!(id, 2);
                assert!(!data.is_empty());
                echoed.extend_from_slice(&data);
            }
            assert_eq!(echoed, b"hello\n");

            node.send_data(2, Bytes::new()).await.expect("close stdin");
            let result = wait_for_exit(&mut node, 2).await;
            assert!(result.stdout_closed);
            assert!(result.stderr_closed);
            assert_eq!(result.code, 0);
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_and_terminal_create_missing_working_directory() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let counter = TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir()
                .join(format!("sf-guest-workdir-{}-{counter}", std::process::id()));
            let exec_dir = base.join("exec").join("nested");
            let exec_text = exec_dir.to_str().expect("exec path is utf-8").to_string();
            node.send(&GuestRequest::Exec {
                stream_id: 2,
                argv: vec!["sh".into(), "-c".into(), "pwd".into()],
                env: BTreeMap::new(),
                cwd: Some(exec_text.clone()),
                pty: None,
            })
            .await
            .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 0);
            assert_eq!(
                String::from_utf8(result.stdout)
                    .expect("stdout is utf-8")
                    .trim(),
                exec_text
            );
            assert!(exec_dir.is_dir());

            let terminal_dir = base.join("terminal").join("nested");
            let terminal_text = terminal_dir
                .to_str()
                .expect("terminal path is utf-8")
                .to_string();
            node.send(&GuestRequest::Exec {
                stream_id: 4,
                argv: vec!["sh".into(), "-c".into(), "pwd".into()],
                env: BTreeMap::new(),
                cwd: Some(terminal_text),
                pty: Some(TerminalSize { cols: 80, rows: 24 }),
            })
            .await
            .expect("send pty exec");
            let result = wait_for_exit(&mut node, 4).await;
            assert_eq!(result.code, 0);
            assert!(terminal_dir.is_dir());
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("nested"),
                "unexpected terminal output: {}",
                String::from_utf8_lossy(&result.stdout)
            );

            let _ = tokio::fs::remove_dir_all(&base).await;
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_with_pty_reports_a_terminal_path() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&GuestRequest::Exec {
                stream_id: 2,
                argv: vec!["sh".into(), "-c".into(), "tty".into()],
                env: BTreeMap::new(),
                cwd: None,
                pty: Some(TerminalSize { cols: 80, rows: 24 }),
            })
            .await
            .expect("send pty exec");
            let result = wait_for_exit(&mut node, 2).await;
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                stdout.contains("/dev/pts/"),
                "unexpected output: {stdout:?}"
            );
            assert!(result.stdout_closed);
            assert!(!result.stderr_closed);
            assert_eq!(result.code, 0);
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn signal_terminates_process_with_128_plus_signal_code() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["sleep", "60"]))
                .await
                .expect("send exec");
            node.send(&GuestRequest::Signal {
                stream_id: 2,
                signal: 15,
            })
            .await
            .expect("send signal");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 143);
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn write_then_read_file_round_trips_and_applies_mode() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let counter = TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("sf-guest-test-{}-{counter}", std::process::id()));
            let path = dir.join("nested").join("data.bin");
            let path_string = path.to_str().expect("temp path is utf-8").to_string();
            let contents: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();

            node.send(&GuestRequest::WriteFile {
                stream_id: 2,
                path: path_string.clone(),
                mode: 0o640,
            })
            .await
            .expect("send write file");
            node.send_data(2, Bytes::from(contents.clone()))
                .await
                .expect("send file data");
            node.send_data(2, Bytes::new())
                .await
                .expect("send end of file");
            let ack = recv_until_empty(&mut node, 2).await;
            assert!(ack.is_empty());

            let metadata = tokio::fs::metadata(&path).await.expect("file metadata");
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
            let written = tokio::fs::read(&path).await.expect("read written file");
            assert_eq!(written, contents);

            node.send(&GuestRequest::ReadFile {
                stream_id: 4,
                path: path_string,
            })
            .await
            .expect("send read file");
            let read_back = recv_until_empty(&mut node, 4).await;
            assert_eq!(read_back, contents);

            let _ = tokio::fs::remove_dir_all(&dir).await;
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn tcp_connect_relays_bytes_both_ways() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind echo server");
            let port = listener.local_addr().expect("local addr").port();
            let echo_server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 1024];
                loop {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let n = socket.read(&mut buf).await.expect("read from client");
                    if n == 0 {
                        break;
                    }
                    socket.write_all(&buf[..n]).await.expect("write to client");
                }
            });

            node.send(&GuestRequest::TcpConnect { stream_id: 2, port })
                .await
                .expect("send tcp connect");
            node.send_data(2, Bytes::from_static(b"ping"))
                .await
                .expect("send tcp data");

            let mut echoed = Vec::new();
            while echoed.len() < 4 {
                let (id, data) = recv_data(&mut node).await;
                assert_eq!(id, 2);
                echoed.extend_from_slice(&data);
            }
            assert_eq!(echoed, b"ping");

            node.send_data(2, Bytes::new())
                .await
                .expect("close tcp input");
            let rest = recv_until_empty(&mut node, 2).await;
            assert!(rest.is_empty());
            echo_server.await.expect("echo server task");
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    /// Connects to port 1, which is privileged and unused; binding and releasing
    /// an ephemeral port is racy with tests running in parallel.
    #[tokio::test]
    async fn tcp_connect_to_refused_port_returns_stream_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let port = 1;

            node.send(&GuestRequest::TcpConnect { stream_id: 2, port })
                .await
                .expect("send tcp connect");
            match recv_message(&mut node).await {
                GuestResponse::StreamError { stream_id, message } => {
                    assert_eq!(stream_id, 2);
                    assert!(message.contains("connect"), "unexpected message: {message}");
                }
                other => panic!("expected stream error, got {other:?}"),
            }
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_of_missing_program_returns_stream_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["/definitely/not/a/program"]))
                .await
                .expect("send exec");
            match recv_message(&mut node).await {
                GuestResponse::StreamError { stream_id, message } => {
                    assert_eq!(stream_id, 2);
                    assert!(!message.is_empty());
                }
                other => panic!("expected stream error, got {other:?}"),
            }
            node.send(&GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await
            .expect("send hello");
            assert!(matches!(
                recv_message(&mut node).await,
                GuestResponse::Hello { .. }
            ));
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn reusing_a_live_stream_id_returns_stream_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["sleep", "60"]))
                .await
                .expect("send first exec");
            node.send(&exec_request(2, &["sleep", "60"]))
                .await
                .expect("send second exec");
            match recv_message(&mut node).await {
                GuestResponse::StreamError { stream_id, message } => {
                    assert_eq!(stream_id, 2);
                    assert!(
                        message.contains("already in use"),
                        "unexpected message: {message}"
                    );
                }
                other => panic!("expected stream error, got {other:?}"),
            }
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_start_with_unknown_agent_returns_session_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let session_id = SessionId::new();
            node.send(&GuestRequest::SessionStart {
                session_id,
                agent: "unknown-agent".into(),
                model: "provider/model".into(),
                gateway_url: "http://127.0.0.1:8080".into(),
                gateway_token: "token".into(),
                goal_file_token: None,
                gateway_api: sf_proto::GatewayApi::default(),
                cwd: "/tmp".into(),
                instructions: String::new(),
                goal_tools: false,
                memory_tools: false,
                resume: false,
                next_local_seq: 0,
            })
            .await
            .expect("send session start");
            match recv_message(&mut node).await {
                GuestResponse::SessionError {
                    session_id: id,
                    message,
                } => {
                    assert_eq!(id, session_id);
                    assert!(
                        message.contains("unknown agent"),
                        "unexpected message: {message}"
                    );
                }
                other => panic!("expected session error, got {other:?}"),
            }
            node.send(&GuestRequest::EventsAck {
                session_id,
                local_seq: 1,
            })
            .await
            .expect("send events ack");
            node.send(&GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await
            .expect("send hello");
            assert!(matches!(
                recv_message(&mut node).await,
                GuestResponse::Hello { .. }
            ));
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_start_with_uncreatable_working_directory_reports_the_directory() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let counter = TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir()
                .join(format!("sf-guest-blocked-{}-{counter}", std::process::id()));
            tokio::fs::create_dir_all(&base).await.expect("create base");
            let blocker = base.join("blocker");
            tokio::fs::write(&blocker, b"not a directory")
                .await
                .expect("write blocker");
            let target = blocker.join("work");
            let target_text = target.to_str().expect("target path is utf-8").to_string();
            let session_id = SessionId::new();
            node.send(&GuestRequest::SessionStart {
                session_id,
                agent: "opencode".into(),
                model: "test-model".into(),
                gateway_url: "http://127.0.0.1:8080".into(),
                gateway_token: "token".into(),
                goal_file_token: None,
                gateway_api: sf_proto::GatewayApi::default(),
                cwd: target_text.clone(),
                instructions: String::new(),
                goal_tools: false,
                memory_tools: false,
                resume: false,
                next_local_seq: 0,
            })
            .await
            .expect("send session start");
            match recv_message(&mut node).await {
                GuestResponse::SessionError {
                    session_id: id,
                    message,
                } => {
                    assert_eq!(id, session_id);
                    assert!(message.contains(&target_text), "message was {message:?}");
                    assert!(
                        !message.contains("failed to spawn"),
                        "message was {message:?}"
                    );
                }
                other => panic!("expected session error, got {other:?}"),
            }
            let _ = tokio::fs::remove_dir_all(&base).await;
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn dropping_client_kills_running_process() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            node.send(&exec_request(2, &["sh", "-c", "echo $$; exec sleep 60"]))
                .await
                .expect("send exec");
            let (id, data) = recv_data(&mut node).await;
            assert_eq!(id, 2);
            let pid: i32 = std::str::from_utf8(&data)
                .expect("pid is utf-8")
                .trim()
                .parse()
                .expect("pid is a number");
            assert!(kill(Pid::from_raw(pid), None::<Signal>).is_ok());

            drop(node);
            server
                .await
                .expect("serve task panicked")
                .expect("serve returned an error");

            assert!(
                kill(Pid::from_raw(pid), None::<Signal>).is_err(),
                "process {pid} is still alive after the client disconnected"
            );
        })
        .await
        .expect("test timed out");
    }

    fn find_on_path(program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(metadata) = candidate.metadata()
                        && metadata.permissions().mode() & 0o111 != 0
                    {
                        return Some(candidate);
                    }
                }
                #[cfg(not(unix))]
                {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn fake_agent_command() -> Option<String> {
        static COMMAND: OnceLock<Option<String>> = OnceLock::new();
        COMMAND
            .get_or_init(|| {
                let python = find_on_path("python3")?;
                let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_agent.py");
                Some(
                    serde_json::json!([python.to_string_lossy(), script.to_string_lossy(),])
                        .to_string(),
                )
            })
            .clone()
    }

    fn enter_fake_agent(test_name: &str) -> bool {
        let Some(command) = fake_agent_command() else {
            return false;
        };
        if std::env::var_os("SF_AGENT_COMMAND_OPENCODE").is_some() {
            return true;
        }
        let exe = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg(test_name)
            .env("SF_AGENT_COMMAND_OPENCODE", command)
            .output()
            .expect("run child test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child test {test_name} failed:\n{stdout}\n{stderr}"
        );
        false
    }

    #[derive(Debug)]
    struct Collected {
        durable: Vec<(u64, NewSessionEvent)>,
        live: Vec<NewSessionEvent>,
        errors: Vec<(SessionId, String)>,
    }

    struct SessionClient {
        node: TestNode,
        server: ServerTask,
        collected: Collected,
    }

    impl SessionClient {
        fn new(host: Arc<SessionHost>) -> Self {
            let (node, server) = start_guest_with_host(host);
            Self {
                node,
                server,
                collected: Collected {
                    durable: Vec::new(),
                    live: Vec::new(),
                    errors: Vec::new(),
                },
            }
        }

        fn record(&mut self, message: GuestResponse) {
            match message {
                GuestResponse::SessionEvents {
                    first_local_seq,
                    events,
                    ..
                } => {
                    for (index, event) in events.into_iter().enumerate() {
                        let seq = first_local_seq
                            + u64::try_from(index).expect("event index fits in u64");
                        self.collected.durable.push((seq, event));
                    }
                }
                GuestResponse::SessionLive { event, .. } => self.collected.live.push(event),
                GuestResponse::SessionError {
                    session_id,
                    message,
                } => self.collected.errors.push((session_id, message)),
                other => panic!("unexpected response {other:?}"),
            }
        }

        async fn recv_one(&mut self) {
            let message = recv_message(&mut self.node).await;
            self.record(message);
        }

        async fn hello_barrier(&mut self) {
            self.node
                .send(&GuestRequest::Hello {
                    protocol_version: PROTOCOL_VERSION,
                })
                .await
                .expect("send hello");
            loop {
                match recv_message(&mut self.node).await {
                    GuestResponse::Hello { .. } => return,
                    other => self.record(other),
                }
            }
        }

        async fn wait_for_last(&mut self, predicate: impl Fn(&EventBody) -> bool) {
            let durable_before = self.collected.durable.len();
            let errors_before = self.collected.errors.len();
            while self.collected.errors.len() == errors_before {
                if self.collected.durable.len() > durable_before
                    && self
                        .collected
                        .durable
                        .last()
                        .is_some_and(|(_, event)| predicate(&event.body))
                {
                    return;
                }
                self.recv_one().await;
            }
        }

        async fn wait_for_error(&mut self) {
            let errors_before = self.collected.errors.len();
            while self.collected.errors.len() == errors_before {
                self.recv_one().await;
            }
        }

        async fn start_session(&mut self, session_id: SessionId, model: &str) {
            self.start_session_with_instructions(session_id, model, "")
                .await;
        }

        async fn start_session_with_instructions(
            &mut self,
            session_id: SessionId,
            model: &str,
            instructions: &str,
        ) {
            self.start_session_with(session_id, model, "/tmp", instructions, false, 0)
                .await;
        }

        #[allow(clippy::too_many_arguments)]
        async fn start_session_with(
            &mut self,
            session_id: SessionId,
            model: &str,
            cwd: &str,
            instructions: &str,
            resume: bool,
            next_local_seq: u64,
        ) {
            self.node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: model.into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: cwd.into(),
                    instructions: instructions.into(),
                    goal_tools: false,
                    memory_tools: false,
                    resume,
                    next_local_seq,
                })
                .await
                .expect("send session start");
            self.wait_for_last(|body| matches!(body, EventBody::SessionStarted { .. }))
                .await;
        }

        async fn prompt(&mut self, session_id: SessionId, run_id: RunId, text: &str) {
            self.node
                .send(&GuestRequest::SessionPrompt {
                    session_id,
                    run_id,
                    text: text.into(),
                })
                .await
                .expect("send session prompt");
        }

        async fn cancel(&mut self, session_id: SessionId) {
            self.node
                .send(&GuestRequest::SessionCancel { session_id })
                .await
                .expect("send session cancel");
        }

        async fn respond_approval(
            &mut self,
            session_id: SessionId,
            approval_id: ApprovalId,
            allowed: bool,
        ) {
            self.node
                .send(&GuestRequest::ApprovalRespond {
                    session_id,
                    approval_id,
                    allowed,
                })
                .await
                .expect("send approval response");
        }

        async fn ack(&mut self, session_id: SessionId, local_seq: u64) {
            self.node
                .send(&GuestRequest::EventsAck {
                    session_id,
                    local_seq,
                })
                .await
                .expect("send events ack");
            self.node
                .send(&GuestRequest::Hello {
                    protocol_version: PROTOCOL_VERSION,
                })
                .await
                .expect("send hello");
            match recv_message(&mut self.node).await {
                GuestResponse::Hello { .. } => {}
                other => panic!("expected hello, got {other:?}"),
            }
        }

        fn bodies(&self) -> Vec<&EventBody> {
            self.collected
                .durable
                .iter()
                .map(|(_, event)| &event.body)
                .collect()
        }

        fn assert_consecutive_seqs(&self) {
            for (index, (seq, _)) in self.collected.durable.iter().enumerate() {
                assert_eq!(*seq, u64::try_from(index).expect("index fits") + 1);
            }
        }

        async fn finish(self) {
            let Self { node, server, .. } = self;
            finish_guest(node, server).await;
        }
    }

    #[tokio::test]
    async fn host_command_override_launches_the_given_agent() {
        let Some(command) = fake_agent_command() else {
            return;
        };
        let argv: Vec<String> = serde_json::from_str(&command).expect("command is a json array");
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::with_agent_commands(
                [("opencode".to_owned(), argv)].into_iter().collect(),
            ));
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            assert!(client.collected.errors.is_empty());
            let bodies = client.bodies();
            assert!(bodies.iter().any(|body| matches!(
                body,
                EventBody::MessageCompleted { role: Role::Assistant, text, .. } if text == "hello world"
            )));
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_hello_streams_deltas_and_completes() {
        if !enter_fake_agent("server::tests::session_hello_streams_deltas_and_completes") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            assert!(matches!(
                &client.bodies()[0],
                EventBody::SessionStarted { agent, model }
                    if agent == "opencode" && model == "test-model"
            ));

            let run_id = RunId::new();
            client.prompt(session_id, run_id, "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            assert!(client.collected.errors.is_empty());
            client.assert_consecutive_seqs();
            let bodies = client.bodies();
            assert_eq!(bodies.len(), 5);
            assert!(matches!(bodies[1], EventBody::RunStarted));
            assert!(matches!(
                bodies[2],
                EventBody::MessageCompleted {
                    role: Role::User,
                    channel: Channel::Text,
                    text,
                } if text == "hello"
            ));
            assert!(matches!(
                bodies[3],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello world"
            ));
            assert!(matches!(
                bodies[4],
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn
                }
            ));
            assert!(
                !client
                    .collected
                    .durable
                    .iter()
                    .any(|(_, event)| matches!(event.body, EventBody::MessageDelta { .. }))
            );
            assert_eq!(client.collected.durable[1].1.run_id, Some(run_id));
            assert_eq!(client.collected.live.len(), 2);
            assert!(matches!(
                &client.collected.live[0].body,
                EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello "
            ));
            assert!(matches!(
                &client.collected.live[1].body,
                EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "world"
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_think_flushes_thought_before_text() {
        if !enter_fake_agent("server::tests::session_think_flushes_thought_before_text") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            let run_id = RunId::new();
            client.prompt(session_id, run_id, "think").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 6);
            assert!(matches!(
                bodies[3],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Thought,
                    text,
                } if text == "thinking..."
            ));
            assert!(matches!(
                bodies[4],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "the answer"
            ));
            assert_eq!(client.collected.live.len(), 3);
            assert!(matches!(
                &client.collected.live[0].body,
                EventBody::MessageDelta {
                    channel: Channel::Thought,
                    text,
                    ..
                } if text == "thinking..."
            ));
            assert!(matches!(
                &client.collected.live[1].body,
                EventBody::MessageDelta {
                    channel: Channel::Text,
                    text,
                    ..
                } if text == "the "
            ));
            assert!(matches!(
                &client.collected.live[2].body,
                EventBody::MessageDelta {
                    channel: Channel::Text,
                    text,
                    ..
                } if text == "answer"
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_tool_emits_tool_calls_with_output() {
        if !enter_fake_agent("server::tests::session_tool_emits_tool_calls_with_output") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "tool").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 7);
            assert!(matches!(
                bodies[3],
                EventBody::ToolCall {
                    tool_call_id,
                    title,
                    kind: ToolKind::Execute,
                    status: ToolStatus::Pending,
                    output: None,
                    ..
                } if tool_call_id == "call_1" && title == "Run command"
            ));
            assert!(matches!(
                bodies[4],
                EventBody::ToolCall {
                    tool_call_id,
                    title,
                    kind: ToolKind::Execute,
                    status: ToolStatus::Completed,
                    output: Some(output),
                    ..
                } if tool_call_id == "call_1"
                    && title == "Run command"
                    && output == "tool output"
            ));
            assert!(matches!(
                bodies[5],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "done"
            ));
            assert_eq!(client.collected.live.len(), 1);
            assert!(matches!(
                &client.collected.live[0].body,
                EventBody::MessageDelta { text, .. } if text == "done"
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_tool_call_enriches_path_and_diff() {
        if !enter_fake_agent("server::tests::session_tool_call_enriches_path_and_diff") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "write").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            let bodies = client.bodies();
            assert!(matches!(
                bodies[3],
                EventBody::ToolCall {
                    tool_call_id,
                    title,
                    kind: ToolKind::Edit,
                    status: ToolStatus::Pending,
                    output: None,
                    ..
                } if tool_call_id == "call_write" && title == "write"
            ));
            assert!(matches!(
                bodies[4],
                EventBody::ToolCall {
                    tool_call_id,
                    title,
                    status: ToolStatus::InProgress,
                    ..
                } if tool_call_id == "call_write" && title == "write notes.txt"
            ));
            let expected_diff = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,4 +1,4 @@\n alpha\n-beta\n+BETA\n gamma\n delta\n";
            assert!(matches!(
                bodies[5],
                EventBody::ToolCall {
                    tool_call_id,
                    title,
                    status: ToolStatus::Completed,
                    output: Some(output),
                    output_blob: None,
                    ..
                } if tool_call_id == "call_write"
                    && title == "write notes.txt"
                    && output == expected_diff
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_plan_emits_plan_updated() {
        if !enter_fake_agent("server::tests::session_plan_emits_plan_updated") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "plan").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 5);
            assert!(matches!(
                bodies[3],
                EventBody::PlanUpdated { entries }
                    if entries.len() == 2
                        && entries[0].content == "step one"
                        && entries[0].status == "pending"
                        && entries[1].content == "step two"
                        && entries[1].status == "in_progress"
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_approval_allow_and_deny_reach_agent() {
        if !enter_fake_agent("server::tests::session_approval_allow_and_deny_reach_agent") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;

            client.prompt(session_id, RunId::new(), "ask").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::ApprovalRequested { .. }))
                .await;
            let approval_id = match &client.collected.durable.last().expect("approval").1.body {
                EventBody::ApprovalRequested {
                    approval_id,
                    summary,
                } => {
                    assert_eq!(summary, "Delete file");
                    *approval_id
                }
                other => panic!("expected approval, got {other:?}"),
            };
            client.respond_approval(session_id, approval_id, true).await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(matches!(
                client.collected.durable[client.collected.durable.len() - 2]
                    .1
                    .body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    ref text,
                } if text == "chosen: allow"
            ));

            client.prompt(session_id, RunId::new(), "ask").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::ApprovalRequested { .. }))
                .await;
            let approval_id = match &client.collected.durable.last().expect("approval").1.body {
                EventBody::ApprovalRequested { approval_id, .. } => *approval_id,
                other => panic!("expected approval, got {other:?}"),
            };
            client
                .respond_approval(session_id, approval_id, false)
                .await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(matches!(
                client.collected.durable[client.collected.durable.len() - 2]
                    .1
                    .body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    ref text,
                } if text == "chosen: reject"
            ));

            client
                .respond_approval(session_id, ApprovalId::new(), true)
                .await;
            client.wait_for_error().await;
            assert!(
                client.collected.errors[0].1.contains("unknown approval id"),
                "unexpected error: {}",
                client.collected.errors[0].1
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn repeated_approval_answer_is_acknowledged_and_applied_once() {
        if !enter_fake_agent(
            "server::tests::repeated_approval_answer_is_acknowledged_and_applied_once",
        ) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "ask").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::ApprovalRequested { .. }))
                .await;
            let approval_id = match &client.collected.durable.last().expect("approval").1.body {
                EventBody::ApprovalRequested { approval_id, .. } => *approval_id,
                other => panic!("expected approval, got {other:?}"),
            };
            client.respond_approval(session_id, approval_id, true).await;
            client.respond_approval(session_id, approval_id, true).await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            client.hello_barrier().await;
            assert!(
                client.collected.errors.is_empty(),
                "unexpected errors: {:?}",
                client.collected.errors
            );
            let run_completed = client
                .bodies()
                .iter()
                .filter(|body| matches!(body, EventBody::RunCompleted { .. }))
                .count();
            let chosen = client
                .bodies()
                .iter()
                .filter(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            text,
                            ..
                        } if text == "chosen: allow"
                    )
                })
                .count();
            assert_eq!(run_completed, 1);
            assert_eq!(chosen, 1);
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_cancel_produces_cancelled_run_completed() {
        if !enter_fake_agent("server::tests::session_cancel_produces_cancelled_run_completed") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "slow").await;
            client
                .wait_for_last(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            ..
                        }
                    )
                })
                .await;
            client.cancel(session_id).await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 4);
            assert!(matches!(
                bodies[3],
                EventBody::RunCompleted {
                    stop_reason: StopReason::Cancelled
                }
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_crash_emits_run_failed_and_session_ended() {
        if !enter_fake_agent("server::tests::session_crash_emits_run_failed_and_session_ended") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "crash").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::SessionEnded { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 5);
            assert!(matches!(
                bodies[3],
                EventBody::RunFailed { error } if !error.is_empty()
            ));
            assert!(matches!(
                bodies[4],
                EventBody::SessionEnded {
                    status: SessionStatus::Failed,
                    reason: Some(reason),
                } if !reason.is_empty()
            ));

            client.prompt(session_id, RunId::new(), "hello").await;
            client.wait_for_error().await;
            assert!(
                client.collected.errors[0]
                    .1
                    .contains("session is not running")
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_boom_emits_run_failed() {
        if !enter_fake_agent("server::tests::session_boom_emits_run_failed") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "boom").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunFailed { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 4);
            assert!(matches!(
                bodies[3],
                EventBody::RunFailed { error } if error.contains("boom")
            ));
            assert!(
                !bodies
                    .iter()
                    .any(|body| matches!(body, EventBody::SessionEnded { .. }))
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_empty_turn_emits_run_failed() {
        if !enter_fake_agent("server::tests::session_empty_turn_emits_run_failed") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "empty").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunFailed { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 4);
            assert!(matches!(
                &bodies[3],
                EventBody::RunFailed { error }
                    if error.contains("no assistant output") && error.contains("no tool call")
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_refusal_emits_run_failed() {
        if !enter_fake_agent("server::tests::session_refusal_emits_run_failed") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "refusal").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunFailed { .. }))
                .await;

            let bodies = client.bodies();
            assert_eq!(bodies.len(), 4);
            assert!(matches!(
                &bodies[3],
                EventBody::RunFailed { error } if error.contains("refused")
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn second_prompt_during_run_is_refused() {
        if !enter_fake_agent("server::tests::second_prompt_during_run_is_refused") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            client.prompt(session_id, RunId::new(), "slow").await;
            client
                .wait_for_last(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            ..
                        }
                    )
                })
                .await;
            client.prompt(session_id, RunId::new(), "hello").await;
            client.wait_for_error().await;
            assert!(
                client.collected.errors[0].1.contains("already in progress"),
                "unexpected error: {}",
                client.collected.errors[0].1
            );

            client.cancel(session_id).await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(matches!(
                client.bodies().last().expect("run completed"),
                EventBody::RunCompleted {
                    stop_reason: StopReason::Cancelled
                }
            ));
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn duplicate_prompt_while_running_is_acknowledged_without_starting_a_run() {
        if !enter_fake_agent(
            "server::tests::duplicate_prompt_while_running_is_acknowledged_without_starting_a_run",
        ) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            let run_id = RunId::new();
            client.prompt(session_id, run_id, "slow").await;
            client
                .wait_for_last(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            ..
                        }
                    )
                })
                .await;
            client.prompt(session_id, run_id, "slow").await;
            client.hello_barrier().await;
            assert!(
                client.collected.errors.is_empty(),
                "unexpected errors: {:?}",
                client.collected.errors
            );
            let run_started = client
                .bodies()
                .iter()
                .filter(|body| matches!(body, EventBody::RunStarted))
                .count();
            let user_prompts = client
                .bodies()
                .iter()
                .filter(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            text,
                            ..
                        } if text == "slow"
                    )
                })
                .count();
            assert_eq!(run_started, 1);
            assert_eq!(user_prompts, 1);
            client.cancel(session_id).await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(client.collected.errors.is_empty());
            assert_eq!(
                client
                    .bodies()
                    .iter()
                    .filter(|body| matches!(body, EventBody::RunStarted))
                    .count(),
                1
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn duplicate_prompt_after_finish_is_acknowledged_without_prompting_again() {
        if !enter_fake_agent(
            "server::tests::duplicate_prompt_after_finish_is_acknowledged_without_prompting_again",
        ) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            let run_id = RunId::new();
            client.prompt(session_id, run_id, "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            client.prompt(session_id, run_id, "hello").await;
            client.hello_barrier().await;
            assert!(
                client.collected.errors.is_empty(),
                "unexpected errors: {:?}",
                client.collected.errors
            );
            let run_started = client
                .bodies()
                .iter()
                .filter(|body| matches!(body, EventBody::RunStarted))
                .count();
            let user_prompts = client
                .bodies()
                .iter()
                .filter(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            text,
                            ..
                        } if text == "hello"
                    )
                })
                .count();
            let assistant_messages = client
                .bodies()
                .iter()
                .filter(|body| {
                    matches!(
                        body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            text,
                            ..
                        } if text == "hello world"
                    )
                })
                .count();
            assert_eq!(run_started, 1);
            assert_eq!(user_prompts, 1);
            assert_eq!(assistant_messages, 1);
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn sixty_fifth_distinct_run_id_evicts_the_first() {
        if !enter_fake_agent("server::tests::sixty_fifth_distinct_run_id_evicts_the_first") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            let first_run = RunId::new();
            client.prompt(session_id, first_run, "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            let mut latest_run = first_run;
            for _ in 1..65 {
                let run_id = RunId::new();
                client.prompt(session_id, run_id, "hello").await;
                client
                    .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                    .await;
                latest_run = run_id;
            }
            assert_eq!(
                client
                    .bodies()
                    .iter()
                    .filter(|body| matches!(body, EventBody::RunStarted))
                    .count(),
                65
            );
            client.prompt(session_id, first_run, "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert_eq!(
                client
                    .bodies()
                    .iter()
                    .filter(|body| matches!(body, EventBody::RunStarted))
                    .count(),
                66
            );
            assert_eq!(
                client
                    .collected
                    .durable
                    .iter()
                    .filter(|(_, event)| {
                        matches!(event.body, EventBody::RunStarted)
                            && event.run_id == Some(first_run)
                    })
                    .count(),
                2
            );
            client.prompt(session_id, latest_run, "hello").await;
            client.hello_barrier().await;
            assert!(
                client.collected.errors.is_empty(),
                "unexpected errors: {:?}",
                client.collected.errors
            );
            assert_eq!(
                client
                    .bodies()
                    .iter()
                    .filter(|body| matches!(body, EventBody::RunStarted))
                    .count(),
                66
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn attach_retries_agent_server_unavailable_before_reporting_resumed_session() {
        let host_root = temp_dir("attach-ready-retry-root");
        let ready_log = host_root.join("ready.log");
        let env = BTreeMap::from([
            ("SF_FAKE_AGENT_READY_FAILURES".to_owned(), "1".to_owned()),
            (
                "SF_FAKE_AGENT_READY_LOG".to_owned(),
                ready_log.to_string_lossy().into_owned(),
            ),
        ]);
        let Some(host) = fake_host_with_env(&host_root, env) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let session_id = SessionId::new();
            let mut first = SessionClient::new(Arc::clone(&host));
            first.start_session(session_id, "test-model").await;
            first.finish().await;

            let mut second = SessionClient::new(Arc::clone(&host));
            second
                .node
                .send(&GuestRequest::SessionAttach { session_id })
                .await
                .expect("send session attach");
            second.hello_barrier().await;
            assert!(
                second.collected.errors.is_empty(),
                "attach reported an error after the agent recovered: {:?}",
                second.collected.errors
            );

            second.prompt(session_id, RunId::new(), "hello").await;
            second
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(second.collected.errors.is_empty());
            assert_eq!(
                second
                    .bodies()
                    .iter()
                    .filter(|body| matches!(body, EventBody::RunStarted))
                    .count(),
                1
            );
            assert!(second.bodies().iter().any(|body| matches!(
                body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello world"
            )));
            assert_eq!(
                std::fs::read_to_string(&ready_log).expect("read ready log"),
                "unavailable\nok\n"
            );
            second.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn persistent_agent_server_unavailable_fails_run_once() {
        let host_root = temp_dir("attach-ready-persistent-root");
        let env = BTreeMap::from([
            ("SF_FAKE_AGENT_READY_FAILURES".to_owned(), "-1".to_owned()),
            (
                "SF_FAKE_AGENT_SERVER_UNAVAILABLE".to_owned(),
                "1".to_owned(),
            ),
        ]);
        let Some(host) = fake_host_with_env(&host_root, env) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let session_id = SessionId::new();
            let mut first = SessionClient::new(Arc::clone(&host));
            first.start_session(session_id, "test-model").await;
            first.finish().await;

            let mut second = SessionClient::new(Arc::clone(&host));
            second
                .node
                .send(&GuestRequest::SessionAttach { session_id })
                .await
                .expect("send session attach");
            second.hello_barrier().await;
            assert_eq!(second.collected.errors.len(), 1);
            assert!(
                second.collected.errors[0]
                    .1
                    .contains("agent did not become ready"),
                "unexpected attach error: {:?}",
                second.collected.errors
            );

            second.prompt(session_id, RunId::new(), "hello").await;
            second
                .wait_for_last(|body| matches!(body, EventBody::RunFailed { .. }))
                .await;
            let failed: Vec<&str> = second
                .bodies()
                .into_iter()
                .filter_map(|body| match body {
                    EventBody::RunFailed { error } => Some(error.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                failed,
                vec!["json-rpc error -32603: Internal error: OpenCode server is unavailable"]
            );
            assert!(
                !second
                    .bodies()
                    .iter()
                    .any(|body| matches!(body, EventBody::RunCompleted { .. }))
            );
            second.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn session_attach_resends_buffered_events_with_original_local_seqs() {
        if !enter_fake_agent(
            "server::tests::session_attach_resends_buffered_events_with_original_local_seqs",
        ) {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let session_id = SessionId::new();
            let mut first = SessionClient::new(Arc::clone(&host));
            first.start_session(session_id, "test-model").await;
            first.prompt(session_id, RunId::new(), "hello").await;
            first
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            first.assert_consecutive_seqs();
            assert_eq!(first.collected.durable.len(), 5);
            first.ack(session_id, 3).await;
            first.finish().await;

            let mut second = SessionClient::new(Arc::clone(&host));
            second
                .node
                .send(&GuestRequest::SessionAttach { session_id })
                .await
                .expect("send session attach");
            second
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(second.collected.errors.is_empty());
            let seqs: Vec<u64> = second
                .collected
                .durable
                .iter()
                .map(|(seq, _)| *seq)
                .collect();
            assert_eq!(seqs, vec![4, 5]);
            let bodies = second.bodies();
            assert_eq!(bodies.len(), 2);
            assert!(matches!(
                bodies[0],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello world"
            ));
            assert!(matches!(
                bodies[1],
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn
                }
            ));
            second.finish().await;
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_attach_unknown_session_returns_error_without_starting_an_agent() {
        let host_root = temp_dir("attach-root");
        let dump_dir = temp_dir("attach-dump");
        let Some(host) = fake_host_with_dump(&host_root, &dump_dir) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client
                .node
                .send(&GuestRequest::SessionAttach { session_id })
                .await
                .expect("send session attach");
            client.wait_for_error().await;
            assert_eq!(client.collected.errors.len(), 1);
            let (failed_session, message) = &client.collected.errors[0];
            assert_eq!(*failed_session, session_id);
            assert!(
                message.contains("not running"),
                "unexpected error: {message}"
            );
            assert!(client.collected.durable.is_empty());
            assert!(
                std::fs::read_dir(&dump_dir)
                    .expect("read dump dir")
                    .next()
                    .is_none(),
                "an agent process was started for an unknown session"
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
        let _ = std::fs::remove_dir_all(&dump_dir);
    }

    #[tokio::test]
    async fn unacknowledged_events_are_resent_after_reconnect() {
        if !enter_fake_agent("server::tests::unacknowledged_events_are_resent_after_reconnect") {
            return;
        }
        tokio::time::timeout(TEST_TIMEOUT, async {
            let host = Arc::new(SessionHost::new());
            let session_id = SessionId::new();
            let mut first = SessionClient::new(Arc::clone(&host));
            first.start_session(session_id, "test-model").await;
            first.prompt(session_id, RunId::new(), "hello").await;
            first
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            first.assert_consecutive_seqs();
            assert_eq!(first.collected.durable.len(), 5);
            first.ack(session_id, 3).await;
            first.finish().await;

            let mut second = SessionClient::new(Arc::clone(&host));
            second
                .node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: "test-model".into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/tmp".into(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: false,
                    next_local_seq: 0,
                })
                .await
                .expect("send reattach");
            second
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(second.collected.errors.is_empty());
            let seqs: Vec<u64> = second
                .collected
                .durable
                .iter()
                .map(|(seq, _)| *seq)
                .collect();
            assert_eq!(seqs, vec![4, 5]);
            let bodies = second.bodies();
            assert_eq!(bodies.len(), 2);
            assert!(matches!(
                bodies[0],
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello world"
            ));
            assert!(matches!(
                bodies[1],
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn
                }
            ));
            second.ack(session_id, 5).await;
            second.finish().await;

            let mut third = SessionClient::new(Arc::clone(&host));
            third
                .node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: "test-model".into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/tmp".into(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: false,
                    next_local_seq: 0,
                })
                .await
                .expect("send reattach");
            third
                .node
                .send(&GuestRequest::Hello {
                    protocol_version: PROTOCOL_VERSION,
                })
                .await
                .expect("send hello");
            match recv_message(&mut third.node).await {
                GuestResponse::Hello { .. } => {}
                other => panic!("expected hello without resent events, got {other:?}"),
            }
            third.finish().await;
        })
        .await
        .expect("test timed out");
    }

    fn temp_dir(label: &str) -> PathBuf {
        let counter = TEST_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("sf-guest-{label}-{}-{counter}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn fake_host_with_dump(sessions_root: &Path, dump_dir: &Path) -> Option<Arc<SessionHost>> {
        fake_host_with_env(
            sessions_root,
            BTreeMap::from([(
                "SF_FAKE_AGENT_DUMP_DIR".to_owned(),
                dump_dir.to_string_lossy().into_owned(),
            )]),
        )
    }

    fn fake_host_with_env(
        sessions_root: &Path,
        env: BTreeMap<String, String>,
    ) -> Option<Arc<SessionHost>> {
        let command = fake_agent_command()?;
        let argv: Vec<String> = serde_json::from_str(&command).expect("fake agent json");
        let host = SessionHost::with_options(SessionHostOptions {
            agent_commands: [("opencode".to_owned(), argv)].into_iter().collect(),
            gateway_override: None,
            egress_proxy: None,
            defaults: crate::config::ImageDefaults {
                env,
                ..Default::default()
            },
            agent_image: Default::default(),
        })
        .with_sessions_root(sessions_root.to_path_buf());
        Some(Arc::new(host))
    }

    fn fake_agent_env(sessions_file: &Path, capabilities: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "SF_FAKE_AGENT_SESSIONS_FILE".to_owned(),
                sessions_file.to_string_lossy().into_owned(),
            ),
            (
                "SF_FAKE_AGENT_CAPABILITIES".to_owned(),
                capabilities.to_owned(),
            ),
        ])
    }

    fn write_acp_session_file(host_root: &Path, session_id: SessionId, contents: &str) {
        let dir = host_root.join(session_id.to_string());
        std::fs::create_dir_all(&dir).expect("create session dir");
        std::fs::write(dir.join("acp.json"), contents).expect("write acp.json");
    }

    #[tokio::test]
    async fn start_without_resume_writes_acp_session_and_keeps_todays_events() {
        let host_root = temp_dir("start-record-root");
        let sessions_file = host_root.join("conversations.json");
        let Some(host) =
            fake_host_with_env(&host_root, fake_agent_env(&sessions_file, "resume,load"))
        else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            let acp_path = host_root.join(session_id.to_string()).join("acp.json");
            let stored: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&acp_path).expect("reads acp.json"))
                    .expect("acp.json is json");
            assert_eq!(stored["acp_session_id"], "ses_fake");
            assert_eq!(stored["cwd"], "/tmp");
            assert_eq!(stored["agent"], "opencode");
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&acp_path)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );

            client.prompt(session_id, RunId::new(), "hello").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(client.collected.errors.is_empty());
            assert!(client.bodies().iter().any(|body| matches!(
                body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "hello world"
            )));
            client.assert_consecutive_seqs();
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn resume_with_session_resume_uses_stored_session_and_continues_counting() {
        let host_root = temp_dir("resume-root");
        let sessions_file = host_root.join("conversations.json");
        let env = fake_agent_env(&sessions_file, "resume,load");
        let Some(first_host) = fake_host_with_env(&host_root, env.clone()) else {
            return;
        };
        let Some(second_host) = fake_host_with_env(&host_root, env) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let session_id = SessionId::new();
            let mut first = SessionClient::new(first_host);
            first.start_session(session_id, "test-model").await;
            first.prompt(session_id, RunId::new(), "hello").await;
            first
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(first.collected.errors.is_empty());
            first.finish().await;

            let mut second = SessionClient::new(second_host);
            second
                .start_session_with(session_id, "test-model", "/", "", true, 42)
                .await;
            assert_eq!(
                second.collected.durable.first().map(|(seq, _)| *seq),
                Some(42)
            );
            assert!(matches!(
                second.bodies()[0],
                EventBody::SessionStarted { .. }
            ));
            let stored: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&sessions_file).expect("reads conversations"),
            )
            .expect("conversations json");
            assert_eq!(stored["ses_fake"]["prompts"], 1);
            assert_eq!(
                stored["ses_fake"]["last_resume"]["method"],
                "session/resume"
            );
            assert_eq!(stored["ses_fake"]["last_resume"]["sessionId"], "ses_fake");
            assert_eq!(stored["ses_fake"]["last_resume"]["cwd"], "/tmp");

            second.prompt(session_id, RunId::new(), "count").await;
            second
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(second.collected.errors.is_empty());
            assert!(second.bodies().iter().any(|body| matches!(
                body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "prompts: 2"
            )));
            for (index, (seq, _)) in second.collected.durable.iter().enumerate() {
                assert_eq!(
                    *seq,
                    42 + u64::try_from(index).expect("index fits u64"),
                    "events must be numbered from next_local_seq"
                );
            }
            second.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn resume_with_only_session_load_discards_replayed_updates() {
        let host_root = temp_dir("load-root");
        let sessions_file = host_root.join("conversations.json");
        let env = fake_agent_env(&sessions_file, "load");
        let Some(first_host) = fake_host_with_env(&host_root, env.clone()) else {
            return;
        };
        let Some(second_host) = fake_host_with_env(&host_root, env) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let session_id = SessionId::new();
            let mut first = SessionClient::new(first_host);
            first.start_session(session_id, "test-model").await;
            assert!(first.collected.errors.is_empty());
            first.finish().await;

            let mut second = SessionClient::new(second_host);
            second
                .start_session_with(session_id, "test-model", "/", "", true, 10)
                .await;
            assert_eq!(
                second.collected.durable.first().map(|(seq, _)| *seq),
                Some(10)
            );
            second.prompt(session_id, RunId::new(), "count").await;
            second
                .wait_for_last(|body| matches!(body, EventBody::RunCompleted { .. }))
                .await;
            assert!(second.collected.errors.is_empty());
            assert!(
                !second.bodies().iter().any(|body| matches!(
                    body,
                    EventBody::ToolCall { tool_call_id, .. } if tool_call_id == "call_replayed"
                )),
                "replayed tool call became a session event"
            );
            assert!(
                !second.collected.live.iter().any(|event| matches!(
                    &event.body,
                    EventBody::MessageDelta { text, .. } if text.contains("replayed history")
                )),
                "replayed update leaked as a live event"
            );
            assert!(second.bodies().iter().any(|body| matches!(
                body,
                EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text,
                } if text == "prompts: 1"
            )));
            let stored: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&sessions_file).expect("reads conversations"),
            )
            .expect("conversations json");
            assert_eq!(stored["ses_fake"]["last_resume"]["method"], "session/load");
            second.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn resume_without_acp_file_errors_with_missing_and_never_creates_session() {
        let host_root = temp_dir("missing-root");
        let sessions_file = host_root.join("conversations.json");
        let Some(host) =
            fake_host_with_env(&host_root, fake_agent_env(&sessions_file, "resume,load"))
        else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client
                .node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: "test-model".into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/tmp".into(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: true,
                    next_local_seq: 0,
                })
                .await
                .expect("send session start");
            client.wait_for_error().await;
            let (failed_session, message) = &client.collected.errors[0];
            assert_eq!(*failed_session, session_id);
            assert!(
                message.contains("missing") && message.contains("acp.json"),
                "unexpected error: {message}"
            );
            assert!(!sessions_file.exists(), "no session/new should be sent");
            assert!(client.collected.durable.is_empty());
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn resume_with_corrupt_acp_file_errors_with_invalid_and_never_creates_session() {
        let host_root = temp_dir("corrupt-root");
        let sessions_file = host_root.join("conversations.json");
        let Some(host) =
            fake_host_with_env(&host_root, fake_agent_env(&sessions_file, "resume,load"))
        else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            write_acp_session_file(&host_root, session_id, "{not json");
            client
                .node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: "test-model".into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/tmp".into(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: true,
                    next_local_seq: 0,
                })
                .await
                .expect("send session start");
            client.wait_for_error().await;
            let (failed_session, message) = &client.collected.errors[0];
            assert_eq!(*failed_session, session_id);
            assert!(
                message.contains("invalid") && message.contains("acp.json"),
                "unexpected error: {message}"
            );
            assert!(!sessions_file.exists(), "no session/new should be sent");
            assert!(client.collected.durable.is_empty());
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[tokio::test]
    async fn resume_with_agent_without_resume_or_load_errors_and_never_creates_session() {
        let host_root = temp_dir("no-methods-root");
        let sessions_file = host_root.join("conversations.json");
        let Some(host) = fake_host_with_env(&host_root, fake_agent_env(&sessions_file, "none"))
        else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            write_acp_session_file(
                &host_root,
                session_id,
                r#"{"acp_session_id":"ses_fake","cwd":"/tmp","agent":"opencode"}"#,
            );
            client
                .node
                .send(&GuestRequest::SessionStart {
                    session_id,
                    agent: "opencode".into(),
                    model: "test-model".into(),
                    gateway_url: "http://127.0.0.1:8080".into(),
                    gateway_token: "secret-gateway-token".into(),
                    goal_file_token: None,
                    gateway_api: sf_proto::GatewayApi::default(),
                    cwd: "/tmp".into(),
                    instructions: String::new(),
                    goal_tools: false,
                    memory_tools: false,
                    resume: true,
                    next_local_seq: 0,
                })
                .await
                .expect("send session start");
            client.wait_for_error().await;
            let (failed_session, message) = &client.collected.errors[0];
            assert_eq!(*failed_session, session_id);
            assert!(
                message.contains("session/resume")
                    && message.contains("session/load")
                    && message.contains("neither"),
                "unexpected error: {message}"
            );
            assert!(!sessions_file.exists(), "no session/new should be sent");
            assert!(client.collected.durable.is_empty());
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
    }

    fn instruction_file(root: &Path, session_id: SessionId) -> PathBuf {
        root.join(session_id.to_string()).join("instructions.md")
    }

    fn dumped_configs(dump_dir: &Path) -> Vec<serde_json::Value> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dump_dir)
            .expect("read dump dir")
            .map(|entry| entry.expect("dir entry").path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let outer: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&path).expect("read dump"))
                        .expect("dump json");
                let raw = outer["OPENCODE_CONFIG_CONTENT"]
                    .as_str()
                    .expect("config content");
                serde_json::from_str(raw).expect("agent config json")
            })
            .collect()
    }

    struct SharedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs() -> Arc<std::sync::Mutex<Vec<u8>>> {
        static LOGS: OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> = OnceLock::new();
        let logs = Arc::clone(LOGS.get_or_init(|| Arc::new(std::sync::Mutex::new(Vec::new()))));
        let writer_logs = Arc::clone(&logs);
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || SharedLog(Arc::clone(&writer_logs)))
            .try_init();
        logs
    }

    #[tokio::test]
    async fn empty_instructions_create_no_instructions_file_and_write_acp_session() {
        let host_root = temp_dir("empty-root");
        let dump_dir = temp_dir("empty-dump");
        let Some(host) = fake_host_with_dump(&host_root, &dump_dir) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client.start_session(session_id, "test-model").await;
            assert!(!instruction_file(&host_root, session_id).exists());
            let acp_path = host_root.join(session_id.to_string()).join("acp.json");
            assert!(acp_path.exists(), "session start must record acp.json");
            let configs = dumped_configs(&dump_dir);
            assert_eq!(configs.len(), 1);
            assert!(configs[0].get("instructions").is_none());
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
        let _ = std::fs::remove_dir_all(&dump_dir);
    }

    #[tokio::test]
    async fn session_instructions_write_private_file_and_reach_the_agent_config() {
        let host_root = temp_dir("write-root");
        let dump_dir = temp_dir("write-dump");
        let Some(host) = fake_host_with_dump(&host_root, &dump_dir) else {
            return;
        };
        let marker = "standing instructions marker 188";
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client
                .start_session_with_instructions(session_id, "test-model", marker)
                .await;
            let path = instruction_file(&host_root, session_id);
            assert_eq!(std::fs::read_to_string(&path).expect("reads file"), marker);
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let configs = dumped_configs(&dump_dir);
            assert_eq!(configs.len(), 1);
            let instructions = configs[0]["instructions"]
                .as_array()
                .expect("instructions array");
            assert_eq!(
                instructions,
                &vec![serde_json::Value::String(
                    path.to_string_lossy().into_owned()
                )]
            );
            assert!(!configs[0].to_string().contains(marker));
            let events = format!("{:?}", client.collected);
            assert!(!events.contains(marker));

            client.prompt(session_id, RunId::new(), "crash").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::SessionEnded { .. }))
                .await;
            assert!(!path.exists(), "instructions file must be removed at end");
            assert!(
                host_root
                    .join(session_id.to_string())
                    .join("acp.json")
                    .exists(),
                "acp record remains on disk"
            );
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
        let _ = std::fs::remove_dir_all(&dump_dir);
    }

    #[tokio::test]
    async fn two_sessions_keep_their_instructions_separate() {
        let host_root = temp_dir("two-root");
        let dump_dir = temp_dir("two-dump");
        let Some(host) = fake_host_with_dump(&host_root, &dump_dir) else {
            return;
        };
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let first = SessionId::new();
            let second = SessionId::new();
            let first_marker = "first session instructions 188";
            let second_marker = "second session instructions 188";
            client
                .start_session_with_instructions(first, "test-model", first_marker)
                .await;
            client
                .start_session_with_instructions(second, "test-model", second_marker)
                .await;
            let first_path = instruction_file(&host_root, first);
            let second_path = instruction_file(&host_root, second);
            assert_eq!(
                std::fs::read_to_string(&first_path).expect("first file"),
                first_marker
            );
            assert_eq!(
                std::fs::read_to_string(&second_path).expect("second file"),
                second_marker
            );
            let configs = dumped_configs(&dump_dir);
            assert_eq!(configs.len(), 2);
            let mut configured: Vec<String> = configs
                .iter()
                .map(|config| {
                    let entries = config["instructions"]
                        .as_array()
                        .expect("instructions array");
                    assert_eq!(entries.len(), 1);
                    entries[0].as_str().expect("path string").to_owned()
                })
                .collect();
            configured.sort();
            let mut expected = vec![
                first_path.to_string_lossy().into_owned(),
                second_path.to_string_lossy().into_owned(),
            ];
            expected.sort();
            assert_eq!(configured, expected);
            client.prompt(first, RunId::new(), "crash").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::SessionEnded { .. }))
                .await;
            assert!(!first_path.exists());
            client.prompt(second, RunId::new(), "crash").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::SessionEnded { .. }))
                .await;
            assert!(!second_path.exists());
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let _ = std::fs::remove_dir_all(&host_root);
        let _ = std::fs::remove_dir_all(&dump_dir);
    }

    #[tokio::test]
    async fn instruction_marker_never_appears_in_logs_events_or_errors() {
        let logs = capture_logs();
        let host_root = temp_dir("logs-root");
        let dump_dir = temp_dir("logs-dump");
        let Some(host) = fake_host_with_dump(&host_root, &dump_dir) else {
            return;
        };
        let marker = "log-secrecy-instruction-marker-188";
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut client = SessionClient::new(host);
            let session_id = SessionId::new();
            client
                .start_session_with_instructions(session_id, "test-model", marker)
                .await;
            client.prompt(session_id, RunId::new(), "crash").await;
            client
                .wait_for_last(|body| matches!(body, EventBody::SessionEnded { .. }))
                .await;
            let events = format!("{:?}", client.collected);
            assert!(!events.contains(marker));
            client.finish().await;
        })
        .await
        .expect("test timed out");
        let captured = String::from_utf8(
            logs.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("logs utf-8");
        assert!(
            captured.contains("session instructions written"),
            "expected instruction log line: {captured}"
        );
        assert!(!captured.contains(marker));
        let _ = std::fs::remove_dir_all(&host_root);
        let _ = std::fs::remove_dir_all(&dump_dir);
    }
    #[tokio::test]
    async fn exec_always_disables_git_terminal_prompt() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let mut env = BTreeMap::new();
            env.insert("GIT_TERMINAL_PROMPT".to_string(), "1".to_string());
            node.send(&GuestRequest::Exec {
                stream_id: 2,
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf %s \"$GIT_TERMINAL_PROMPT\"".into(),
                ],
                env,
                cwd: None,
                pty: None,
            })
            .await
            .expect("send exec");
            let result = wait_for_exit(&mut node, 2).await;
            assert_eq!(result.code, 0);
            assert_eq!(result.stdout, b"0");
            finish_guest(node, server).await;
        })
        .await
        .expect("test timed out");
    }
}
