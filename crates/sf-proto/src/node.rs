//! Node link: control plane ⇄ node agent.
//!
//! The node agent dials `wss://<control-plane>/v1/node/connect` and keeps the
//! WebSocket open; the control plane never connects to a node. Text frames
//! carry a [`NodeMessage`] (node → control plane) or a [`ControlMessage`]
//! (control plane → node) as JSON. Binary frames carry tunnelled bytes:
//! a `u64` big-endian tunnel id followed by the payload.
//!
//! Work is pushed, not polled: the scheduler picks a connected node and sends
//! a [`Command`]. A node holds its computers for as long as it heartbeats; if
//! heartbeats stop for longer than the lease, the control plane treats the
//! node's computers as lost and reschedules their sessions.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sf_core::{
    compute::{BackendCapabilities, ComputerSpec, ComputerState, SnapshotInfo, StopMode},
    ids::{ApprovalId, ComputerId, NodeId, RunId, SessionId, SnapshotId},
    session::NewSessionEvent,
};

/// What a node has in total and what is still free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// vCPUs that can be handed to computers (after overcommit).
    pub vcpus_total: u32,
    /// vCPUs not yet handed out.
    pub vcpus_free: u32,
    /// Memory in MiB that can be handed to computers.
    pub memory_mib_total: u64,
    /// Memory in MiB not yet handed out.
    pub memory_mib_free: u64,
    /// Disk in GiB that can be handed to computers.
    pub disk_gib_total: u64,
    /// Disk in GiB not yet handed out.
    pub disk_gib_free: u64,
}

/// How a node proves who it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeAuth {
    /// First connection: a one-time join token issued for a pool.
    JoinToken {
        /// The token.
        token: String,
    },
    /// Later connections: the id and secret returned in [`ControlMessage::Welcome`].
    Credential {
        /// The node's id.
        node_id: NodeId,
        /// The node's secret.
        secret: String,
    },
}

/// A message from a node agent to the control plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMessage {
    /// First message on every connection.
    Hello {
        /// Sender's [`crate::PROTOCOL_VERSION`].
        protocol_version: u32,
        /// Node agent build version.
        agent_version: String,
        /// Proof of identity.
        auth: NodeAuth,
        /// What the node's backend can do.
        capabilities: BackendCapabilities,
        /// Current capacity.
        capacity: Capacity,
        /// Free-form labels for scheduling, e.g. `region=home`.
        #[serde(default)]
        labels: BTreeMap<String, String>,
        /// Computers that exist on the node right now, so the control plane
        /// can reconcile after a restart on either side.
        #[serde(default)]
        computers: Vec<ComputerReport>,
    },
    /// Sent every `heartbeat_secs`.
    Heartbeat {
        /// Current capacity.
        capacity: Capacity,
    },
    /// Outcome of a [`Command`].
    CommandResult {
        /// Id of the command.
        command_id: u64,
        /// Outcome.
        result: CommandOutcome,
    },
    /// A computer changed state.
    ComputerState(ComputerReport),
    /// Events from a session's agent, relayed from the guest. Same delivery
    /// rules as `GuestResponse::SessionEvents`.
    SessionEvents {
        /// The session.
        session_id: SessionId,
        /// Local sequence number of the first event.
        first_local_seq: u64,
        /// The events.
        events: Vec<NewSessionEvent>,
    },
    /// A live-only session event relayed from the guest, unsequenced. See
    /// `GuestResponse::SessionLive`.
    SessionLive {
        /// The session.
        session_id: SessionId,
        /// The event.
        event: NewSessionEvent,
    },
    /// A session-level request failed in the guest. See
    /// `GuestResponse::SessionError`.
    SessionFailed {
        /// The session.
        session_id: SessionId,
        /// Human-readable cause.
        message: String,
    },
    /// A tunnel was closed by the node side.
    TunnelClosed {
        /// The tunnel.
        tunnel_id: u64,
        /// Cause, when it was an error.
        error: Option<String>,
    },
    /// A process started through a tunnel exited.
    TunnelExited {
        /// The tunnel.
        tunnel_id: u64,
        /// Exit code.
        code: i32,
    },
}

/// A computer and its state, as seen by its node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerReport {
    /// The computer.
    pub computer_id: ComputerId,
    /// Its state.
    #[serde(flatten)]
    pub state: ComputerState,
}

/// Result of a [`Command`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CommandOutcome {
    /// It worked.
    Ok,
    /// It worked and produced a snapshot.
    Snapshot(SnapshotInfo),
    /// It failed.
    Error {
        /// Stable machine-readable code.
        code: ErrorCode,
        /// Human-readable cause.
        message: String,
    },
}

/// Why a command failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The backend cannot do this.
    Unsupported,
    /// No such computer, snapshot or session on this node.
    NotFound,
    /// The node is full.
    NoCapacity,
    /// Not valid in the current state.
    InvalidState,
    /// The snapshot cannot be restored here.
    IncompatibleSnapshot,
    /// May succeed if retried.
    Transient,
    /// Anything else.
    Internal,
}

