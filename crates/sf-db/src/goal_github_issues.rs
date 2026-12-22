//! Postgres-backed GitHub issues and comments created by goal agents.

use serde_json::{Map, Value};
use sf_core::{
    ids::{GoalId, GoalTaskId, OrgId, SessionId},
    store::{StoreError, StoreResult},
};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    goals::GoalError,
    pool::{Db, store_error},
};

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// Whether a goal call created an issue or commented on one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalGithubIssueKind {
    /// A new issue was created.
    Issue,
    /// A comment was posted on an issue or pull request.
    Comment,
}

impl GoalGithubIssueKind {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Comment => "comment",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "issue" => Ok(Self::Issue),
            "comment" => Ok(Self::Comment),
            other => Err(GoalError::Store(StoreError::Backend(Box::new(
                UnknownIssueValue {
                    kind: "kind",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown github issue {kind}: {value}")]
struct UnknownIssueValue {
    kind: &'static str,
    value: String,
}

/// A GitHub issue or comment created by a goal agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalGithubIssueRecord {
    /// Row id.
    pub id: i64,
    /// Owning organisation.
    pub org_id: OrgId,
    /// Owning goal.
    pub goal_id: GoalId,
    /// Session that asked for the call.
    pub session_id: SessionId,
    /// Task the session worked on, when tied to one.
    pub task_id: Option<GoalTaskId>,
    /// Whether an issue was created or a comment was posted.
    pub kind: GoalGithubIssueKind,
    /// Repository full name.
    pub repository: String,
    /// Issue or pull request number.
    pub number: i32,
    /// Web URL of the created issue or comment.
    pub url: String,
    /// Issue title, for created issues.
    pub title: Option<String>,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// Fields for recording a successful GitHub issue or comment call.
#[derive(Debug, Clone)]
pub struct NewGoalGithubIssue {
    /// Owning organisation.
    pub org_id: OrgId,
    /// Owning goal.
    pub goal_id: GoalId,
    /// Session that asked for the call.
    pub session_id: SessionId,
    /// Task the session worked on, when tied to one.
    pub task_id: Option<GoalTaskId>,
    /// Whether an issue was created or a comment was posted.
    pub kind: GoalGithubIssueKind,
    /// Repository full name.
    pub repository: String,
    /// Issue or pull request number.
    pub number: i32,
    /// Web URL of the created issue or comment.
    pub url: String,
    /// Issue title, for created issues.
    pub title: Option<String>,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// Postgres-backed GitHub issues and comments created by goals.
#[derive(Clone)]
pub struct GoalGithubIssueStore {
    db: Db,
}

impl GoalGithubIssueStore {
    /// Creates an issue record store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Inserts one successful call row and its audit event in one transaction.
    pub async fn record_audited(
        &self,
        actor: AuditActor,
        context: &AuditContext,
        new: NewGoalGithubIssue,
    ) -> Result<GoalGithubIssueRecord, GoalError> {
        self.insert_audited(actor, context, new, None).await
    }

    /// Records a successful call and consumes its reservation in one transaction.
    pub async fn record_reserved_audited(
        &self,
        actor: AuditActor,
        context: &AuditContext,
        new: NewGoalGithubIssue,
        reservation_id: i64,
    ) -> Result<GoalGithubIssueRecord, GoalError> {
        self.insert_audited(actor, context, new, Some(reservation_id))
            .await
    }

    async fn insert_audited(
        &self,
        actor: AuditActor,
        context: &AuditContext,
        new: NewGoalGithubIssue,
        reservation_id: Option<i64>,
    ) -> Result<GoalGithubIssueRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let _: Option<uuid::Uuid> =
            sqlx::query_scalar("SELECT id FROM goals WHERE id = $1 FOR UPDATE")
                .bind(new.goal_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .store()?;
        if let Some(reservation_id) = reservation_id {
            sqlx::query(
                "DELETE FROM goal_github_issue_reservations
                 WHERE id = $1 AND goal_id = $2",
            )
            .bind(reservation_id)
            .bind(new.goal_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        }
        let task_number: Option<i32> = match new.task_id {
            Some(task_id) => sqlx::query_scalar(
                "SELECT number
                 FROM goal_tasks
                 WHERE id = $1 AND goal_id = $2",
            )
            .bind(task_id.as_uuid())
            .bind(new.goal_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?,
            None => None,
        };
        let row = sqlx::query(
            "INSERT INTO goal_github_issues
             (org_id, goal_id, session_id, task_id, kind, repository, number, url, title,
              created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             RETURNING id, org_id, goal_id, session_id, task_id, kind, repository, number,
                       url, title, created_at",
        )
        .bind(new.org_id.as_uuid())
        .bind(new.goal_id.as_uuid())
        .bind(new.session_id.as_uuid())
        .bind(new.task_id.map(|id| id.as_uuid()))
        .bind(new.kind.as_str())
        .bind(&new.repository)
        .bind(new.number)
        .bind(&new.url)
        .bind(new.title.as_deref())
        .bind(new.created_at)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let record = record_from_row(&row)?;
        let action = match record.kind {
            GoalGithubIssueKind::Issue => AuditAction::GithubIssueCreated,
            GoalGithubIssueKind::Comment => AuditAction::GithubIssueCommented,
        };
        let mut detail = Map::new();
        detail.insert(
            "repository".to_owned(),
            Value::String(record.repository.clone()),
        );
        detail.insert("number".to_owned(), Value::from(record.number));
        detail.insert("url".to_owned(), Value::String(record.url.clone()));
        detail.insert("goal".to_owned(), Value::String(record.goal_id.to_string()));
        if let Some(number) = task_number {
            detail.insert("task".to_owned(), Value::from(number));
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(record.org_id),
                actor,
                action,
                &record.goal_id.to_string(),
                Value::Object(detail),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(record)
    }

    /// Reserves one issue or comment call against a goal's rolling limit.
    ///
    /// Serializes reservations per goal, counts recorded rows in the window
    /// plus live reservations, and returns the reservation id when the call
    /// may go ahead.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve(
        &self,
        goal_id: GoalId,
        kind: GoalGithubIssueKind,
        limit: i64,
        window_start: OffsetDateTime,
        now: OffsetDateTime,
        expires_at: OffsetDateTime,
    ) -> Result<Option<i64>, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let locked: Option<uuid::Uuid> =
            sqlx::query_scalar("SELECT id FROM goals WHERE id = $1 FOR UPDATE")
                .bind(goal_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .store()?;
        if locked.is_none() {
            return Err(GoalError::NotFound);
        }
        sqlx::query(
            "DELETE FROM goal_github_issue_reservations
             WHERE goal_id = $1 AND kind = $2 AND expires_at <= $3",
        )
        .bind(goal_id.as_uuid())
        .bind(kind.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .store()?;
        let recorded: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
             FROM goal_github_issues
             WHERE goal_id = $1 AND kind = $2 AND created_at > $3",
        )
        .bind(goal_id.as_uuid())
        .bind(kind.as_str())
        .bind(window_start)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let reserved: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
             FROM goal_github_issue_reservations
             WHERE goal_id = $1 AND kind = $2 AND expires_at > $3",
        )
        .bind(goal_id.as_uuid())
        .bind(kind.as_str())
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if recorded.saturating_add(reserved) >= limit {
            tx.commit().await.store()?;
            return Ok(None);
        }
        let reservation_id: i64 = sqlx::query_scalar(
            "INSERT INTO goal_github_issue_reservations
             (goal_id, kind, created_at, expires_at)
             VALUES ($1, $2, $3, $4)
             RETURNING id",
        )
        .bind(goal_id.as_uuid())
        .bind(kind.as_str())
        .bind(now)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(Some(reservation_id))
    }

    /// Releases an unused reservation after a refused or failed call.
    pub async fn release_reservation(
        &self,
        goal_id: GoalId,
        reservation_id: i64,
    ) -> Result<(), GoalError> {
        sqlx::query(
            "DELETE FROM goal_github_issue_reservations
             WHERE id = $1 AND goal_id = $2",
        )
        .bind(reservation_id)
        .bind(goal_id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Counts calls of one kind for a goal since `since`.
    pub async fn count_since(
        &self,
        goal_id: GoalId,
        kind: GoalGithubIssueKind,
        since: OffsetDateTime,
    ) -> Result<i64, GoalError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
             FROM goal_github_issues
             WHERE goal_id = $1 AND kind = $2 AND created_at > $3",
        )
        .bind(goal_id.as_uuid())
        .bind(kind.as_str())
        .bind(since)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(count)
    }
}

fn record_from_row(row: &PgRow) -> Result<GoalGithubIssueRecord, GoalError> {
    let kind_name: String = row.try_get("kind").store()?;
    Ok(GoalGithubIssueRecord {
        id: row.try_get("id").store()?,
        org_id: OrgId::from_uuid(row.try_get("org_id").store()?),
        goal_id: GoalId::from_uuid(row.try_get("goal_id").store()?),
        session_id: SessionId::from_uuid(row.try_get("session_id").store()?),
        task_id: row
            .try_get::<Option<uuid::Uuid>, _>("task_id")
            .store()?
            .map(GoalTaskId::from_uuid),
        kind: GoalGithubIssueKind::from_db(&kind_name)?,
        repository: row.try_get("repository").store()?,
        number: row.try_get("number").store()?,
        url: row.try_get("url").store()?,
        title: row.try_get("title").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}
