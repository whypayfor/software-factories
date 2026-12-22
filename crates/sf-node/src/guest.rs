//! Guest link connections managed by the node agent.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use sf_compute::{BackendError, ComputeBackend, GuestStream as ComputeGuestStream};
use sf_core::{
    ids::{ComputerId, SessionId},
    session::NewSessionEvent,
};
use sf_proto::{
    PROTOCOL_VERSION,
    codec::{GuestLinkSink, GuestLinkStream, Incoming, NodeSide},
    guest::{GuestRequest, GuestResponse, TerminalSize},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const LINK_CHANNEL_CAPACITY: usize = 256;
const STREAM_CHANNEL_CAPACITY: usize = 256;
const INITIAL_STREAM_ID: u32 = 2;
const COMPUTER_ENV_PATH: &str = "/run/sf/computer-env.json";
const NODE_CA_PATH: &str = "/.sf/ca.pem";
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

type NodeSink = GuestLinkSink<Box<dyn ComputeGuestStream>, GuestRequest>;
type NodeStream = GuestLinkStream<Box<dyn ComputeGuestStream>, GuestResponse>;

/// An update from a guest link that belongs to a session.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestUpdate {
    /// Events produced by a session's agent.
    SessionEvents {
        /// The session.
        session_id: SessionId,
        /// Local sequence number of the first event.
        first_local_seq: u64,
        /// The events.
        events: Vec<NewSessionEvent>,
        /// ACP agent name and version reported at initialization.
        acp_agent: Option<sf_proto::AcpAgentInfo>,
    },
    /// A live-only event from a session's agent, unsequenced; it may be dropped
    /// rather than block the link.
    SessionLive {
        /// The session.
        session_id: SessionId,
        /// The event.
        event: NewSessionEvent,
    },
    /// A session-level request failed in the guest.
    SessionError {
        /// The session.
        session_id: SessionId,
        /// Human-readable cause.
        message: String,
    },
}

/// Why a guest link operation failed.
#[derive(Debug, thiserror::Error)]
pub enum GuestError {
    /// The compute backend could not provide a guest stream.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// The guest link handshake or protocol failed.
    #[error("guest protocol error: {0}")]
    Protocol(String),
    /// The guest link is closed or broken.
    #[error("guest link closed: {0}")]
    Closed(String),
    /// The guest agent does not support the operation.
    #[error("guest does not support {0}")]
    Unsupported(String),
}

/// One item delivered for a registered guest stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// Bytes from the guest.
    Data(Bytes),
    /// A process started on the stream exited.
    Exited {
        /// Exit code, or `128 + signal` when killed by a signal.
        code: i32,
    },
    /// The stream failed.
    Error(String),
}

/// A cloneable handle to a registered guest stream.
#[derive(Clone)]
pub struct GuestStreamHandle {
    inner: Arc<LinkInner>,
    out_tx: mpsc::Sender<LinkOut>,
    registration: Arc<StreamRegistration>,
}

impl GuestStreamHandle {
    /// Returns the guest stream id.
    pub fn stream_id(&self) -> u32 {
        self.registration.stream_id
    }

    /// Sends stream data, where an empty payload closes the input side.
    pub async fn send_data(&self, data: Bytes) -> Result<(), GuestError> {
        send_data(&self.inner, &self.out_tx, self.registration.stream_id, data).await
    }

    /// Writes a request to the guest link.
    pub async fn send_request(&self, request: GuestRequest) -> Result<(), GuestError> {
        send_request(&self.inner, &self.out_tx, request).await
    }

    /// Removes the stream's registrations from its link.
    pub fn forget(&self) {
        self.registration.forget();
    }
}

/// An open guest stream and its event receiver.
pub struct GuestStream {
    handle: GuestStreamHandle,
    events: mpsc::Receiver<StreamEvent>,
}

impl GuestStream {
    /// Returns the guest stream id.
    pub fn stream_id(&self) -> u32 {
        self.handle.stream_id()
    }

    /// Returns a cloneable handle for sending to the stream.
    pub fn handle(&self) -> GuestStreamHandle {
        self.handle.clone()
    }

    /// Receives the next event, or `None` when the link closes the stream.
    pub async fn recv(&mut self) -> Option<StreamEvent> {
        self.events.recv().await
    }

    /// Sends stream data, where an empty payload closes the input side.
    pub async fn send_data(&self, data: Bytes) -> Result<(), GuestError> {
        self.handle.send_data(data).await
    }

    /// Writes a request to the guest link.
    pub async fn send_request(&self, request: GuestRequest) -> Result<(), GuestError> {
        self.handle.send_request(request).await
    }

    /// Removes the stream's registrations from its link.
    pub fn forget(&self) {
        self.handle.forget();
    }
}

