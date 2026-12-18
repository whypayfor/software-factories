//! Sessions and their event log.
//!
//! A session is one agent conversation attached to a computer. Everything
//! that happens in it is recorded as a [`SessionEvent`] with a gapless,
//! per-session sequence number. That log, stored by the control plane, is the
//! source of truth: UIs replay it, and a session can be resumed from it on a
//! fresh computer.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    authz::Principal,
    ids::{ApprovalId, ArtifactId, ComputerId, OrgId, ProjectId, RunId, SessionId},
    policy::Policy,
};

/// Lifecycle state of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Waiting for its computer to become ready.
    Starting,
    /// The agent is working on a run.
    Running,
    /// The agent finished its run and is waiting for the next prompt.
    Idle,
    /// Paused until a human answers an approval request.
    AwaitingApproval,
    /// Finished normally.
    Completed,
    /// Stopped by a user.
    Cancelled,
    /// Stopped by an error or an exhausted budget.
    Failed,
}

impl SessionStatus {
    /// Whether the session can still receive prompts.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

/// A session record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// Identity.
    pub id: SessionId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Who started it; their budget and permissions apply.
    pub created_by: Principal,
    /// The computer it is attached to, once scheduled.
    pub computer_id: Option<ComputerId>,
    /// ACP agent to launch, e.g. `opencode`.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Current state.
    pub status: SessionStatus,
    /// Policy resolved and frozen when the session started.
    pub policy: Policy,
    /// Short human-readable title.
    pub title: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One entry in a session's event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEvent {
    /// Session this belongs to.
    pub session_id: SessionId,
    /// Position in the session's log: starts at 1, no gaps. Clients resume a
    /// stream by passing the last `seq` they saw.
    pub seq: u64,
    /// Run this event is part of, if any.
    pub run_id: Option<RunId>,
    /// When the event happened at its source.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// What happened.
    #[serde(flatten)]
    pub body: EventBody,
}

/// An event before the event store assigns its sequence number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSessionEvent {
    /// Run this event is part of, if any.
    pub run_id: Option<RunId>,
    /// When the event happened at its source.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// What happened.
    #[serde(flatten)]
    pub body: EventBody,
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A human or an API caller.
    User,
    /// The agent.
    Assistant,
}

/// Which stream of the agent's output a message belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// The visible answer.
    Text,
    /// The model's reasoning.
    Thought,
}

/// Category of a tool call, following ACP's `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Read a file or resource.
    Read,
    /// Change a file.
    Edit,
    /// Delete a file.
    Delete,
    /// Move or rename a file.
    Move,
    /// Search files or the web.
    Search,
    /// Run a command.
    Execute,
    /// Internal reasoning step.
    Think,
    /// Fetch a URL.
    Fetch,
    /// Anything else.
    Other,
}

/// Progress of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Announced, not yet started.
    Pending,
    /// Running.
    InProgress,
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed,
}

/// Why a run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The agent finished its turn.
    EndTurn,
    /// The model hit its output limit.
    MaxTokens,
    /// The agent hit its step limit.
    MaxTurnRequests,
    /// The model refused.
    Refusal,
    /// A user cancelled the run.
    Cancelled,
    /// The session's budget ran out.
    BudgetExhausted,
}

/// What kind of output an artifact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// A file stored in blob storage.
    File,
    /// A unified diff.
    Diff,
    /// A link to a pull request.
    PullRequest,
    /// A link to anything else.
    Link,
}

/// Token counts and cost for one model call, as measured by the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cached_input_tokens: u64,
    /// Output tokens, including reasoning.
    pub output_tokens: u64,
    /// Cost in micro-dollars.
    pub cost_micros: u64,
}