/// A message from the control plane to a node agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// Reply to [`NodeMessage::Hello`].
    Welcome {
        /// The node's id.
        node_id: NodeId,
        /// Secret to use with [`NodeAuth::Credential`] from now on. Only set
        /// when the node joined with a token.
        secret: Option<String>,
        /// How often to send [`NodeMessage::Heartbeat`].
        heartbeat_secs: u32,
        /// Heartbeat silence after which the node's computers are
        /// rescheduled.
        lease_secs: u32,
    },
    /// The hello was refused; the connection closes after this.
    Rejected {
        /// Why.
        reason: String,
    },
    /// Do something and answer with [`NodeMessage::CommandResult`].
    Command {
        /// Id echoed in the result. Commands are idempotent per id: a node
        /// that receives an id it has already handled returns the earlier
        /// outcome without acting again. Ids must therefore be unique across
        /// connections and control plane restarts, not just per connection.
        command_id: u64,
        /// What to do.
        command: Command,
    },
    /// Events up to `local_seq` are stored; relay to the guest.
    EventsAck {
        /// The session.
        session_id: SessionId,
        /// Highest stored local sequence number.
        local_seq: u64,
    },
    /// Open a byte tunnel into a computer. Bytes then flow as binary frames
    /// tagged with `tunnel_id`.
    OpenTunnel {
        /// Id chosen by the control plane, unique per connection.
        tunnel_id: u64,
        /// The computer.
        computer_id: ComputerId,
        /// What the tunnel connects to.
        target: TunnelTarget,
    },
    /// Resize the terminal behind a tunnel.
    ResizeTunnel {
        /// The tunnel.
        tunnel_id: u64,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Close a tunnel from the control plane side.
    CloseTunnel {
        /// The tunnel.
        tunnel_id: u64,
    },
    /// Cumulative bytes delivered to the API client for a tunnel. The node
    /// uses this to stop reading from the guest while more than a window of
    /// output is unacknowledged. A control plane that supports flow control
    /// sends a zero-byte acknowledgement just before opening a tunnel.
    TunnelAck {
        /// The tunnel.
        tunnel_id: u64,
        /// Cumulative bytes delivered to the client since the tunnel opened.
        acked_bytes: u64,
    },
}

/// What a tunnel connects to inside a computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TunnelTarget {
    /// A process with a terminal.
    Terminal {
        /// Program and arguments.
        argv: Vec<String>,
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// A process without a terminal; stdout and stderr are interleaved.
    Exec {
        /// Program and arguments.
        argv: Vec<String>,
        /// Working directory.
        cwd: Option<String>,
    },
    /// A TCP port inside the computer.
    Port {
        /// The port.
        port: u16,
    },
    /// A guest file session carrying [`crate::files`] messages.
    Files,
}

/// Work for a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    /// Create and boot a computer.
    CreateComputer {
        /// Id assigned by the control plane.
        computer_id: ComputerId,
        /// What to create.
        spec: ComputerSpec,
    },
    /// Boot or resume a computer.
    StartComputer {
        /// The computer.
        computer_id: ComputerId,
    },
    /// Stop a computer.
    StopComputer {
        /// The computer.
        computer_id: ComputerId,
        /// How.
        mode: StopMode,
    },
    /// Destroy a computer.
    DestroyComputer {
        /// The computer.
        computer_id: ComputerId,
    },
    /// Snapshot a computer.
    SnapshotComputer {
        /// The computer.
        computer_id: ComputerId,
        /// Id for the new snapshot.
        snapshot_id: SnapshotId,
        /// Whether to include memory.
        include_memory: bool,
    },
    /// Launch (or reattach to) a session's agent in a computer.
    StartSession {
        /// The computer.
        computer_id: ComputerId,
        /// The session.
        session_id: SessionId,
        /// ACP agent to launch.
        agent: String,
        /// Model as `provider/model`.
        model: String,
        /// Base URL of the inference gateway.
        gateway_url: String,
        /// Short-lived token scoped to this session.
        gateway_token: String,
        /// API the agent must use to reach the gateway.
        #[serde(default)]
        gateway_api: crate::GatewayApi,
        /// Working directory for the agent.
        cwd: String,
    },
    /// Send a prompt to a session.
    Prompt {
        /// The session.
        session_id: SessionId,
        /// Run id for this turn.
        run_id: RunId,
        /// Prompt text.
        text: String,
    },
    /// Cancel a session's current run.
    CancelRun {
        /// The session.
        session_id: SessionId,
    },
    /// Answer an approval request.
    RespondApproval {
        /// The session.
        session_id: SessionId,
        /// The request.
        approval_id: ApprovalId,
        /// Whether the action may proceed.
        allowed: bool,
    },
}

#[cfg(test)]
mod tests {
    use sf_core::compute::ComputerState;

    use super::*;

    #[test]
    fn computer_report_flattens_state() {
        let report = ComputerReport {
            computer_id: ComputerId::new(),
            state: ComputerState::Running,
        };
        let json = serde_json::to_value(&report).expect("serializes");
        assert_eq!(json["state"], "running");
        let back: ComputerReport = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, report);
    }

    #[test]
    fn command_message_round_trips() {
        let msg = ControlMessage::Command {
            command_id: 3,
            command: Command::StopComputer {
                computer_id: ComputerId::new(),
                mode: StopMode::Suspend,
            },
        };
        let json = serde_json::to_string(&msg).expect("serializes");
        let back: ControlMessage = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, msg);
    }
}