/// Manages one lazily opened guest link per running computer.
pub struct GuestConnections {
    backend: Arc<dyn ComputeBackend>,
    updates: mpsc::Sender<GuestUpdate>,
    slots: Mutex<HashMap<ComputerId, Arc<ComputerSlot>>>,
    environments: Mutex<HashMap<ComputerId, BTreeMap<String, String>>>,
    guest_versions: Mutex<HashMap<ComputerId, String>>,
    ca_pem: Mutex<Option<String>>,
}

struct ComputerSlot {
    link: tokio::sync::Mutex<Option<Arc<Link>>>,
    version_warned: AtomicBool,
}

struct Link {
    inner: Arc<LinkInner>,
    out_tx: mpsc::Sender<LinkOut>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.inner.cancel.cancel();
        self.inner.fail_streams("guest link closed");
        let tasks: Vec<JoinHandle<()>> = self
            .tasks
            .lock()
            .expect("link tasks mutex poisoned")
            .drain(..)
            .collect();
        for task in tasks {
            task.abort();
        }
    }
}

struct LinkInner {
    computer_id: ComputerId,
    cancel: CancellationToken,
    state: Mutex<LinkStreams>,
    updates: mpsc::Sender<GuestUpdate>,
    env_written: AtomicBool,
    goal_files: bool,
    pending_attach: Mutex<Option<PendingGuestReply>>,
}

struct PendingGuestReply {
    session_id: Option<SessionId>,
    reply: Option<oneshot::Sender<Result<(), String>>>,
}

impl LinkInner {
    fn fail_streams(&self, message: &str) {
        let senders: Vec<mpsc::Sender<StreamEvent>> = {
            let mut state = self.state.lock().expect("link streams mutex poisoned");
            state.streams.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.try_send(StreamEvent::Error(message.to_owned()));
        }
        let pending = self
            .pending_attach
            .lock()
            .expect("pending attach mutex poisoned")
            .take();
        if let Some(mut pending) = pending
            && let Some(reply) = pending.reply.take()
        {
            let _ = reply.send(Err(message.to_owned()));
        }
    }

    fn take_pending_attach_for(&self, session_id: SessionId) -> Option<PendingGuestReply> {
        let mut pending = self
            .pending_attach
            .lock()
            .expect("pending attach mutex poisoned");
        if pending
            .as_ref()
            .is_some_and(|pending| pending.session_id == Some(session_id))
        {
            pending.take()
        } else {
            None
        }
    }

    fn take_pending_attach(&self) -> Option<PendingGuestReply> {
        self.pending_attach
            .lock()
            .expect("pending attach mutex poisoned")
            .take()
    }

    fn set_pending_attach(
        &self,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), String>>,
    ) -> Result<(), GuestError> {
        let mut pending = self
            .pending_attach
            .lock()
            .expect("pending attach mutex poisoned");
        if pending.is_some() {
            return Err(GuestError::Protocol(
                "another session attach is already in progress".to_owned(),
            ));
        }
        *pending = Some(PendingGuestReply {
            session_id,
            reply: Some(reply),
        });
        Ok(())
    }
}

struct LinkStreams {
    next_stream_id: u32,
    streams: HashMap<u32, mpsc::Sender<StreamEvent>>,
}

struct StreamRegistration {
    inner: Arc<LinkInner>,
    stream_id: u32,
    ids: Vec<u32>,
}

impl StreamRegistration {
    fn forget(&self) {
        let mut state = self
            .inner
            .state
            .lock()
            .expect("link streams mutex poisoned");
        for id in &self.ids {
            state.streams.remove(id);
        }
    }
}

impl Drop for StreamRegistration {
    fn drop(&mut self) {
        self.forget();
    }
}

enum LinkOut {
    Message {
        request: GuestRequest,
        done: Option<oneshot::Sender<Result<(), String>>>,
    },
    Data {
        stream_id: u32,
        data: Bytes,
    },
}

impl Link {
    fn is_closed(&self) -> bool {
        self.inner.cancel.is_cancelled()
    }

    fn shutdown(&self, reason: &str) {
        self.inner.cancel.cancel();
        self.inner.fail_streams(reason);
        let tasks: Vec<JoinHandle<()>> = self
            .tasks
            .lock()
            .expect("link tasks mutex poisoned")
            .drain(..)
            .collect();
        for task in tasks {
            task.abort();
        }
    }

    async fn send_request(&self, request: GuestRequest) -> Result<(), GuestError> {
        send_request(&self.inner, &self.out_tx, request).await
    }

