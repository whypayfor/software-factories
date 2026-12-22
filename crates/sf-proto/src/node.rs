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
        /// Whether this node can serve the goal file mount.
        #[serde(default)]
        goal_files: bool,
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
        /// Environment details when this batch starts a session's agent.
        #[serde(default)]
        environment: Option<crate::SessionEnvironment>,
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
    /// Secrets the egress proxy attached for a computer since the last
    /// report, for the audit log. Sent at most every few seconds per
    /// computer and once more when the computer is destroyed.
    SecretsUsed {
        /// The computer.
        computer_id: ComputerId,
        /// One entry per secret and host.
        uses: Vec<SecretUse>,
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
    /// Replaces the secrets the node's egress proxy injects for a computer.
    /// The node keeps them in memory only, never writes them to disk, never
    /// passes them into the computer and never logs their values. Sent after
    /// a computer is created, whenever its secrets change, and again after
    /// the node reconnects. An empty list removes them all.
    SetComputerSecrets {
        /// The computer.
        computer_id: ComputerId,
        /// Every secret that applies to it.
        rules: Vec<SecretRule>,
    },
}

/// One secret the egress proxy attaches to matching outbound requests, so
/// the secret never enters the computer.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRule {
    /// The secret's name, used in audit records. Not sent upstream.
    pub name: String,
    /// Hosts the secret may be sent to. Same matching as
    /// `EgressPolicy::allow_hosts`: an exact name, or `*.example.com` for
    /// any subdomain. A request to any other host never carries it.
    pub hosts: Vec<String>,
    /// How the value is attached.
    pub inject: SecretInjection,
    /// The secret value.
    pub value: String,
}

impl std::fmt::Debug for SecretRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretRule")
            .field("name", &self.name)
            .field("hosts", &self.hosts)
            .field("inject", &self.inject)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// How a secret is attached to a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretInjection {
    /// Sets a request header to `prefix` followed by the value, replacing
    /// any header of that name the computer sent. For a bearer token:
    /// header `authorization`, prefix `Bearer `.
    Header {
        /// Header name, lowercase.
        header: String,
        /// Text placed before the value; may be empty.
        prefix: String,
    },
    /// Sets HTTP Basic authentication with this user name and the value as
    /// the password, replacing any `authorization` header the computer
    /// sent. This is what git over HTTPS uses.
    BasicAuth {
        /// The user name.
        username: String,
    },
}

