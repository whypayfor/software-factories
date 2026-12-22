//! Storage seams.
//!
//! Callers depend on these traits, never on Postgres directly. The first
//! implementations live in `sf-db` and are all backed by Postgres; the traits
//! exist so the event log, pub/sub and job queue can each move to a dedicated
//! system later without touching callers.

use std::{ops::Range, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    authz::Principal,
    ids::{JobId, OrgId, ProjectId, SessionId},
    session::{NewSessionEvent, SessionEvent, TokenUsage},
};

/// Error from a storage backend.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The requested row or object does not exist.
    #[error("not found")]
    NotFound,
    /// A uniqueness or ordering rule was violated.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The requested byte range starts past the end of the object.
    #[error("range starts past the end of the object")]
    RangeNotSatisfiable,
    /// The backend failed; retrying may help.
    #[error("storage backend failed: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Result alias for storage calls.
pub type StoreResult<T> = Result<T, StoreError>;

/// The append-only session event log.
#[async_trait]
pub trait EventStore: Send + Sync + 'static {
    /// Appends events to a session's log, assigning consecutive sequence
    /// numbers, and returns them as stored. All events are written or none.
    ///
    /// Events for which [`crate::session::EventBody::is_persisted`] is false
    /// must not be passed here.
    async fn append(
        &self,
        session: SessionId,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>>;

    /// Appends events relayed from a guest agent, dropping redeliveries.
    ///
    /// `first_local_seq` is the guest's sequence number of `events[0]`; the
    /// rest follow consecutively. Events whose local sequence number is at or
    /// below the session's stored high-water mark are skipped. The remaining
    /// events are appended and the high-water mark advanced, atomically.
    /// Returns the newly stored events (empty when all were duplicates).
    ///
    /// Fails with [`StoreError::Conflict`] when `first_local_seq` is more
    /// than one past the high-water mark, because events would be missing.
    async fn append_from_guest(
        &self,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<Vec<SessionEvent>>;

    /// The guest sequence number up to which events are stored, or 0.
    async fn last_local_seq(&self, session: SessionId) -> StoreResult<u64>;

    /// Reads up to `limit` events with `seq > after_seq`, in order.
    async fn read(
        &self,
        session: SessionId,
        after_seq: u64,
        limit: u32,
    ) -> StoreResult<Vec<SessionEvent>>;

    /// The highest sequence number stored for the session, or 0 if none.
    async fn last_seq(&self, session: SessionId) -> StoreResult<u64>;
}

/// A message on the [`EventBus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BusMessage {
    /// New events were stored for the session; read them from the
    /// [`EventStore`] starting after the last `seq` you have.
    Appended {
        /// Highest stored sequence number.
        last_seq: u64,
    },
    /// A live-only event (a message delta). Lost if nobody is listening.
    Live(Box<SessionEvent>),
}

/// Cross-process fan-out of session activity. Carries wake-ups and live
/// deltas only; durable data is always read from the [`EventStore`].
#[async_trait]
pub trait EventBus: Send + Sync + 'static {
    /// Publishes a message to every subscriber of the session, on any
    /// instance.
    async fn publish(&self, session: SessionId, message: BusMessage) -> StoreResult<()>;

    /// Subscribes to a session. Messages published before this call returns
    /// are not delivered; callers catch up from the [`EventStore`].
    async fn subscribe(&self, session: SessionId) -> StoreResult<BoxStream<'static, BusMessage>>;
}

/// A unit of background work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    /// Identity.
    pub id: JobId,
    /// Queue name, e.g. `environment_build`.
    pub queue: String,
    /// Opaque payload understood by the queue's handler.
    pub payload: serde_json::Value,
    /// How many times it has been claimed.
    pub attempts: u32,
}

/// A durable job queue with at-least-once delivery.
#[async_trait]
pub trait JobQueue: Send + Sync + 'static {
    /// Enqueues a job to run at or after `run_at` (now when `None`).
    async fn enqueue(
        &self,
        queue: &str,
        payload: serde_json::Value,
        run_at: Option<OffsetDateTime>,
    ) -> StoreResult<JobId>;

    /// Claims the next due job on `queue`, hiding it from other workers for
    /// `lease_secs`. Returns `None` when nothing is due.
    async fn claim(&self, queue: &str, lease_secs: u32) -> StoreResult<Option<Job>>;

    /// Marks a claimed job as done and removes it.
    async fn complete(&self, job: JobId) -> StoreResult<()>;

    /// Returns a claimed job to the queue to be retried after `retry_in_secs`.
    async fn fail(&self, job: JobId, error: &str, retry_in_secs: u32) -> StoreResult<()>;
}

/// Object storage for artifacts, large tool output and snapshots.
#[async_trait]
pub trait BlobStore: Send + Sync + 'static {
    /// Stores an object under `key`, replacing any existing one.
    async fn put(&self, key: &str, data: Bytes) -> StoreResult<()>;

    /// Fetches the object stored under `key`.
    async fn get(&self, key: &str) -> StoreResult<Bytes>;

    /// Deletes the object stored under `key`; succeeds if it is already gone.
    async fn delete(&self, key: &str) -> StoreResult<()>;

    /// Fetches part of the object stored under `key`.
    async fn get_range(&self, key: &str, range: Range<u64>) -> StoreResult<Bytes>;

    /// Stores an object from a stream, replacing any existing one; nothing is
    /// visible under `key` unless the whole stream succeeds.
    async fn put_stream(
        &self,
        key: &str,
        body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> StoreResult<()>;

    /// Copies `source` to `destination` without buffering the object in memory,
    /// failing with [`StoreError::Conflict`] when `destination` already exists
    /// and [`StoreError::NotFound`] when `source` is missing.
    async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()>;

    /// Returns the size of the object stored under `key`.
    async fn size(&self, key: &str) -> StoreResult<u64>;

    /// Returns a URL that allows fetching `key` for `ttl`, or `None` when this
    /// store cannot make one.
    async fn presign_get(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>>;

    /// Returns a URL that allows storing `key` for `ttl`, or `None` when this
    /// store cannot make one.
    async fn presign_put(&self, key: &str, ttl: Duration) -> StoreResult<Option<String>>;
}

/// What a usage record measures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageKind {
    /// One model call.
    Model {
        /// Model as `provider/model`.
        model: String,
        /// Token counts.
        usage: TokenUsage,
    },
    /// Time a computer spent running.
    Compute {
        /// vCPU-seconds consumed.
        vcpu_seconds: u64,
        /// GiB-seconds of memory consumed.
        memory_gib_seconds: u64,
    },
}

/// One line in the usage ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Org that pays.
    pub org_id: OrgId,
    /// Project it is attributed to.
    pub project_id: ProjectId,
    /// Principal it is attributed to.
    pub principal: Principal,
    /// Session it belongs to, if any.
    pub session_id: Option<SessionId>,
    /// What was used.
    pub kind: UsageKind,
    /// Price in micro-dollars.
    pub cost_micros: u64,
    /// When it happened.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
}

/// The append-only usage ledger that budgets are enforced against.
#[async_trait]
pub trait UsageLedger: Send + Sync + 'static {
    /// Appends records. Implementations may batch.
    async fn record(&self, records: Vec<UsageRecord>) -> StoreResult<()>;

    /// Total cost in micro-dollars for a session.
    async fn session_cost_micros(&self, session: SessionId) -> StoreResult<u64>;

    /// Total cost in micro-dollars for an org since `since`.
    async fn org_cost_micros(&self, org: OrgId, since: OffsetDateTime) -> StoreResult<u64>;
}