    async fn wait_hello_barrier(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<Result<(), String>, GuestError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.inner.set_pending_attach(session_id, reply_tx)?;
        if let Err(error) = self
            .send_request(GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await
        {
            let _ = self.inner.take_pending_attach();
            return Err(error);
        }
        match reply_rx.await {
            Ok(result) => Ok(result),
            Err(_) => Err(GuestError::Closed(
                "guest link closed while waiting for guest".to_owned(),
            )),
        }
    }

    async fn attach_session(
        &self,
        session_id: SessionId,
    ) -> Result<Result<(), String>, GuestError> {
        let _ = self.wait_hello_barrier(None).await?;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        self.inner.set_pending_attach(Some(session_id), reply_tx)?;
        if let Err(error) = self
            .send_request(GuestRequest::SessionAttach { session_id })
            .await
        {
            let _ = self.inner.take_pending_attach_for(session_id);
            if let Ok(result) = reply_rx.try_recv() {
                return Ok(result);
            }
            return Err(error);
        }
        if let Err(error) = self
            .send_request(GuestRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            })
            .await
        {
            let _ = self.inner.take_pending_attach_for(session_id);
            if let Ok(result) = reply_rx.try_recv() {
                return Ok(result);
            }
            return Err(error);
        }
        match reply_rx.await {
            Ok(result) => Ok(result),
            Err(_) => Err(GuestError::Closed(
                "guest link closed while attaching session".to_owned(),
            )),
        }
    }

    fn allocate_stream(
        &self,
        secondary: bool,
    ) -> Result<(GuestStreamHandle, mpsc::Receiver<StreamEvent>), GuestError> {
        if self.is_closed() {
            return Err(GuestError::Closed("guest link is closed".to_owned()));
        }
        let mut state = self
            .inner
            .state
            .lock()
            .expect("link streams mutex poisoned");
        let stream_id = state.next_stream_id;
        let next = stream_id
            .checked_add(2)
            .ok_or_else(|| GuestError::Protocol("guest stream ids exhausted".to_owned()))?;
        state.next_stream_id = next;
        let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        state.streams.insert(stream_id, tx.clone());
        let mut ids = vec![stream_id];
        if secondary {
            state.streams.insert(stream_id + 1, tx);
            ids.push(stream_id + 1);
        }
        drop(state);
        let registration = Arc::new(StreamRegistration {
            inner: Arc::clone(&self.inner),
            stream_id,
            ids,
        });
        Ok((
            GuestStreamHandle {
                inner: Arc::clone(&self.inner),
                out_tx: self.out_tx.clone(),
                registration,
            },
            rx,
        ))
    }
}

impl GuestConnections {
    /// Creates a connection manager backed by `backend`.
    pub fn new(backend: Arc<dyn ComputeBackend>, updates: mpsc::Sender<GuestUpdate>) -> Self {
        Self {
            backend,
            updates,
            slots: Mutex::new(HashMap::new()),
            environments: Mutex::new(HashMap::new()),
            guest_versions: Mutex::new(HashMap::new()),
            ca_pem: Mutex::new(None),
        }
    }

    /// Returns the guest agent version last reported for `computer_id`.
    pub(crate) fn guest_agent_version(&self, computer_id: ComputerId) -> Option<String> {
        self.guest_versions
            .lock()
            .expect("guest versions mutex poisoned")
            .get(&computer_id)
            .cloned()
    }

    pub(crate) fn set_ca(&self, pem: String) {
        *self.ca_pem.lock().expect("guest ca mutex poisoned") = Some(pem);
    }

    fn ca_pem(&self) -> Option<String> {
        self.ca_pem.lock().expect("guest ca mutex poisoned").clone()
    }

    pub(crate) async fn ensure_ca(&self, computer_id: ComputerId) -> Result<(), GuestError> {
        if self.ca_pem().is_none() {
            return Ok(());
        }
        self.link(computer_id).await.map(|_| ())
    }

    pub(crate) fn set_environment(&self, computer_id: ComputerId, env: BTreeMap<String, String>) {
        self.environments
            .lock()
            .expect("guest environments mutex poisoned")
            .insert(computer_id, env);
    }

    pub(crate) fn remove_environment(&self, computer_id: ComputerId) {
        self.environments
            .lock()
            .expect("guest environments mutex poisoned")
            .remove(&computer_id);
    }

