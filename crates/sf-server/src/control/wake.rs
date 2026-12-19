//! On-demand wake-up of suspended computers.

use std::time::Duration;

/// What caused a suspended computer to be resumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeTrigger {
    /// A prompt was about to be sent to a session.
    Prompt,
    /// A terminal, exec or port-forward tunnel was about to open.
    Tunnel,
    /// The Files API was called for the computer.
    Files,
    /// A goal agent was about to start on the goal's shared computer.
    GoalAgentStart,
}

impl WakeTrigger {
    /// The audit detail value naming this trigger.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Tunnel => "tunnel",
            Self::Files => "files",
            Self::GoalAgentStart => "goal_agent_start",
        }
    }
}

pub(crate) const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const WAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);
