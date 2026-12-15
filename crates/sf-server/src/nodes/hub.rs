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
    ids::{NodeId, SessionId},
    session::NewSessionEvent,
};
use sf_proto::node::{Command, CommandOutcome, ComputerReport, ControlMessage};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::registry::NodeRegistry;

const CONNECTION_CHANNEL_CAPACITY: usize = 256;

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

    /// A node's link closed.
    async fn node_offline(&self, node: NodeId);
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
}

struct Connection {
    id: u64,
    tx: mpsc::Sender<ControlMessage>,
    pending: HashMap<u64, oneshot::Sender<CommandOutcome>>,
    cancel: CancellationToken,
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

        let message = ControlMessage::Command {
            command_id,
            command,
        };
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

    pub(crate) fn connect(
        &self,
        node: NodeId,
    ) -> (u64, mpsc::Receiver<ControlMessage>, CancellationToken) {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(CONNECTION_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let connection = Connection {
            id: connection_id,
            tx,
            pending: HashMap::new(),
            cancel: cancel.clone(),
        };
        let mut connections = lock(&self.connections);
        if let Some(old) = connections.insert(node, connection) {
            old.cancel.cancel();
        }
        (connection_id, rx, cancel)
    }

    pub(crate) fn disconnect(&self, node: NodeId, connection_id: u64) -> bool {
        let mut connections = lock(&self.connections);
        let is_current = connections
            .get(&node)
            .is_some_and(|connection| connection.id == connection_id);
        if is_current && let Some(connection) = connections.remove(&node) {
            connection.cancel.cancel();
        }
        is_current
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
        tx.send(message).await.is_ok()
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
