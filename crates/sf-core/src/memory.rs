//! In-memory implementations of the storage traits.
//!
//! These are intended for tests in other crates. Clones share state through an
//! `Arc`, so a clone can stand in for another handle to the same backend.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use time::{Duration, OffsetDateTime};
use tokio::sync::broadcast;

use crate::{
    ids::{JobId, OrgId, SessionId},
    session::{NewSessionEvent, SessionEvent},
    store::{
        BlobStore, BusMessage, EventBus, EventStore, Job, JobQueue, StoreError, StoreResult,
        UsageLedger, UsageRecord,
    },
};

const BUS_CAPACITY: usize = 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An in-memory [`EventStore`].
#[derive(Clone, Default)]
pub struct MemoryEventStore {
    sessions: Arc<Mutex<HashMap<SessionId, SessionLog>>>,
}

#[derive(Default)]
struct SessionLog {
    events: Vec<SessionEvent>,
    last_local_seq: u64,
}

impl SessionLog {
    fn last_seq(&self) -> u64 {
        self.events.last().map_or(0, |event| event.seq)
    }

    fn append(&mut self, session_id: SessionId, events: Vec<NewSessionEvent>) -> Vec<SessionEvent> {
        let mut seq = self.last_seq() + 1;
        let stored: Vec<SessionEvent> = events
            .into_iter()
            .map(|event| {
                let stored = SessionEvent {
                    session_id,
                    seq,
                    run_id: event.run_id,
                    ts: event.ts,
                    body: event.body,
                };
                seq += 1;
                stored
            })
            .collect();
        self.events.extend(stored.iter().cloned());
        stored
    }
}

