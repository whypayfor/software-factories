//! Human-readable rendering of session events.

use std::{collections::HashMap, io::Write};

use sf_core::session::{Channel, EventBody, Role, SessionEvent, SessionStatus, ToolStatus};

/// Renders one event without retaining state between calls.
///
/// Use [`Renderer`] when rendering a stream so deltas, completed messages and
/// repeated tool statuses are handled correctly.
pub fn render(event: &SessionEvent, out: &mut impl Write) -> std::io::Result<()> {
    Renderer::new(false).render(event, out)
}

/// Whether colour should be enabled for the given flag and terminal state.
#[must_use]
pub fn should_color(force: bool, stdout_is_terminal: bool, no_color_set: bool) -> bool {
    force && stdout_is_terminal && !no_color_set
}

/// Stateful renderer for a stream of session events.
#[derive(Debug, Default)]
pub struct Renderer {
    color: bool,
    text_delta_seen: bool,
    thought_delta_seen: bool,
    tool_statuses: HashMap<String, ToolStatus>,
}

impl Renderer {
    /// Creates a renderer that dims thoughts when `color` is true.
    #[must_use]
    pub fn new(color: bool) -> Self {
        Self {
            color,
            text_delta_seen: false,
            thought_delta_seen: false,
            tool_statuses: HashMap::new(),
        }
    }

    /// Writes one event to `out`.
    pub fn render(&mut self, event: &SessionEvent, out: &mut impl Write) -> std::io::Result<()> {
        match &event.body {
            EventBody::MessageDelta {
                role: Role::Assistant,
                channel,
                text,
            } => match channel {
                Channel::Text => {
                    self.text_delta_seen = true;
                    out.write_all(text.as_bytes())?;
                }
                Channel::Thought => {
                    self.thought_delta_seen = true;
                    self.write_thought(out, text)?;
                }
            },
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel,
                text,
            } => match channel {
                Channel::Text => {
                    if !self.text_delta_seen {
                        out.write_all(text.as_bytes())?;
                    }
                    self.text_delta_seen = false;
                    out.write_all(b"\n")?;
                }
                Channel::Thought => {
                    if !self.thought_delta_seen {
                        self.write_thought(out, text)?;
                    }
                    self.thought_delta_seen = false;
                    out.write_all(b"\n")?;
                }
            },
            EventBody::ToolCall {
                tool_call_id,
                title,
                status,
                ..
            } => {
                if self.tool_statuses.get(tool_call_id) != Some(status) {
                    self.tool_statuses.insert(tool_call_id.clone(), *status);
                    writeln!(out, "▸ {title} [{}]", tool_status(*status))?;
                }
            }
            EventBody::PlanUpdated { entries } => {
                write!(out, "plan:")?;
                for entry in entries {
                    write!(out, " {} ({})", entry.content, entry.status)?;
                }
                writeln!(out)?;
            }
            EventBody::ApprovalRequested {
                approval_id,
                summary,
            } => {
                writeln!(
                    out,
                    "approval {approval_id}: {summary} (answer: sf sessions approve {} {approval_id} or deny)",
                    event.session_id
                )?;
            }
            EventBody::RunFailed { error } => {
                writeln!(out, "run failed: {error}")?;
            }
            EventBody::SessionEnded { status, reason } => match reason {
                Some(reason) => {
                    writeln!(out, "session ended: {}: {reason}", session_status(*status))?;
                }
                None => {
                    writeln!(out, "session ended: {}", session_status(*status))?;
                }
            },
            EventBody::ModelUsage { model, usage } => {
                let dollars = usage.cost_micros as f64 / 1_000_000.0;
                writeln!(out, "model {model}: ${dollars:.4}")?;
            }
            _ => {}
        }
        Ok(())
    }

    fn write_thought(&self, out: &mut impl Write, text: &str) -> std::io::Result<()> {
        if self.color {
            out.write_all(b"\x1b[2m")?;
            out.write_all(text.as_bytes())?;
            out.write_all(b"\x1b[0m")
        } else {
            out.write_all(text.as_bytes())
        }
    }
}

fn tool_status(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "pending",
        ToolStatus::InProgress => "in_progress",
        ToolStatus::Completed => "completed",
        ToolStatus::Failed => "failed",
    }
}

fn session_status(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Starting => "starting",
        SessionStatus::Running => "running",
        SessionStatus::Idle => "idle",
        SessionStatus::AwaitingApproval => "awaiting_approval",
        SessionStatus::Completed => "completed",
        SessionStatus::Cancelled => "cancelled",
        SessionStatus::Failed => "failed",
    }
}

#[cfg(test)]
mod tests {
    use sf_core::{
        ids::{ApprovalId, SessionId},
        session::{PlanEntry, TokenUsage},
    };
    use time::OffsetDateTime;

    use super::*;

