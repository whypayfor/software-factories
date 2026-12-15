//! Human-readable rendering of session events.

use std::{collections::HashMap, io::Write};

use sf_core::session::{
    Channel, EventBody, Role, SessionEvent, SessionStatus, StopReason, ToolStatus,
};

/// Renders one event without retaining state between calls.
///
/// Use [`Renderer`] when rendering a stream so deltas, completed messages and
/// repeated tool statuses are handled correctly.
pub fn render(event: &SessionEvent, out: &mut impl Write) -> std::io::Result<()> {
    Renderer::new(false, false).render(event, out)
}

/// Whether colour should be enabled for the given flag and terminal state.
#[must_use]
pub fn should_color(force: bool, stdout_is_terminal: bool, no_color_set: bool) -> bool {
    force && stdout_is_terminal && !no_color_set
}

/// Stateful renderer for a stream of session events.
#[derive(Debug)]
pub struct Renderer {
    color: bool,
    verbose: bool,
    text_delta_seen: bool,
    thought_delta_seen: bool,
    tool_statuses: HashMap<String, ToolStatus>,
    at_line_start: bool,
    total_cost_micros: u64,
    model_calls: u64,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new(false, false)
    }
}

impl Renderer {
    /// Creates a renderer that dims thoughts when `color` is true.
    ///
    /// When `verbose` is false, `model.usage` events update the running total
    /// but print nothing; use [`Renderer::write_cost_summary`] to print the
    /// total at the end of a run.
    #[must_use]
    pub fn new(color: bool, verbose: bool) -> Self {
        Self {
            color,
            verbose,
            text_delta_seen: false,
            thought_delta_seen: false,
            tool_statuses: HashMap::new(),
            at_line_start: true,
            total_cost_micros: 0,
            model_calls: 0,
        }
    }