#[async_trait]
impl EventStore for MemoryEventStore {
    async fn append(
        &self,
        session: SessionId,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>> {
        let mut guard = lock(&self.sessions);
        let log = guard.entry(session).or_default();
        Ok(log.append(session, events))
    }

    async fn append_from_guest(
        &self,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>> {
        let mut guard = lock(&self.sessions);
        let log = guard.entry(session).or_default();
        if first_local_seq.saturating_sub(1) > log.last_local_seq {
            return Err(StoreError::Conflict(format!(
                "guest event gap: expected local seq {} but got {first_local_seq}",
                log.last_local_seq + 1
            )));
        }

        let mut staged = Vec::new();
        let mut local_seq = first_local_seq;
        let mut iter = events.into_iter().peekable();
        while let Some(event) = iter.next() {
            if local_seq > log.last_local_seq {
                staged.push((local_seq, event));
            }
            if iter.peek().is_some() {
                local_seq = local_seq
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Conflict("guest sequence overflow".into()))?;
            }
        }

        let Some(new_mark) = staged.last().map(|(local_seq, _)| *local_seq) else {
            return Ok(Vec::new());
        };
        let mut seq = log.last_seq() + 1;
        let stored: Vec<SessionEvent> = staged
            .into_iter()
            .map(|(_, event)| {
                let stored = SessionEvent {
                    session_id: session,
                    seq,
                    run_id: event.run_id,
                    ts: event.ts,
                    body: event.body,
                };
                seq += 1;
                stored
            })
            .collect();
        log.events.extend(stored.iter().cloned());
        log.last_local_seq = new_mark;
        Ok(stored)
    }

    async fn last_local_seq(&self, session: SessionId) -> StoreResult<u64> {
        let guard = lock(&self.sessions);
        Ok(guard.get(&session).map_or(0, |log| log.last_local_seq))
    }

    async fn read(
        &self,
        session: SessionId,
        after_seq: u64,
        limit: u32,
    ) -> StoreResult<Vec<SessionEvent>> {
        let guard = lock(&self.sessions);
        let Some(log) = guard.get(&session) else {
            return Ok(Vec::new());
        };
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        Ok(log
            .events
            .iter()
            .filter(|event| event.seq > after_seq)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn last_seq(&self, session: SessionId) -> StoreResult<u64> {
        let guard = lock(&self.sessions);
        Ok(guard.get(&session).map_or(0, SessionLog::last_seq))
    }
}

/// An in-memory [`EventBus`].
#[derive(Clone, Default)]
pub struct MemoryEventBus {
    channels: Arc<Mutex<HashMap<SessionId, broadcast::Sender<BusMessage>>>>,
}

impl MemoryEventBus {
    fn sender(
        guard: &mut HashMap<SessionId, broadcast::Sender<BusMessage>>,
        session: SessionId,
    ) -> &mut broadcast::Sender<BusMessage> {
        guard
            .entry(session)
            .or_insert_with(|| broadcast::channel(BUS_CAPACITY).0)
    }
}

#[async_trait]
impl EventBus for MemoryEventBus {
    async fn publish(&self, session: SessionId, message: BusMessage) -> StoreResult<()> {
        let mut guard = lock(&self.channels);
        let sender = Self::sender(&mut guard, session);
        let _ = sender.send(message);
        Ok(())
    }

    async fn subscribe(&self, session: SessionId) -> StoreResult<BoxStream<'static, BusMessage>> {
        let receiver = {
            let mut guard = lock(&self.channels);
            Self::sender(&mut guard, session).subscribe()
        };
        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            loop {
                match receiver.recv().await {
                    Ok(message) => return Some((message, receiver)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        let stream: BoxStream<'static, BusMessage> = Box::pin(stream);
        Ok(stream)
    }
}

/// An in-memory [`JobQueue`].
#[derive(Clone, Default)]
pub struct MemoryJobQueue {
    jobs: Arc<Mutex<HashMap<JobId, JobEntry>>>,
}

struct JobEntry {
    queue: String,
    payload: serde_json::Value,
    run_at: OffsetDateTime,
    attempts: u32,
    claimed_until: Option<OffsetDateTime>,
}

#[async_trait]
impl JobQueue for MemoryJobQueue {
    async fn enqueue(
        &self,
        queue: &str,
        payload: serde_json::Value,
        run_at: Option<OffsetDateTime>,
    ) -> StoreResult<JobId> {
        let id = JobId::new();
        let entry = JobEntry {
            queue: queue.to_owned(),
            payload,
            run_at: run_at.unwrap_or_else(OffsetDateTime::now_utc),
            attempts: 0,
            claimed_until: None,
        };
        lock(&self.jobs).insert(id, entry);
        Ok(id)
    }

    async fn claim(&self, queue: &str, lease_secs: u32) -> StoreResult<Option<Job>> {
        let mut guard = lock(&self.jobs);
        let now = OffsetDateTime::now_utc();
        let id = guard
            .iter()
            .filter(|(_, entry)| {
                entry.queue == queue
                    && entry.run_at <= now
                    && entry.claimed_until.is_none_or(|until| until <= now)
            })
            .min_by_key(|(id, entry)| (entry.run_at, **id))
            .map(|(id, _)| *id);
        let Some(id) = id else {
            return Ok(None);
        };
        let entry = guard.get_mut(&id).ok_or(StoreError::NotFound)?;
        entry.attempts += 1;
        entry.claimed_until = Some(now + Duration::seconds(i64::from(lease_secs)));
        Ok(Some(Job {
            id,
            queue: entry.queue.clone(),
            payload: entry.payload.clone(),
            attempts: entry.attempts,
        }))
    }

    async fn complete(&self, job: JobId) -> StoreResult<()> {
        lock(&self.jobs).remove(&job);
        Ok(())
    }

    async fn fail(&self, job: JobId, _error: &str, retry_in_secs: u32) -> StoreResult<()> {
        let mut guard = lock(&self.jobs);
        if let Some(entry) = guard.get_mut(&job) {
            entry.run_at = OffsetDateTime::now_utc() + Duration::seconds(i64::from(retry_in_secs));
            entry.claimed_until = None;
        }
        Ok(())
    }
}

/// An in-memory [`BlobStore`].
#[derive(Clone, Default)]
pub struct MemoryBlobStore {
    blobs: Arc<Mutex<HashMap<String, Bytes>>>,
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put(&self, key: &str, data: Bytes) -> StoreResult<()> {
        lock(&self.blobs).insert(key.to_owned(), data);
        Ok(())
    }

    async fn get(&self, key: &str) -> StoreResult<Bytes> {
        lock(&self.blobs)
            .get(key)
            .cloned()
            .ok_or(StoreError::NotFound)
    }

    async fn delete(&self, key: &str) -> StoreResult<()> {
        lock(&self.blobs).remove(key);
        Ok(())
    }

    async fn get_range(&self, key: &str, range: Range<u64>) -> StoreResult<Bytes> {
        let guard = lock(&self.blobs);
        let data = guard.get(key).ok_or(StoreError::NotFound)?;
        let range = clamp_range(range, data.len() as u64)?;
        if range.start == range.end {
            return Ok(Bytes::new());
        }
        let start = usize::try_from(range.start).map_err(|_| StoreError::RangeNotSatisfiable)?;
        let end = usize::try_from(range.end).map_err(|_| StoreError::RangeNotSatisfiable)?;
        Ok(data.slice(start..end))
    }

    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> StoreResult<()> {
        let mut data = Vec::new();
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk?);
        }
        lock(&self.blobs).insert(key.to_owned(), Bytes::from(data));
        Ok(())
    }

    async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()> {
        let mut guard = lock(&self.blobs);
        let data = guard.get(source).cloned().ok_or(StoreError::NotFound)?;
        if guard.contains_key(destination) {
            return Err(StoreError::Conflict("object already exists".to_owned()));
        }
        guard.insert(destination.to_owned(), data);
        Ok(())
    }

    async fn size(&self, key: &str) -> StoreResult<u64> {
        lock(&self.blobs)
            .get(key)
            .map(|data| data.len() as u64)
            .ok_or(StoreError::NotFound)
    }

    async fn presign_get(
        &self,
        _key: &str,
        _ttl: std::time::Duration,
    ) -> StoreResult<Option<String>> {
        Ok(None)
    }

    async fn presign_put(
        &self,
        _key: &str,
        _ttl: std::time::Duration,
    ) -> StoreResult<Option<String>> {
        Ok(None)
    }
}

fn clamp_range(range: Range<u64>, size: u64) -> StoreResult<Range<u64>> {
    if range.start > range.end || range.start > size {
        return Err(StoreError::RangeNotSatisfiable);
    }
    Ok(range.start..range.end.min(size))
}

/// An in-memory [`UsageLedger`].
#[derive(Clone, Default)]
pub struct MemoryUsageLedger {
    records: Arc<Mutex<Vec<UsageRecord>>>,
}

#[async_trait]
impl UsageLedger for MemoryUsageLedger {
    async fn record(&self, records: Vec<UsageRecord>) -> StoreResult<()> {
        lock(&self.records).extend(records);
        Ok(())
    }

    async fn session_cost_micros(&self, session: SessionId) -> StoreResult<u64> {
        let guard = lock(&self.records);
        Ok(guard
            .iter()
            .filter(|record| record.session_id == Some(session))
            .map(|record| record.cost_micros)
            .sum())
    }

    async fn org_cost_micros(&self, org: OrgId, since: OffsetDateTime) -> StoreResult<u64> {
        let guard = lock(&self.records);
        Ok(guard
            .iter()
            .filter(|record| record.org_id == org && record.ts >= since)
            .map(|record| record.cost_micros)
            .sum())
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use serde_json::json;
    use time::OffsetDateTime;

    use super::*;
    use crate::{
        authz::Principal,
        ids::{OrgId, ProjectId, SessionId, UserId},
        session::{Channel, EventBody, Role, TokenUsage},
        store::UsageKind,
    };

    fn new_event(tag: &str) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::MessageCompleted {
                role: Role::User,
                channel: Channel::Text,
                text: tag.to_owned(),
            },
        }
    }

    fn record(
        org: OrgId,
        project: ProjectId,
        principal: Principal,
        session: Option<SessionId>,
        cost_micros: u64,
        ts: OffsetDateTime,
    ) -> UsageRecord {
        UsageRecord {
            org_id: org,
            project_id: project,
            principal,
            session_id: session,
            kind: UsageKind::Model {
                model: "test/model".into(),
                usage: TokenUsage::default(),
            },
            cost_micros,
            ts,
        }
    }

    #[tokio::test]
    async fn append_assigns_gapless_seq_across_calls() {
        let store = MemoryEventStore::default();
        let session = SessionId::new();

        let first = store
            .append(session, vec![new_event("a"), new_event("b")])
            .await
            .expect("append succeeds");
        assert_eq!(
            first.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );

        let second = store
            .append(session, vec![new_event("c")])
            .await
            .expect("append succeeds");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].seq, 3);
        assert_eq!(store.last_seq(session).await.expect("last seq"), 3);

        let read = store.read(session, 1, 10).await.expect("read succeeds");
        assert_eq!(
            read.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(store.last_seq(SessionId::new()).await.expect("last seq"), 0);
    }

    #[tokio::test]
    async fn append_from_guest_skips_redelivery_and_partial_overlap() {
        let store = MemoryEventStore::default();
        let session = SessionId::new();

        let stored = store
            .append_from_guest(session, 1, vec![new_event("a"), new_event("b")])
            .await
            .expect("append succeeds");
        assert_eq!(
            stored.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(store.last_local_seq(session).await.expect("local seq"), 2);

        let redelivered = store
            .append_from_guest(session, 1, vec![new_event("a"), new_event("b")])
            .await
            .expect("redelivery succeeds");
        assert!(redelivered.is_empty());
        assert_eq!(store.last_local_seq(session).await.expect("local seq"), 2);
        assert_eq!(store.last_seq(session).await.expect("last seq"), 2);

        let overlap = store
            .append_from_guest(
                session,
                2,
                vec![new_event("b"), new_event("c"), new_event("d")],
            )
            .await
            .expect("overlap succeeds");
        assert_eq!(
            overlap
                .iter()
                .map(|event| (event.seq, &event.body))
                .collect::<Vec<_>>(),
            vec![
                (
                    3,
                    &EventBody::MessageCompleted {
                        role: Role::User,
                        channel: Channel::Text,
                        text: "c".into(),
                    }
                ),
                (
                    4,
                    &EventBody::MessageCompleted {
                        role: Role::User,
                        channel: Channel::Text,
                        text: "d".into(),
                    }
                ),
            ]
        );
        assert_eq!(store.last_local_seq(session).await.expect("local seq"), 4);
        assert_eq!(store.last_seq(session).await.expect("last seq"), 4);
    }

    #[tokio::test]
    async fn append_from_guest_conflicts_on_gap() {
        let store = MemoryEventStore::default();
        let session = SessionId::new();

        store
            .append_from_guest(session, 1, vec![new_event("a"), new_event("b")])
            .await
            .expect("append succeeds");
        let err = store
            .append_from_guest(session, 4, vec![new_event("d")])
            .await
            .expect_err("gap is rejected");
        assert!(matches!(err, StoreError::Conflict(_)));
        assert_eq!(store.last_local_seq(session).await.expect("local seq"), 2);
        assert_eq!(store.last_seq(session).await.expect("last seq"), 2);

        let initial_gap = store
            .append_from_guest(SessionId::new(), 2, vec![new_event("a")])
            .await
            .expect_err("gap from zero is rejected");
        assert!(matches!(initial_gap, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn subscribe_receives_only_messages_published_after_it_returns() {
        let bus = MemoryEventBus::default();
        let session = SessionId::new();
        bus.publish(session, BusMessage::Appended { last_seq: 1 })
            .await
            .expect("publish succeeds");

        let mut stream = bus.subscribe(session).await.expect("subscribe succeeds");
        bus.publish(session, BusMessage::Appended { last_seq: 2 })
            .await
            .expect("publish succeeds");
        let message = stream.next().await.expect("stream yields a message");
        assert_eq!(message, BusMessage::Appended { last_seq: 2 });
    }

    #[tokio::test]
    async fn two_subscribers_both_receive_published_message() {
        let bus = MemoryEventBus::default();
        let clone = bus.clone();
        let session = SessionId::new();
        let mut first = bus.subscribe(session).await.expect("subscribe succeeds");
        let mut second = clone.subscribe(session).await.expect("subscribe succeeds");

        let message = BusMessage::Appended { last_seq: 5 };
        bus.publish(session, message.clone())
            .await
            .expect("publish succeeds");
        assert_eq!(first.next().await.expect("first receives"), message.clone());
        assert_eq!(second.next().await.expect("second receives"), message);
    }

    #[tokio::test]
    async fn lagged_subscriber_skips_ahead_instead_of_ending() {
        let bus = MemoryEventBus::default();
        let session = SessionId::new();
        let mut stream = bus.subscribe(session).await.expect("subscribe succeeds");

        for last_seq in 1..=1100 {
            bus.publish(session, BusMessage::Appended { last_seq })
                .await
                .expect("publish succeeds");
        }

        let first = stream.next().await.expect("stream does not end");
        assert_eq!(first, BusMessage::Appended { last_seq: 77 });
        let second = stream.next().await.expect("stream does not end");
        assert_eq!(second, BusMessage::Appended { last_seq: 78 });
    }

    #[tokio::test]
    async fn claim_returns_earliest_due_job_and_hides_it_for_lease() {
        let queue = MemoryJobQueue::default();
        let now = OffsetDateTime::now_utc();
        let early = queue
            .enqueue("work", json!({"n": 1}), Some(now - Duration::seconds(20)))
            .await
            .expect("enqueue succeeds");
        let later = queue
            .enqueue("work", json!({"n": 2}), Some(now - Duration::seconds(10)))
            .await
            .expect("enqueue succeeds");
        queue
            .enqueue("work", json!({"n": 3}), Some(now + Duration::seconds(60)))
            .await
            .expect("enqueue succeeds");
        queue
            .enqueue("other", json!({"n": 4}), Some(now - Duration::seconds(30)))
            .await
            .expect("enqueue succeeds");

        let job = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, early);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.payload, json!({"n": 1}));

        let job = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, later);
        assert_eq!(job.attempts, 1);

        assert_eq!(queue.claim("work", 60).await.expect("claim succeeds"), None);
    }

    #[tokio::test]
    async fn expired_lease_makes_job_claimable_again() {
        let queue = MemoryJobQueue::default();
        let id = queue
            .enqueue("work", json!(null), None)
            .await
            .expect("enqueue succeeds");

        let first = queue
            .claim("work", 0)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(first.id, id);
        assert_eq!(first.attempts, 1);

        let second = queue
            .claim("work", 0)
            .await
            .expect("claim succeeds")
            .expect("expired lease is due again");
        assert_eq!(second.id, id);
        assert_eq!(second.attempts, 2);
    }

    #[tokio::test]
    async fn complete_removes_job() {
        let queue = MemoryJobQueue::default();
        let id = queue
            .enqueue("work", json!(null), None)
            .await
            .expect("enqueue succeeds");
        let job = queue
            .claim("work", 0)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, id);

        queue.complete(id).await.expect("complete succeeds");
        assert_eq!(queue.claim("work", 0).await.expect("claim succeeds"), None);
    }

    #[tokio::test]
    async fn fail_makes_job_due_again_after_retry_delay() {
        let queue = MemoryJobQueue::default();
        let delayed = queue
            .enqueue("work", json!({"n": 1}), None)
            .await
            .expect("enqueue succeeds");
        let job = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, delayed);
        queue
            .fail(delayed, "boom", 60)
            .await
            .expect("fail succeeds");
        assert_eq!(queue.claim("work", 60).await.expect("claim succeeds"), None);

        let immediate = queue
            .enqueue("other", json!({"n": 2}), None)
            .await
            .expect("enqueue succeeds");
        let job = queue
            .claim("other", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, immediate);
        queue
            .fail(immediate, "boom", 0)
            .await
            .expect("fail succeeds");
        let retried = queue
            .claim("other", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due after retry delay");
        assert_eq!(retried.id, immediate);
        assert_eq!(retried.attempts, 2);
    }

    #[tokio::test]
    async fn blob_put_get_replace_and_delete() {
        let blobs = MemoryBlobStore::default();
        blobs
            .put("key", Bytes::from_static(b"first"))
            .await
            .expect("put succeeds");
        assert_eq!(
            blobs.get("key").await.expect("get succeeds"),
            Bytes::from_static(b"first")
        );

        blobs
            .put("key", Bytes::from_static(b"second"))
            .await
            .expect("put succeeds");
        assert_eq!(
            blobs.get("key").await.expect("get succeeds"),
            Bytes::from_static(b"second")
        );

        blobs.delete("key").await.expect("delete succeeds");
        blobs.delete("key").await.expect("deleting again succeeds");
        assert!(matches!(blobs.get("key").await, Err(StoreError::NotFound)));
    }

    #[tokio::test]
    async fn blob_get_missing_is_not_found() {
        let blobs = MemoryBlobStore::default();
        assert!(matches!(
            blobs.get("missing").await,
            Err(StoreError::NotFound)
        ));
        blobs
            .delete("missing")
            .await
            .expect("deleting missing succeeds");
    }

    #[tokio::test]
    async fn usage_ledger_sums_session_and_org_costs_since() {
        let ledger = MemoryUsageLedger::default();
        let org = OrgId::new();
        let other_org = OrgId::new();
        let project = ProjectId::new();
        let principal = Principal::User(UserId::new());
        let session = SessionId::new();
        let other_session = SessionId::new();
        let base = OffsetDateTime::UNIX_EPOCH;

        ledger
            .record(vec![
                record(
                    org,
                    project,
                    principal,
                    Some(session),
                    100,
                    base + Duration::seconds(10),
                ),
                record(
                    org,
                    project,
                    principal,
                    Some(session),
                    50,
                    base + Duration::seconds(20),
                ),
                record(
                    org,
                    project,
                    principal,
                    Some(other_session),
                    70,
                    base + Duration::seconds(30),
                ),
                record(
                    other_org,
                    project,
                    principal,
                    None,
                    40,
                    base + Duration::seconds(25),
                ),
            ])
            .await
            .expect("record succeeds");

        assert_eq!(
            ledger
                .session_cost_micros(session)
                .await
                .expect("session cost"),
            150
        );
        assert_eq!(
            ledger
                .session_cost_micros(other_session)
                .await
                .expect("session cost"),
            70
        );
        assert_eq!(
            ledger
                .session_cost_micros(SessionId::new())
                .await
                .expect("session cost"),
            0
        );
        assert_eq!(
            ledger.org_cost_micros(org, base).await.expect("org cost"),
            220
        );
        assert_eq!(
            ledger
                .org_cost_micros(org, base + Duration::seconds(15))
                .await
                .expect("org cost"),
            120
        );
        assert_eq!(
            ledger
                .org_cost_micros(other_org, base)
                .await
                .expect("org cost"),
            40
        );
    }

    #[tokio::test]
    async fn clones_share_state() {
        let store = MemoryEventStore::default();
        let clone = store.clone();
        let session = SessionId::new();
        clone
            .append(session, vec![new_event("a")])
            .await
            .expect("append succeeds");
        assert_eq!(store.last_seq(session).await.expect("last seq"), 1);

        let blobs = MemoryBlobStore::default();
        let clone = blobs.clone();
        clone
            .put("key", Bytes::from_static(b"data"))
            .await
            .expect("put succeeds");
        assert_eq!(
            blobs.get("key").await.expect("get succeeds"),
            Bytes::from_static(b"data")
        );
    }
}