    fn event(body: EventBody) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new(),
            seq: 1,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    fn render_one(renderer: &mut Renderer, event: &SessionEvent) -> String {
        let mut out = Vec::new();
        renderer.render(event, &mut out).expect("renders");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn assistant_deltas_print_once_and_completed_ends_the_line() {
        let mut renderer = Renderer::new(false);
        let delta = event(EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "Hel".to_owned(),
        });
        let delta2 = event(EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "lo".to_owned(),
        });
        let completed = event(EventBody::MessageCompleted {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "Hello".to_owned(),
        });
        assert_eq!(render_one(&mut renderer, &delta), "Hel");
        assert_eq!(render_one(&mut renderer, &delta2), "lo");
        assert_eq!(render_one(&mut renderer, &completed), "\n");

        let completed_without_delta = event(EventBody::MessageCompleted {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "full text".to_owned(),
        });
        assert_eq!(
            render_one(&mut renderer, &completed_without_delta),
            "full text\n"
        );
    }

    #[test]
    fn thoughts_are_dimmed_only_when_color_is_on() {
        let thought = event(EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Thought,
            text: "thinking".to_owned(),
        });
        let mut colored = Renderer::new(true);
        assert_eq!(render_one(&mut colored, &thought), "\x1b[2mthinking\x1b[0m");
        let mut plain = Renderer::new(false);
        assert_eq!(render_one(&mut plain, &thought), "thinking");
        assert!(should_color(true, true, false));
        assert!(!should_color(true, false, false));
        assert!(!should_color(true, true, true));
        assert!(!should_color(false, true, false));
    }

    #[test]
    fn tool_calls_print_once_per_status_change() {
        let mut renderer = Renderer::new(false);
        let mut out = Vec::new();
        for status in [
            ToolStatus::Pending,
            ToolStatus::InProgress,
            ToolStatus::InProgress,
            ToolStatus::Completed,
        ] {
            let event = event(EventBody::ToolCall {
                tool_call_id: "call-1".to_owned(),
                title: "cargo test".to_owned(),
                kind: sf_core::session::ToolKind::Execute,
                status,
                output: None,
                output_blob: None,
            });
            renderer.render(&event, &mut out).expect("renders");
        }
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "▸ cargo test [pending]\n▸ cargo test [in_progress]\n▸ cargo test [completed]\n"
        );
    }

    #[test]
    fn user_messages_print_nothing() {
        let mut renderer = Renderer::new(true);
        let delta = event(EventBody::MessageDelta {
            role: Role::User,
            channel: Channel::Text,
            text: "ignored".to_owned(),
        });
        let completed = event(EventBody::MessageCompleted {
            role: Role::User,
            channel: Channel::Text,
            text: "ignored".to_owned(),
        });
        assert_eq!(render_one(&mut renderer, &delta), "");
        assert_eq!(render_one(&mut renderer, &completed), "");
    }

    #[test]
    fn one_line_events_render_expected_text() {
        let mut renderer = Renderer::new(false);
        let mut out = Vec::new();
        let approval_id = ApprovalId::new();
        let session_id = SessionId::new();
        let events = [
            SessionEvent {
                session_id,
                seq: 1,
                run_id: None,
                ts: OffsetDateTime::UNIX_EPOCH,
                body: EventBody::PlanUpdated {
                    entries: vec![
                        PlanEntry {
                            content: "read".to_owned(),
                            status: "completed".to_owned(),
                        },
                        PlanEntry {
                            content: "write".to_owned(),
                            status: "pending".to_owned(),
                        },
                    ],
                },
            },
            SessionEvent {
                session_id,
                seq: 2,
                run_id: None,
                ts: OffsetDateTime::UNIX_EPOCH,
                body: EventBody::ApprovalRequested {
                    approval_id,
                    summary: "push branch".to_owned(),
                },
            },
            event(EventBody::RunFailed {
                error: "boom".to_owned(),
            }),
            event(EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some("boom".to_owned()),
            }),
            event(EventBody::ModelUsage {
                model: "anthropic/claude".to_owned(),
                usage: TokenUsage {
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    output_tokens: 5,
                    cost_micros: 12_345,
                },
            }),
        ];
        for event in &events {
            renderer.render(event, &mut out).expect("renders");
        }
        let text = String::from_utf8(out).expect("utf8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "plan: read (completed) write (pending)");
        assert!(lines[1].contains(&approval_id.to_string()));
        assert!(lines[1].contains("push branch"));
        assert!(lines[1].contains("sf sessions approve"));
        assert_eq!(lines[2], "run failed: boom");
        assert_eq!(lines[3], "session ended: failed: boom");
        assert_eq!(lines[4], "model anthropic/claude: $0.0123");
    }

    #[test]
    fn free_render_function_writes_plain_output() {
        let mut out = Vec::new();
        render(
            &event(EventBody::RunFailed {
                error: "nope".to_owned(),
            }),
            &mut out,
        )
        .expect("renders");
        assert_eq!(String::from_utf8(out).expect("utf8"), "run failed: nope\n");
    }
}
