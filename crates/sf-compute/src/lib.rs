//! The seam between the node agent and whatever actually runs computers.
//!
//! A [`ComputeBackend`] owns lifecycle only: create, start, stop, snapshot,
//! restore, destroy. Everything interactive (exec, terminals, files, port
//! forwards, the agent itself) goes through the guest agent, reached over the
//! byte stream returned by [`ComputeBackend::connect_guest`]. The guest
//! protocol is therefore written once and shared by every backend.

pub mod fake;

use async_trait::async_trait;
use futures::stream::BoxStream;
use sf_core::{
    compute::{BackendCapabilities, ComputerSpec, ComputerState, SnapshotInfo, StopMode},
    ids::{ComputerId, SnapshotId},
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Error from a compute backend.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BackendError {
    /// The backend cannot do this at all; check [`BackendCapabilities`].
    #[error("operation not supported by this backend: {0}")]
    Unsupported(&'static str),
    /// No such computer or snapshot on this node.
    #[error("not found")]
    NotFound,
    /// The node has no room for the requested resources.
    #[error("node is out of capacity")]
    NoCapacity,
    /// The operation is not valid in the computer's current state.
    #[error("invalid state: {0}")]
    InvalidState(String),
    /// The snapshot cannot be restored on this node.
    #[error("incompatible snapshot: {0}")]
    IncompatibleSnapshot(String),
    /// A failure that may succeed if retried.
    #[error("transient backend failure: {0}")]
    Transient(String),
    /// Any other failure.
    #[error("backend failure: {0}")]
    Other(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Result alias for backend calls.
pub type BackendResult<T> = Result<T, BackendError>;

/// A bidirectional byte stream to the guest agent inside a computer.
pub trait GuestStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> GuestStream for T {}

/// Something the backend noticed on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// A computer changed state without being asked to (crash, OOM, guest
    /// shutdown).
    StateChanged {
        /// The computer.
        id: ComputerId,
        /// Its new state.
        state: ComputerState,
    },
}

/// A connection opened from inside a computer to its node.
///
/// Computers have no network of their own. Anything they need from outside
/// (the inference gateway, and later filtered internet egress) is reached by
/// dialling a numbered port on the node, which decides where the bytes go.
pub struct GuestDial {
    /// The computer that opened the connection.
    pub computer: ComputerId,
    /// The port it dialled; see `sf_proto::GATEWAY_VSOCK_PORT`.
    pub port: u32,
    /// The connection.
    pub stream: Box<dyn GuestStream>,
}

impl std::fmt::Debug for GuestDial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestDial")
            .field("computer", &self.computer)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// Runs computers on one node.
///
/// Implementations must be safe to call concurrently for different computers.
/// Calls for the same computer are serialised by the caller.
#[async_trait]
pub trait ComputeBackend: Send + Sync + 'static {
    /// What this backend can do on this node.
    fn capabilities(&self) -> &BackendCapabilities;

    /// Allocates a computer (disk, network) without booting it. The id is
    /// chosen by the control plane.
    async fn create(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()>;

    /// Boots a created, stopped or crashed computer, or resumes a paused or
    /// suspended one. Returns once the guest agent is reachable.
    async fn start(&self, id: ComputerId) -> BackendResult<()>;

    /// Stops a running computer in the given way.
    async fn stop(&self, id: ComputerId, mode: StopMode) -> BackendResult<()>;

    /// Releases everything the computer holds. Succeeds if it is already
    /// gone.
    async fn destroy(&self, id: ComputerId) -> BackendResult<()>;

    /// Current state of a computer.
    async fn state(&self, id: ComputerId) -> BackendResult<ComputerState>;

    /// Allocated disk bytes of the computer's current memory file, when one exists.
    ///
    /// This covers both a suspended computer's memory file and a file still mapped
    /// after a resume. `None` means the caller should charge the full memory size.
    async fn suspended_bytes(&self, _id: ComputerId) -> BackendResult<Option<u64>> {
        Ok(None)
    }

    /// Snapshots a computer under the given id. With `include_memory` the
    /// snapshot can be resumed; otherwise it cold-boots from disk.
    async fn snapshot(
        &self,
        id: ComputerId,
        snapshot: SnapshotId,
        include_memory: bool,
    ) -> BackendResult<SnapshotInfo>;

    /// Deletes a snapshot from this node. Succeeds if it is already gone.
    async fn delete_snapshot(&self, snapshot: SnapshotId) -> BackendResult<()>;

    /// Opens a byte stream to the guest agent. May be called many times;
    /// each call is an independent connection.
    async fn connect_guest(&self, id: ComputerId) -> BackendResult<Box<dyn GuestStream>>;

    /// Unsolicited state changes. Called once, at startup.
    fn events(&self) -> BoxStream<'static, BackendEvent>;

    /// Connections opened from inside computers. Called once, at startup; a
    /// backend whose computers cannot dial out returns an empty stream.
    fn guest_dials(&self) -> BoxStream<'static, GuestDial>;
}
