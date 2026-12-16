//! Live node connections and command round trips.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use sf_core::{
    ids::{ComputerId, NodeId, SessionId},
    session::NewSessionEvent,
};
use sf_proto::node::{Command, CommandOutcome, ComputerReport, ControlMessage, TunnelTarget};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::registry::NodeRegistry;

const CONNECTION_CHANNEL_CAPACITY: usize = 256;
const TUNNEL_CHANNEL_CAPACITY: usize = 64;
const TUNNEL_ID_LEN: usize = 8;

/// Events from nodes delivered to the rest of the control plane.
#[async_trait]
pub trait NodeEvents: Send + Sync + 'static {
    /// A computer changed state on a node.
    async fn computer_state(&self, node: NodeId, report: ComputerReport);

    /// Session events arrived from a node.
    ///
    /// Returns the local sequence number to acknowledge, if any.
    async fn session_events(
        &self,
        node: NodeId,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
    ) -> Option<u64>;

    /// A node relayed a live-only session event (a message delta). It is not
    /// stored and needs no acknowledgement.
    async fn session_live(&self, node: NodeId, session: SessionId, event: NewSessionEvent);

    /// A node relayed a session-level request failure from the guest.
    async fn session_failed(&self, _node: NodeId, _session: SessionId, _message: String) {}

    /// A node's link closed.
    async fn node_offline(&self, node: NodeId);

    /// A node connected and reported the computers it currently holds.
    async fn reconcile_node(&self, _node: NodeId, _computers: Vec<ComputerReport>) {}
}

/// Why a command could not be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HubError {
    /// The node has no active connection.
    #[error("node not connected")]
    NotConnected,
    /// The node did not answer before the timeout.
    #[error("command timed out")]
    Timeout,
    /// The node's connection ended while waiting for the result.
    #[error("node disconnected")]
    Disconnected,
}

/// Timing parameters for the node link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubConfig {
    /// How often nodes are asked to send a heartbeat.
    pub heartbeat_secs: u32,
    /// Heartbeat silence after which a connection is closed.
    pub lease_secs: u32,
}

/// An event from an open tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    /// Bytes from the process, terminal or port.
    Data(Vec<u8>),
    /// The process exited with the given code.
    Exited {
        /// Exit code reported by the guest.
        code: i32,
    },
    /// The tunnel closed, with an error when it failed.
    Closed {
        /// Why the tunnel failed, if it did.
        error: Option<String>,
    },
}

/// A message sent over a node connection.
pub(crate) enum LinkOutgoing {
    /// A JSON control message.
    Message(ControlMessage),
    /// A binary tunnel frame.
    Binary(Vec<u8>),
}

/// A cloneable handle for sending to and closing an open tunnel.
#[derive(Clone)]
pub struct TunnelHandle {
    hub: NodeHub,
    node: NodeId,
    connection_id: u64,
    tunnel_id: u64,
}

impl TunnelHandle {
    /// Returns the tunnel id on its node connection.
    pub fn id(&self) -> u64 {
        self.tunnel_id
    }

    /// Sends bytes to the process, terminal or port behind the tunnel.
    pub async fn send(&self, data: Vec<u8>) -> Result<(), HubError> {
        self.hub
            .send_tunnel_data(self.node, self.connection_id, self.tunnel_id, data)
            .await
    }

    /// Resizes the terminal behind the tunnel.
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), HubError> {
        self.hub
            .resize_tunnel(self.node, self.connection_id, self.tunnel_id, cols, rows)
            .await
    }

    /// Closes the tunnel and asks the node to stop its process.
    pub async fn close(&self) {
        self.hub
            .close_tunnel(self.node, self.connection_id, self.tunnel_id)
            .await;
    }
}

/// An open tunnel and the stream of events from it.
pub struct Tunnel {
    handle: TunnelHandle,
    events: mpsc::Receiver<TunnelEvent>,
}

impl Tunnel {
    /// Returns a cloneable handle for sending to and closing the tunnel.
    pub fn handle(&self) -> TunnelHandle {
        self.handle.clone()
    }

    /// Returns the tunnel id on its node connection.
    pub fn id(&self) -> u64 {
        self.handle.id()
    }

    /// Receives the next event, or `None` when the tunnel is gone.
    pub async fn recv(&mut self) -> Option<TunnelEvent> {
        self.events.recv().await
    }
}

