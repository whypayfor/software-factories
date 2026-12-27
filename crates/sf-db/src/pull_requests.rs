//! Postgres-backed GitHub pull requests tracked on goal boards.

pub use sf_core::ids::PullRequestId;

use serde_json::Value;
use sf_core::{
    authz::Principal,
    ids::{GoalId, GoalTaskId, OrgId, SessionId},
    protected_paths::FileChange,
    store::{StoreError, StoreResult},
};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    goals::{GoalError, WakeupKind, insert_wakeup_tx},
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

/// Lifecycle state of a tracked pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PullRequestState {
    /// The server has written the record and is about to call GitHub.
    Opening,
    /// The create call's result is not known and must be reconciled.
    Unknown,
    /// The pull request is open on GitHub.
    Open,
    /// The pull request was closed without being merged.
    Closed,
    /// The pull request was merged.
    Merged,
    /// Opening was refused, or reconciliation found no pull request.
    Failed,
}

impl PullRequestState {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Unknown => "unknown",
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
            Self::Failed => "failed",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "opening" => Ok(Self::Opening),
            "unknown" => Ok(Self::Unknown),
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            "merged" => Ok(Self::Merged),
            "failed" => Ok(Self::Failed),
            other => Err(GoalError::Store(StoreError::Backend(Box::new(
                UnknownPullRequestValue {
                    kind: "state",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

/// GitHub's review decision for a tracked pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PullRequestReview {
    /// No review decision is set.
    None,
    /// GitHub requires a review from someone else.
    ReviewRequired,
    /// The latest review approved the pull request.
    Approved,
    /// A reviewer requested changes.
    ChangesRequested,
}

impl PullRequestReview {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReviewRequired => "review_required",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "none" => Ok(Self::None),
            "review_required" => Ok(Self::ReviewRequired),
            "approved" => Ok(Self::Approved),
            "changes_requested" => Ok(Self::ChangesRequested),
            other => Err(GoalError::Store(StoreError::Backend(Box::new(
                UnknownPullRequestValue {
                    kind: "review",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

/// Combined status of a tracked pull request's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PullRequestChecks {
    /// No checks are reported.
    None,
    /// Checks are still running.
    Pending,
    /// All checks passed.
    Success,
    /// At least one check failed.
    Failure,
}

impl PullRequestChecks {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "none" => Ok(Self::None),
            "pending" => Ok(Self::Pending),
            "success" => Ok(Self::Success),
            "failure" => Ok(Self::Failure),
            other => Err(GoalError::Store(StoreError::Backend(Box::new(
                UnknownPullRequestValue {
                    kind: "checks",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown pull request {kind}: {value}")]
struct UnknownPullRequestValue {
    kind: &'static str,
    value: String,
}

/// A pull request shown as the link on one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalTaskPullRequestRecord {
    /// Pull request id.
    pub id: PullRequestId,
    /// Repository full name.
    pub repository: String,
    /// GitHub pull request number, when known.
    pub number: Option<i32>,
    /// Title.
    pub title: String,
    /// Lifecycle state.
    pub state: PullRequestState,
    /// Web URL, empty until known.
    pub url: String,
}

/// A pull request tracked on a goal board.
#[derive(Debug, Clone, PartialEq)]
pub struct GoalPullRequestRecord {
    /// Pull request id.
    pub id: PullRequestId,
    /// Owning goal.
    pub goal_id: GoalId,
    /// Task the request came from, when tied to one.
    pub task_id: Option<GoalTaskId>,
    /// Task number, when tied to a task.
    pub task_number: Option<i32>,
    /// Session whose agent asked for it, when opened by a goal session.
    pub session_id: Option<SessionId>,
    /// GitHub App installation id.
    pub installation_id: i64,
    /// GitHub's numeric repository id.
    pub repo_id: i64,
    /// Repository full name.
    pub repository: String,
    /// GitHub pull request number, when known.
    pub number: Option<i32>,
    /// GitHub GraphQL node id, when known.
    pub node_id: Option<String>,
    /// Head branch.
    pub head_ref: String,
    /// Base branch.
    pub base_ref: String,
    /// Current head commit sha, when known.
    pub head_sha: String,
    /// Web URL, empty until known.
    pub url: String,
    /// Title.
    pub title: String,
    /// Lifecycle state.
    pub state: PullRequestState,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Review decision.
    pub review: PullRequestReview,
    /// Check rollup state.
    pub checks: PullRequestChecks,
    /// Protected files hit by the last comparison.
    pub protected_files: Vec<FileChange>,
    /// Head commit the protected file comparison belongs to.
    pub protected_checked_sha: Option<String>,
    /// Id of the opening request, kept for an unknown outcome.
    pub request_id: String,
    /// The request body sent to GitHub, kept for an unknown outcome.
    pub request: Value,
    /// Why the pull request failed, when it failed.
    pub failure_reason: Option<String>,
    /// How many reconciler looks have happened for an unknown outcome.
    pub reconcile_attempts: i32,
    /// When the reconciler last looked.
    pub reconcile_checked_at: Option<OffsetDateTime>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last successful sync time.
    pub synced_at: OffsetDateTime,
}

/// Fields for writing a pull request row before the GitHub call.
#[derive(Debug, Clone)]
pub struct NewGoalPullRequest {
    /// Owning goal.
    pub goal_id: GoalId,
    /// Task the request came from.
    pub task_id: Option<GoalTaskId>,
    /// Session that asked for it.
    pub session_id: Option<SessionId>,
    /// Installation id.
    pub installation_id: i64,
    /// Repository id.
    pub repo_id: i64,
    /// Repository full name.
    pub repository: String,
    /// Head branch.
    pub head_ref: String,
    /// Base branch.
    pub base_ref: String,
    /// Title.
    pub title: String,
    /// Whether it is a draft.
    pub draft: bool,
    /// Protected files hit by the comparison before opening.
    pub protected_files: Vec<FileChange>,
    /// Head commit the protected file comparison belongs to.
    pub protected_checked_sha: Option<String>,
    /// Principal the request opened as.
    pub opened_by: Principal,
    /// Request id receipt.
    pub request_id: String,
    /// Request body sent to GitHub.
    pub request: Value,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// GitHub facts needed to mark a pull request open.
#[derive(Debug, Clone)]
pub struct OpenedPullRequest {
    /// GitHub number.
    pub number: i32,
    /// GraphQL node id.
    pub node_id: String,
    /// Head commit sha.
    pub head_sha: String,
    /// Web URL.
    pub url: String,
    /// Title as GitHub reports it.
    pub title: String,
    /// State derived from the GitHub response.
    pub state: PullRequestState,
    /// Draft flag.
    pub draft: bool,
    /// Review decision.
    pub review: PullRequestReview,
    /// Checks state.
    pub checks: PullRequestChecks,
    /// Sync time.
    pub synced_at: OffsetDateTime,
}

/// GitHub facts used when an unknown outcome reconciles to an open pull request.
#[derive(Debug, Clone)]
pub struct ReconciledPullRequest {
    /// GitHub number.
    pub number: i32,
    /// GraphQL node id.
    pub node_id: String,
    /// Head commit sha.
    pub head_sha: String,
    /// Web URL.
    pub url: String,
    /// Title.
    pub title: String,
    /// Draft flag.
    pub draft: bool,
    /// Sync time.
    pub synced_at: OffsetDateTime,
}

/// Polled fields and wake-ups for one pull request.
#[derive(Debug, Clone)]
pub struct PolledPullRequestUpdate {
    /// New state.
    pub state: PullRequestState,
    /// New draft flag.
    pub draft: bool,
    /// New review decision.
    pub review: PullRequestReview,
    /// New checks state.
    pub checks: PullRequestChecks,
    /// New head commit sha.
    pub head_sha: String,
    /// New title, when GitHub returned one.
    pub title: Option<String>,
    /// New URL, when GitHub returned one.
    pub url: Option<String>,
    /// Sync time.
    pub synced_at: OffsetDateTime,
}

macro_rules! record_sql {
    ($tail:literal) => {
        concat!(
            "SELECT p.id, p.goal_id, p.task_id, t.number AS task_number, p.session_id, ",
            "p.installation_id, p.repo_id, p.repo_full_name, p.number, p.node_id, p.head_ref, ",
            "p.base_ref, p.head_sha, p.url, p.title, p.state, p.draft, p.review, p.checks, ",
            "p.protected_files, p.protected_checked_sha, ",
            "p.opened_by_principal, p.opened_by_kind, p.request_id, p.request, ",
            "p.failure_reason, p.reconcile_attempts, p.reconcile_checked_at, p.created_at, ",
            "p.synced_at ",
            $tail
        )
    };
}

/// A Postgres-backed repository for goal pull requests.
#[derive(Clone)]
pub struct GoalPullRequestStore {
    db: Db,
}

impl GoalPullRequestStore {
    /// Creates a pull request store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Lists all pull requests tracked for a goal, oldest first.
    pub async fn list_for_goal(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Vec<GoalPullRequestRecord>, GoalError> {
        let rows = sqlx::query(record_sql!("FROM goal_pull_requests p JOIN goals g ON g.id = p.goal_id LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.goal_id = $1 AND g.org_id = $2 ORDER BY p.created_at ASC, p.id ASC"))
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(record_from_row).collect()
    }

    /// Returns one pull request visible in `org`, if it belongs to `goal`.
    pub async fn get(
        &self,
        org: OrgId,
        goal_id: GoalId,
        id: PullRequestId,
    ) -> Result<Option<GoalPullRequestRecord>, GoalError> {
        let row = sqlx::query(record_sql!("FROM goal_pull_requests p JOIN goals g ON g.id = p.goal_id LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.id = $1 AND p.goal_id = $2 AND g.org_id = $3"))
        .bind(id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Finds the non-failed record for a goal, repository and head branch.
    pub async fn find_active_by_head(
        &self,
        goal_id: GoalId,
        repository: &str,
        head_ref: &str,
    ) -> Result<Option<GoalPullRequestRecord>, GoalError> {
        let row = sqlx::query(record_sql!("FROM goal_pull_requests p LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.goal_id = $1 AND p.repo_full_name = $2 AND p.head_ref = $3 AND p.state <> 'failed' ORDER BY p.created_at DESC, p.id DESC LIMIT 1"))
        .bind(goal_id.as_uuid())
        .bind(repository)
        .bind(head_ref)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Returns a record by repository and number, when tracked anywhere.
    pub async fn find_by_number(
        &self,
        repo_id: i64,
        number: i32,
    ) -> Result<Option<GoalPullRequestRecord>, GoalError> {
        let row = sqlx::query(record_sql!("FROM goal_pull_requests p LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.repo_id = $1 AND p.number = $2"))
        .bind(repo_id)
        .bind(number)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Returns the database handle used by this store.
    #[must_use]
    pub fn database(&self) -> Db {
        self.db.clone()
    }

    /// Inserts a pull request row in `opening` state.
    pub async fn insert_opening(
        &self,
        new: NewGoalPullRequest,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let id = PullRequestId::new();
        let (kind, principal) = principal_columns(new.opened_by);
        let protected_files = serde_json::to_value(&new.protected_files)
            .map_err(|error| GoalError::Store(StoreError::Backend(Box::new(error))))?;
        sqlx::query(
            "INSERT INTO goal_pull_requests
             (id, goal_id, task_id, session_id, installation_id, repo_id, repo_full_name,
              head_ref, base_ref, title, state, draft, protected_files, protected_checked_sha,
              opened_by_principal, opened_by_kind, request_id, request, created_at, synced_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'opening', $11, $12, $13, $14, $15,
                     $16, $17, $18, $18)",
        )
        .bind(id.as_uuid())
        .bind(new.goal_id.as_uuid())
        .bind(new.task_id.map(|task| task.as_uuid()))
        .bind(new.session_id.map(|session| session.as_uuid()))
        .bind(new.installation_id)
        .bind(new.repo_id)
        .bind(&new.repository)
        .bind(&new.head_ref)
        .bind(&new.base_ref)
        .bind(&new.title)
        .bind(new.draft)
        .bind(&protected_files)
        .bind(new.protected_checked_sha.as_deref())
        .bind(principal)
        .bind(kind)
        .bind(&new.request_id)
        .bind(&new.request)
        .bind(new.created_at)
        .execute(self.db.pool())
        .await
        .store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Returns a record by id without an organisation filter.
    pub async fn get_by_id(
        &self,
        id: PullRequestId,
    ) -> Result<Option<GoalPullRequestRecord>, GoalError> {
        let row = sqlx::query(record_sql!(
            "FROM goal_pull_requests p LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Marks a pull request opened and records `pull_request.opened`.
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_opened(
        &self,
        org: OrgId,
        id: PullRequestId,
        opened: OpenedPullRequest,
        existing: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        sqlx::query(
            "UPDATE goal_pull_requests
             SET number = $2, node_id = $3, head_sha = $4, url = $5, title = $6,
                 state = $7, draft = $8, review = $9, checks = $10,
                 failure_reason = NULL, synced_at = $11
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(opened.number)
        .bind(&opened.node_id)
        .bind(&opened.head_sha)
        .bind(&opened.url)
        .bind(&opened.title)
        .bind(opened.state.as_str())
        .bind(opened.draft)
        .bind(opened.review.as_str())
        .bind(opened.checks.as_str())
        .bind(opened.synced_at)
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PullRequestOpened,
                &record.goal_id.to_string(),
                serde_json::json!({
                    "pull_request_id": id.to_string(),
                    "repository": record.repository,
                    "number": opened.number,
                    "head": record.head_ref,
                    "base": record.base_ref,
                    "task": record.task_number,
                    "url": opened.url,
                    "existing": existing,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Marks a definite GitHub refusal failed and records `pull_request.open_refused`.
    #[allow(clippy::too_many_arguments)]
    pub async fn mark_github_refused(
        &self,
        org: OrgId,
        id: PullRequestId,
        reason: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        let now = OffsetDateTime::now_utc();
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = 'failed', failure_reason = $2, synced_at = $3
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(reason)
        .bind(now)
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PullRequestOpenRefused,
                &record.goal_id.to_string(),
                serde_json::json!({
                    "pull_request_id": id.to_string(),
                    "repository": record.repository,
                    "head": record.head_ref,
                    "task": record.task_number,
                    "reason": reason,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Marks an opening request with an unknown outcome and records it.
    pub async fn mark_unknown(
        &self,
        org: OrgId,
        id: PullRequestId,
        error: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = 'unknown', failure_reason = NULL
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PullRequestOutcomeUnknown,
                &record.goal_id.to_string(),
                serde_json::json!({
                    "pull_request_id": id.to_string(),
                    "request_id": record.request_id,
                    "repository": record.repository,
                    "head": record.head_ref,
                    "task": record.task_number,
                    "error": error,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Marks requests left in `opening` since before `cutoff` as unknown.
    ///
    /// A request stays in `opening` only when the control plane stopped
    /// while GitHub was being called, so its outcome is not known.
    pub async fn mark_stale_opening_unknown(
        &self,
        cutoff: OffsetDateTime,
    ) -> Result<usize, GoalError> {
        let rows = sqlx::query(
            "SELECT p.id, g.org_id
             FROM goal_pull_requests p
             JOIN goals g ON g.id = p.goal_id
             WHERE p.state = 'opening' AND p.created_at < $1
             ORDER BY p.created_at ASC, p.id ASC",
        )
        .bind(cutoff)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut marked = 0;
        for row in rows {
            let id = PullRequestId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
            let mut tx = self.db.pool().begin().await.store()?;
            let record = lock_record(&mut tx, id).await?;
            if record.state != PullRequestState::Opening {
                continue;
            }
            sqlx::query("UPDATE goal_pull_requests SET state = 'unknown' WHERE id = $1")
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await
                .store()?;
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    AuditActor::System,
                    AuditAction::PullRequestOutcomeUnknown,
                    &record.goal_id.to_string(),
                    serde_json::json!({
                        "pull_request_id": id.to_string(),
                        "request_id": record.request_id,
                        "repository": record.repository,
                        "head": record.head_ref,
                        "task": record.task_number,
                        "error": "the request was interrupted before github answered",
                    }),
                    &AuditContext::default(),
                )
                .await?;
            tx.commit().await.store()?;
            marked += 1;
        }
        Ok(marked)
    }

    /// Lists open and unknown pull requests for one installation, oldest first.
    pub async fn list_pollable_for_installation(
        &self,
        installation_id: i64,
    ) -> Result<Vec<GoalPullRequestRecord>, GoalError> {
        let rows = sqlx::query(record_sql!("FROM goal_pull_requests p LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.installation_id = $1 AND p.state IN ('open', 'unknown') ORDER BY p.created_at ASC, p.id ASC"))
        .bind(installation_id)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(record_from_row).collect()
    }

    /// Records that the reconciler looked once and found nothing yet.
    ///
    /// Only the first look is counted, so concurrent pollers cannot skip the
    /// second look by both incrementing the same attempt.
    pub async fn record_reconcile_attempt(
        &self,
        id: PullRequestId,
        checked_at: OffsetDateTime,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        sqlx::query(
            "UPDATE goal_pull_requests
             SET reconcile_attempts = reconcile_attempts + 1, reconcile_checked_at = $2
             WHERE id = $1 AND state = 'unknown' AND reconcile_attempts = 0",
        )
        .bind(id.as_uuid())
        .bind(checked_at)
        .execute(self.db.pool())
        .await
        .store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Marks an unknown record open from a reconciled pull request.
    pub async fn mark_reconciled_open(
        &self,
        org: OrgId,
        id: PullRequestId,
        reconciled: ReconciledPullRequest,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        if record.state != PullRequestState::Unknown {
            tx.rollback().await.store()?;
            return Ok(record);
        }
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = 'open', number = $2, node_id = $3, head_sha = $4, url = $5,
                 title = $6, draft = $7, review = 'none', checks = 'none',
                 failure_reason = NULL, reconcile_checked_at = $8, synced_at = $8
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(reconciled.number)
        .bind(&reconciled.node_id)
        .bind(&reconciled.head_sha)
        .bind(&reconciled.url)
        .bind(&reconciled.title)
        .bind(reconciled.draft)
        .bind(reconciled.synced_at)
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                AuditActor::System,
                AuditAction::PullRequestReconciled,
                &record.goal_id.to_string(),
                serde_json::json!({
                    "pull_request_id": id.to_string(),
                    "request_id": record.request_id,
                    "repository": record.repository,
                    "number": reconciled.number,
                    "task": record.task_number,
                    "outcome": "found",
                }),
                &AuditContext::default(),
            )
            .await?;
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Marks an unknown record failed after two checks found no pull request.
    pub async fn mark_reconcile_failed(
        &self,
        org: OrgId,
        id: PullRequestId,
        checked_at: OffsetDateTime,
    ) -> Result<GoalPullRequestRecord, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        if record.state != PullRequestState::Unknown {
            tx.rollback().await.store()?;
            return Ok(record);
        }
        let reason = "no open pull request was found on GitHub after two checks";
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = 'failed', failure_reason = $2, reconcile_checked_at = $3,
                 synced_at = $3
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(reason)
        .bind(checked_at)
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                AuditActor::System,
                AuditAction::PullRequestReconciled,
                &record.goal_id.to_string(),
                serde_json::json!({
                    "pull_request_id": id.to_string(),
                    "request_id": record.request_id,
                    "repository": record.repository,
                    "task": record.task_number,
                    "outcome": "not_found",
                    "reason": reason,
                }),
                &AuditContext::default(),
            )
            .await?;
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Stores the protected files checked at `checked_sha`, optionally auditing a hit and queueing a wake-up.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_protected_check<F>(
        &self,
        org: OrgId,
        id: PullRequestId,
        checked_sha: &str,
        files: Vec<FileChange>,
        on_match: Option<&str>,
        outcome: Option<&str>,
        wakeup: Option<F>,
        actor: AuditActor,
    ) -> Result<GoalPullRequestRecord, GoalError>
    where
        F: FnOnce(&GoalPullRequestRecord, &[FileChange]) -> String + Send,
    {
        let mut tx = self.db.pool().begin().await.store()?;
        let record = lock_record(&mut tx, id).await?;
        let files_value = serde_json::to_value(&files)
            .map_err(|error| GoalError::Store(StoreError::Backend(Box::new(error))))?;
        sqlx::query(
            "UPDATE goal_pull_requests
             SET protected_files = $2, protected_checked_sha = $3
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(&files_value)
        .bind(checked_sha)
        .execute(&mut *tx)
        .await
        .store()?;
        if let (Some(on_match), Some(outcome)) = (on_match, outcome) {
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    actor,
                    AuditAction::PullRequestProtectedPathsHit,
                    &record.goal_id.to_string(),
                    serde_json::json!({
                        "pull_request_id": id.to_string(),
                        "repository": record.repository,
                        "number": record.number,
                        "head": record.head_ref,
                        "head_sha": checked_sha,
                        "on_match": on_match,
                        "outcome": outcome,
                        "task": record.task_number,
                        "files": files,
                    }),
                    &AuditContext::default(),
                )
                .await?;
        }
        if let Some(build) = wakeup {
            let line = build(&record, &files);
            crate::goals::insert_wakeup_tx(
                &mut tx,
                record.goal_id,
                WakeupKind::PullRequestChanged,
                record.session_id,
                record.task_id,
                &line,
            )
            .await?;
        }
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }

    /// Applies a polled state update and queues one wake-up per real change.
    ///
    /// `wakeups` builds the wake-up lines from the row locked in this
    /// transaction, not from the caller's earlier snapshot, so concurrent
    /// pollers cannot queue the same change twice. Older snapshots are ignored
    /// and a merged record never regresses.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_poll_update<F>(
        &self,
        org: OrgId,
        id: PullRequestId,
        value: PolledPullRequestUpdate,
        wakeups: F,
    ) -> Result<GoalPullRequestRecord, GoalError>
    where
        F: FnOnce(&GoalPullRequestRecord) -> Vec<String> + Send,
    {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(record_sql!(
            "FROM goal_pull_requests p JOIN goals g ON g.id = p.goal_id LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.id = $1 AND g.org_id = $2 FOR UPDATE OF p"
        ))
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let record = record_from_row(&row)?;
        if value.synced_at < record.synced_at
            || (record.state == PullRequestState::Merged && value.state != PullRequestState::Merged)
        {
            tx.rollback().await.store()?;
            return Ok(record);
        }
        let lines = wakeups(&record);
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = $2, draft = $3, review = $4, checks = $5, head_sha = $6,
                 title = COALESCE($7, title), url = COALESCE($8, url),
                 synced_at = $9
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(value.state.as_str())
        .bind(value.draft)
        .bind(value.review.as_str())
        .bind(value.checks.as_str())
        .bind(&value.head_sha)
        .bind(value.title.as_deref())
        .bind(value.url.as_deref())
        .bind(value.synced_at)
        .execute(&mut *tx)
        .await
        .store()?;
        for line in &lines {
            insert_wakeup_tx(
                &mut tx,
                record.goal_id,
                WakeupKind::PullRequestChanged,
                record.session_id,
                record.task_id,
                line,
            )
            .await?;
        }
        tx.commit().await.store()?;
        self.get_by_id(id).await?.ok_or(GoalError::NotFound)
    }
}

async fn lock_record(
    tx: &mut Transaction<'_, Postgres>,
    id: PullRequestId,
) -> Result<GoalPullRequestRecord, GoalError> {
    let row = sqlx::query(record_sql!("FROM goal_pull_requests p LEFT JOIN goal_tasks t ON t.id = p.task_id WHERE p.id = $1 FOR UPDATE OF p"))
    .bind(id.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?
    .ok_or(GoalError::NotFound)?;
    record_from_row(&row)
}

fn record_from_row(row: &PgRow) -> Result<GoalPullRequestRecord, GoalError> {
    let state_name: String = row.try_get("state").store()?;
    let review_name: String = row.try_get("review").store()?;
    let checks_name: String = row.try_get("checks").store()?;
    Ok(GoalPullRequestRecord {
        id: PullRequestId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        goal_id: GoalId::from_uuid(row.try_get::<Uuid, _>("goal_id").store()?),
        task_id: row
            .try_get::<Option<Uuid>, _>("task_id")
            .store()?
            .map(GoalTaskId::from_uuid),
        task_number: row.try_get("task_number").store()?,
        session_id: row
            .try_get::<Option<Uuid>, _>("session_id")
            .store()?
            .map(SessionId::from_uuid),
        installation_id: row.try_get("installation_id").store()?,
        repo_id: row.try_get("repo_id").store()?,
        repository: row.try_get("repo_full_name").store()?,
        number: row.try_get("number").store()?,
        node_id: row.try_get("node_id").store()?,
        head_ref: row.try_get("head_ref").store()?,
        base_ref: row.try_get("base_ref").store()?,
        head_sha: row.try_get("head_sha").store()?,
        url: row.try_get("url").store()?,
        title: row.try_get("title").store()?,
        state: PullRequestState::from_db(&state_name)?,
        draft: row.try_get("draft").store()?,
        review: PullRequestReview::from_db(&review_name)?,
        checks: PullRequestChecks::from_db(&checks_name)?,
        protected_files: {
            let value: Value = row.try_get("protected_files").store()?;
            serde_json::from_value(value)
                .map_err(|error| GoalError::Store(StoreError::Backend(Box::new(error))))?
        },
        protected_checked_sha: row.try_get("protected_checked_sha").store()?,
        request_id: row.try_get("request_id").store()?,
        request: row.try_get("request").store()?,
        failure_reason: row.try_get("failure_reason").store()?,
        reconcile_attempts: row.try_get("reconcile_attempts").store()?,
        reconcile_checked_at: row.try_get("reconcile_checked_at").store()?,
        created_at: row.try_get("created_at").store()?,
        synced_at: row.try_get("synced_at").store()?,
    })
}

fn principal_columns(principal: Principal) -> (&'static str, Uuid) {
    match principal {
        Principal::User(id) => ("user", id.as_uuid()),
        Principal::ServiceAccount(id) => ("service_account", id.as_uuid()),
    }
}