    fn environment(&self, computer_id: ComputerId) -> BTreeMap<String, String> {
        self.environments
            .lock()
            .expect("guest environments mutex poisoned")
            .get(&computer_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Opens an exec stream on `computer_id`.
    pub async fn exec(
        &self,
        computer_id: ComputerId,
        argv: Vec<String>,
        cwd: Option<String>,
        pty: Option<TerminalSize>,
    ) -> Result<GuestStream, GuestError> {
        let link = self.link(computer_id).await?;
        let (handle, events) = link.allocate_stream(pty.is_none())?;
        let env = process_env(&self.environment(computer_id));
        let request = GuestRequest::Exec {
            stream_id: handle.stream_id(),
            argv,
            env,
            cwd,
            pty,
        };
        if let Err(error) = handle.send_request(request).await {
            handle.forget();
            return Err(error);
        }
        Ok(GuestStream { handle, events })
    }

    /// Opens a TCP connection stream to a port inside `computer_id`.
    pub async fn tcp_connect(
        &self,
        computer_id: ComputerId,
        port: u16,
    ) -> Result<GuestStream, GuestError> {
        let link = self.link(computer_id).await?;
        let (handle, events) = link.allocate_stream(false)?;
        let request = GuestRequest::TcpConnect {
            stream_id: handle.stream_id(),
            port,
        };
        if let Err(error) = handle.send_request(request).await {
            handle.forget();
            return Err(error);
        }
        Ok(GuestStream { handle, events })
    }

    /// Opens a file session stream on `computer_id`.
    pub async fn files(&self, computer_id: ComputerId) -> Result<GuestStream, GuestError> {
        let link = self.link(computer_id).await?;
        let (handle, events) = link.allocate_stream(false)?;
        let request = GuestRequest::FileSession {
            stream_id: handle.stream_id(),
        };
        if let Err(error) = handle.send_request(request).await {
            handle.forget();
            return Err(error);
        }
        Ok(GuestStream { handle, events })
    }

    /// Asks the guest to mount the goal file store at `path`.
    pub async fn mount_goal_files(
        &self,
        computer_id: ComputerId,
        path: &str,
    ) -> Result<(), GuestError> {
        let link = self.link(computer_id).await?;
        if !link.inner.goal_files {
            return Err(GuestError::Unsupported("goal files".to_owned()));
        }
        link.send_request(GuestRequest::MountGoalFiles {
            path: path.to_owned(),
        })
        .await
    }

    /// Attaches to a session's running agent and returns the guest's refusal message, if any.
    pub(crate) async fn attach_session(
        &self,
        computer_id: ComputerId,
        session_id: SessionId,
    ) -> Result<Result<(), String>, GuestError> {
        let link = self.link(computer_id).await?;
        link.attach_session(session_id).await
    }

    /// Writes a session-level request to `computer_id`'s guest link.
    pub async fn send_request(
        &self,
        computer_id: ComputerId,
        request: GuestRequest,
    ) -> Result<(), GuestError> {
        let link = self.link(computer_id).await?;
        if matches!(request, GuestRequest::SessionStart { .. }) {
            self.write_computer_env(&link, computer_id).await?;
        }
        link.send_request(request).await
    }

    async fn write_computer_env(
        &self,
        link: &Link,
        computer_id: ComputerId,
    ) -> Result<(), GuestError> {
        let env = self.environment(computer_id);
        if env.is_empty() {
            return Ok(());
        }
        if link.inner.env_written.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let result = write_computer_env(link, &env).await;
        if result.is_err() {
            link.inner.env_written.store(false, Ordering::Release);
        }
        result
    }

    /// Drops the guest link for `computer_id`, closing all its streams.
    pub async fn close(&self, computer_id: ComputerId) {
        let slot = {
            let slots = self.slots.lock().expect("guest slots mutex poisoned");
            slots.get(&computer_id).cloned()
        };
        let Some(slot) = slot else {
            return;
        };
        let link = slot.link.lock().await.take();
        if let Some(link) = link {
            link.shutdown("computer closed");
        }
    }

    async fn link(&self, computer_id: ComputerId) -> Result<Arc<Link>, GuestError> {
        let slot = {
            let mut slots = self.slots.lock().expect("guest slots mutex poisoned");
            Arc::clone(slots.entry(computer_id).or_insert_with(|| {
                Arc::new(ComputerSlot {
                    link: tokio::sync::Mutex::new(None),
                    version_warned: AtomicBool::new(false),
                })
            }))
        };
        let mut guard = slot.link.lock().await;
        if let Some(link) = guard.as_ref()
            && !link.is_closed()
        {
            return Ok(Arc::clone(link));
        }
        *guard = None;
        let link = self.connect(computer_id, &slot.version_warned).await?;
        *guard = Some(Arc::clone(&link));
        Ok(link)
    }

    async fn connect(
        &self,
        computer_id: ComputerId,
        version_warned: &AtomicBool,
    ) -> Result<Arc<Link>, GuestError> {
        let stream = self.backend.connect_guest(computer_id).await?;
        let mut link = NodeSide::new(stream);
        link.send(&GuestRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .await
        .map_err(|error| GuestError::Protocol(format!("failed to send hello: {error}")))?;
        let goal_files = match link
            .recv()
            .await
            .map_err(|error| GuestError::Protocol(format!("failed to read hello: {error}")))?
        {
            Some(Incoming::Message(GuestResponse::Hello {
                protocol_version,
                agent_version,
                goal_files,
            })) => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(GuestError::Protocol(format!(
                        "protocol version mismatch: guest speaks {protocol_version}, node speaks {PROTOCOL_VERSION}"
                    )));
                }
                if agent_version != crate::VERSION && !version_warned.swap(true, Ordering::Relaxed)
                {
                    tracing::warn!(
                        computer_id = %computer_id,
                        guest_version = %agent_version,
                        node_version = %crate::VERSION,
                        "guest agent version differs from node"
                    );
                }
                self.guest_versions
                    .lock()
                    .expect("guest versions mutex poisoned")
                    .insert(computer_id, agent_version);
                goal_files
            }
            Some(Incoming::Message(other)) => {
                return Err(GuestError::Protocol(format!(
                    "expected hello response, got {other:?}"
                )));
            }
            Some(Incoming::Data { .. }) => {
                return Err(GuestError::Protocol(
                    "expected hello response, got stream data".to_owned(),
                ));
            }
            None => {
                return Err(GuestError::Closed(
                    "guest closed before hello response".to_owned(),
                ));
            }
        };
        let (sink, reader) = link.split();
        let (out_tx, out_rx) = mpsc::channel::<LinkOut>(LINK_CHANNEL_CAPACITY);
        let inner = Arc::new(LinkInner {
            computer_id,
            cancel: CancellationToken::new(),
            state: Mutex::new(LinkStreams {
                next_stream_id: INITIAL_STREAM_ID,
                streams: HashMap::new(),
            }),
            updates: self.updates.clone(),
            env_written: AtomicBool::new(false),
            goal_files,
            pending_attach: Mutex::new(None),
        });
        let writer_inner = Arc::clone(&inner);
        let writer = tokio::spawn(async move {
            writer_task(writer_inner, sink, out_rx).await;
        });
        let reader_inner = Arc::clone(&inner);
        let reader = tokio::spawn(async move {
            reader_task(reader_inner, reader).await;
        });
        let link = Arc::new(Link {
            inner,
            out_tx,
            tasks: Mutex::new(vec![writer, reader]),
        });
        if let Some(pem) = self.ca_pem() {
            write_guest_file(&link, NODE_CA_PATH, 0o644, pem.as_bytes()).await?;
        }
        Ok(link)
    }
}

async fn send_request(
    inner: &LinkInner,
    out_tx: &mpsc::Sender<LinkOut>,
    request: GuestRequest,
) -> Result<(), GuestError> {
    if inner.cancel.is_cancelled() {
        return Err(GuestError::Closed("guest link is closed".to_owned()));
    }
    let (done_tx, done_rx) = oneshot::channel();
    out_tx
        .send(LinkOut::Message {
            request,
            done: Some(done_tx),
        })
        .await
        .map_err(|_| GuestError::Closed("guest link writer stopped".to_owned()))?;
    match done_rx.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(message)) => Err(GuestError::Closed(message)),
        Err(_) => Err(GuestError::Closed("guest link writer stopped".to_owned())),
    }
}

