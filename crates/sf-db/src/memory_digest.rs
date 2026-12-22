//! Postgres-backed organisation memory digest runs and input collection.

use std::{fmt, str::FromStr};

use serde_json::json;
use sf_core::{
    ids::{OrgId, ProjectId, SessionId},
    store::{StoreError, StoreResult},
};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    goals::{GoalError, GoalStatus, TaskStatus},
    pool::{Db, store_error},
    pull_requests::PullRequestState,
};

/// Days of activity that include a shared goal in a digest.
pub const DIGEST_WINDOW_DAYS: i64 = 14;
/// Maximum number of shared goals included in one digest.
pub const MAX_DIGEST_GOALS: usize = 40;
/// Maximum tasks read from each included goal.
pub const MAX_DIGEST_TASKS: usize = 30;
/// Maximum pull requests read from each included goal.
pub const MAX_DIGEST_PULL_REQUESTS: usize = 20;
/// Minimum number of short entries the model must publish.
pub const MIN_DIGEST_ENTRIES: usize = 1;
/// Maximum number of short entries the model may publish.
pub const MAX_DIGEST_ENTRIES: usize = 40;
/// Maximum characters in one digest entry.
pub const MAX_DIGEST_ENTRY_CHARS: usize = 300;
/// Maximum server-computed repository link entries per publish.
pub const MAX_DIGEST_LINK_ENTRIES: usize = 20;
/// Hours between scheduled digest runs for one organisation.
pub const DIGEST_INTERVAL_HOURS: i64 = 24;
/// Minutes before a still-running digest run is failed as timed out.
pub const DIGEST_TIMEOUT_MINUTES: i64 = 30;
/// Consecutive failed runs that turn the digest switch off.
pub const DIGEST_FAILURES_TO_DISABLE: i64 = 3;

/// A memory digest run identifier with the `mdig_` string prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MemoryDigestRunId(Uuid);

impl MemoryDigestRunId {
    /// Prefix used in the string form.
    pub const PREFIX: &'static str = "mdig";

    /// Generates a new time-ordered run id.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wraps a raw UUID read from the database.
    #[must_use]
    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Returns the raw UUID.
    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for MemoryDigestRunId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MemoryDigestRunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}_{}", Self::PREFIX, self.0.simple())
    }
}

impl FromStr for MemoryDigestRunId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let rest = value
            .strip_prefix("mdig_")
            .ok_or_else(|| format!("invalid memory digest run id: {value}"))?;
        Uuid::try_parse(rest)
            .map(Self)
            .map_err(|_| format!("invalid memory digest run id: {value}"))
    }
}

/// Lifecycle state of a memory digest run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DigestRunStatus {
    /// The agent session is still working.
    Running,
    /// Entries were published.
    Completed,
    /// The run failed or timed out.
    Failed,
    /// No qualifying shared goal was found.
    Skipped,
}

