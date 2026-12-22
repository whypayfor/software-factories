//! Guest link: node agent ⇄ guest agent.
//!
//! The node agent opens a stream with `ComputeBackend::connect_guest` and
//! exchanges [`crate::frame::Frame`]s. JSON frames carry a [`GuestRequest`]
//! (node → guest) or a [`GuestResponse`] (guest → node). Data frames carry
//! bytes for a stream id that a request opened.
//!
//! Durable session events are delivered at least once: the guest numbers them with a
//! per-session `local_seq`, keeps them buffered, and resends everything after
//! the last [`GuestRequest::EventsAck`] when a connection is re-established.
//! Live-only events travel separately as [`GuestResponse::SessionLive`] and
//! never consume a `local_seq`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sf_core::{
    ids::{ApprovalId, RunId, SessionId},
    session::NewSessionEvent,
};

/// A message from the node agent to the guest agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuestRequest {
    /// First message on every connection.
    Hello {
        /// Sender's [`crate::PROTOCOL_VERSION`].
        protocol_version: u32,
    },
    /// Starts a process. Its stdin arrives, and its output is sent, as data
    /// frames on `stream_id`; stderr is sent on `stream_id + 1` unless a
    /// terminal was requested.
    Exec {
        /// Stream id chosen by the caller; must be even and unused.
        stream_id: u32,
        /// Program and arguments.
        argv: Vec<String>,
        /// Extra environment variables.
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// Working directory; the guest's default when `None`.
        cwd: Option<String>,
        /// Allocate a terminal of this size.
        pty: Option<TerminalSize>,
    },
    /// Resizes the terminal of a running process.
    Resize {
        /// Stream of the process.
        stream_id: u32,
        /// New size.
        size: TerminalSize,
    },
    /// Sends a signal to a running process.
    Signal {
        /// Stream of the process.
        stream_id: u32,
        /// Signal number, e.g. 15.
        signal: i32,
    },
    /// Writes a file. Contents follow as data frames on `stream_id`, ended by
    /// an empty data frame.
    WriteFile {
        /// Stream id chosen by the caller.
        stream_id: u32,
        /// Absolute path in the guest.
        path: String,
        /// Unix permission bits.
        mode: u32,
    },
    /// Reads a file. Contents are sent as data frames on `stream_id`, ended
    /// by an empty data frame.
    ReadFile {
        /// Stream id chosen by the caller.
        stream_id: u32,
        /// Absolute path in the guest.
        path: String,
    },
    /// Opens a file session stream. Length-prefixed JSON frames in
    /// [`crate::files`] travel as data frames on `stream_id`.
    FileSession {
        /// Stream id chosen by the caller.
        stream_id: u32,
    },
    /// Stops a stream that has no process, such as a file session, aborting
    /// any temporary file it is writing.
    CloseStream {
        /// Stream id to stop.
        stream_id: u32,
    },
    /// Opens a TCP connection to `127.0.0.1:port` inside the guest and
    /// relays bytes on `stream_id`. Used for port forwards and previews.
    TcpConnect {
        /// Stream id chosen by the caller.
        stream_id: u32,
        /// Port inside the guest.
        port: u16,
    },
    /// Launches the ACP agent for a session, or reattaches to it if it is
    /// already running.
    SessionStart {
        /// The session.
        session_id: SessionId,
        /// ACP agent to launch, e.g. `opencode`.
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
    /// Mounts the computer's goal file store at `path`.
    MountGoalFiles {
        /// Absolute mount point inside the guest.
        path: String,
    },
    /// Attaches to a session's running agent and resends its buffered events.
    /// Never launches an agent.
    SessionAttach {
        /// The session.
        session_id: SessionId,
    },
    /// Sends a prompt to a session's agent. A run id the session has already
    /// started is acknowledged without acting.
    SessionPrompt {
        /// The session.
        session_id: SessionId,
        /// Run id assigned by the control plane.
        run_id: RunId,
        /// Prompt text.
        text: String,
    },
    /// Cancels the session's current run.
    SessionCancel {
        /// The session.
        session_id: SessionId,
    },
    /// Answers an approval request raised by the agent.
    ApprovalRespond {
        /// The session.
        session_id: SessionId,
        /// The request being answered.
        approval_id: ApprovalId,
        /// Whether the action may proceed.
        allowed: bool,
    },
    /// Confirms that events up to and including `local_seq` are stored by the
    /// control plane; the guest may drop them from its buffer.
    EventsAck {
        /// The session.
        session_id: SessionId,
        /// Highest stored local sequence number.
        local_seq: u64,
    },
}

/// Rows and columns of a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSize {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