/// Live connections to nodes and the commands waiting on them.
#[derive(Clone)]
pub struct NodeHub {
    registry: Arc<dyn NodeRegistry>,
    events: Arc<dyn NodeEvents>,
    config: HubConfig,
    connections: Arc<Mutex<HashMap<NodeId, Connection>>>,
    next_connection_id: Arc<AtomicU64>,
    /// Command ids are unique across connections and restarts, because a node
    /// deduplicates retried commands by id.
    next_command_id: Arc<AtomicU64>,
    /// Tunnel ids are unique across connections and never reused while open.
    next_tunnel_id: Arc<AtomicU64>,
}

struct Connection {
    id: u64,
    tx: mpsc::Sender<LinkOutgoing>,
    pending: HashMap<u64, oneshot::Sender<CommandOutcome>>,
    tunnels: HashMap<u64, TunnelEntry>,
    cancel: CancellationToken,
}

struct TunnelEntry {
    events: mpsc::Sender<TunnelEvent>,
}

/// Starts the command id sequence at the current time in microseconds, so ids
/// issued after a restart never repeat ids issued before it.
fn initial_command_id() -> u64 {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros());
    u64::try_from(micros).unwrap_or(0).max(1)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl NodeHub {
    /// Creates a node hub backed by a registry and event handler.
    pub fn new(
        registry: Arc<dyn NodeRegistry>,
        events: Arc<dyn NodeEvents>,
        config: HubConfig,
    ) -> Self {
        Self {
            registry,
            events,
            config,
            connections: Arc::new(Mutex::new(HashMap::new())),
            next_connection_id: Arc::new(AtomicU64::new(1)),
            next_command_id: Arc::new(AtomicU64::new(initial_command_id())),
            next_tunnel_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Sends a command to a connected node and waits for its result.
    pub async fn send_command(
        &self,
        node: NodeId,
        command: Command,
        timeout: Duration,
    ) -> Result<CommandOutcome, HubError> {
        let (connection_id, tx, command_id, result) = {
            let mut connections = lock(&self.connections);
            let connection = connections.get_mut(&node).ok_or(HubError::NotConnected)?;
            let connection_id = connection.id;
            let command_id = self.next_command_id.fetch_add(1, Ordering::Relaxed);
            let (result_tx, result_rx) = oneshot::channel();
            connection.pending.insert(command_id, result_tx);
            (connection_id, connection.tx.clone(), command_id, result_rx)
        };

        let message = LinkOutgoing::Message(ControlMessage::Command {
            command_id,
            command,
        });
        let wait = async move {
            tx.send(message).await.map_err(|_| HubError::Disconnected)?;
            result.await.map_err(|_| HubError::Disconnected)
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => {
                self.remove_pending(node, connection_id, command_id);
                Err(error)
            }
            Err(_) => {
                self.remove_pending(node, connection_id, command_id);
                Err(HubError::Timeout)
            }
        }
    }

    /// Whether the node currently has an active connection.
    pub fn is_connected(&self, node: NodeId) -> bool {
        lock(&self.connections).contains_key(&node)
    }

    pub(crate) fn registry(&self) -> Arc<dyn NodeRegistry> {
        Arc::clone(&self.registry)
    }

    pub(crate) fn events(&self) -> Arc<dyn NodeEvents> {
        Arc::clone(&self.events)
    }

    pub(crate) fn config(&self) -> HubConfig {
        self.config
    }

    /// Opens a byte tunnel into a computer on a connected node.
    pub async fn open_tunnel(
        &self,
        node: NodeId,
        computer_id: ComputerId,
        target: TunnelTarget,
    ) -> Result<Tunnel, HubError> {
        let (connection_id, tx, tunnel_id, events) = {
            let mut connections = lock(&self.connections);
            let connection = connections.get_mut(&node).ok_or(HubError::NotConnected)?;
            let tunnel_id = self.next_tunnel_id.fetch_add(1, Ordering::Relaxed);
            let (events_tx, events_rx) = mpsc::channel(TUNNEL_CHANNEL_CAPACITY);
            connection
                .tunnels
                .insert(tunnel_id, TunnelEntry { events: events_tx });
            (connection.id, connection.tx.clone(), tunnel_id, events_rx)
        };
        let message = LinkOutgoing::Message(ControlMessage::OpenTunnel {
            tunnel_id,
            computer_id,
            target,
        });
        if tx.send(message).await.is_err() {
            self.remove_tunnel(node, connection_id, tunnel_id);
            return Err(HubError::Disconnected);
        }
        let handle = TunnelHandle {
            hub: self.clone(),
            node,
            connection_id,
            tunnel_id,
        };
        Ok(Tunnel { handle, events })
    }

    pub(crate) fn connect(
        &self,
        node: NodeId,
    ) -> (u64, mpsc::Receiver<LinkOutgoing>, CancellationToken) {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let connection = Connection {
            id: connection_id,
            tx,
            pending: HashMap::new(),
            tunnels: HashMap::new(),
            cancel: cancel.clone(),
        };
        let old_tunnels = {
            let mut connections = lock(&self.connections);
            connections.insert(node, connection).map(|old| {
                old.cancel.cancel();
                old.tunnels
                    .into_values()
                    .map(|entry| entry.events)
                    .collect::<Vec<_>>()
            })
        };
        if let Some(tunnels) = old_tunnels {
            fail_tunnels(tunnels, "node disconnected");
        }
        (connection_id, rx, cancel)
    }

    pub(crate) fn disconnect(&self, node: NodeId, connection_id: u64) -> bool {
        let (is_current, tunnels) = {
            let mut connections = lock(&self.connections);
            let is_current = connections
                .get(&node)
                .is_some_and(|connection| connection.id == connection_id);
            let tunnels = if is_current {
                connections
                    .remove(&node)
                    .map(|connection| {
                        connection.cancel.cancel();
                        connection
                            .tunnels
                            .into_values()
                            .map(|entry| entry.events)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            (is_current, tunnels)
        };
        if is_current {
            fail_tunnels(tunnels, "node disconnected");
        }
        is_current
    }

    /// Closes the active connection for `node`, if any.
    #[cfg(test)]
    pub(crate) fn disconnect_node(&self, node: NodeId) -> bool {
        let mut connections = lock(&self.connections);
        if let Some(connection) = connections.remove(&node) {
            connection.cancel.cancel();
            true
        } else {
            false
        }
    }

    pub(crate) fn complete_command(
        &self,
        node: NodeId,
        connection_id: u64,
        command_id: u64,
        outcome: CommandOutcome,
    ) {
        let sender = {
            let mut connections = lock(&self.connections);
            connections.get_mut(&node).and_then(|connection| {
                if connection.id == connection_id {
                    connection.pending.remove(&command_id)
                } else {
                    None
                }
            })
        };
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
    }

    pub(crate) async fn send_control(
        &self,
        node: NodeId,
        connection_id: u64,
        message: ControlMessage,
    ) -> bool {
        let tx = {
            let connections = lock(&self.connections);
            connections.get(&node).and_then(|connection| {
                if connection.id == connection_id {
                    Some(connection.tx.clone())
                } else {
                    None
                }
            })
        };
        let Some(tx) = tx else {
            return false;
        };
        tx.send(LinkOutgoing::Message(message)).await.is_ok()
    }

    pub(crate) fn tunnel_binary(&self, node: NodeId, connection_id: u64, frame: &[u8]) {
        let Some((id_bytes, payload)) = frame.split_at_checked(TUNNEL_ID_LEN) else {
            tracing::warn!(len = frame.len(), "ignoring short tunnel frame");
            return;
        };
        let mut id = [0u8; TUNNEL_ID_LEN];
        id.copy_from_slice(id_bytes);
        let tunnel_id = u64::from_be_bytes(id);
        let Some(sender) = self.tunnel_sender(node, connection_id, tunnel_id) else {
            return;
        };
        match sender.try_send(TunnelEvent::Data(payload.to_vec())) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.close_slow_tunnel(node, connection_id, tunnel_id);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.remove_tunnel(node, connection_id, tunnel_id);
            }
        }
    }

    pub(crate) fn tunnel_exited(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
        code: i32,
    ) {
        let Some(sender) = self.tunnel_sender(node, connection_id, tunnel_id) else {
            return;
        };
        match sender.try_send(TunnelEvent::Exited { code }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.close_slow_tunnel(node, connection_id, tunnel_id);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.remove_tunnel(node, connection_id, tunnel_id);
            }
        }
    }

    pub(crate) fn tunnel_closed(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
        error: Option<String>,
    ) {
        let Some(sender) = self.remove_tunnel(node, connection_id, tunnel_id) else {
            return;
        };
        let _ = sender.try_send(TunnelEvent::Closed { error });
    }

    async fn send_tunnel_data(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
        data: Vec<u8>,
    ) -> Result<(), HubError> {
        let tx = self.tunnel_control_sender(node, connection_id, tunnel_id)?;
        let frame = encode_tunnel_frame(tunnel_id, &data);
        tx.send(LinkOutgoing::Binary(frame))
            .await
            .map_err(|_| HubError::Disconnected)
    }

    async fn resize_tunnel(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
        cols: u16,
        rows: u16,
    ) -> Result<(), HubError> {
        let tx = self.tunnel_control_sender(node, connection_id, tunnel_id)?;
        let message = LinkOutgoing::Message(ControlMessage::ResizeTunnel {
            tunnel_id,
            cols,
            rows,
        });
        tx.send(message).await.map_err(|_| HubError::Disconnected)
    }

    async fn close_tunnel(&self, node: NodeId, connection_id: u64, tunnel_id: u64) {
        let tx = {
            let mut connections = lock(&self.connections);
            connections.get_mut(&node).and_then(|connection| {
                if connection.id == connection_id && connection.tunnels.remove(&tunnel_id).is_some()
                {
                    Some(connection.tx.clone())
                } else {
                    None
                }
            })
        };
        if let Some(tx) = tx {
            let _ = tx
                .send(LinkOutgoing::Message(ControlMessage::CloseTunnel {
                    tunnel_id,
                }))
                .await;
        }
    }

    fn tunnel_control_sender(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
    ) -> Result<mpsc::Sender<LinkOutgoing>, HubError> {
        let connections = lock(&self.connections);
        connections
            .get(&node)
            .and_then(|connection| {
                if connection.id == connection_id && connection.tunnels.contains_key(&tunnel_id) {
                    Some(connection.tx.clone())
                } else {
                    None
                }
            })
            .ok_or(HubError::Disconnected)
    }

    fn tunnel_sender(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
    ) -> Option<mpsc::Sender<TunnelEvent>> {
        let connections = lock(&self.connections);
        connections.get(&node).and_then(|connection| {
            if connection.id == connection_id {
                connection
                    .tunnels
                    .get(&tunnel_id)
                    .map(|entry| entry.events.clone())
            } else {
                None
            }
        })
    }

    fn close_slow_tunnel(&self, node: NodeId, connection_id: u64, tunnel_id: u64) {
        let tx = {
            let mut connections = lock(&self.connections);
            connections.get_mut(&node).and_then(|connection| {
                if connection.id == connection_id && connection.tunnels.remove(&tunnel_id).is_some()
                {
                    Some(connection.tx.clone())
                } else {
                    None
                }
            })
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(LinkOutgoing::Message(ControlMessage::CloseTunnel {
                tunnel_id,
            }));
        }
    }

    fn remove_tunnel(
        &self,
        node: NodeId,
        connection_id: u64,
        tunnel_id: u64,
    ) -> Option<mpsc::Sender<TunnelEvent>> {
        let mut connections = lock(&self.connections);
        connections.get_mut(&node).and_then(|connection| {
            if connection.id == connection_id {
                connection
                    .tunnels
                    .remove(&tunnel_id)
                    .map(|entry| entry.events)
            } else {
                None
            }
        })
    }

    fn remove_pending(&self, node: NodeId, connection_id: u64, command_id: u64) {
        let mut connections = lock(&self.connections);
        if let Some(connection) = connections.get_mut(&node)
            && connection.id == connection_id
        {
            connection.pending.remove(&command_id);
        }
    }
}

fn fail_tunnels(tunnels: Vec<mpsc::Sender<TunnelEvent>>, message: &str) {
    for sender in tunnels {
        let _ = sender.try_send(TunnelEvent::Closed {
            error: Some(message.to_owned()),
        });
    }
}

fn encode_tunnel_frame(tunnel_id: u64, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(TUNNEL_ID_LEN + data.len());
    frame.extend_from_slice(&tunnel_id.to_be_bytes());
    frame.extend_from_slice(data);
    frame
}