async fn send_data(
    inner: &LinkInner,
    out_tx: &mpsc::Sender<LinkOut>,
    stream_id: u32,
    data: Bytes,
) -> Result<(), GuestError> {
    if inner.cancel.is_cancelled() {
        return Err(GuestError::Closed("guest link is closed".to_owned()));
    }
    out_tx
        .send(LinkOut::Data { stream_id, data })
        .await
        .map_err(|_| GuestError::Closed("guest link writer stopped".to_owned()))
}

fn fail_link(inner: &LinkInner, reason: &str) {
    inner.cancel.cancel();
    inner.fail_streams(reason);
}

async fn writer_task(
    inner: Arc<LinkInner>,
    mut sink: NodeSink,
    mut out_rx: mpsc::Receiver<LinkOut>,
) {
    loop {
        let item = tokio::select! {
            _ = inner.cancel.cancelled() => break,
            item = out_rx.recv() => item,
        };
        let Some(item) = item else {
            fail_link(&inner, "guest link closed");
            break;
        };
        match item {
            LinkOut::Message { request, done } => {
                let result = tokio::select! {
                    _ = inner.cancel.cancelled() => Err("guest link closed".to_owned()),
                    result = sink.send(&request) => result.map_err(|error| error.to_string()),
                };
                match result {
                    Ok(()) => {
                        if let Some(done) = done {
                            let _ = done.send(Ok(()));
                        }
                    }
                    Err(error) => {
                        if let Some(done) = done {
                            let _ = done.send(Err(error.clone()));
                        }
                        if !inner.cancel.is_cancelled() {
                            tracing::warn!(
                                computer_id = %inner.computer_id,
                                error = %error,
                                "guest link write failed"
                            );
                            fail_link(&inner, &format!("guest link write failed: {error}"));
                        }
                        break;
                    }
                }
            }
            LinkOut::Data { stream_id, data } => {
                let result = tokio::select! {
                    _ = inner.cancel.cancelled() => break,
                    result = sink.send_data(stream_id, data) => result,
                };
                if let Err(error) = result {
                    tracing::warn!(
                        computer_id = %inner.computer_id,
                        error = %error,
                        "guest link data write failed"
                    );
                    fail_link(&inner, &format!("guest link write failed: {error}"));
                    break;
                }
            }
        }
    }
}

