//! Stream server for the guest link.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use sf_proto::PROTOCOL_VERSION;
use sf_proto::codec::{CodecError, GuestSide, Incoming};
use sf_proto::guest::{GuestRequest, GuestResponse, TerminalSize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::exec;
use crate::files;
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
    tx: mpsc::Sender<Outgoing>,
}

impl Outbox {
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
        if let Some(entry) = self.entries.remove(&stream_id) {
            self.used.remove(&stream_id);
            if let Some(id) = entry.secondary {
                self.used.remove(&id);
            }
        }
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
pub async fn serve<S>(stream: S) -> Result<(), ServeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sink, mut reader) = GuestSide::new(stream).split();
    let (out_tx, mut out_rx) = mpsc::channel::<Outgoing>(OUTGOING_CAPACITY);
    let outbox = Outbox { tx: out_tx };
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
                        match handle_request(request, &mut streams, &outbox, &done_tx).await {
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
) -> RequestOutcome {
    match request {
        GuestRequest::Hello { protocol_version } => {
            let reply = GuestResponse::Hello {
                protocol_version: PROTOCOL_VERSION,
                agent_version: env!("CARGO_PKG_VERSION").to_string(),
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
        GuestRequest::SessionStart { session_id, .. }
        | GuestRequest::SessionPrompt { session_id, .. }
        | GuestRequest::SessionCancel { session_id }
        | GuestRequest::ApprovalRespond { session_id, .. } => {
            let reply = GuestResponse::SessionError {
                session_id,
                message: "agent sessions are not supported by this guest agent build".to_string(),
            };
            if outbox.send_message(reply).await.is_err() {
                return RequestOutcome::SendFailed;
            }
            RequestOutcome::Continue
        }
        GuestRequest::EventsAck { .. } => RequestOutcome::Continue,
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use bytes::Bytes;
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use sf_core::ids::SessionId;
    use sf_proto::PROTOCOL_VERSION;
    use sf_proto::codec::{Incoming, MAX_DATA_CHUNK, NodeSide};
    use sf_proto::guest::{GuestRequest, GuestResponse, TerminalSize};
    use tokio::io::DuplexStream;
    use tokio::task::JoinHandle;

    use super::{ServeError, serve};

    const TEST_TIMEOUT: Duration = Duration::from_secs(20);

    type TestNode = NodeSide<DuplexStream>;
    type ServerTask = JoinHandle<Result<(), ServeError>>;

    static TEST_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn start_guest() -> (TestNode, ServerTask) {
        let (node_io, guest_io) = tokio::io::duplex(MAX_DATA_CHUNK * 8);
        let server = tokio::spawn(serve(guest_io));
        (NodeSide::new(node_io), server)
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
                } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    assert_eq!(agent_version, env!("CARGO_PKG_VERSION"));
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

    #[tokio::test]
    async fn tcp_connect_to_refused_port_returns_stream_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind probe listener");
            let port = listener.local_addr().expect("local addr").port();
            drop(listener);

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
    async fn session_request_returns_session_error() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (mut node, server) = start_guest();
            let session_id = SessionId::new();
            node.send(&GuestRequest::SessionStart {
                session_id,
                agent: "opencode".into(),
                model: "provider/model".into(),
                gateway_url: "http://127.0.0.1:8080".into(),
                gateway_token: "token".into(),
                cwd: "/tmp".into(),
            })
            .await
            .expect("send session start");
            match recv_message(&mut node).await {
                GuestResponse::SessionError {
                    session_id: id,
                    message,
                } => {
                    assert_eq!(id, session_id);
                    assert_eq!(
                        message,
                        "agent sessions are not supported by this guest agent build"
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
}
