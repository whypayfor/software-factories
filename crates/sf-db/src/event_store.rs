//! Postgres-backed session event log.

use async_trait::async_trait;
use sf_core::{
    authz::Principal,
    ids::{RunId, SessionId},
    session::{Channel, EventBody, NewSessionEvent, Role, SessionEvent, SessionStatus, StopReason},
    store::{EventStore, StoreError, StoreResult},
};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::pool::{Db, store_error};

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// A Postgres implementation of [`EventStore`].
pub struct PgEventStore {
    db: Db,
}

impl PgEventStore {
    /// Creates an event store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

fn to_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn to_i64(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn body_to_value(body: &EventBody) -> StoreResult<serde_json::Value> {
    serde_json::to_value(body).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn value_to_body(value: serde_json::Value) -> StoreResult<EventBody> {
    serde_json::from_value(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

struct Batch {
    seqs: Vec<i64>,
    run_ids: Vec<Option<Uuid>>,
    timestamps: Vec<OffsetDateTime>,
    bodies: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
struct InboxState {
    kind: Option<String>,
    seq: i64,
    ts: Option<OffsetDateTime>,
    summary: Option<String>,
    last_assistant_line: Option<String>,
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}

fn failure_summary(error: &str) -> String {
    first_line(error).chars().take(200).collect()
}

impl InboxState {
    fn from_row(row: &sqlx::postgres::PgRow) -> StoreResult<Self> {
        Ok(Self {
            kind: row.try_get("inbox_kind").store()?,
            seq: row.try_get("inbox_seq").store()?,
            ts: row.try_get("inbox_ts").store()?,
            summary: row.try_get("inbox_summary").store()?,
            last_assistant_line: row.try_get("last_assistant_line").store()?,
        })
    }

    fn clear(&mut self) {
        self.kind = None;
        self.seq = 0;
        self.ts = None;
        self.summary = None;
    }

    fn set(
        &mut self,
        kind: &str,
        seq: u64,
        ts: OffsetDateTime,
        summary: String,
    ) -> StoreResult<()> {
        self.kind = Some(kind.to_owned());
        self.seq = to_i64(seq)?;
        self.ts = Some(ts);
        self.summary = Some(summary);
        Ok(())
    }

    fn apply(&mut self, event: &SessionEvent) -> StoreResult<()> {
        match &event.body {
            EventBody::RunStarted => self.clear(),
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text,
            } => {
                let line = first_line(text);
                if self.kind.as_deref() == Some("done") {
                    self.summary = Some(line.clone());
                }
                self.last_assistant_line = Some(line);
            }
            EventBody::RunCompleted { stop_reason } => match stop_reason {
                StopReason::BudgetExhausted => {
                    self.set("failed", event.seq, event.ts, "budget exhausted".to_owned())?;
                }
                StopReason::Cancelled => self.clear(),
                _ => {
                    let summary = self.last_assistant_line.clone().unwrap_or_default();
                    self.set("done", event.seq, event.ts, summary)?;
                }
            },
            EventBody::RunFailed { error } => {
                self.set("failed", event.seq, event.ts, failure_summary(error))?;
            }
            EventBody::SessionEnded { status, reason } => match status {
                SessionStatus::Completed => {
                    let summary = self.last_assistant_line.clone().unwrap_or_default();
                    self.set("done", event.seq, event.ts, summary)?;
                }
                SessionStatus::Failed => {
                    let summary = failure_summary(reason.as_deref().unwrap_or("session failed"));
                    self.set("failed", event.seq, event.ts, summary)?;
                }
                SessionStatus::Cancelled => self.clear(),
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }
}

async fn apply_approval_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &SessionEvent,
) -> StoreResult<()> {
    match &event.body {
        EventBody::ApprovalRequested {
            approval_id,
            summary,
        } => {
            sqlx::query(
                "INSERT INTO approvals (id, session_id, summary, event_seq, created_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (id) DO UPDATE SET
                     summary = EXCLUDED.summary,
                     event_seq = EXCLUDED.event_seq,
                     created_at = EXCLUDED.created_at",
            )
            .bind(approval_id.as_uuid())
            .bind(event.session_id.as_uuid())
            .bind(summary)
            .bind(to_i64(event.seq)?)
            .bind(event.ts)
            .execute(&mut **tx)
            .await
            .store()?;
        }
        EventBody::ApprovalResolved {
            approval_id,
            allowed,
            decided_by,
        } => {
            let decided_by = match decided_by {
                Principal::User(id) => Some(id.as_uuid()),
                Principal::ServiceAccount(_) => None,
            };
            sqlx::query(
                "UPDATE approvals
                 SET allowed = $2,
                     decided_at = COALESCE(decided_at, $3),
                     decided_by_user_id = COALESCE(decided_by_user_id, $4)
                 WHERE id = $1 AND allowed IS NULL",
            )
            .bind(approval_id.as_uuid())
            .bind(allowed)
            .bind(event.ts)
            .bind(decided_by)
            .execute(&mut **tx)
            .await
            .store()?;
        }
        _ => {}
    }
    Ok(())
}

async fn insert_batch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: SessionId,
    batch: Batch,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO session_events (session_id, seq, run_id, ts, body)
         SELECT $1, u.seq, u.run_id, u.ts, u.body
         FROM UNNEST($2::bigint[], $3::uuid[], $4::timestamptz[], $5::jsonb[])
              AS u(seq, run_id, ts, body)",
    )
    .bind(session.as_uuid())
    .bind(batch.seqs)
    .bind(batch.run_ids)
    .bind(batch.timestamps)
    .bind(batch.bodies)
    .execute(&mut **tx)
    .await
    .store()?;
    Ok(())
}

fn prepare_events(
    session: SessionId,
    first_seq: u64,
    events: Vec<NewSessionEvent>,
) -> StoreResult<(Batch, Vec<SessionEvent>)> {
    let mut batch = Batch {
        seqs: Vec::with_capacity(events.len()),
        run_ids: Vec::with_capacity(events.len()),
        timestamps: Vec::with_capacity(events.len()),
        bodies: Vec::with_capacity(events.len()),
    };
    let mut stored = Vec::with_capacity(events.len());
    for (offset, event) in events.into_iter().enumerate() {
        let seq = first_seq + offset as u64;
        let body = body_to_value(&event.body)?;
        batch.seqs.push(to_i64(seq)?);
        batch.run_ids.push(event.run_id.map(|id| id.as_uuid()));
        batch.timestamps.push(event.ts);
        batch.bodies.push(body);
        stored.push(SessionEvent {
            session_id: session,
            seq,
            run_id: event.run_id,
            ts: event.ts,
            body: event.body,
        });
    }
    Ok((batch, stored))
}

#[async_trait]
impl EventStore for PgEventStore {
    async fn append(
        &self,
        session: SessionId,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT last_seq, last_local_seq, inbox_kind, inbox_seq, inbox_ts,
                    inbox_summary, last_assistant_line
             FROM sessions
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(session.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let last_seq = to_u64(row.try_get::<i64, _>("last_seq").store()?)?;
        let last_local_seq = row.try_get::<i64, _>("last_local_seq").store()?;
        let mut inbox = InboxState::from_row(&row)?;

        let (batch, stored) = prepare_events(session, last_seq + 1, events)?;
        let new_last_seq = to_i64(last_seq + stored.len() as u64)?;
        insert_batch(&mut tx, session, batch).await?;
        for event in &stored {
            inbox.apply(event)?;
            apply_approval_event(&mut tx, event).await?;
        }
        sqlx::query(
            "UPDATE sessions
             SET last_seq = $2,
                 last_local_seq = $3,
                 inbox_kind = $4,
                 inbox_seq = $5,
                 inbox_ts = $6,
                 inbox_summary = $7,
                 last_assistant_line = $8
             WHERE id = $1",
        )
        .bind(session.as_uuid())
        .bind(new_last_seq)
        .bind(last_local_seq)
        .bind(inbox.kind)
        .bind(inbox.seq)
        .bind(inbox.ts)
        .bind(inbox.summary)
        .bind(inbox.last_assistant_line)
        .execute(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(stored)
    }

    async fn append_from_guest(
        &self,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT last_seq, last_local_seq, inbox_kind, inbox_seq, inbox_ts,
                    inbox_summary, last_assistant_line
             FROM sessions
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(session.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let last_seq = to_u64(row.try_get::<i64, _>("last_seq").store()?)?;
        let last_local_seq = to_u64(row.try_get::<i64, _>("last_local_seq").store()?)?;
        let mut inbox = InboxState::from_row(&row)?;

        if first_local_seq > last_local_seq + 1 {
            return Err(StoreError::Conflict(format!(
                "guest event sequence gap: got {first_local_seq} after {last_local_seq}"
            )));
        }

        let total = events.len() as u64;
        let skip = if first_local_seq <= last_local_seq {
            let skip = last_local_seq - first_local_seq + 1;
            usize::try_from(skip).unwrap_or(usize::MAX)
        } else {
            0
        };
        if skip >= events.len() {
            return Ok(Vec::new());
        }
        let new_events = events.into_iter().skip(skip).collect::<Vec<_>>();
        let new_last_local_seq = first_local_seq + total - 1;

        let (batch, stored) = prepare_events(session, last_seq + 1, new_events)?;
        let new_last_seq = to_i64(last_seq + stored.len() as u64)?;
        insert_batch(&mut tx, session, batch).await?;
        for event in &stored {
            inbox.apply(event)?;
            apply_approval_event(&mut tx, event).await?;
        }
        sqlx::query(
            "UPDATE sessions
             SET last_seq = $2,
                 last_local_seq = $3,
                 inbox_kind = $4,
                 inbox_seq = $5,
                 inbox_ts = $6,
                 inbox_summary = $7,
                 last_assistant_line = $8
             WHERE id = $1",
        )
        .bind(session.as_uuid())
        .bind(new_last_seq)
        .bind(to_i64(new_last_local_seq)?)
        .bind(inbox.kind)
        .bind(inbox.seq)
        .bind(inbox.ts)
        .bind(inbox.summary)
        .bind(inbox.last_assistant_line)
        .execute(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(stored)
    }

    async fn last_local_seq(&self, session: SessionId) -> StoreResult<u64> {
        let last_local_seq: i64 =
            sqlx::query_scalar("SELECT last_local_seq FROM sessions WHERE id = $1")
                .bind(session.as_uuid())
                .fetch_one(self.db.pool())
                .await
                .store()?;
        to_u64(last_local_seq)
    }

    async fn read(
        &self,
        session: SessionId,
        after_seq: u64,
        limit: u32,
    ) -> StoreResult<Vec<SessionEvent>> {
        let rows = sqlx::query(
            "SELECT session_id, seq, run_id, ts, body
             FROM session_events
             WHERE session_id = $1 AND seq > $2
             ORDER BY seq ASC
             LIMIT $3",
        )
        .bind(session.as_uuid())
        .bind(to_i64(after_seq)?)
        .bind(i64::from(limit))
        .fetch_all(self.db.pool())
        .await
        .store()?;

        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let session_id = SessionId::from_uuid(row.try_get::<Uuid, _>("session_id").store()?);
            let seq = to_u64(row.try_get::<i64, _>("seq").store()?)?;
            let run_id = row
                .try_get::<Option<Uuid>, _>("run_id")
                .store()?
                .map(RunId::from_uuid);
            let ts = row.try_get::<OffsetDateTime, _>("ts").store()?;
            let body = value_to_body(row.try_get::<serde_json::Value, _>("body").store()?)?;
            events.push(SessionEvent {
                session_id,
                seq,
                run_id,
                ts,
                body,
            });
        }
        Ok(events)
    }

    async fn last_seq(&self, session: SessionId) -> StoreResult<u64> {
        let last_seq: i64 = sqlx::query_scalar("SELECT last_seq FROM sessions WHERE id = $1")
            .bind(session.as_uuid())
            .fetch_one(self.db.pool())
            .await
            .store()?;
        to_u64(last_seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{insert_test_session, test_db};
    use sf_core::{
        ids::RunId,
        session::{Channel, Role},
        store::StoreError,
    };

    fn event(body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    #[tokio::test]
    async fn append_assigns_consecutive_sequences_and_continues() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);

        let first = store
            .append(
                session,
                vec![
                    event(EventBody::RunStarted),
                    event(EventBody::RunCompleted {
                        stop_reason: sf_core::session::StopReason::EndTurn,
                    }),
                ],
            )
            .await
            .expect("appends");
        assert_eq!(first.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);

        let second = store
            .append(session, vec![event(EventBody::RunStarted)])
            .await
            .expect("appends again");
        assert_eq!(second[0].seq, 3);
        assert_eq!(store.last_seq(session).await.expect("last_seq"), 3);
    }

    #[tokio::test]
    async fn read_respects_after_seq_and_limit() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);

        let events = (0..5)
            .map(|_| event(EventBody::RunStarted))
            .collect::<Vec<_>>();
        store.append(session, events).await.expect("appends");

        let page = store.read(session, 1, 2).await.expect("reads");
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);

        let rest = store.read(session, 3, 10).await.expect("reads rest");
        assert_eq!(rest.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4, 5]);
    }

    #[tokio::test]
    async fn last_seq_of_empty_session_is_zero() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);
        assert_eq!(store.last_seq(session).await.expect("last_seq"), 0);
        assert_eq!(store.last_local_seq(session).await.expect("local"), 0);
    }

    #[tokio::test]
    async fn append_to_unknown_session_is_not_found() {
        let Some(db) = test_db().await else { return };
        let store = PgEventStore::new(db);
        let result = store
            .append(SessionId::new(), vec![event(EventBody::RunStarted)])
            .await;
        assert!(matches!(result, Err(StoreError::NotFound)));
    }

    #[tokio::test]
    async fn append_from_guest_drops_redeliveries() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);

        let stored = store
            .append_from_guest(
                session,
                1,
                vec![event(EventBody::RunStarted), event(EventBody::RunStarted)],
            )
            .await
            .expect("appends");
        assert_eq!(stored.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(store.last_local_seq(session).await.expect("local"), 2);

        let redelivered = store
            .append_from_guest(
                session,
                1,
                vec![event(EventBody::RunStarted), event(EventBody::RunStarted)],
            )
            .await
            .expect("drops duplicates");
        assert!(redelivered.is_empty());
        assert_eq!(store.last_seq(session).await.expect("last_seq"), 2);
        assert_eq!(store.last_local_seq(session).await.expect("local"), 2);
    }

    #[tokio::test]
    async fn append_from_guest_skips_partial_overlap() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);

