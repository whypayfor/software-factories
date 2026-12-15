//! Postgres-backed job queue.

use async_trait::async_trait;
use sf_core::{
    ids::JobId,
    store::{Job, JobQueue, StoreError, StoreResult},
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

fn to_u32(value: i32) -> StoreResult<u32> {
    u32::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

/// A Postgres implementation of [`JobQueue`].
pub struct PgJobQueue {
    db: Db,
}

impl PgJobQueue {
    /// Creates a job queue backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait]
impl JobQueue for PgJobQueue {
    async fn enqueue(
        &self,
        queue: &str,
        payload: serde_json::Value,
        run_at: Option<OffsetDateTime>,
    ) -> StoreResult<JobId> {
        let id = JobId::new();
        sqlx::query(
            "INSERT INTO jobs (id, queue, payload, run_at)
             VALUES ($1, $2, $3, COALESCE($4, now()))",
        )
        .bind(id.as_uuid())
        .bind(queue)
        .bind(payload)
        .bind(run_at)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(id)
    }

    async fn claim(&self, queue: &str, lease_secs: u32) -> StoreResult<Option<Job>> {
        let row = sqlx::query(
            "WITH next_job AS (
                 SELECT id
                 FROM jobs
                 WHERE queue = $1
                   AND run_at <= now()
                   AND (leased_until IS NULL OR leased_until <= now())
                 ORDER BY run_at ASC, id ASC
                 FOR UPDATE SKIP LOCKED
                 LIMIT 1
             )
             UPDATE jobs
             SET attempts = jobs.attempts + 1,
                 leased_until = now() + make_interval(secs => $2)
             FROM next_job
             WHERE jobs.id = next_job.id
             RETURNING jobs.id, jobs.queue, jobs.payload, jobs.attempts",
        )
        .bind(queue)
        .bind(f64::from(lease_secs))
        .fetch_optional(self.db.pool())
        .await
        .store()?;

        let Some(row) = row else {
            return Ok(None);
        };
        let id = JobId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let queue: String = row.try_get("queue").store()?;
        let payload: serde_json::Value = row.try_get("payload").store()?;
        let attempts = to_u32(row.try_get::<i32, _>("attempts").store()?)?;
        Ok(Some(Job {
            id,
            queue,
            payload,
            attempts,
        }))
    }

    async fn complete(&self, job: JobId) -> StoreResult<()> {
        sqlx::query("DELETE FROM jobs WHERE id = $1")
            .bind(job.as_uuid())
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(())
    }

    async fn fail(&self, job: JobId, error: &str, retry_in_secs: u32) -> StoreResult<()> {
        sqlx::query(
            "UPDATE jobs
             SET last_error = $2,
                 leased_until = NULL,
                 run_at = now() + make_interval(secs => $3)
             WHERE id = $1",
        )
        .bind(job.as_uuid())
        .bind(error)
        .bind(f64::from(retry_in_secs))
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::test_db;
    use serde_json::json;
    use std::sync::Arc;
    use time::Duration;

    #[tokio::test]
    async fn enqueue_then_claim_returns_job_with_first_attempt() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

        let id = queue
            .enqueue("work", json!({"n": 1}), None)
            .await
            .expect("enqueue succeeds");
        let job = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");

        assert_eq!(job.id, id);
        assert_eq!(job.queue, "work");
        assert_eq!(job.payload, json!({"n": 1}));
        assert_eq!(job.attempts, 1);
    }

    #[tokio::test]
    async fn claimed_job_is_not_claimable_while_leased() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

        let id = queue
            .enqueue("work", json!(null), None)
            .await
            .expect("enqueue succeeds");
        let first = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(first.id, id);
        assert_eq!(queue.claim("work", 60).await.expect("claim succeeds"), None);
    }

    #[tokio::test]
    async fn expired_zero_lease_makes_job_claimable_again() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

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
    async fn concurrent_claims_on_one_job_give_exactly_one_some() {
        let Some(db) = test_db().await else { return };
        let queue = Arc::new(PgJobQueue::new(db));

        queue
            .enqueue("work", json!({"n": 1}), None)
            .await
            .expect("enqueue succeeds");
        let first = Arc::clone(&queue);
        let second = Arc::clone(&queue);
        let (left, right) = tokio::join!(first.claim("work", 60), second.claim("work", 60),);
        let left = left.expect("first claim succeeds");
        let right = right.expect("second claim succeeds");

        let claimed = [left, right].into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].attempts, 1);
    }

    #[tokio::test]
    async fn jobs_come_back_in_run_at_order() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);
        let now = OffsetDateTime::now_utc();

        let later = queue
            .enqueue("work", json!({"n": 1}), Some(now - Duration::seconds(10)))
            .await
            .expect("enqueue succeeds");
        let earlier = queue
            .enqueue("work", json!({"n": 2}), Some(now - Duration::seconds(20)))
            .await
            .expect("enqueue succeeds");

        let first = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(first.id, earlier);

        let second = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(second.id, later);
    }

    #[tokio::test]
    async fn future_job_is_not_claimed() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

        queue
            .enqueue(
                "work",
                json!(null),
                Some(OffsetDateTime::now_utc() + Duration::seconds(60)),
            )
            .await
            .expect("enqueue succeeds");
        assert_eq!(queue.claim("work", 60).await.expect("claim succeeds"), None);
    }

    #[tokio::test]
    async fn complete_removes_job_and_missing_complete_succeeds() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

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
        queue
            .complete(id)
            .await
            .expect("completing missing succeeds");
    }

    #[tokio::test]
    async fn fail_makes_job_claimable_after_retry_delay_with_second_attempt() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db.clone());

        let id = queue
            .enqueue("work", json!(null), None)
            .await
            .expect("enqueue succeeds");
        let job = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, id);
        assert_eq!(job.attempts, 1);

        queue.fail(id, "boom", 0).await.expect("fail succeeds");
        let row = sqlx::query("SELECT last_error FROM jobs WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads job");
        let last_error: Option<String> = row.try_get("last_error").expect("last error");
        assert_eq!(last_error.as_deref(), Some("boom"));

        let retried = queue
            .claim("work", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due after retry delay");
        assert_eq!(retried.id, id);
        assert_eq!(retried.attempts, 2);

        queue
            .fail(JobId::new(), "missing", 0)
            .await
            .expect("failing missing succeeds");
    }

    #[tokio::test]
    async fn queues_are_independent() {
        let Some(db) = test_db().await else { return };
        let queue = PgJobQueue::new(db);

        let id = queue
            .enqueue("alpha", json!(null), None)
            .await
            .expect("enqueue succeeds");
        assert_eq!(queue.claim("beta", 60).await.expect("claim succeeds"), None);

        let job = queue
            .claim("alpha", 60)
            .await
            .expect("claim succeeds")
            .expect("job is due");
        assert_eq!(job.id, id);
    }
}