/// A message from the guest agent to the node agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuestResponse {
    /// Reply to [`GuestRequest::Hello`].
    Hello {
        /// Sender's [`crate::PROTOCOL_VERSION`].
        protocol_version: u32,
        /// Guest agent build version.
        agent_version: String,
        /// Whether this guest can mount the goal file store.
        #[serde(default)]
        goal_files: bool,
    },
    /// A process started by [`GuestRequest::Exec`] exited.
    Exited {
        /// Stream of the process.
        stream_id: u32,
        /// Exit code, or `128 + signal` when killed by a signal.
        code: i32,
    },
    /// A stream-opening request failed, or an open stream broke.
    StreamError {
        /// The stream.
        stream_id: u32,
        /// Human-readable cause.
        message: String,
    },
    /// A session-level request failed.
    SessionError {
        /// The session.
        session_id: SessionId,
        /// Human-readable cause.
        message: String,
    },
    /// A live-only event (a message delta, see `EventBody::is_persisted`). It
    /// has no sequence number, is never buffered or resent, and may be lost.
    SessionLive {
        /// The session.
        session_id: SessionId,
        /// The event.
        event: NewSessionEvent,
    },
    /// Events produced by a session's agent, in order. `first_local_seq` is
    /// the local sequence number of `events[0]`; the rest follow
    /// consecutively.
    SessionEvents {
        /// The session.
        session_id: SessionId,
        /// Local sequence number of the first event.
        first_local_seq: u64,
        /// The events.
        events: Vec<NewSessionEvent>,
        /// ACP agent name and version reported at initialization.
        #[serde(default)]
        acp_agent: Option<crate::AcpAgentInfo>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_hello_without_goal_files_defaults_false() {
        let json = serde_json::json!({
            "op": "hello",
            "protocol_version": 1,
            "agent_version": "0.1.0",
        });
        let hello: GuestResponse = serde_json::from_value(json).expect("deserializes");
        assert_eq!(
            hello,
            GuestResponse::Hello {
                protocol_version: 1,
                agent_version: "0.1.0".to_owned(),
                goal_files: false,
            }
        );
    }

    #[test]
    fn request_uses_op_tag() {
        let req = GuestRequest::TcpConnect {
            stream_id: 4,
            port: 3000,
        };
        let json = serde_json::to_value(&req).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({"op": "tcp_connect", "stream_id": 4, "port": 3000})
        );
        let back: GuestRequest = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, req);
    }

    #[test]
    fn session_events_defaults_missing_acp_agent_from_an_older_guest() {
        let json = serde_json::json!({
            "op": "session_events",
            "session_id": SessionId::new().to_string(),
            "first_local_seq": 1,
            "events": [],
        });
        let parsed: GuestResponse = serde_json::from_value(json).expect("deserializes");
        let GuestResponse::SessionEvents { acp_agent, .. } = parsed else {
            panic!("expected session events");
        };
        assert_eq!(acp_agent, None);
    }

    #[test]
    fn session_attach_round_trips() {
        let session_id = SessionId::new();
        let req = GuestRequest::SessionAttach { session_id };
        let json = serde_json::to_value(&req).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({"op": "session_attach", "session_id": session_id.to_string()})
        );
        let back: GuestRequest = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, req);
    }

    #[test]
    fn session_start_round_trips_and_defaults_missing_instructions() {
        let req = GuestRequest::SessionStart {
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
            next_local_seq: 7,
        };
        let json = serde_json::to_value(&req).expect("serializes");
        let back: GuestRequest = serde_json::from_value(json.clone()).expect("deserializes");
        assert_eq!(back, req);

        let mut legacy = json.clone();
        legacy
            .as_object_mut()
            .expect("request object")
            .remove("instructions");
        let back: GuestRequest =
            serde_json::from_value(legacy.clone()).expect("deserializes legacy");
        let GuestRequest::SessionStart {
            instructions,
            goal_file_token,
            ..
        } = back
        else {
            panic!("expected session start");
        };
        assert_eq!(instructions, "");
        assert_eq!(goal_file_token, Some("goal-token".to_owned()));

        let mut legacy_token = legacy;
        legacy_token
            .as_object_mut()
            .expect("request object")
            .remove("goal_file_token");
        let back: GuestRequest =
            serde_json::from_value(legacy_token).expect("deserializes legacy token");
        let GuestRequest::SessionStart {
            goal_file_token, ..
        } = back
        else {
            panic!("expected session start");
        };
        assert_eq!(goal_file_token, None);

        let mut legacy_goal_tools = json.clone();
        legacy_goal_tools
            .as_object_mut()
            .expect("request object")
            .remove("goal_tools");
        legacy_goal_tools
            .as_object_mut()
            .expect("request object")
            .remove("resume");
        legacy_goal_tools
            .as_object_mut()
            .expect("request object")
            .remove("next_local_seq");
        let back: GuestRequest =
            serde_json::from_value(legacy_goal_tools.clone()).expect("deserializes legacy");
        let GuestRequest::SessionStart { goal_tools, .. } = back else {
            panic!("expected session start");
        };
        assert!(!goal_tools);

        let mut legacy_memory_tools = json;
        legacy_memory_tools
            .as_object_mut()
            .expect("request object")
            .remove("memory_tools");
        let back: GuestRequest =
            serde_json::from_value(legacy_memory_tools).expect("deserializes legacy");
        let GuestRequest::SessionStart { memory_tools, .. } = back else {
            panic!("expected session start");
        };
        assert!(!memory_tools);

        let back: GuestRequest =
            serde_json::from_value(legacy_goal_tools).expect("deserializes legacy");
        let GuestRequest::SessionStart {
            resume,
            next_local_seq,
            ..
        } = back
        else {
            panic!("expected session start");
        };
        assert!(!resume);
        assert_eq!(next_local_seq, 0);
    }
}