async fn reader_task(inner: Arc<LinkInner>, mut stream: NodeStream) {
    loop {
        let incoming = tokio::select! {
            _ = inner.cancel.cancelled() => break,
            incoming = stream.recv() => incoming,
        };
        match incoming {
            Ok(Some(Incoming::Data { stream_id, data })) => {
                let tx = {
                    let state = inner.state.lock().expect("link streams mutex poisoned");
                    state.streams.get(&stream_id).cloned()
                };
                let Some(tx) = tx else {
                    continue;
                };
                let result = tokio::select! {
                    _ = inner.cancel.cancelled() => break,
                    result = tx.send(StreamEvent::Data(data)) => result,
                };
                if result.is_err() {
                    let mut state = inner.state.lock().expect("link streams mutex poisoned");
                    state.streams.remove(&stream_id);
                }
            }
            Ok(Some(Incoming::Message(message))) => match message {
                GuestResponse::Hello { .. } => {
                    let pending = inner.take_pending_attach();
                    if let Some(mut pending) = pending
                        && let Some(reply) = pending.reply.take()
                    {
                        let _ = reply.send(Ok(()));
                    }
                }
                GuestResponse::Exited { stream_id, code } => {
                    let tx = take_stream_pair(&inner, stream_id);
                    if let Some(tx) = tx {
                        let _ = tokio::select! {
                            _ = inner.cancel.cancelled() => break,
                            result = tx.send(StreamEvent::Exited { code }) => result,
                        };
                    }
                }
                GuestResponse::StreamError { stream_id, message } => {
                    let tx = take_stream_pair(&inner, stream_id);
                    if let Some(tx) = tx {
                        let _ = tokio::select! {
                            _ = inner.cancel.cancelled() => break,
                            result = tx.send(StreamEvent::Error(message)) => result,
                        };
                    }
                }
                GuestResponse::SessionEvents {
                    session_id,
                    first_local_seq,
                    events,
                    acp_agent,
                } => {
                    let update = GuestUpdate::SessionEvents {
                        session_id,
                        first_local_seq,
                        events,
                        acp_agent,
                    };
                    let result = tokio::select! {
                        _ = inner.cancel.cancelled() => break,
                        result = inner.updates.send(update) => result,
                    };
                    if result.is_err() {
                        fail_link(&inner, "guest update channel closed");
                        break;
                    }
                }
                GuestResponse::SessionLive { session_id, event } => {
                    let _ = inner
                        .updates
                        .try_send(GuestUpdate::SessionLive { session_id, event });
                }
                GuestResponse::SessionError {
                    session_id,
                    message,
                } => {
                    let attach_reply = inner
                        .take_pending_attach_for(session_id)
                        .and_then(|mut pending| pending.reply.take());
                    if let Some(reply) = attach_reply {
                        let _ = reply.send(Err(message));
                        continue;
                    }
                    let update = GuestUpdate::SessionError {
                        session_id,
                        message,
                    };
                    let result = tokio::select! {
                        _ = inner.cancel.cancelled() => break,
                        result = inner.updates.send(update) => result,
                    };
                    if result.is_err() {
                        fail_link(&inner, "guest update channel closed");
                        break;
                    }
                }
            },
            Ok(None) => {
                fail_link(&inner, "guest link closed");
                break;
            }
            Err(error) => {
                tracing::warn!(
                    computer_id = %inner.computer_id,
                    error = %error,
                    "guest link read failed"
                );
                fail_link(&inner, &format!("guest link read failed: {error}"));
                break;
            }
        }
    }
}

fn process_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| !PROXY_ENV_VARS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

async fn write_computer_env(link: &Link, env: &BTreeMap<String, String>) -> Result<(), GuestError> {
    let bytes = serde_json::to_vec(env)
        .map_err(|error| GuestError::Protocol(format!("failed to encode computer env: {error}")))?;
    write_guest_file(link, COMPUTER_ENV_PATH, 0o600, &bytes).await
}