        store
            .append_from_guest(
                session,
                1,
                vec![event(EventBody::RunStarted), event(EventBody::RunStarted)],
            )
            .await
            .expect("appends");
        let stored = store
            .append_from_guest(
                session,
                2,
                vec![
                    event(EventBody::RunStarted),
                    event(EventBody::RunStarted),
                    event(EventBody::RunStarted),
                ],
            )
            .await
            .expect("appends new tail");
        assert_eq!(stored.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4]);
        assert_eq!(store.last_local_seq(session).await.expect("local"), 4);

        let all = store.read(session, 0, 10).await.expect("reads");
        assert_eq!(
            all.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    #[tokio::test]
    async fn append_from_guest_rejects_gap() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);

        store
            .append_from_guest(
                session,
                1,
                vec![event(EventBody::RunStarted), event(EventBody::RunStarted)],
            )
            .await
            .expect("appends");
        let result = store
            .append_from_guest(session, 4, vec![event(EventBody::RunStarted)])
            .await;
        assert!(matches!(result, Err(StoreError::Conflict(_))));
        assert_eq!(store.last_seq(session).await.expect("last_seq"), 2);
        assert_eq!(store.last_local_seq(session).await.expect("local"), 2);
    }

    #[tokio::test]
    async fn event_bodies_round_trip_through_the_database() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let store = PgEventStore::new(db);
        let ts = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        let run_id = RunId::new();

        let events = vec![
            NewSessionEvent {
                run_id: Some(run_id),
                ts,
                body: EventBody::RunStarted,
            },
            NewSessionEvent {
                run_id: None,
                ts,
                body: EventBody::MessageCompleted {
                    role: Role::Assistant,
                    channel: Channel::Text,
                    text: "hello".into(),
                },
            },
        ];
        let stored = store.append(session, events).await.expect("appends");
        let read = store.read(session, 0, 10).await.expect("reads");

        assert_eq!(read, stored);
        assert_eq!(read[0].body, EventBody::RunStarted);
        assert_eq!(read[0].run_id, Some(run_id));
        assert_eq!(read[0].ts, ts);
        assert_eq!(
            read[1].body,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "hello".into(),
            }
        );
    }
}