/// The payload of a session event. The `type` tag is the public event name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
#[non_exhaustive]
pub enum EventBody {
    /// The agent process is up and the session is ready for prompts.
    #[serde(rename = "session.started")]
    SessionStarted {
        /// Agent that was launched.
        agent: String,
        /// Model in use.
        model: String,
    },
    /// The session was restored after its computer started again.
    #[serde(rename = "session.resumed")]
    SessionResumed {
        /// Computer it now runs on.
        computer_id: ComputerId,
    },
    /// The session reached a terminal state.
    #[serde(rename = "session.ended")]
    SessionEnded {
        /// Final status.
        status: SessionStatus,
        /// Cause, when it failed.
        reason: Option<String>,
    },
    /// A prompt was accepted and the agent began working.
    #[serde(rename = "run.started")]
    RunStarted,
    /// The agent finished the run.
    #[serde(rename = "run.completed")]
    RunCompleted {
        /// Why it stopped.
        stop_reason: StopReason,
    },
    /// The run ended with an error.
    #[serde(rename = "run.failed")]
    RunFailed {
        /// Human-readable cause.
        error: String,
    },
    /// A complete message. Streaming deltas are sent live but only whole
    /// messages are stored.
    #[serde(rename = "message.completed")]
    MessageCompleted {
        /// Author.
        role: Role,
        /// Output stream.
        channel: Channel,
        /// Full text.
        text: String,
    },
    /// A combined prompt from people delivered to a goal orchestrator, with
    /// who said each part.
    #[serde(rename = "message.user")]
    UserMessage {
        /// Full prompt text sent to the agent.
        text: String,
        /// Person messages and board updates in the order they were sent.
        parts: Vec<UserMessagePart>,
    },
    /// A fragment of a message still being generated. Delivered to live
    /// subscribers only; never persisted and carries the `seq` of the last
    /// persisted event.
    #[serde(rename = "message.delta")]
    MessageDelta {
        /// Author.
        role: Role,
        /// Output stream.
        channel: Channel,
        /// Text to append.
        text: String,
    },
    /// The agent's plan changed.
    #[serde(rename = "plan.updated")]
    PlanUpdated {
        /// Plan entries, in order.
        entries: Vec<PlanEntry>,
    },
    /// A tool call was announced or changed state.
    #[serde(rename = "tool.call")]
    ToolCall {
        /// Stable id of the call within the session.
        tool_call_id: String,
        /// Short description, e.g. the command line.
        title: String,
        /// Category.
        kind: ToolKind,
        /// Progress.
        status: ToolStatus,
        /// Text output so far, truncated to 64 KiB; the rest is in
        /// `output_blob`.
        output: Option<String>,
        /// Blob key of the full output when it was truncated.
        output_blob: Option<String>,
    },
    /// The agent needs a human decision before continuing.
    #[serde(rename = "approval.requested")]
    ApprovalRequested {
        /// Identity of the request.
        approval_id: ApprovalId,
        /// What the agent wants to do.
        summary: String,
    },
    /// A human answered an approval request.
    #[serde(rename = "approval.resolved")]
    ApprovalResolved {
        /// Identity of the request.
        approval_id: ApprovalId,
        /// Whether it was allowed.
        allowed: bool,
        /// Who decided.
        decided_by: Principal,
    },
    /// One model call finished. Emitted by the gateway, which is the only
    /// trusted source of usage.
    #[serde(rename = "model.usage")]
    ModelUsage {
        /// Model as `provider/model`.
        model: String,
        /// Tokens and cost.
        usage: TokenUsage,
    },
    /// The session produced an output.
    #[serde(rename = "artifact.created")]
    ArtifactCreated {
        /// Identity of the artifact.
        artifact_id: ArtifactId,
        /// What it is.
        kind: ArtifactKind,
        /// Display name.
        name: String,
        /// Blob key or URL.
        location: String,
    },
}

/// One author's part of a combined user prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMessagePart {
    /// Display name of the person who wrote it, when it came from a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Text of the part.
    pub text: String,
}

/// One step in an agent's plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    /// What the step is.
    pub content: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
}

impl EventBody {
    /// Whether this event is stored in the log. Deltas are live-only.
    #[must_use]
    pub const fn is_persisted(&self) -> bool {
        !matches!(self, Self::MessageDelta { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_as_flat_envelope_with_type_and_payload() {
        let event = SessionEvent {
            session_id: SessionId::new(),
            seq: 7,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn,
            },
        };
        let json = serde_json::to_value(&event).expect("serializes");
        assert_eq!(json["seq"], 7);
        assert_eq!(json["type"], "run.completed");
        assert_eq!(json["payload"]["stop_reason"], "end_turn");
        assert_eq!(json["ts"], "1970-01-01T00:00:00Z");
        let back: SessionEvent = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, event);
    }

    #[test]
    fn unit_variant_round_trips_without_payload() {
        let json = serde_json::to_value(EventBody::RunStarted).expect("serializes");
        assert_eq!(json, serde_json::json!({"type": "run.started"}));
        let back: EventBody = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, EventBody::RunStarted);
    }

    #[test]
    fn user_message_round_trips_with_authors_in_parts() {
        let body = EventBody::UserMessage {
            text: "Ana: hello".into(),
            parts: vec![UserMessagePart {
                author: Some("Ana".into()),
                text: "hello".into(),
            }],
        };
        let json = serde_json::to_value(&body).expect("serializes");
        assert_eq!(json["type"], "message.user");
        assert_eq!(json["payload"]["parts"][0]["author"], "Ana");
        let back: EventBody = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, body);
    }

    #[test]
    fn only_deltas_are_live_only() {
        let delta = EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "hi".into(),
        };
        assert!(!delta.is_persisted());
        assert!(EventBody::RunStarted.is_persisted());
    }
}