impl DigestRunStatus {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, MemoryDigestError> {
        match value {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            other => Err(MemoryDigestError::Store(StoreError::Backend(Box::new(
                UnknownDigestValue {
                    kind: "run status",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

/// What started a digest run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DigestTrigger {
    /// The background runner fired a due organisation.
    Schedule,
    /// A person asked for a run now.
    Manual,
}

impl DigestTrigger {
    /// Stored audit detail form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown {kind}: {value}")]
struct UnknownDigestValue {
    kind: &'static str,
    value: String,
}

/// One recorded digest run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDigestRun {
    /// Run identifier.
    pub id: MemoryDigestRunId,
    /// Owning organisation.
    pub org_id: OrgId,
    /// When the run started.
    pub started_at: OffsetDateTime,
    /// When the run reached a terminal status.
    pub finished_at: Option<OffsetDateTime>,
    /// Current run status.
    pub status: DigestRunStatus,
    /// Agent session handling the run, once created.
    pub session_id: Option<SessionId>,
    /// Failure reason or timeout detail.
    pub detail: Option<String>,
    /// Number of generated memories written by this run.
    pub memories_written: i32,
}

/// Digest settings for one organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgDigestSettings {
    /// Whether the digest switch is on for the organisation.
    pub enabled: bool,
    /// Configured model as `provider/model`.
    pub model: Option<String>,
    /// Whether both instance and organisation memories switches are on.
    pub memories_enabled: bool,
}

/// One task in the digest input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestTask {
    /// Task title.
    pub title: String,
    /// Task status.
    pub status: TaskStatus,
}

/// One pull request in the digest input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestPullRequest {
    /// Repository full name.
    pub repository: String,
    /// Pull request title.
    pub title: String,
    /// Pull request state.
    pub state: PullRequestState,
}

/// One shared goal in the digest input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestGoal {
    /// Goal name.
    pub name: String,
    /// Goal status.
    pub status: GoalStatus,
    /// Display name of the creator.
    pub creator_name: String,
    /// Goal creation time.
    pub created_at: OffsetDateTime,
    /// Display names of people who wrote in the thread in the window.
    pub thread_people: Vec<String>,
    /// Tasks on the goal, up to the cap.
    pub tasks: Vec<DigestTask>,
    /// Pull requests on the goal, up to the cap.
    pub pull_requests: Vec<DigestPullRequest>,
}

/// Errors from memory digest storage and runs.
#[derive(Debug, thiserror::Error)]
pub enum MemoryDigestError {
    /// The organisation or run does not exist.
    #[error("not found")]
    NotFound,
    /// The digest is disabled for the organisation or memories are off.
    #[error("digest is disabled")]
    Disabled,
    /// Another digest run is already running for the organisation.
    #[error("digest run already in progress")]
    Running,
    /// This run already published its digest.
    #[error("the digest was already published")]
    AlreadyPublished,
    /// The run is no longer running, so it cannot publish.
    #[error("the digest run is no longer running")]
    NotRunning,
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for MemoryDigestError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            other => Self::Store(other),
        }
    }
}

fn from_sql(error: sqlx::Error) -> MemoryDigestError {
    MemoryDigestError::from(store_error(error))
}

fn from_goal_error(error: GoalError) -> MemoryDigestError {
    match error {
        GoalError::NotFound => MemoryDigestError::NotFound,
        GoalError::Store(error) => MemoryDigestError::Store(error),
        other => MemoryDigestError::Store(StoreError::Backend(Box::new(other))),
    }
}

fn status_from_db(value: &str) -> Result<GoalStatus, MemoryDigestError> {
    GoalStatus::from_db(value).map_err(from_goal_error)
}

fn task_status_from_db(value: &str) -> Result<TaskStatus, MemoryDigestError> {
    TaskStatus::from_db(value).map_err(from_goal_error)
}

fn pull_request_state_from_db(value: &str) -> Result<PullRequestState, MemoryDigestError> {
    PullRequestState::from_db(value).map_err(from_goal_error)
}

fn format_date(value: OffsetDateTime) -> String {
    let date = value.date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// Renders collected goal metadata as the plain-text digest input block.
#[must_use]
pub fn render_digest_input(goals: &[DigestGoal]) -> String {
    if goals.is_empty() {
        return String::new();
    }
    let mut blocks = Vec::with_capacity(goals.len());
    for goal in goals {
        let mut lines = vec![
            format!("Goal: {}", goal.name),
            format!("Status: {}", goal.status.as_str()),
            format!("Created by: {}", goal.creator_name),
            format!("Created: {}", format_date(goal.created_at)),
        ];
        if goal.thread_people.is_empty() {
            lines.push("People in thread: none".to_owned());
        } else {
            lines.push(format!(
                "People in thread: {}",
                goal.thread_people.join(", ")
            ));
        }
        if goal.tasks.is_empty() {
            lines.push("Tasks: none".to_owned());
        } else {
            lines.push(format!("Tasks ({}):", goal.tasks.len()));
            for task in &goal.tasks {
                lines.push(format!("- {} [{}]", task.title, task.status.as_str()));
            }
        }
        if goal.pull_requests.is_empty() {
            lines.push("Pull requests: none".to_owned());
        } else {
            lines.push(format!("Pull requests ({}):", goal.pull_requests.len()));
            for pull_request in &goal.pull_requests {
                lines.push(format!(
                    "- {}: {} [{}]",
                    pull_request.repository,
                    pull_request.title,
                    pull_request.state.as_str()
                ));
            }
        }
        blocks.push(lines.join("\n"));
    }
    blocks.join("\n\n")
}

/// Formats one server-computed repository link entry, cut to the entry limit.
#[must_use]
pub fn format_digest_link(goal_names: &[String], repository: &str) -> String {
    let names = goal_names.join(", ");
    let text = format!("Goals {names} all have pull requests in {repository}.");
    text.chars().take(MAX_DIGEST_ENTRY_CHARS).collect()
}

fn run_from_row(row: &PgRow) -> Result<MemoryDigestRun, MemoryDigestError> {
    let status_name: String = row.try_get("status").map_err(from_sql)?;
    Ok(MemoryDigestRun {
        id: MemoryDigestRunId::from_uuid(row.try_get::<Uuid, _>("id").map_err(from_sql)?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").map_err(from_sql)?),
        started_at: row.try_get("started_at").map_err(from_sql)?,
        finished_at: row.try_get("finished_at").map_err(from_sql)?,
        status: DigestRunStatus::from_db(&status_name)?,
        session_id: row
            .try_get::<Option<Uuid>, _>("session_id")
            .map_err(from_sql)?
            .map(SessionId::from_uuid),
        detail: row.try_get("detail").map_err(from_sql)?,
        memories_written: row.try_get("memories_written").map_err(from_sql)?,
    })
}

/// A store for organisation memory digest settings, runs and input.
#[derive(Clone)]
pub struct MemoryDigestStore {
    db: Db,
}

impl MemoryDigestStore {
    /// Creates a store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns the digest settings and effective memories switch for an organisation.
    pub async fn settings(&self, org: OrgId) -> Result<OrgDigestSettings, MemoryDigestError> {
        let row = sqlx::query(
            "SELECT o.memories_digest_enabled, o.memories_digest_model,
                    (o.memories_enabled AND s.memories_enabled) AS memories_enabled
             FROM orgs o
             CROSS JOIN instance_settings s
             WHERE o.id = $1 AND s.singleton",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?
        .ok_or(MemoryDigestError::NotFound)?;
        Ok(OrgDigestSettings {
            enabled: row.try_get("memories_digest_enabled").map_err(from_sql)?,
            model: row.try_get("memories_digest_model").map_err(from_sql)?,
            memories_enabled: row.try_get("memories_enabled").map_err(from_sql)?,
        })
    }

    /// Sets the digest switch and model, auditing a change.
    pub async fn set_settings_audited(
        &self,
        org: OrgId,
        enabled: bool,
        model: Option<String>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<OrgDigestSettings, MemoryDigestError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let row = sqlx::query(
            "SELECT memories_digest_enabled, memories_digest_model
             FROM orgs
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?
        .ok_or(MemoryDigestError::NotFound)?;
        let current_enabled: bool = row.try_get("memories_digest_enabled").map_err(from_sql)?;
        let current_model: Option<String> =
            row.try_get("memories_digest_model").map_err(from_sql)?;
        if current_enabled == enabled && current_model == model {
            tx.commit().await.map_err(from_sql)?;
            return self.settings(org).await;
        }
        sqlx::query(
            "UPDATE orgs
             SET memories_digest_enabled = $2, memories_digest_model = $3
             WHERE id = $1",
        )
        .bind(org.as_uuid())
        .bind(enabled)
        .bind(&model)
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoriesDigestSettingUpdated,
                &org.to_string(),
                json!({"enabled": enabled, "model": model}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        self.settings(org).await
    }

    /// Returns the newest digest run for an organisation.
    pub async fn last_run(&self, org: OrgId) -> Result<Option<MemoryDigestRun>, MemoryDigestError> {
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE org_id = $1
             ORDER BY started_at DESC, id DESC
             LIMIT 1",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?;
        row.as_ref().map(run_from_row).transpose()
    }

    /// Returns one run by id and organisation.
    pub async fn get_run(
        &self,
        org: OrgId,
        run_id: MemoryDigestRunId,
    ) -> Result<Option<MemoryDigestRun>, MemoryDigestError> {
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE id = $1 AND org_id = $2",
        )
        .bind(run_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?;
        row.as_ref().map(run_from_row).transpose()
    }

    /// Returns the newest digest run attached to a session.
    pub async fn run_for_session(
        &self,
        session: SessionId,
    ) -> Result<Option<MemoryDigestRun>, MemoryDigestError> {
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE session_id = $1
             ORDER BY started_at DESC, id DESC
             LIMIT 1",
        )
        .bind(session.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?;
        row.as_ref().map(run_from_row).transpose()
    }

    /// Lists every running digest run.
    pub async fn running_runs(&self) -> Result<Vec<MemoryDigestRun>, MemoryDigestError> {
        let rows = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE status = 'running'
             ORDER BY started_at ASC, id ASC",
        )
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        rows.iter().map(run_from_row).collect()
    }

    /// Lists organisations whose digest is due at `now`.
    pub async fn due_organisations(
        &self,
        now: OffsetDateTime,
    ) -> Result<Vec<OrgId>, MemoryDigestError> {
        let cutoff = now - time::Duration::hours(DIGEST_INTERVAL_HOURS);
        let rows = sqlx::query(
            "SELECT o.id
             FROM orgs o
             CROSS JOIN instance_settings s
             WHERE s.singleton
               AND o.memories_enabled
               AND s.memories_enabled
               AND o.memories_digest_enabled
               AND NULLIF(trim(o.memories_digest_model), '') IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM memory_digest_runs r
                   WHERE r.org_id = o.id AND r.status = 'running'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM memory_digest_runs r
                   WHERE r.org_id = o.id AND r.started_at >= $1
               )
             ORDER BY o.id",
        )
        .bind(cutoff)
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        rows.iter()
            .map(|row| {
                row.try_get::<Uuid, _>("id")
                    .map(OrgId::from_uuid)
                    .map_err(from_sql)
            })
            .collect()
    }

    /// Starts a digest run for an organisation when it is allowed and due.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_run_audited(
        &self,
        org: OrgId,
        trigger: DigestTrigger,
        now: OffsetDateTime,
        manual: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<Option<MemoryDigestRun>, MemoryDigestError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let row = sqlx::query(
            "SELECT o.memories_digest_enabled, o.memories_digest_model,
                    (o.memories_enabled AND s.memories_enabled) AS memories_enabled
             FROM orgs o
             CROSS JOIN instance_settings s
             WHERE o.id = $1 AND s.singleton
             FOR UPDATE OF o",
        )
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?;
        let Some(row) = row else {
            return if manual {
                Err(MemoryDigestError::NotFound)
            } else {
                Ok(None)
            };
        };
        let enabled: bool = row.try_get("memories_digest_enabled").map_err(from_sql)?;
        let model: Option<String> = row.try_get("memories_digest_model").map_err(from_sql)?;
        let memories_enabled: bool = row.try_get("memories_enabled").map_err(from_sql)?;
        let model_ready = model
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        if !enabled || !memories_enabled || !model_ready {
            return if manual {
                Err(MemoryDigestError::Disabled)
            } else {
                Ok(None)
            };
        }
        let running: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM memory_digest_runs
                 WHERE org_id = $1 AND status = 'running'
             )",
        )
        .bind(org.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(from_sql)?;
        if running {
            return if manual {
                Err(MemoryDigestError::Running)
            } else {
                Ok(None)
            };
        }
        if !manual {
            let cutoff = now - time::Duration::hours(DIGEST_INTERVAL_HOURS);
            let recent: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1 FROM memory_digest_runs
                     WHERE org_id = $1 AND started_at >= $2
                 )",
            )
            .bind(org.as_uuid())
            .bind(cutoff)
            .fetch_one(&mut *tx)
            .await
            .map_err(from_sql)?;
            if recent {
                return Ok(None);
            }
        }
        let id = MemoryDigestRunId::new();
        sqlx::query(
            "INSERT INTO memory_digest_runs (id, org_id, started_at, status)
             VALUES ($1, $2, $3, 'running')",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoriesDigestRunStarted,
                &org.to_string(),
                json!({"run_id": id.to_string(), "trigger": trigger.as_str()}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(Some(MemoryDigestRun {
            id,
            org_id: org,
            started_at: now,
            finished_at: None,
            status: DigestRunStatus::Running,
            session_id: None,
            detail: None,
            memories_written: 0,
        }))
    }

    /// Attaches the agent session that handles a running digest run.
    pub async fn attach_session(
        &self,
        run_id: MemoryDigestRunId,
        session: SessionId,
    ) -> Result<(), MemoryDigestError> {
        let result = sqlx::query(
            "UPDATE memory_digest_runs
             SET session_id = $2
             WHERE id = $1 AND status = 'running'",
        )
        .bind(run_id.as_uuid())
        .bind(session.as_uuid())
        .execute(self.db.pool())
        .await
        .map_err(from_sql)?;
        if result.rows_affected() == 0 {
            return Err(MemoryDigestError::NotRunning);
        }
        Ok(())
    }

    /// Marks a running digest run skipped and removes the previous generated digest.
    pub async fn skip_run(
        &self,
        org: OrgId,
        run_id: MemoryDigestRunId,
        now: OffsetDateTime,
    ) -> Result<MemoryDigestRun, MemoryDigestError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(run_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?
        .ok_or(MemoryDigestError::NotFound)?;
        let current = run_from_row(&row)?;
        if current.status != DigestRunStatus::Running {
            return Ok(current);
        }
        sqlx::query(
            "UPDATE memory_digest_runs
             SET status = 'skipped', finished_at = $2, detail = NULL
             WHERE id = $1",
        )
        .bind(run_id.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?;
        sqlx::query("DELETE FROM memories WHERE org_id = $1 AND kind = 'generated'")
            .bind(org.as_uuid())
            .execute(&mut *tx)
            .await
            .map_err(from_sql)?;
        tx.commit().await.map_err(from_sql)?;
        self.get_run(org, run_id)
            .await?
            .ok_or(MemoryDigestError::NotFound)
    }

    /// Marks a running digest run failed, disabling the digest after three consecutive failures.
    pub async fn fail_run(
        &self,
        run_id: MemoryDigestRunId,
        detail: &str,
        now: OffsetDateTime,
    ) -> Result<MemoryDigestRun, MemoryDigestError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(run_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?
        .ok_or(MemoryDigestError::NotFound)?;
        let current = run_from_row(&row)?;
        if current.status != DigestRunStatus::Running {
            return Ok(current);
        }
        let org = current.org_id;
        sqlx::query(
            "UPDATE memory_digest_runs
             SET status = 'failed', finished_at = $2, detail = $3
             WHERE id = $1",
        )
        .bind(run_id.as_uuid())
        .bind(now)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?;
        let statuses: Vec<String> = sqlx::query_scalar(
            "SELECT status
             FROM memory_digest_runs
             WHERE org_id = $1
             ORDER BY started_at DESC, id DESC
             LIMIT $2",
        )
        .bind(org.as_uuid())
        .bind(DIGEST_FAILURES_TO_DISABLE)
        .fetch_all(&mut *tx)
        .await
        .map_err(from_sql)?;
        let all_failed = i64::try_from(statuses.len()).unwrap_or(0) == DIGEST_FAILURES_TO_DISABLE
            && statuses.iter().all(|status| status == "failed");
        if all_failed {
            let reason = format!("disabled after 3 consecutive failed runs: {detail}");
            sqlx::query("UPDATE memory_digest_runs SET detail = $2 WHERE id = $1")
                .bind(run_id.as_uuid())
                .bind(&reason)
                .execute(&mut *tx)
                .await
                .map_err(from_sql)?;
            let org_row = sqlx::query(
                "SELECT memories_digest_enabled, memories_digest_model
                 FROM orgs
                 WHERE id = $1
                 FOR UPDATE",
            )
            .bind(org.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .map_err(from_sql)?;
            let enabled: bool = org_row
                .try_get("memories_digest_enabled")
                .map_err(from_sql)?;
            let model: Option<String> =
                org_row.try_get("memories_digest_model").map_err(from_sql)?;
            if enabled {
                sqlx::query("UPDATE orgs SET memories_digest_enabled = false WHERE id = $1")
                    .bind(org.as_uuid())
                    .execute(&mut *tx)
                    .await
                    .map_err(from_sql)?;
                AuditLog::new(self.db.clone())
                    .record(
                        &mut tx,
                        Some(org),
                        AuditActor::System,
                        AuditAction::MemoriesDigestSettingUpdated,
                        &org.to_string(),
                        json!({"enabled": false, "model": model}),
                        &AuditContext::default(),
                    )
                    .await?;
            }
        }
        tx.commit().await.map_err(from_sql)?;
        self.get_run(org, run_id)
            .await?
            .ok_or(MemoryDigestError::NotFound)
    }

    /// Returns the recorded reason a session ended, when one exists.
    pub async fn session_end_reason(
        &self,
        session: SessionId,
    ) -> Result<Option<String>, MemoryDigestError> {
        let reason: Option<Option<String>> = sqlx::query_scalar(
            "SELECT detail->>'reason'
             FROM audit_events
             WHERE action = 'session.ended' AND target = $1
             ORDER BY id DESC
             LIMIT 1",
        )
        .bind(session.to_string())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?;
        Ok(reason.flatten())
    }

    /// Collects shared goal metadata that had activity in the last 14 days.
    pub async fn collect_digest_goals(
        &self,
        org: OrgId,
        now: OffsetDateTime,
    ) -> Result<Vec<DigestGoal>, MemoryDigestError> {
        let cutoff = now - time::Duration::days(DIGEST_WINDOW_DAYS);
        let rows = sqlx::query(
            "SELECT g.id, g.name, g.status, g.created_at,
                    COALESCE(NULLIF(btrim(split_part(u.display_name, '@', 1)), ''), 'Someone') AS creator_name
             FROM goals g
             JOIN users u ON u.id = g.created_by
             WHERE g.org_id = $1
               AND g.visibility = 'shared'
               AND g.status <> 'archived'
               AND GREATEST(
                   g.created_at,
                   COALESCE((SELECT max(t.updated_at) FROM goal_tasks t WHERE t.goal_id = g.id), g.created_at),
                   COALESCE((SELECT max(w.created_at) FROM goal_wakeups w WHERE w.goal_id = g.id AND w.kind IN ('message', 'schedule', 'pull_request_changed')), g.created_at),
                   COALESCE((SELECT max(p.created_at) FROM goal_pull_requests p WHERE p.goal_id = g.id AND p.state <> 'failed'), g.created_at)
               ) >= $2
             ORDER BY GREATEST(
                   g.created_at,
                   COALESCE((SELECT max(t.updated_at) FROM goal_tasks t WHERE t.goal_id = g.id), g.created_at),
                   COALESCE((SELECT max(w.created_at) FROM goal_wakeups w WHERE w.goal_id = g.id AND w.kind IN ('message', 'schedule', 'pull_request_changed')), g.created_at),
                   COALESCE((SELECT max(p.created_at) FROM goal_pull_requests p WHERE p.goal_id = g.id AND p.state <> 'failed'), g.created_at)
               ) DESC, g.created_at DESC, g.id DESC
             LIMIT $3",
        )
        .bind(org.as_uuid())
        .bind(cutoff)
        .bind(i64::try_from(MAX_DIGEST_GOALS).unwrap_or(40))
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        let mut goals = Vec::with_capacity(rows.len());
        for row in &rows {
            let id: Uuid = row.try_get("id").map_err(from_sql)?;
            let status_name: String = row.try_get("status").map_err(from_sql)?;
            let creator_name: String = row.try_get("creator_name").map_err(from_sql)?;
            let people_rows = sqlx::query(
                "SELECT DISTINCT
                        COALESCE(NULLIF(btrim(split_part(u.display_name, '@', 1)), ''), 'Someone') AS name
                 FROM goal_wakeups w
                 JOIN users u ON u.id = w.author_user_id
                 WHERE w.goal_id = $1
                   AND w.kind = 'message'
                   AND w.created_at >= $2
                   AND w.author_user_id IS NOT NULL
                 ORDER BY name",
            )
            .bind(id)
            .bind(cutoff)
            .fetch_all(self.db.pool())
            .await
            .map_err(from_sql)?;
            let thread_people = people_rows
                .iter()
                .map(|person| person.try_get::<String, _>("name").map_err(from_sql))
                .collect::<Result<Vec<_>, _>>()?;
            let task_rows = sqlx::query(
                "SELECT title, status
                 FROM goal_tasks
                 WHERE goal_id = $1
                 ORDER BY number ASC, id ASC
                 LIMIT $2",
            )
            .bind(id)
            .bind(i64::try_from(MAX_DIGEST_TASKS).unwrap_or(30))
            .fetch_all(self.db.pool())
            .await
            .map_err(from_sql)?;
            let mut tasks = Vec::with_capacity(task_rows.len());
            for task in &task_rows {
                let status: String = task.try_get("status").map_err(from_sql)?;
                tasks.push(DigestTask {
                    title: task.try_get("title").map_err(from_sql)?,
                    status: task_status_from_db(&status)?,
                });
            }
            let pull_rows = sqlx::query(
                "SELECT repo_full_name, title, state
                 FROM goal_pull_requests
                 WHERE goal_id = $1 AND state <> 'failed'
                 ORDER BY created_at DESC, id DESC
                 LIMIT $2",
            )
            .bind(id)
            .bind(i64::try_from(MAX_DIGEST_PULL_REQUESTS).unwrap_or(20))
            .fetch_all(self.db.pool())
            .await
            .map_err(from_sql)?;
            let mut pull_requests = Vec::with_capacity(pull_rows.len());
            for pull in &pull_rows {
                let state_name: String = pull.try_get("state").map_err(from_sql)?;
                pull_requests.push(DigestPullRequest {
                    repository: pull.try_get("repo_full_name").map_err(from_sql)?,
                    title: pull.try_get("title").map_err(from_sql)?,
                    state: pull_request_state_from_db(&state_name)?,
                });
            }
            goals.push(DigestGoal {
                name: row.try_get("name").map_err(from_sql)?,
                status: status_from_db(&status_name)?,
                creator_name,
                created_at: row.try_get("created_at").map_err(from_sql)?,
                thread_people,
                tasks,
                pull_requests,
            });
        }
        Ok(goals)
    }

    /// Publishes entries, replaces previous generated memories and completes the run.
    #[allow(clippy::too_many_arguments)]
    pub async fn publish_audited(
        &self,
        org: OrgId,
        run_id: MemoryDigestRunId,
        session: SessionId,
        entries: &[String],
        actor: AuditActor,
        context: &AuditContext,
        now: OffsetDateTime,
    ) -> Result<i32, MemoryDigestError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let row = sqlx::query(
            "SELECT id, org_id, started_at, finished_at, status, session_id, detail,
                    memories_written

             FROM memory_digest_runs
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(run_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?
        .ok_or(MemoryDigestError::NotFound)?;
        let run = run_from_row(&row)?;
        match run.status {
            DigestRunStatus::Running => {}
            DigestRunStatus::Completed => return Err(MemoryDigestError::AlreadyPublished),
            DigestRunStatus::Failed | DigestRunStatus::Skipped => {
                return Err(MemoryDigestError::NotRunning);
            }
        }
        if run.session_id != Some(session) {
            return Err(MemoryDigestError::NotRunning);
        }
        sqlx::query("DELETE FROM memories WHERE org_id = $1 AND kind = 'generated'")
            .bind(org.as_uuid())
            .execute(&mut *tx)
            .await
            .map_err(from_sql)?;
        let created_at = now;
        for text in entries {
            insert_generated_memory(&mut tx, org, text, session, created_at).await?;
        }
        let links = digest_links(&mut tx, org, run.started_at).await?;
        for text in &links {
            insert_generated_memory(&mut tx, org, text, session, created_at).await?;
        }
        let count = entries.len() + links.len();
        let count_i32 = i32::try_from(count)
            .map_err(|error| MemoryDigestError::Store(StoreError::Backend(Box::new(error))))?;
        sqlx::query(
            "UPDATE memory_digest_runs
             SET status = 'completed', finished_at = $2, memories_written = $3, detail = NULL
             WHERE id = $1",
        )
        .bind(run_id.as_uuid())
        .bind(now)
        .bind(count_i32)
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoriesDigestPublished,
                &org.to_string(),
                json!({"run_id": run_id.to_string(), "count": count_i32}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(count_i32)
    }
}

async fn insert_generated_memory(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    text: &str,
    session: SessionId,
    created_at: OffsetDateTime,
) -> Result<(), MemoryDigestError> {
    let id = sf_core::ids::MemoryId::new();
    sqlx::query(
        "INSERT INTO memories
         (id, org_id, scope, owner_user_id, text, created_by_user_id,
          source_session_id, kind, created_at, updated_at)
         VALUES ($1, $2, 'org', NULL, $3, NULL, $4, 'generated', $5, $5)",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(text)
    .bind(session.as_uuid())
    .bind(created_at)
    .execute(&mut **tx)
    .await
    .map_err(from_sql)?;
    Ok(())
}

async fn digest_links(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: OrgId,
    started_at: OffsetDateTime,
) -> Result<Vec<String>, MemoryDigestError> {
    let cutoff = started_at - time::Duration::days(DIGEST_WINDOW_DAYS);
    let rows = sqlx::query(
        "WITH active_goals AS (
             SELECT g.id, g.name
             FROM goals g
             WHERE g.org_id = $1
               AND g.visibility = 'shared'
               AND g.status <> 'archived'
               AND GREATEST(
                   g.created_at,
                   COALESCE((SELECT max(t.updated_at) FROM goal_tasks t WHERE t.goal_id = g.id), g.created_at),
                   COALESCE((SELECT max(w.created_at) FROM goal_wakeups w WHERE w.goal_id = g.id AND w.kind IN ('message', 'schedule', 'pull_request_changed')), g.created_at),
                   COALESCE((SELECT max(p.created_at) FROM goal_pull_requests p WHERE p.goal_id = g.id AND p.state <> 'failed'), g.created_at)
               ) >= $2
         ),
         repo_goals AS (
             SELECT p.repo_full_name,
                    array_agg(DISTINCT a.name ORDER BY a.name) AS goal_names
             FROM active_goals a
             JOIN goal_pull_requests p ON p.goal_id = a.id AND p.state <> 'failed'
             GROUP BY p.repo_full_name
             HAVING count(DISTINCT a.id) >= 2
         )
         SELECT repo_full_name, goal_names
         FROM repo_goals
         ORDER BY repo_full_name ASC
         LIMIT $3",
    )
    .bind(org.as_uuid())
    .bind(cutoff)
    .bind(i64::try_from(MAX_DIGEST_LINK_ENTRIES).unwrap_or(20))
    .fetch_all(&mut **tx)
    .await
    .map_err(from_sql)?;
    let mut links = Vec::with_capacity(rows.len());
    for row in &rows {
        let repository: String = row.try_get("repo_full_name").map_err(from_sql)?;
        let goal_names: Vec<String> = row.try_get("goal_names").map_err(from_sql)?;
        links.push(format_digest_link(&goal_names, &repository));
    }
    Ok(links)
}

/// Returns whether a project belongs to an organisation and is active.
pub async fn default_project_for_org(db: &Db, org: OrgId) -> StoreResult<Option<ProjectId>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM projects
         WHERE org_id = $1 AND archived_at IS NULL
         ORDER BY created_at ASC, id ASC
         LIMIT 1",
    )
    .bind(org.as_uuid())
    .fetch_optional(db.pool())
    .await
    .map_err(store_error)?;
    Ok(id.map(ProjectId::from_uuid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn goal() -> DigestGoal {
        DigestGoal {
            name: "Ship release".to_owned(),
            status: GoalStatus::Active,
            creator_name: "Ada".to_owned(),
            created_at: datetime!(2026-12-20 12:00 UTC),
            thread_people: vec!["Bob".to_owned(), "Cy".to_owned()],
            tasks: vec![
                DigestTask {
                    title: "Write notes".to_owned(),
                    status: TaskStatus::InProgress,
                },
                DigestTask {
                    title: "Tag build".to_owned(),
                    status: TaskStatus::Done,
                },
            ],
            pull_requests: vec![DigestPullRequest {
                repository: "acme/web".to_owned(),
                title: "Release notes".to_owned(),
                state: PullRequestState::Open,
            }],
        }
    }

    #[test]
    fn renders_goal_metadata_without_descriptions_or_messages() {
        let text = render_digest_input(&[goal()]);
        for expected in [
            "Goal: Ship release",
            "Status: active",
            "Created by: Ada",
            "Created: 2026-12-20",
            "People in thread: Bob, Cy",
            "Tasks (2):",
            "- Write notes [in_progress]",
            "- Tag build [done]",
            "Pull requests (1):",
            "- acme/web: Release notes [open]",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }

    #[test]
    fn renders_empty_input_as_an_empty_string() {
        assert_eq!(render_digest_input(&[]), "");
    }

    #[test]
    fn formats_link_entries_and_cuts_at_the_character_limit() {
        let names = vec!["Alpha".to_owned(), "Beta".to_owned()];
        assert_eq!(
            format_digest_link(&names, "acme/web"),
            "Goals Alpha, Beta all have pull requests in acme/web."
        );
        let long_names: Vec<String> = (0..20)
            .map(|index| format!("Goal-{index:02}-long-name"))
            .collect();
        let long = format_digest_link(&long_names, "acme/web");
        assert_eq!(long.chars().count(), MAX_DIGEST_ENTRY_CHARS);
    }

    #[test]
    fn parses_run_ids_with_their_prefix() {
        let id = MemoryDigestRunId::new();
        assert_eq!(
            id.to_string().parse::<MemoryDigestRunId>().expect("parses"),
            id
        );
        assert!("mdr_bad".parse::<MemoryDigestRunId>().is_err());
    }

    #[tokio::test]
    async fn collects_only_recent_shared_goal_metadata_with_caps() {
        let Some(db) = crate::testing::test_db().await else {
            return;
        };
        let tenancy = crate::Tenancy::new(db.clone());
        let org = tenancy
            .create_org("digest-org", "Digest Org")
            .await
            .expect("creates org");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        let alice = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates alice");
        let bob = tenancy
            .create_user("bob@example.com", "bob@example.com", false)
            .await
            .expect("creates bob");
        let minion_id: Uuid =
            sqlx::query_scalar("SELECT id FROM minions WHERE org_id = $1 AND is_default")
                .bind(org.id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads default minion");
        let now = OffsetDateTime::now_utc();
        let recent = now - time::Duration::days(1);
        let old = now - time::Duration::days(20);
        let shared_recent = sf_core::ids::GoalId::new();
        let shared_old = sf_core::ids::GoalId::new();
        let shared_archived = sf_core::ids::GoalId::new();
        let private_recent = sf_core::ids::GoalId::new();
        for (id, name, visibility, status, created_at) in [
            (shared_recent, "Recent shared", "shared", "active", recent),
            (shared_old, "Old shared", "shared", "active", old),
            (
                shared_archived,
                "Archived shared",
                "shared",
                "archived",
                recent,
            ),
            (private_recent, "Private work", "private", "active", recent),
        ] {
            let minion: Option<Uuid> = (visibility == "shared").then_some(minion_id);
            sqlx::query(
                "INSERT INTO goals
                 (id, org_id, project_id, name, visibility, minion_id, status,
                  created_by, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
            )
            .bind(id.as_uuid())
            .bind(org.id.as_uuid())
            .bind(project.id.as_uuid())
            .bind(name)
            .bind(visibility)
            .bind(minion)
            .bind(status)
            .bind(alice.id.as_uuid())
            .bind(created_at)
            .execute(db.pool())
            .await
            .expect("inserts goal");
        }
        for (count, goal) in [
            (35_i32, shared_recent),
            (3_i32, private_recent),
            (2_i32, shared_old),
        ] {
            sqlx::query(
                "INSERT INTO goal_tasks
                 (id, goal_id, number, title, description, status, updated_at)
                 SELECT md5($1 || '-' || n::text)::uuid, $2, n, 'Task ' || n,
                        'TASK-DESCRIPTION-SECRET', 'in_progress', $3
                 FROM generate_series(1, $4) AS series(n)",
            )
            .bind(goal.to_string())
            .bind(goal.as_uuid())
            .bind(if goal == shared_recent || goal == private_recent {
                recent
            } else {
                old
            })
            .bind(count)
            .execute(db.pool())
            .await
            .expect("inserts tasks");
        }
        for (index, (goal, repo_id, count, created_at)) in [
            (shared_recent, 1_i64, 22_i32, recent),
            (private_recent, 2_i64, 2_i32, recent),
            (shared_old, 3_i64, 2_i32, old),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query(
                "INSERT INTO goal_pull_requests
                 (id, goal_id, installation_id, repo_id, repo_full_name, number,
                  head_ref, base_ref, title, state, opened_by_principal, opened_by_kind,
                  request_id, request, created_at, synced_at)
                 SELECT md5($1 || '-' || n::text)::uuid, $2, 1, $3, 'acme/web', n,
                        'feature-' || n, 'main', 'PR ' || n, 'open', $4, 'user',
                        'req-' || $1 || '-' || n, '{}'::jsonb, $5, $7
                 FROM generate_series(1, $6) AS series(n)",
            )
            .bind(format!("pr-{index}"))
            .bind(goal.as_uuid())
            .bind(repo_id)
            .bind(alice.id.as_uuid())
            .bind(created_at)
            .bind(count)
            .bind(now)
            .execute(db.pool())
            .await
            .expect("inserts pull requests");
        }
        sqlx::query(
            "INSERT INTO goal_wakeups (goal_id, kind, author_user_id, text, created_at)
             VALUES ($1, 'message', $2, 'MESSAGE-TEXT-SECRET', $3),
                    ($1, 'message', $4, 'OLD-MESSAGE-TEXT', $5)",
        )
        .bind(shared_recent.as_uuid())
        .bind(bob.id.as_uuid())
        .bind(recent)
        .bind(alice.id.as_uuid())
        .bind(old)
        .execute(db.pool())
        .await
        .expect("inserts messages");
        sqlx::query(
            "INSERT INTO goal_wakeups (goal_id, kind, author_user_id, text, created_at)
             VALUES ($1, 'message', $2, 'PRIVATE-MESSAGE-TEXT', $3)",
        )
        .bind(private_recent.as_uuid())
        .bind(bob.id.as_uuid())
        .bind(recent)
        .execute(db.pool())
        .await
        .expect("inserts private message");

        let goals = MemoryDigestStore::new(db.clone())
            .collect_digest_goals(org.id, now)
            .await
            .expect("collects goals");
        assert_eq!(goals.len(), 1);
        let goal = &goals[0];
        assert_eq!(goal.name, "Recent shared");
        assert_eq!(goal.creator_name, "Alice");
        assert_eq!(goal.thread_people, vec!["bob".to_owned()]);
        assert_eq!(goal.tasks.len(), MAX_DIGEST_TASKS);
        assert_eq!(goal.pull_requests.len(), MAX_DIGEST_PULL_REQUESTS);
        let text = render_digest_input(&goals);
        assert!(text.contains("Recent shared"));
        assert!(text.contains("bob"));
        assert!(text.contains("Task 1"));
        assert!(text.contains("acme/web: PR 1 [open]"));
        assert!(!text.contains("Private work"));
        assert!(!text.contains("Old shared"));
        assert!(!text.contains("Archived shared"));
        assert!(!text.contains("TASK-DESCRIPTION-SECRET"));
        assert!(!text.contains("MESSAGE-TEXT-SECRET"));
        assert!(!text.contains("PRIVATE-MESSAGE-TEXT"));
        assert!(!text.contains("OLD-MESSAGE-TEXT"));
    }
}