async fn write_guest_file(
    link: &Link,
    path: &str,
    mode: u32,
    bytes: &[u8],
) -> Result<(), GuestError> {
    let (handle, mut events) = link.allocate_stream(false)?;
    let request = GuestRequest::WriteFile {
        stream_id: handle.stream_id(),
        path: path.to_owned(),
        mode,
    };
    if let Err(error) = handle.send_request(request).await {
        handle.forget();
        return Err(error);
    }
    if let Err(error) = handle.send_data(Bytes::copy_from_slice(bytes)).await {
        handle.forget();
        return Err(error);
    }
    if let Err(error) = handle.send_data(Bytes::new()).await {
        handle.forget();
        return Err(error);
    }
    let result = loop {
        match events.recv().await {
            Some(StreamEvent::Data(data)) if data.is_empty() => break Ok(()),
            Some(StreamEvent::Data(_)) => {}
            Some(StreamEvent::Error(message)) => break Err(GuestError::Protocol(message)),
            Some(StreamEvent::Exited { .. }) => {
                break Err(GuestError::Protocol(format!(
                    "guest exited while writing {path}"
                )));
            }
            None => {
                break Err(GuestError::Closed(format!(
                    "guest link closed while writing {path}"
                )));
            }
        }
    };
    handle.forget();
    result
}