/// How often one secret was attached for one host since the last report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretUse {
    /// The secret's name.
    pub name: String,
    /// The host it was sent to.
    pub host: String,
    /// Number of requests that carried it.
    pub count: u64,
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
    /// Mount the goal file store in a goal computer.
    MountGoalFiles {
        /// The goal computer.
        computer_id: ComputerId,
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
        /// Per-session credential for attributing goal file writes.
        #[serde(default)]
        goal_file_token: Option<String>,
        /// API the agent must use to reach the gateway.
        #[serde(default)]
        gateway_api: crate::GatewayApi,
        /// Working directory for the agent.
        cwd: String,
        /// Standing instructions for the agent; never logged.
        #[serde(default)]
        instructions: String,
        /// Whether the agent may use the goal board tools.
        #[serde(default)]
        goal_tools: bool,
        /// Whether the agent may use the memory tools.
        #[serde(default)]
        memory_tools: bool,
        /// Whether to resume the session's existing ACP conversation.
        #[serde(default)]
        resume: bool,
        /// Local sequence number for the first event; 0 starts at 1.
        #[serde(default)]
        next_local_seq: u64,
    },
    /// Attach to a running session's agent and resend its buffered events.
    AttachSession {
        /// The computer hosting the session.
        computer_id: ComputerId,
        /// The session.
        session_id: SessionId,
        /// Per-session credential for attributing goal file writes.
        #[serde(default)]
        goal_file_token: Option<String>,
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
    fn legacy_hello_without_goal_files_defaults_false() {
        let json = serde_json::json!({
            "type": "hello",
            "protocol_version": 1,
            "agent_version": "0.1.0",
            "auth": {"kind": "credential", "node_id": NodeId::new(), "secret": "s"},
            "capabilities": {
                "backend": "fake",
                "isolation": "micro_vm",
                "arch": "x86_64",
                "disk_snapshot": false,
                "memory_snapshot": false,
                "pause": false,
                "fork": false,
                "docker_in_guest": false,
            },
            "capacity": {
                "vcpus_total": 1,
                "vcpus_free": 1,
                "memory_mib_total": 512,
                "memory_mib_free": 512,
                "disk_gib_total": 10,
                "disk_gib_free": 10,
            },
            "labels": {},
            "computers": [],
        });
        let hello: NodeMessage = serde_json::from_value(json).expect("deserializes");
        let NodeMessage::Hello { goal_files, .. } = hello else {
            panic!("expected hello");
        };
        assert!(!goal_files);
    }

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

    #[test]
    fn attach_session_command_round_trips() {
        let computer_id = ComputerId::new();
        let session_id = SessionId::new();
        let msg = ControlMessage::Command {
            command_id: 9,
            command: Command::AttachSession {
                computer_id,
                session_id,
                goal_file_token: Some("goal-token".to_owned()),
            },
        };
        let json = serde_json::to_value(&msg).expect("serializes");
        assert_eq!(json["command"]["op"], "attach_session");
        assert_eq!(json["command"]["goal_file_token"], "goal-token");
        let back: ControlMessage = serde_json::from_value(json.clone()).expect("deserializes");
        assert_eq!(back, msg);
        let mut legacy = json;
        legacy["command"]
            .as_object_mut()
            .expect("command object")
            .remove("goal_file_token");
        let back: ControlMessage = serde_json::from_value(legacy).expect("deserializes old attach");
        let ControlMessage::Command {
            command: Command::AttachSession {
                goal_file_token, ..
            },
            ..
        } = back
        else {
            panic!("expected attach session");
        };
        assert_eq!(goal_file_token, None);
    }

    #[test]
    fn session_events_defaults_missing_environment_from_an_older_node() {
        let json = serde_json::json!({
            "type": "session_events",
            "session_id": SessionId::new().to_string(),
            "first_local_seq": 1,
            "events": [],
        });
        let parsed: NodeMessage = serde_json::from_value(json).expect("deserializes");
        let NodeMessage::SessionEvents { environment, .. } = parsed else {
            panic!("expected session events");
        };
        assert_eq!(environment, None);
    }

    #[test]
    fn start_session_round_trips_and_defaults_missing_instructions() {
        let command = Command::StartSession {
            computer_id: ComputerId::new(),
            session_id: SessionId::new(),
            agent: "opencode".to_owned(),
            model: "test/model".to_owned(),
            gateway_url: "http://gateway.test".to_owned(),
            gateway_token: "token".to_owned(),
            goal_file_token: Some("goal-token".to_owned()),
            gateway_api: crate::GatewayApi::default(),
            cwd: "/workspace".to_owned(),
            instructions: "always run the checks".to_owned(),
            goal_tools: true,
            memory_tools: true,
            resume: true,
            next_local_seq: 9,
        };
        let msg = ControlMessage::Command {
            command_id: 4,
            command: command.clone(),
        };
        let json = serde_json::to_value(&msg).expect("serializes");
        let back: ControlMessage = serde_json::from_value(json.clone()).expect("deserializes");
        assert_eq!(back, msg);

        let mut legacy = json.clone();
        legacy["command"]
            .as_object_mut()
            .expect("command object")
            .remove("instructions");
        let back: ControlMessage = serde_json::from_value(legacy).expect("deserializes legacy");
        let ControlMessage::Command {
            command: Command::StartSession { instructions, .. },
            ..
        } = back
        else {
            panic!("expected start session");
        };
        assert_eq!(instructions, "");

        let mut legacy_token = json.clone();
        legacy_token["command"]
            .as_object_mut()
            .expect("command object")
            .remove("goal_file_token");
        let back: ControlMessage =
            serde_json::from_value(legacy_token).expect("deserializes legacy token");
        let ControlMessage::Command {
            command: Command::StartSession {
                goal_file_token, ..
            },
            ..
        } = back
        else {
            panic!("expected start session");
        };
        assert_eq!(goal_file_token, None);

        let mut legacy_goal_tools = json.clone();
        legacy_goal_tools["command"]
            .as_object_mut()
            .expect("command object")
            .remove("goal_tools");
        legacy_goal_tools["command"]
            .as_object_mut()
            .expect("command object")
            .remove("resume");
        legacy_goal_tools["command"]
            .as_object_mut()
            .expect("command object")
            .remove("next_local_seq");
        let back: ControlMessage =
            serde_json::from_value(legacy_goal_tools.clone()).expect("deserializes legacy");
        let ControlMessage::Command {
            command: Command::StartSession { goal_tools, .. },
            ..
        } = back
        else {
            panic!("expected start session");
        };
        assert!(!goal_tools);

        let mut legacy_memory_tools = json;
        legacy_memory_tools["command"]
            .as_object_mut()
            .expect("command object")
            .remove("memory_tools");
        let back: ControlMessage =
            serde_json::from_value(legacy_memory_tools).expect("deserializes legacy");
        let ControlMessage::Command {
            command: Command::StartSession { memory_tools, .. },
            ..
        } = back
        else {
            panic!("expected start session");
        };
        assert!(!memory_tools);

        let back: ControlMessage =
            serde_json::from_value(legacy_goal_tools).expect("deserializes legacy");
        let ControlMessage::Command {
            command:
                Command::StartSession {
                    resume,
                    next_local_seq,
                    ..
                },
            ..
        } = back
        else {
            panic!("expected start session");
        };
        assert!(!resume);
        assert_eq!(next_local_seq, 0);
    }
}