    /// Writes the accumulated model cost for the run, if any model calls were
    /// recorded.
    pub fn write_cost_summary(&self, out: &mut impl Write) -> std::io::Result<()> {
        if self.model_calls == 0 {
            return Ok(());
        }
        let dollars = self.total_cost_micros as f64 / 1_000_000.0;
        writeln!(
            out,
            "cost: ${dollars:.4} ({} model calls)",
            self.model_calls
        )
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
                    self.write_text(out, text)?;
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
                        self.ensure_line_start(out)?;
                        self.write_text(out, text)?;
                    }
                    self.text_delta_seen = false;
                    out.write_all(b"\n")?;
                    self.at_line_start = true;
                }
                Channel::Thought => {
                    if !self.thought_delta_seen {
                        self.ensure_line_start(out)?;
                        self.write_thought(out, text)?;
                    }
                    self.thought_delta_seen = false;
                    out.write_all(b"\n")?;
                    self.at_line_start = true;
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
                    self.ensure_line_start(out)?;
                    writeln!(out, "▸ {title} [{}]", tool_status(*status))?;
                }
            }
            EventBody::PlanUpdated { entries } => {
                self.ensure_line_start(out)?;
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
                self.ensure_line_start(out)?;
                writeln!(
                    out,
                    "approval {approval_id}: {summary} (answer: sf sessions approve {} {approval_id} or deny)",
                    event.session_id
                )?;
            }
            EventBody::RunFailed { error } => {
                self.ensure_line_start(out)?;
                writeln!(out, "run failed: {error}")?;
            }
            EventBody::RunCompleted { stop_reason } => {
                if *stop_reason == StopReason::BudgetExhausted {
                    self.ensure_line_start(out)?;
                    writeln!(
                        out,
                        "run stopped: the budget is exhausted. The session reached its cost cap, or the organisation has no credit and no model provider of its own."
                    )?;
                }
            }
            EventBody::SessionEnded { status, reason } => {
                self.ensure_line_start(out)?;
                match reason {
                    Some(reason) => {
                        writeln!(out, "session ended: {}: {reason}", session_status(*status))?;
                    }
                    None => {
                        writeln!(out, "session ended: {}", session_status(*status))?;
                    }
                }
            }
            EventBody::ModelUsage { model, usage } => {
                self.total_cost_micros = self.total_cost_micros.saturating_add(usage.cost_micros);
                self.model_calls += 1;
                if self.verbose {
                    self.ensure_line_start(out)?;
                    let dollars = usage.cost_micros as f64 / 1_000_000.0;
                    writeln!(out, "model {model}: ${dollars:.4}")?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn ensure_line_start(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if !self.at_line_start {
            out.write_all(b"\n")?;
            self.at_line_start = true;
        }
        Ok(())
    }

    fn write_text(&mut self, out: &mut impl Write, text: &str) -> std::io::Result<()> {
        out.write_all(text.as_bytes())?;
        self.at_line_start = text.ends_with('\n');
        Ok(())
    }

    fn write_thought(&mut self, out: &mut impl Write, text: &str) -> std::io::Result<()> {
        if self.color {
            out.write_all(b"\x1b[2m")?;
            out.write_all(text.as_bytes())?;
            out.write_all(b"\x1b[0m")?;
        } else {
            out.write_all(text.as_bytes())?;
        }
        self.at_line_start = text.ends_with('\n');
        Ok(())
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

    fn usage(cost_micros: u64) -> SessionEvent {
        event(EventBody::ModelUsage {
            model: "fake/test-model".to_owned(),
            usage: TokenUsage {
                input_tokens: 10,
                cached_input_tokens: 0,
                output_tokens: 5,
                cost_micros,
            },
        })
    }

    #[test]
    fn assistant_deltas_print_once_and_completed_ends_the_line() {
        let mut renderer = Renderer::new(false, false);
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
    fn events_after_assistant_output_start_on_a_new_line() {
        let mut renderer = Renderer::new(false, false);
        let mut out = Vec::new();
        renderer
            .render(
                &event(EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "it works.".to_owned(),
                }),
                &mut out,
            )
            .expect("renders delta");
        renderer
            .render(
                &event(EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "it works.".to_owned(),
                }),
                &mut out,
            )
            .expect("renders completed");
        renderer
            .render(
                &event(EventBody::PlanUpdated {
                    entries: vec![PlanEntry {
                        content: "done".to_owned(),
                        status: "completed".to_owned(),
                    }],
                }),
                &mut out,
            )
            .expect("renders plan");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "it works.\nplan: done (completed)\n"
        );

        let mut interrupted = Renderer::new(false, false);
        let mut out = Vec::new();
        interrupted
            .render(
                &event(EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "partial".to_owned(),
                }),
                &mut out,
            )
            .expect("renders delta");
        interrupted
            .render(
                &event(EventBody::RunFailed {
                    error: "boom".to_owned(),
                }),
                &mut out,
            )
            .expect("renders failure");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "partial\nrun failed: boom\n"
        );
    }

    #[test]
    fn model_usage_is_silent_by_default_and_totalled_at_the_end() {
        let mut renderer = Renderer::new(false, false);
        assert_eq!(render_one(&mut renderer, &usage(1_200)), "");
        assert_eq!(render_one(&mut renderer, &usage(1_300)), "");
        let mut summary = Vec::new();
        renderer
            .write_cost_summary(&mut summary)
            .expect("writes summary");
        assert_eq!(
            String::from_utf8(summary).expect("utf8"),
            "cost: $0.0025 (2 model calls)\n"
        );
    }

    #[test]
    fn verbose_mode_prints_one_line_per_model_call() {
        let mut renderer = Renderer::new(false, true);
        assert_eq!(
            render_one(&mut renderer, &usage(1_200)),
            "model fake/test-model: $0.0012\n"
        );
        assert_eq!(
            render_one(&mut renderer, &usage(1_300)),
            "model fake/test-model: $0.0013\n"
        );
        let mut summary = Vec::new();
        renderer
            .write_cost_summary(&mut summary)
            .expect("writes summary");
        assert_eq!(
            String::from_utf8(summary).expect("utf8"),
            "cost: $0.0025 (2 model calls)\n"
        );
    }

    #[test]
    fn verbose_usage_after_partial_assistant_output_starts_on_a_new_line() {
        let mut renderer = Renderer::new(false, true);
        let mut out = Vec::new();
        renderer
            .render(
                &event(EventBody::MessageDelta {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "it works.".to_owned(),
                }),
                &mut out,
            )
            .expect("renders delta");
        renderer
            .render(&usage(1_200), &mut out)
            .expect("renders usage");
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            "it works.\nmodel fake/test-model: $0.0012\n"
        );
    }

    #[test]
    fn thoughts_are_dimmed_only_when_color_is_on() {
        let thought = event(EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Thought,
            text: "thinking".to_owned(),
        });
        let mut colored = Renderer::new(true, false);
        assert_eq!(render_one(&mut colored, &thought), "\x1b[2mthinking\x1b[0m");
        let mut plain = Renderer::new(false, false);
        assert_eq!(render_one(&mut plain, &thought), "thinking");
        assert!(should_color(true, true, false));
        assert!(!should_color(true, false, false));
        assert!(!should_color(true, true, true));
        assert!(!should_color(false, true, false));
    }

    #[test]
    fn tool_calls_print_once_per_status_change() {
        let mut renderer = Renderer::new(false, false);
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
        let mut renderer = Renderer::new(true, false);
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
        let mut renderer = Renderer::new(false, false);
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
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "plan: read (completed) write (pending)");
        assert!(lines[1].contains(&approval_id.to_string()));
        assert!(lines[1].contains("push branch"));
        assert!(lines[1].contains("sf sessions approve"));
        assert_eq!(lines[2], "run failed: boom");
        assert_eq!(lines[3], "session ended: failed: boom");
    }

    #[test]
    fn budget_exhausted_completion_prints_clear_message() {
        let mut renderer = Renderer::new(false, false);
        assert_eq!(
            render_one(
                &mut renderer,
                &event(EventBody::RunCompleted {
                    stop_reason: StopReason::BudgetExhausted,
                })
            ),
            "run stopped: the budget is exhausted. The session reached its cost cap, or the organisation has no credit and no model provider of its own.\n"
        );
        assert_eq!(
            render_one(
                &mut renderer,
                &event(EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                })
            ),
            ""
        );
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
