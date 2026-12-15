//! Server-Sent Events streaming for session events.

use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};

use axum::response::{
    IntoResponse, Response,
    sse::{Event, KeepAlive, Sse},
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use sf_core::{
    ids::SessionId,
    session::{EventBody, SessionEvent},
    store::{BusMessage, EventStore},
};

use super::{AppState, error::ApiError};

const PAGE_SIZE: u32 = 500;
const KEEPALIVE_SECS: u64 = 15;

struct StreamState {
    store: Arc<dyn EventStore>,
    session: SessionId,
    bus: BoxStream<'static, BusMessage>,
    last_sent: u64,
    pending: VecDeque<SessionEvent>,
    catching_up: bool,
    ended: bool,
}

fn event_to_sse(event: &SessionEvent, with_id: bool) -> Option<Event> {
    let value = match serde_json::to_value(event) {
        Ok(value) => value,
        Err(error) => {
            tracing::error!(session_id = %event.session_id, error = %error, "failed to serialize session event");
            return None;
        }
    };
    let event_type = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("message")
        .to_owned();
    let data = value.to_string();
    let sse = if with_id {
        Event::default()
            .id(event.seq.to_string())
            .event(event_type)
            .data(data)
    } else {
        Event::default().event(event_type).data(data)
    };
    Some(sse)
}

/// Subscribes to the bus and returns an SSE response replaying then streaming events.
pub(super) async fn stream_response(
    state: &AppState,
    session: SessionId,
    after_seq: u64,
) -> Result<Response, ApiError> {
    let bus = state.bus.subscribe(session).await?;
    let stream_state = StreamState {
        store: Arc::clone(&state.events),
        session,
        bus,
        last_sent: after_seq,
        pending: VecDeque::new(),
        catching_up: true,
        ended: false,
    };
    let stream = stream::unfold(stream_state, |mut state| async move {
        loop {
            if state.ended {
                return None;
            }
            if let Some(event) = state.pending.pop_front() {
                state.last_sent = state.last_sent.max(event.seq);
                let ended = matches!(event.body, EventBody::SessionEnded { .. });
                let sse = event_to_sse(&event, true)?;
                if ended {
                    state.ended = true;
                }
                return Some((Ok::<Event, Infallible>(sse), state));
            }
            if state.catching_up {
                match state
                    .store
                    .read(state.session, state.last_sent, PAGE_SIZE)
                    .await
                {
                    Ok(events) => {
                        let count = events.len();
                        if count == 0 {
                            state.catching_up = false;
                            continue;
                        }
                        state.pending.extend(events);
                        if count < PAGE_SIZE as usize {
                            state.catching_up = false;
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            session_id = %state.session,
                            error = %error,
                            "failed to read session events for stream"
                        );
                        return None;
                    }
                }
                continue;
            }
            match state.bus.next().await {
                Some(BusMessage::Appended { .. }) => {
                    state.catching_up = true;
                }
                Some(BusMessage::Live(event)) => {
                    let ended = matches!(event.body, EventBody::SessionEnded { .. });
                    let sse = event_to_sse(&event, false)?;
                    if ended {
                        state.ended = true;
                    }
                    return Some((Ok::<Event, Infallible>(sse), state));
                }
                None => return None,
            }
        }
    });
    let response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(KEEPALIVE_SECS))
                .text("keepalive"),
        )
        .into_response();
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{
        body::BodyDataStream,
        http::{StatusCode, header},
        response::Response,
    };
    use futures::StreamExt;
    use serde_json::Value;
    use sf_core::{
        ids::SessionId,
        session::{
            Channel, EventBody, NewSessionEvent, Role, SessionEvent, SessionStatus, StopReason,
        },
        store::BusMessage,
    };
    use time::OffsetDateTime;

    use crate::http::test_support::{RouteEnv, request, test_env};

    const READ_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug, Default, PartialEq, Eq)]
    struct SseMessage {
        id: Option<String>,
        event: Option<String>,
        data: Option<String>,
    }

    struct SseReader {
        stream: BodyDataStream,
        buffer: String,
    }

    impl SseReader {
        fn new(response: Response) -> Self {
            Self {
                stream: response.into_body().into_data_stream(),
                buffer: String::new(),
            }
        }

        async fn next(&mut self) -> Option<SseMessage> {
            loop {
                if let Some(position) = self.buffer.find("\n\n") {
                    let block = self.buffer[..position].to_owned();
                    self.buffer.drain(..position + 2);
                    if block.starts_with(':') {
                        continue;
                    }
                    return Some(parse_block(&block));
                }
                let chunk = tokio::time::timeout(READ_TIMEOUT, self.stream.next())
                    .await
                    .expect("sse event arrives before timeout")?;
                let bytes = chunk.expect("sse body chunk is ok");
                self.buffer
                    .push_str(core::str::from_utf8(&bytes).expect("sse body chunk is utf-8"));
            }
        }
    }

    fn parse_block(block: &str) -> SseMessage {
        let mut message = SseMessage::default();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("id: ") {
                message.id = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("event: ") {
                message.event = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("data: ") {
                match &mut message.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => message.data = Some(value.to_owned()),
                }
            }
        }
        message
    }

    fn event(body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    fn run_started() -> NewSessionEvent {
        event(EventBody::RunStarted)
    }

    fn message_completed(text: &str) -> NewSessionEvent {
        event(EventBody::MessageCompleted {
            role: Role::Assistant,
            channel: Channel::Text,
            text: text.to_owned(),
        })
    }

    fn session_ended() -> NewSessionEvent {
        event(EventBody::SessionEnded {
            status: SessionStatus::Completed,
            reason: None,
        })
    }

    async fn create_session(env: &RouteEnv) -> SessionId {
        env.create_session(env.org, env.project, env.owner_user, "Stream")
            .await
            .id
    }

    async fn append(env: &RouteEnv, session: SessionId, events: Vec<NewSessionEvent>) {
        env.state
            .events
            .append(session, events)
            .await
            .expect("appends events");
    }

    async fn open_stream(
        env: &RouteEnv,
        session: SessionId,
        query: &str,
        headers: &[(&str, &str)],
    ) -> SseReader {
        let response = request(
            &env.state,
            "GET",
            &format!("/v1/sessions/{session}/events/stream{query}"),
            Some(&env.owner_key),
            None,
            headers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .expect("content type is set");
        assert!(
            content_type.starts_with("text/event-stream"),
            "content type was {content_type:?}"
        );
        SseReader::new(response)
    }

    fn data_json(message: &SseMessage) -> Value {
        let data = message.data.as_deref().expect("event has data");
        serde_json::from_str(data).expect("event data is json")
    }

    #[tokio::test]
    async fn stream_replays_stored_events_then_appended_and_live_events() {
        let Some(env) = test_env().await else { return };
        let session = create_session(&env).await;
        append(
            &env,
            session,
            vec![run_started(), message_completed("hello")],
        )
        .await;

        let mut reader = open_stream(&env, session, "?after_seq=0", &[]).await;
        let first = reader.next().await.expect("first event arrives");
        assert_eq!(first.id.as_deref(), Some("1"));
        assert_eq!(first.event.as_deref(), Some("run.started"));
        let first_data = data_json(&first);
        assert_eq!(first_data["seq"], 1);
        assert_eq!(first_data["type"], "run.started");
        let parsed: SessionEvent =
            serde_json::from_value(first_data).expect("data is a session event");
        assert_eq!(parsed.session_id, session);

        let second = reader.next().await.expect("second event arrives");
        assert_eq!(second.id.as_deref(), Some("2"));
        assert_eq!(second.event.as_deref(), Some("message.completed"));
        let second_data = data_json(&second);
        assert_eq!(second_data["seq"], 2);
        assert_eq!(second_data["payload"]["text"], "hello");

        append(
            &env,
            session,
            vec![event(EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn,
            })],
        )
        .await;
        env.state
            .bus
            .publish(session, BusMessage::Appended { last_seq: 3 })
            .await
            .expect("publishes appended");
        let third = reader.next().await.expect("appended event arrives");
        assert_eq!(third.id.as_deref(), Some("3"));
        assert_eq!(third.event.as_deref(), Some("run.completed"));
        assert_eq!(data_json(&third)["seq"], 3);

        let live = SessionEvent {
            session_id: session,
            seq: 3,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::MessageDelta {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "streamed".to_owned(),
            },
        };
        env.state
            .bus
            .publish(session, BusMessage::Live(Box::new(live)))
            .await
            .expect("publishes live");
        let fourth = reader.next().await.expect("live event arrives");
        assert_eq!(fourth.id, None);
        assert_eq!(fourth.event.as_deref(), Some("message.delta"));
        let live_data = data_json(&fourth);
        assert_eq!(live_data["seq"], 3);
        assert_eq!(live_data["payload"]["text"], "streamed");
    }

    #[tokio::test]
    async fn stream_resumes_from_last_event_id_without_duplicates() {
        let Some(env) = test_env().await else { return };
        let session = create_session(&env).await;
        append(&env, session, vec![run_started(), message_completed("one")]).await;

        let mut first_connection = open_stream(&env, session, "?after_seq=0", &[]).await;
        let first = first_connection.next().await.expect("first event arrives");
        assert_eq!(first.id.as_deref(), Some("1"));
        let second = first_connection.next().await.expect("second event arrives");
        assert_eq!(second.id.as_deref(), Some("2"));

        let live = SessionEvent {
            session_id: session,
            seq: 2,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::MessageDelta {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "live".to_owned(),
            },
        };
        env.state
            .bus
            .publish(session, BusMessage::Live(Box::new(live)))
            .await
            .expect("publishes live");
        let live_message = first_connection.next().await.expect("live event arrives");
        assert_eq!(live_message.id, None);
        assert_eq!(live_message.event.as_deref(), Some("message.delta"));
        drop(first_connection);

        append(&env, session, vec![run_started(), message_completed("two")]).await;
        let mut resumed =
            open_stream(&env, session, "?after_seq=0", &[("last-event-id", "2")]).await;
        let third = resumed.next().await.expect("third event arrives");
        assert_eq!(third.id.as_deref(), Some("3"));
        assert_eq!(data_json(&third)["seq"], 3);
        let fourth = resumed.next().await.expect("fourth event arrives");
        assert_eq!(fourth.id.as_deref(), Some("4"));
        assert_eq!(data_json(&fourth)["seq"], 4);
    }

    #[tokio::test]
    async fn stream_closes_after_session_ended() {
        let Some(env) = test_env().await else { return };
        let session = create_session(&env).await;
        append(&env, session, vec![run_started(), session_ended()]).await;

        let mut reader = open_stream(&env, session, "?after_seq=0", &[]).await;
        let first = reader.next().await.expect("first event arrives");
        assert_eq!(first.id.as_deref(), Some("1"));
        let second = reader.next().await.expect("ended event arrives");
        assert_eq!(second.id.as_deref(), Some("2"));
        assert_eq!(second.event.as_deref(), Some("session.ended"));
        assert_eq!(data_json(&second)["payload"]["status"], "completed");
        assert_eq!(reader.next().await, None, "stream ends after session.ended");
    }

    #[tokio::test]
    async fn stream_sends_1200_preexisting_events_in_order() {
        let Some(env) = test_env().await else { return };
        let session = create_session(&env).await;
        let events: Vec<NewSessionEvent> = (0..1200).map(|_| run_started()).collect();
        append(&env, session, events).await;

        let mut reader = open_stream(&env, session, "?after_seq=0", &[]).await;
        for expected in 1..=1200_u64 {
            let message = reader
                .next()
                .await
                .unwrap_or_else(|| panic!("event {expected} is missing"));
            let expected_id = expected.to_string();
            assert_eq!(
                message.id.as_deref(),
                Some(expected_id.as_str()),
                "event {expected} has the wrong id"
            );
            assert_eq!(message.event.as_deref(), Some("run.started"));
            assert_eq!(data_json(&message)["seq"], expected);
        }
    }
}