fn take_stream_pair(inner: &LinkInner, stream_id: u32) -> Option<mpsc::Sender<StreamEvent>> {
    let mut state = inner.state.lock().expect("link streams mutex poisoned");
    if stream_id.is_multiple_of(2) {
        let tx = state.streams.remove(&stream_id);
        state.streams.remove(&(stream_id + 1));
        tx
    } else {
        let tx = state.streams.remove(&stream_id);
        state.streams.remove(&(stream_id - 1));
        tx
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{BootSource, ComputerSpec, EgressPolicy, IsolationLevel, Resources, Retention},
        ids::{ComputerId, SessionId},
        session::NewSessionEvent,
    };
    use sf_proto::{
        PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
        node::{Command, CommandOutcome, ErrorCode, NodeMessage},
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::{dispatch::Dispatcher, link::guest_update_to_message};

    const TEST_TIMEOUT: Duration = Duration::from_secs(30);

    fn spec() -> ComputerSpec {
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

    fn sample_event() -> NewSessionEvent {
        serde_json::from_value(serde_json::json!({
            "ts": "1970-01-01T00:00:00Z",
            "type": "run.started"
        }))
        .expect("valid event json")
    }

    fn guest_backend<F>(handler: F) -> Arc<FakeBackend>
    where
        F: Fn(ComputerId, tokio::io::DuplexStream) + Send + Sync + 'static,
    {
        Arc::new(FakeBackend::new(
            FakeBackend::default_capabilities(),
            Arc::new(handler),
        ))
    }

    async fn running_computer(backend: &FakeBackend) -> ComputerId {
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        id
    }

    #[tokio::test]
    async fn session_events_become_node_message_and_events_ack_reaches_guest() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let session_id = SessionId::new();
            let event = sample_event();
            let (ack_tx, mut ack_rx) = mpsc::unbounded_channel();
            let backend = guest_backend(move |_id, stream| {
                let ack_tx = ack_tx.clone();
                let event = event.clone();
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
                                guest
                                    .send(&GuestResponse::SessionEvents {
                                        session_id,
                                        first_local_seq: 5,
                                        events: vec![event.clone()],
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
            let computer_id = running_computer(&backend).await;
            let (updates_tx, mut updates_rx) = mpsc::channel(8);
            let guests = Arc::new(GuestConnections::new(backend.clone(), updates_tx));
            let dispatcher = Dispatcher::new(backend.clone(), Arc::clone(&guests));

            let outcome = dispatcher
                .handle(
                    1,
                    Command::StartSession {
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
                )
                .await;
            assert_eq!(outcome, CommandOutcome::Ok);

            let update = tokio::time::timeout(Duration::from_secs(5), updates_rx.recv())
                .await
                .expect("update timeout")
                .expect("update channel");
            assert_eq!(
                update,
                GuestUpdate::SessionEvents {
                    session_id,
                    first_local_seq: 5,
                    events: vec![sample_event()],
                    acp_agent: None,
                }
            );
            let message = guest_update_to_message(update).expect("node message");
            assert_eq!(
                message,
                NodeMessage::SessionEvents {
                    session_id,
                    first_local_seq: 5,
                    events: vec![sample_event()],
                    environment: None,
                }
            );

            dispatcher
                .events_ack(session_id, 5)
                .await
                .expect("send events ack");
            let ack = tokio::time::timeout(Duration::from_secs(5), ack_rx.recv())
                .await
                .expect("ack timeout")
                .expect("ack channel");
            assert_eq!(ack, (session_id, 5));
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn guest_session_error_becomes_session_failed_node_message() {
        let session_id = SessionId::new();
        let message = guest_update_to_message(GuestUpdate::SessionError {
            session_id,
            message: "failed to spawn opencode".to_owned(),
        });
        assert_eq!(
            message,
            Some(NodeMessage::SessionFailed {
                session_id,
                message: "failed to spawn opencode".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn stream_ids_are_not_reused_on_the_same_link() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (ids_tx, mut ids_rx) = mpsc::unbounded_channel();
            let backend = guest_backend(move |_id, stream| {
                let ids_tx = ids_tx.clone();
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
                            Ok(Some(Incoming::Message(GuestRequest::Exec {
                                stream_id, ..
                            }))) => {
                                let _ = ids_tx.send(stream_id);
                                guest
                                    .send(&GuestResponse::Exited { stream_id, code: 0 })
                                    .await
                                    .expect("send exited");
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                });
            });
            let computer_id = running_computer(&backend).await;
            let (updates_tx, _updates_rx) = mpsc::channel(8);
            let guests = GuestConnections::new(backend.clone(), updates_tx);

            let mut first = guests
                .exec(computer_id, vec!["true".into()], None, None)
                .await
                .expect("first exec");
            assert_eq!(first.stream_id(), 2);
            assert_eq!(first.recv().await, Some(StreamEvent::Exited { code: 0 }));
            first.forget();

            let mut second = guests
                .exec(
                    computer_id,
                    vec!["true".into()],
                    None,
                    Some(TerminalSize { cols: 80, rows: 24 }),
                )
                .await
                .expect("second exec");
            assert_eq!(second.stream_id(), 4);
            assert_eq!(second.recv().await, Some(StreamEvent::Exited { code: 0 }));
            second.forget();

            let first_id = tokio::time::timeout(Duration::from_secs(5), ids_rx.recv())
                .await
                .expect("first id timeout")
                .expect("first id");
            let second_id = tokio::time::timeout(Duration::from_secs(5), ids_rx.recv())
                .await
                .expect("second id timeout")
                .expect("second id");
            assert_eq!((first_id, second_id), (2, 4));
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn exec_tunnel_carries_computer_environment_without_proxy_overrides() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let (env_tx, mut env_rx) = mpsc::unbounded_channel();
            let backend = guest_backend(move |_id, stream| {
                let env_tx = env_tx.clone();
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
                            Ok(Some(Incoming::Message(GuestRequest::Exec {
                                stream_id,
                                env,
                                ..
                            }))) => {
                                let _ = env_tx.send(env);
                                guest
                                    .send(&GuestResponse::Exited { stream_id, code: 0 })
                                    .await
                                    .expect("send exited");
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                });
            });
            let (updates_tx, _updates_rx) = mpsc::channel(8);
            let guests = Arc::new(GuestConnections::new(backend.clone(), updates_tx));
            let dispatcher = Dispatcher::new(backend.clone(), Arc::clone(&guests));
            let managed = ComputerId::new();
            let mut managed_spec = spec();
            managed_spec.env = BTreeMap::from([
                ("GREETING".to_owned(), "hola".to_owned()),
                ("PATH_EXTRA".to_owned(), "x".to_owned()),
                (
                    "HTTP_PROXY".to_owned(),
                    "http://computer-proxy:1".to_owned(),
                ),
            ]);
            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::CreateComputer {
                            computer_id: managed,
                            spec: managed_spec,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            let mut stream = guests
                .exec(managed, vec!["true".into()], None, None)
                .await
                .expect("exec");
            assert_eq!(stream.recv().await, Some(StreamEvent::Exited { code: 0 }));
            stream.forget();
            let env = tokio::time::timeout(Duration::from_secs(5), env_rx.recv())
                .await
                .expect("env timeout")
                .expect("env channel");
            assert_eq!(
                env,
                BTreeMap::from([
                    ("GREETING".to_owned(), "hola".to_owned()),
                    ("PATH_EXTRA".to_owned(), "x".to_owned()),
                ])
            );
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn prompt_for_unknown_session_is_not_found() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let backend = guest_backend(|_id, stream| drop(stream));
            let (updates_tx, _updates_rx) = mpsc::channel(8);
            let guests = Arc::new(GuestConnections::new(backend.clone(), updates_tx));
            let dispatcher = Dispatcher::new(backend, guests);
            let outcome = dispatcher
                .handle(
                    1,
                    Command::Prompt {
                        session_id: SessionId::new(),
                        run_id: sf_core::ids::RunId::new(),
                        text: "hello".to_owned(),
                    },
                )
                .await;
            match outcome {
                CommandOutcome::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
                other => panic!("expected not found, got {other:?}"),
            }
        })
        .await
        .expect("test timed out");
    }
}
