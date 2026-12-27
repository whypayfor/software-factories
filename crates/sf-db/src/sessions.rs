//! Postgres-backed session repository.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Value, json};
use sf_core::{
    authz::Principal,
    compute::{BootSource, ComputerSpec},
    ids::{
        ApprovalId, ArtifactId, ComputerId, OrgId, ProjectId, RunId, ServiceAccountId, SessionId,
        UserId,
    },
    policy::Policy,
    session::{ArtifactKind, Session, SessionStatus},
    store::{StoreError, StoreResult},
};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{
        AuditAction, AuditActor, AuditContext, AuditLog, canonical_json, sha256_bytes, sha256_hex,
    },
    goals::{GoalId, GoalRole, GoalTaskId},
    inbox::InboxListing,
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

#[derive(Debug, thiserror::Error)]
#[error("unknown session status: {0}")]
struct UnknownSessionStatus(String);

#[derive(Debug, thiserror::Error)]
#[error("unknown artifact kind: {0}")]
struct UnknownArtifactKind(String);

#[derive(Debug, thiserror::Error)]
#[error("row has an invalid created_by principal")]
struct InvalidPrincipal;

/// Fields needed to create a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSession {
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Who started the session.
    pub created_by: Principal,
    /// The person who requested it when it runs as a minion.
    pub requested_by: Option<UserId>,
    /// Standing instructions stored for the session.
    pub instructions: String,
    /// ACP agent to launch.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Policy resolved and frozen when the session started.
    pub policy: Policy,
    /// Short human-readable title.
    pub title: String,
}

/// Extra session fields outside the core session model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionExtras {
    /// The person who requested the session when it runs as a minion.
    pub requested_by: Option<UserId>,
    /// Standing instructions stored for the session.
    pub instructions: String,
    /// Goal the session belongs to, when it is a goal session.
    pub goal_id: Option<GoalId>,
    /// Role the session holds on its goal.
    pub goal_role: Option<GoalRole>,
    /// Task the session is working on, when it is tied to one.
    pub goal_task_id: Option<GoalTaskId>,
    /// Number of the task the session is working on.
    pub goal_task_number: Option<i32>,
}

/// Goal fields recorded in a session manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ManifestGoalInfo {
    /// Goal the session belongs to.
    pub goal_id: Option<GoalId>,
    /// Role the session holds on its goal.
    pub goal_role: Option<GoalRole>,
    /// Task the session is working on.
    pub goal_task_id: Option<GoalTaskId>,
    /// Number of the task.
    pub goal_task_number: Option<i32>,
}

/// Usage figures for a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionUsage {
    /// Accumulated model cost in micro-dollars.
    pub cost_micros: i64,
    /// Running time on the session's computer within the session window in
    /// milliseconds, or `None` when no computer or no recorded periods exist.
    pub active_compute_ms: Option<i64>,
}

const SESSION_USAGE_SELECT: &str = "
    SELECT s.id, s.cost_micros,
           CASE
               WHEN s.computer_id IS NULL THEN NULL
               WHEN c.started_at IS NOT NULL AND NOT EXISTS (
                   SELECT 1 FROM computer_state_periods p WHERE p.computer_id = c.id
               ) THEN NULL
               ELSE COALESCE((
                   SELECT sum(GREATEST(0, EXTRACT(EPOCH FROM (
                       LEAST(COALESCE(p.ended_at, now()), COALESCE(s.ended_at, now()))
                       - GREATEST(p.started_at, s.created_at)
                   )) * 1000))
                   FROM computer_state_periods p
                   WHERE p.computer_id = s.computer_id AND p.state = 'running'
               ), 0)::bigint
           END AS active_compute_ms
    FROM sessions s
    LEFT JOIN computers c ON c.id = s.computer_id";

/// One session's immutable manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionManifest {
    /// The session.
    pub session_id: SessionId,
    /// What was requested when the session was created.
    pub requested: Value,
    /// When the requested half was written.
    pub requested_at: OffsetDateTime,
    /// What the node and guest resolved when the agent first started.
    pub resolved: Option<Value>,
    /// When the resolved half was written.
    pub resolved_at: Option<OffsetDateTime>,
    /// SHA-256 of the canonical JSON of both halves, once resolved.
    pub sha256: Option<Vec<u8>>,
}

/// A Postgres-backed repository for sessions, approvals and artifacts.
pub struct Sessions {
    db: Db,
}

impl Sessions {
    /// Creates a session repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns an audit log backed by the same database.
    #[must_use]
    pub fn audit_log(&self) -> AuditLog {
        AuditLog::new(self.db.clone())
    }

    /// Creates a session in the `starting` state with no computer attached.
    pub async fn create(&self, new: NewSession) -> StoreResult<Session> {
        self.create_inner(new, &AuditContext::default(), false)
            .await
    }

    /// Creates a session and records the request context.
    pub async fn create_audited(
        &self,
        new: NewSession,
        context: &AuditContext,
    ) -> StoreResult<Session> {
        self.create_inner(new, context, false).await
    }

    async fn create_inner(
        &self,
        new: NewSession,
        context: &AuditContext,
        existing_computer: bool,
    ) -> StoreResult<Session> {
        let id = SessionId::new();
        let policy_value =
            serde_json::to_value(&new.policy).map_err(|err| StoreError::Backend(Box::new(err)))?;
        let (user_id, service_account_id) = principal_columns(new.created_by);
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO sessions
             (id, org_id, project_id, created_by_user_id, created_by_service_account_id,
              requested_by_user_id, instructions, agent, model, status, policy, title)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             RETURNING created_at",
        )
        .bind(id.as_uuid())
        .bind(new.org_id.as_uuid())
        .bind(new.project_id.as_uuid())
        .bind(user_id)
        .bind(service_account_id)
        .bind(new.requested_by.map(|id| id.as_uuid()))
        .bind(&new.instructions)
        .bind(&new.agent)
        .bind(&new.model)
        .bind(session_status_as_str(SessionStatus::Starting))
        .bind(policy_value)
        .bind(&new.title)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let manifest_sha = insert_requested_manifest_tx(&mut tx, id, &new, None, None).await?;
        let detail = session_created_detail(
            &new.model,
            None,
            &new.policy,
            existing_computer,
            new.requested_by,
            &manifest_sha,
        );
        let mut audit_context = context.clone();
        audit_context.session_id = Some(id);
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(new.org_id),
                AuditActor::from_principal(new.created_by),
                AuditAction::SessionCreated,
                &id.to_string(),
                detail,
                &audit_context,
            )
            .await?;
        tx.commit().await.store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        Ok(Session {
            id,
            org_id: new.org_id,
            project_id: new.project_id,
            created_by: new.created_by,
            computer_id: None,
            agent: new.agent,
            model: new.model,
            status: SessionStatus::Starting,
            policy: new.policy,
            title: new.title,
            created_at,
        })
    }

    /// Creates a session already attached to `computer`, refusing when that
    /// computer already hosts a non-terminal session.
    pub async fn create_attached(
        &self,
        new: NewSession,
        computer: ComputerId,
    ) -> StoreResult<Option<Session>> {
        self.create_attached_inner(new, computer, &AuditContext::default(), true)
            .await
    }

    /// Creates an attached session and records the request context.
    pub async fn create_attached_audited(
        &self,
        new: NewSession,
        computer: ComputerId,
        existing_computer: bool,
        context: &AuditContext,
    ) -> StoreResult<Option<Session>> {
        self.create_attached_inner(new, computer, context, existing_computer)
            .await
    }

    async fn create_attached_inner(
        &self,
        new: NewSession,
        computer: ComputerId,
        context: &AuditContext,
        existing_computer: bool,
    ) -> StoreResult<Option<Session>> {
        let id = SessionId::new();
        let policy_value =
            serde_json::to_value(&new.policy).map_err(|err| StoreError::Backend(Box::new(err)))?;
        let (user_id, service_account_id) = principal_columns(new.created_by);
        let mut tx = self.db.pool().begin().await.store()?;
        let locked = sqlx::query("SELECT id, spec FROM computers WHERE id = $1 FOR UPDATE")
            .bind(computer.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?;
        let Some(locked) = locked else {
            return Err(StoreError::NotFound);
        };
        let spec_value: Value = locked.try_get("spec").store()?;
        let spec: ComputerSpec =
            serde_json::from_value(spec_value).map_err(|err| StoreError::Backend(Box::new(err)))?;
        let busy: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1
                 FROM sessions
                 WHERE computer_id = $1
                   AND status NOT IN ('completed', 'cancelled', 'failed')
             )",
        )
        .bind(computer.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if busy {
            return Ok(None);
        }
        let row = sqlx::query(
            "INSERT INTO sessions
             (id, org_id, project_id, computer_id, created_by_user_id,
              created_by_service_account_id, requested_by_user_id, instructions,
              agent, model, status, policy, title)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             RETURNING created_at",
        )
        .bind(id.as_uuid())
        .bind(new.org_id.as_uuid())
        .bind(new.project_id.as_uuid())
        .bind(computer.as_uuid())
        .bind(user_id)
        .bind(service_account_id)
        .bind(new.requested_by.map(|id| id.as_uuid()))
        .bind(&new.instructions)
        .bind(&new.agent)
        .bind(&new.model)
        .bind(session_status_as_str(SessionStatus::Starting))
        .bind(policy_value)
        .bind(&new.title)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let manifest_sha =
            insert_requested_manifest_tx(&mut tx, id, &new, Some(&spec), None).await?;
        let detail = session_created_detail(
            &new.model,
            Some(computer),
            &new.policy,
            existing_computer,
            new.requested_by,
            &manifest_sha,
        );
        let mut audit_context = context.clone();
        audit_context.session_id = Some(id);
        audit_context.computer_id = Some(computer);
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(new.org_id),
                AuditActor::from_principal(new.created_by),
                AuditAction::SessionCreated,
                &id.to_string(),
                detail,
                &audit_context,
            )
            .await?;
        tx.commit().await.store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        Ok(Some(Session {
            id,
            org_id: new.org_id,
            project_id: new.project_id,
            created_by: new.created_by,
            computer_id: Some(computer),
            agent: new.agent,
            model: new.model,
            status: SessionStatus::Starting,
            policy: new.policy,
            title: new.title,
            created_at,
        }))
    }

    /// Returns the session with `id`, if it exists.
    pub async fn get(&self, id: SessionId) -> StoreResult<Option<Session>> {
        let row = sqlx::query(
            "SELECT id, org_id, project_id, computer_id, created_by_user_id,
                    created_by_service_account_id, agent, model, status, policy, title,
                    created_at
             FROM sessions
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(session_from_row).transpose()
    }

    /// Returns the usage figures for session `id`, if it exists.
    pub async fn usage(&self, id: SessionId) -> StoreResult<Option<SessionUsage>> {
        let sql = format!("{SESSION_USAGE_SELECT} WHERE s.id = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.as_uuid())
            .fetch_optional(self.db.pool())
            .await
            .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(usage_from_row(&row)?))
    }

    /// Returns usage figures for the given sessions, keyed by session id.
    pub async fn usage_for_sessions(
        &self,
        ids: &[SessionId],
    ) -> StoreResult<HashMap<SessionId, SessionUsage>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let raw_ids: Vec<Uuid> = ids.iter().map(|id| id.as_uuid()).collect();
        let sql = format!("{SESSION_USAGE_SELECT} WHERE s.id = ANY($1)");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&raw_ids)
            .fetch_all(self.db.pool())
            .await
            .store()?;
        let mut usages = HashMap::with_capacity(rows.len());
        for row in &rows {
            let id = SessionId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            usages.insert(id, usage_from_row(row)?);
        }
        Ok(usages)
    }

    /// Returns the manifest stored for session `id`.
    pub async fn manifest(&self, id: SessionId) -> StoreResult<Option<SessionManifest>> {
        let row = sqlx::query(
            "SELECT session_id, requested, requested_at, resolved, resolved_at, sha256
             FROM session_manifests
             WHERE session_id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(SessionManifest {
            session_id: SessionId::from_uuid(row.try_get::<Uuid, _>("session_id").store()?),
            requested: row.try_get("requested").store()?,
            requested_at: row.try_get("requested_at").store()?,
            resolved: row.try_get("resolved").store()?,
            resolved_at: row.try_get("resolved_at").store()?,
            sha256: row.try_get("sha256").store()?,
        }))
    }

    /// Records the resolved environment the first time a session's agent starts.
    ///
    /// A later resolve never overwrites the stored manifest; if its values
    /// differ it records `session.environment_changed` with the differing keys.
    pub async fn resolve_manifest(&self, id: SessionId, resolved: Value) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT m.requested, m.resolved, s.org_id, s.computer_id
             FROM sessions s
             JOIN session_manifests m ON m.session_id = s.id
             WHERE s.id = $1
             FOR UPDATE OF m",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(());
        };
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let computer_id = row
            .try_get::<Option<Uuid>, _>("computer_id")
            .store()?
            .map(ComputerId::from_uuid);
        let requested: Value = row.try_get("requested").store()?;
        let existing: Option<Value> = row.try_get("resolved").store()?;
        if let Some(existing) = existing {
            let keys = differing_keys(&existing, &resolved);
            if !keys.is_empty() {
                let context = AuditContext {
                    session_id: Some(id),
                    computer_id,
                    ..AuditContext::default()
                };
                AuditLog::new(self.db.clone())
                    .record(
                        &mut tx,
                        Some(org),
                        AuditActor::System,
                        AuditAction::SessionEnvironmentChanged,
                        &id.to_string(),
                        json!({"keys": keys}),
                        &context,
                    )
                    .await?;
                tx.commit().await.store()?;
            }
            return Ok(());
        }
        let both = json!({"requested": requested, "resolved": resolved});
        let canonical = canonical_json(&both);
        let sha = sha256_bytes(canonical.as_bytes());
        sqlx::query(
            "UPDATE session_manifests
             SET resolved = $2, resolved_at = now(), sha256 = $3
             WHERE session_id = $1 AND resolved IS NULL",
        )
        .bind(id.as_uuid())
        .bind(&resolved)
        .bind(sha)
        .execute(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Returns the extra fields stored for session `id`.
    pub async fn extras(&self, id: SessionId) -> StoreResult<Option<SessionExtras>> {
        let row = sqlx::query(
            "SELECT s.requested_by_user_id, s.instructions, s.goal_id, s.goal_role,
                    s.goal_task_id, t.number AS goal_task_number
             FROM sessions s
             LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
             WHERE s.id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let goal_role = row
            .try_get::<Option<String>, _>("goal_role")
            .store()?
            .map(|name| {
                GoalRole::from_db(&name).map_err(|error| StoreError::Backend(Box::new(error)))
            })
            .transpose()?;
        Ok(Some(SessionExtras {
            requested_by: row
                .try_get::<Option<Uuid>, _>("requested_by_user_id")
                .store()?
                .map(UserId::from_uuid),
            instructions: row.try_get("instructions").store()?,
            goal_id: row
                .try_get::<Option<Uuid>, _>("goal_id")
                .store()?
                .map(GoalId::from_uuid),
            goal_role,
            goal_task_id: row
                .try_get::<Option<Uuid>, _>("goal_task_id")
                .store()?
                .map(GoalTaskId::from_uuid),
            goal_task_number: row.try_get("goal_task_number").store()?,
        }))
    }

    /// Lists up to `limit` sessions in `project`, newest first.
    pub async fn list_for_project(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, computer_id, created_by_user_id,
                    created_by_service_account_id, agent, model, status, policy, title,
                    created_at
             FROM sessions
             WHERE project_id = $1
             ORDER BY created_at DESC, id DESC
             LIMIT $2",
        )
        .bind(project.as_uuid())
        .bind(i64::from(limit))
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(session_from_row).collect()
    }

    /// Attaches `computer` to the session with `id`, returning whether a row
    /// was updated.
    pub async fn attach_computer(&self, id: SessionId, computer: ComputerId) -> StoreResult<bool> {
        let result = sqlx::query("UPDATE sessions SET computer_id = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(computer.as_uuid())
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Updates a session's status.
    ///
    /// A session in a terminal status never changes again. Entering a
    /// terminal status sets `ended_at` once. Returns whether a row was
    /// updated.
    pub async fn set_status(&self, id: SessionId, status: SessionStatus) -> StoreResult<bool> {
        self.set_status_inner(id, status, None, None, None).await
    }

    /// Updates a session's status only when it is currently `from`.
    pub async fn set_status_from(
        &self,
        id: SessionId,
        from: SessionStatus,
        status: SessionStatus,
    ) -> StoreResult<bool> {
        self.set_status_inner(id, status, None, Some(from), None)
            .await
    }

    /// Updates a session's status and records the ending reason.
    pub async fn set_status_ended(
        &self,
        id: SessionId,
        status: SessionStatus,
        reason: Option<&str>,
    ) -> StoreResult<bool> {
        self.set_status_inner(id, status, reason, None, None).await
    }

    /// Ends an idle session configured to end when idle if no other prompt job remains.
    ///
    /// Prompt jobs are counted whether queued or currently leased, except the
    /// job of `finished_run`: that prompt has already run, and its job may
    /// not have been removed yet. Returns whether the session was ended.
    pub async fn end_idle_session(
        &self,
        id: SessionId,
        status: SessionStatus,
        reason: Option<&str>,
        finished_run: Option<RunId>,
    ) -> StoreResult<bool> {
        self.set_status_inner(id, status, reason, None, Some(finished_run))
            .await
    }

    /// Moves an idle session to `running` for one prompt, returning whether it won.
    pub async fn begin_run(&self, id: SessionId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE sessions
             SET status = 'running', idle_since = NULL
             WHERE id = $1 AND status = 'idle'",
        )
        .bind(id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Marks whether the session is waiting for its resumed agent to start.
    pub async fn set_resume_pending(&self, id: SessionId, pending: bool) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE sessions
             SET resume_pending = $2
             WHERE id = $1
               AND status NOT IN ('completed', 'cancelled', 'failed')",
        )
        .bind(id.as_uuid())
        .bind(pending)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Clears and returns whether the session was waiting for a resumed agent.
    pub async fn take_resume_pending(&self, id: SessionId) -> StoreResult<bool> {
        let pending: Option<bool> = sqlx::query_scalar(
            "UPDATE sessions
             SET resume_pending = false
             WHERE id = $1 AND resume_pending
             RETURNING true",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(pending.unwrap_or(false))
    }

    async fn set_status_inner(
        &self,
        id: SessionId,
        status: SessionStatus,
        reason: Option<&str>,
        only_from: Option<SessionStatus>,
        idle_end: Option<Option<RunId>>,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "UPDATE sessions
             SET status = $2,
                 resume_pending = CASE WHEN $3 THEN false ELSE resume_pending END,
                 ended_at = CASE
                     WHEN $3 THEN COALESCE(ended_at, now())
                     ELSE ended_at
                 END,
                 idle_since = CASE
                     WHEN $3 THEN NULL
                     WHEN $2 = 'idle' THEN COALESCE(idle_since, now())
                     ELSE NULL
                 END
             WHERE id = $1
               AND status NOT IN ('completed', 'cancelled', 'failed')
               AND ($4::text IS NULL OR status = $4::text)
               AND (
                   NOT $5
                   OR (
                       status = 'idle'
                       AND end_when_idle
                       AND NOT EXISTS (
                           SELECT 1
                           FROM jobs
                           WHERE queue = 'session_prompt'
                             AND payload->>'session_id' = $6
                             AND ($7::text IS NULL OR payload->>'run_id' IS DISTINCT FROM $7)
                       )
                   )
               )
             RETURNING org_id, computer_id, goal_id, goal_role, goal_task_id",
        )
        .bind(id.as_uuid())
        .bind(session_status_as_str(status))
        .bind(status.is_terminal())
        .bind(only_from.map(session_status_as_str))
        .bind(idle_end.is_some())
        .bind(id.to_string())
        .bind(idle_end.flatten().map(|run| run.to_string()))
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(false);
        };
        if status.is_terminal() {
            let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
            let computer_id = row
                .try_get::<Option<Uuid>, _>("computer_id")
                .store()?
                .map(ComputerId::from_uuid);
            let goal_id = row
                .try_get::<Option<Uuid>, _>("goal_id")
                .store()?
                .map(GoalId::from_uuid);
            let goal_role = row
                .try_get::<Option<String>, _>("goal_role")
                .store()?
                .map(|name| {
                    GoalRole::from_db(&name).map_err(|error| StoreError::Backend(Box::new(error)))
                })
                .transpose()?;
            let goal_task_id = row
                .try_get::<Option<Uuid>, _>("goal_task_id")
                .store()?
                .map(GoalTaskId::from_uuid);
            if let (Some(goal_id), Some(goal_task_id)) = (goal_id, goal_task_id) {
                let task_status = match status {
                    SessionStatus::Completed => Some("in_review"),
                    SessionStatus::Failed => Some("blocked"),
                    SessionStatus::Cancelled
                    | SessionStatus::Starting
                    | SessionStatus::Running
                    | SessionStatus::Idle
                    | SessionStatus::AwaitingApproval => None,
                };
                if let Some(task_status) = task_status {
                    let updated = sqlx::query(
                        "UPDATE goal_tasks
                         SET status = $2, updated_at = now()
                         WHERE id = $1
                           AND status = 'in_progress'
                           AND session_id = $3
                         RETURNING number",
                    )
                    .bind(goal_task_id.as_uuid())
                    .bind(task_status)
                    .bind(id.as_uuid())
                    .fetch_optional(&mut *tx)
                    .await
                    .store()?;
                    if let Some(task_row) = updated {
                        let number: i32 = task_row.try_get("number").store()?;
                        AuditLog::new(self.db.clone())
                            .record(
                                &mut tx,
                                Some(org),
                                AuditActor::System,
                                AuditAction::GoalTaskUpdated,
                                &goal_id.to_string(),
                                serde_json::json!({
                                    "task_id": goal_task_id.to_string(),
                                    "number": number,
                                    "changed": ["status"],
                                }),
                                &AuditContext {
                                    session_id: Some(id),
                                    computer_id,
                                    ..AuditContext::default()
                                },
                            )
                            .await?;
                    }
                }
            }
            if let Some(goal_id) = goal_id
                && goal_role == Some(GoalRole::Agent)
            {
                crate::goals::queue_agent_ended_wakeup(
                    &mut tx,
                    goal_id,
                    id,
                    goal_task_id,
                    status,
                    reason,
                )
                .await?;
            }
            let context = AuditContext {
                session_id: Some(id),
                computer_id,
                ..AuditContext::default()
            };
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    AuditActor::System,
                    AuditAction::SessionEnded,
                    &id.to_string(),
                    serde_json::json!({
                        "status": session_status_as_str(status),
                        "reason": reason,
                    }),
                    &context,
                )
                .await?;
        }
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Lists non-terminal sessions attached to `computer`, oldest first.
    pub async fn list_active_on_computer(&self, computer: ComputerId) -> StoreResult<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, computer_id, created_by_user_id,
                    created_by_service_account_id, agent, model, status, policy, title,
                    created_at
             FROM sessions
             WHERE computer_id = $1
               AND status NOT IN ('completed', 'cancelled', 'failed')
             ORDER BY created_at ASC, id ASC",
        )
        .bind(computer.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(session_from_row).collect()
    }

    /// Lists idle goal agent sessions that became idle at or before `before`.
    pub async fn list_idle_goal_agents(&self, before: OffsetDateTime) -> StoreResult<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, computer_id, created_by_user_id,
                    created_by_service_account_id, agent, model, status, policy, title,
                    created_at
             FROM sessions
             WHERE goal_id IS NOT NULL
               AND goal_role = 'agent'
               AND status = 'idle'
               AND idle_since IS NOT NULL
               AND idle_since <= $1
             ORDER BY idle_since ASC, id ASC",
        )
        .bind(before)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(session_from_row).collect()
    }

    /// Lists all sessions attached to `computer`, oldest first.
    pub async fn list_on_computer(&self, computer: ComputerId) -> StoreResult<Vec<Session>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, computer_id, created_by_user_id,
                    created_by_service_account_id, agent, model, status, policy, title,
                    created_at
             FROM sessions
             WHERE computer_id = $1
             ORDER BY created_at ASC, id ASC",
        )
        .bind(computer.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(session_from_row).collect()
    }

    /// Returns when `id` became idle, or `None` when it is not idle.
    pub async fn idle_since(&self, id: SessionId) -> StoreResult<Option<OffsetDateTime>> {
        let idle_since: Option<Option<OffsetDateTime>> = sqlx::query_scalar(
            "SELECT idle_since
             FROM sessions
             WHERE id = $1 AND status = 'idle'",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(idle_since.flatten())
    }

    /// Returns whether a queued start, prompt or restart job blocks suspending
    /// `computer`.
    pub async fn has_queued_suspend_job(
        &self,
        computer: ComputerId,
        sessions: &[SessionId],
    ) -> StoreResult<bool> {
        let restart: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM jobs
                 WHERE queue = 'computer_restart'
                   AND payload->>'computer_id' = $1
             )",
        )
        .bind(computer.to_string())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        if restart {
            return Ok(true);
        }
        let session_ids: Vec<String> = sessions.iter().map(ToString::to_string).collect();
        let queued: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM jobs
                 WHERE queue IN ('session_start', 'session_prompt')
                   AND payload->>'session_id' = ANY($1)
             )",
        )
        .bind(session_ids)
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(queued)
    }

    /// Sets whether the session ends after its current run completes.
    ///
    /// Returns whether a row was updated.
    pub async fn set_end_when_idle(&self, id: SessionId, end_when_idle: bool) -> StoreResult<bool> {
        let result = sqlx::query("UPDATE sessions SET end_when_idle = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(end_when_idle)
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns whether the session ends after its current run completes.
    ///
    /// Missing sessions report `false`.
    pub async fn end_when_idle(&self, id: SessionId) -> StoreResult<bool> {
        let value: Option<bool> =
            sqlx::query_scalar("SELECT end_when_idle FROM sessions WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .store()?;
        Ok(value.unwrap_or(false))
    }

    /// Returns whether `session` has a queued prompt waiting for its computer to resume.
    pub async fn resuming_computer(&self, session: SessionId) -> StoreResult<bool> {
        let resuming: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1
                 FROM sessions s
                 JOIN computers c ON c.id = s.computer_id
                 WHERE s.id = $1
                   AND (
                       c.state = 'suspended'
                       OR (c.state = 'creating' AND c.started_at IS NOT NULL)
                       OR c.state = 'crashed'
                   )
                   AND EXISTS (
                       SELECT 1
                       FROM jobs j
                       WHERE j.queue = 'session_prompt'
                         AND j.payload->>'session_id' = $2
                   )
             )",
        )
        .bind(session.as_uuid())
        .bind(session.to_string())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(resuming)
    }

    /// Returns whether a prompt job is waiting for `session`.
    pub async fn has_pending_prompt(&self, session: SessionId) -> StoreResult<bool> {
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1
                 FROM jobs
                 WHERE queue = 'session_prompt'
                   AND payload->>'session_id' = $1
                   AND (leased_until IS NULL OR leased_until <= now())
             )",
        )
        .bind(session.to_string())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(pending)
    }

    /// Lists inbox items for `user` in `project`, blocking first then newest first.
    pub async fn inbox(&self, project: ProjectId, user: UserId) -> StoreResult<InboxListing> {
        crate::inbox::list(&self.db, project, user).await
    }

    /// Records that `user` dismissed inbox items for `session` up to `upto_seq`.
    pub async fn dismiss_inbox(
        &self,
        user: UserId,
        session: SessionId,
        upto_seq: u64,
    ) -> StoreResult<()> {
        crate::inbox::dismiss(&self.db, user, session, upto_seq).await
    }

    /// Records a pending approval reported by the guest under `id`.
    ///
    /// Redelivery of the same approval id is ignored.
    pub async fn record_approval(
        &self,
        session: SessionId,
        id: ApprovalId,
        summary: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO approvals (id, session_id, summary, event_seq)
             VALUES ($1, $2, $3, COALESCE((SELECT last_seq FROM sessions WHERE id = $2), 0))
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.as_uuid())
        .bind(session.as_uuid())
        .bind(summary)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Records a decision on an undecided approval, returning whether it was
    /// decided now.
    pub async fn decide_approval(
        &self,
        id: ApprovalId,
        allowed: bool,
        decided_by: UserId,
    ) -> StoreResult<bool> {
        self.decide_approval_audited(id, allowed, decided_by, &AuditContext::default())
            .await
    }

    /// Records an approval decision and its audit event in one transaction.
    pub async fn decide_approval_audited(
        &self,
        id: ApprovalId,
        allowed: bool,
        decided_by: UserId,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.store()?;
        let session_row = sqlx::query(
            "SELECT s.org_id, s.computer_id
             FROM approvals a
             JOIN sessions s ON s.id = a.session_id
             WHERE a.id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let result = sqlx::query(
            "UPDATE approvals
             SET allowed = $2,
                 decided_by_user_id = $3,
                 decided_at = now()
             WHERE id = $1 AND allowed IS NULL",
        )
        .bind(id.as_uuid())
        .bind(allowed)
        .bind(decided_by.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        let (org, session_id, computer_id) = match session_row {
            Some(row) => {
                let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
                let computer_id = row
                    .try_get::<Option<Uuid>, _>("computer_id")
                    .store()?
                    .map(ComputerId::from_uuid);
                let session_id: Option<Uuid> =
                    sqlx::query_scalar("SELECT session_id FROM approvals WHERE id = $1")
                        .bind(id.as_uuid())
                        .fetch_one(&mut *tx)
                        .await
                        .store()?;
                (Some(org), session_id.map(SessionId::from_uuid), computer_id)
            }
            None => (None, None, None),
        };
        let mut audit_context = context.clone();
        audit_context.session_id = session_id;
        audit_context.computer_id = computer_id;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                AuditActor::User(decided_by),
                AuditAction::ApprovalDecided,
                &id.to_string(),
                serde_json::json!({
                    "allowed": allowed,
                    "decision": if allowed { "allowed" } else { "denied" },
                }),
                &audit_context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Lists pending approvals for `session` as `(id, summary)`, oldest first.
    pub async fn pending_approvals(
        &self,
        session: SessionId,
    ) -> StoreResult<Vec<(ApprovalId, String)>> {
        let rows = sqlx::query(
            "SELECT id, summary
             FROM approvals
             WHERE session_id = $1 AND allowed IS NULL
             ORDER BY created_at ASC, id ASC",
        )
        .bind(session.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                Ok((
                    ApprovalId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    row.try_get("summary").store()?,
                ))
            })
            .collect()
    }

    /// Records an artifact produced by `session`.
    pub async fn add_artifact(
        &self,
        session: SessionId,
        kind: ArtifactKind,
        name: &str,
        location: &str,
    ) -> StoreResult<ArtifactId> {
        let id = ArtifactId::new();
        sqlx::query(
            "INSERT INTO artifacts (id, session_id, kind, name, location)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id.as_uuid())
        .bind(session.as_uuid())
        .bind(artifact_kind_as_str(kind))
        .bind(name)
        .bind(location)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(id)
    }

    /// Lists artifacts for `session` as `(id, kind, name, location)`, oldest
    /// first.
    pub async fn list_artifacts(
        &self,
        session: SessionId,
    ) -> StoreResult<Vec<(ArtifactId, ArtifactKind, String, String)>> {
        let rows = sqlx::query(
            "SELECT id, kind, name, location
             FROM artifacts
             WHERE session_id = $1
             ORDER BY created_at ASC, id ASC",
        )
        .bind(session.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                let kind_name: String = row.try_get("kind").store()?;
                Ok((
                    ArtifactId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    artifact_kind_from_str(&kind_name)?,
                    row.try_get("name").store()?,
                    row.try_get("location").store()?,
                ))
            })
            .collect()
    }
}

fn principal_columns(principal: Principal) -> (Option<Uuid>, Option<Uuid>) {
    match principal {
        Principal::User(id) => (Some(id.as_uuid()), None),
        Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
    }
}

fn session_status_as_str(status: SessionStatus) -> &'static str {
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

fn session_status_from_str(status: &str) -> StoreResult<SessionStatus> {
    match status {
        "starting" => Ok(SessionStatus::Starting),
        "running" => Ok(SessionStatus::Running),
        "idle" => Ok(SessionStatus::Idle),
        "awaiting_approval" => Ok(SessionStatus::AwaitingApproval),
        "completed" => Ok(SessionStatus::Completed),
        "cancelled" => Ok(SessionStatus::Cancelled),
        "failed" => Ok(SessionStatus::Failed),
        other => Err(StoreError::Backend(Box::new(UnknownSessionStatus(
            other.to_owned(),
        )))),
    }
}

fn artifact_kind_as_str(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::File => "file",
        ArtifactKind::Diff => "diff",
        ArtifactKind::PullRequest => "pull_request",
        ArtifactKind::Link => "link",
    }
}

fn artifact_kind_from_str(kind: &str) -> StoreResult<ArtifactKind> {
    match kind {
        "file" => Ok(ArtifactKind::File),
        "diff" => Ok(ArtifactKind::Diff),
        "pull_request" => Ok(ArtifactKind::PullRequest),
        "link" => Ok(ArtifactKind::Link),
        other => Err(StoreError::Backend(Box::new(UnknownArtifactKind(
            other.to_owned(),
        )))),
    }
}

fn session_created_detail(
    model: &str,
    computer: Option<ComputerId>,
    policy: &Policy,
    existing_computer: bool,
    requested_by: Option<UserId>,
    manifest_requested_sha256: &str,
) -> serde_json::Value {
    let mut detail = serde_json::json!({
        "model": model,
        "computer_id": computer.map(|id| id.to_string()),
        "spend_cap_micros": policy.max_session_cost_micros,
        "existing_computer": existing_computer,
        "manifest_requested_sha256": manifest_requested_sha256,
    });
    if let Some(user) = requested_by {
        detail["requested_by"] = serde_json::json!(user.to_string());
    }
    detail
}

fn differing_keys(left: &Value, right: &Value) -> Vec<String> {
    let (Some(left_object), Some(right_object)) = (left.as_object(), right.as_object()) else {
        return if left == right {
            Vec::new()
        } else {
            vec!["resolved".to_owned()]
        };
    };
    let keys: BTreeSet<&String> = left_object.keys().chain(right_object.keys()).collect();
    keys.into_iter()
        .filter(|key| left_object.get(*key) != right_object.get(*key))
        .map(Clone::clone)
        .collect()
}

fn control_plane_build() -> (&'static str, &'static str) {
    let full = env!("SF_BUILD_VERSION");
    match full.split_once('+') {
        Some((version, revision)) => (version, revision),
        None => (full, ""),
    }
}

fn manifest_computer(spec: &ComputerSpec) -> StoreResult<Value> {
    let boot = match &spec.boot {
        BootSource::Oci { reference, digest } => json!({
            "kind": "oci",
            "reference": reference,
            "digest": digest,
        }),
        BootSource::Snapshot { id } => json!({
            "kind": "snapshot",
            "id": id.to_string(),
        }),
    };
    let isolation = serde_json::to_value(spec.min_isolation)
        .map_err(|err| StoreError::Backend(Box::new(err)))?;
    let egress =
        serde_json::to_value(&spec.egress).map_err(|err| StoreError::Backend(Box::new(err)))?;
    let retention =
        serde_json::to_value(spec.retention).map_err(|err| StoreError::Backend(Box::new(err)))?;
    let resources =
        serde_json::to_value(spec.resources).map_err(|err| StoreError::Backend(Box::new(err)))?;
    Ok(json!({
        "boot": boot,
        "resources": resources,
        "isolation": isolation,
        "egress": egress,
        "retention": retention,
    }))
}

fn manifest_requested_value(
    new: &NewSession,
    computer: Option<&ComputerSpec>,
    goal: Option<ManifestGoalInfo>,
) -> StoreResult<Value> {
    let (version, revision) = control_plane_build();
    let policy =
        serde_json::to_value(&new.policy).map_err(|err| StoreError::Backend(Box::new(err)))?;
    let runs_as =
        serde_json::to_value(new.created_by).map_err(|err| StoreError::Backend(Box::new(err)))?;
    let computer_value = computer.map(manifest_computer).transpose()?;
    Ok(json!({
        "control_plane_version": version,
        "git_revision": revision,
        "model": new.model,
        "agent": new.agent,
        "policy": policy,
        "instructions_sha256": sha256_hex(new.instructions.as_bytes()),
        "computer": computer_value,
        "runs_as": runs_as,
        "requested_by": new.requested_by.map(|id| id.to_string()),
        "goal_id": goal.and_then(|goal| goal.goal_id).map(|id| id.to_string()),
        "goal_role": goal.and_then(|goal| goal.goal_role).map(GoalRole::as_str),
        "goal_task_id": goal.and_then(|goal| goal.goal_task_id).map(|id| id.to_string()),
        "goal_task_number": goal.and_then(|goal| goal.goal_task_number),
    }))
}

/// Inserts the requested half of a session manifest inside `tx` and returns
/// the SHA-256 hex of its canonical JSON.
pub(crate) async fn insert_requested_manifest_tx(
    tx: &mut Transaction<'_, Postgres>,
    session_id: SessionId,
    new: &NewSession,
    computer: Option<&ComputerSpec>,
    goal: Option<ManifestGoalInfo>,
) -> StoreResult<String> {
    let requested = manifest_requested_value(new, computer, goal)?;
    let sha = sha256_hex(canonical_json(&requested).as_bytes());
    sqlx::query(
        "INSERT INTO session_manifests (session_id, requested, requested_at)
         VALUES ($1, $2, now())",
    )
    .bind(session_id.as_uuid())
    .bind(&requested)
    .execute(&mut **tx)
    .await
    .store()?;
    Ok(sha)
}

fn usage_from_row(row: &PgRow) -> StoreResult<SessionUsage> {
    Ok(SessionUsage {
        cost_micros: row.try_get("cost_micros").store()?,
        active_compute_ms: row.try_get("active_compute_ms").store()?,
    })
}

fn session_from_row(row: &PgRow) -> StoreResult<Session> {
    let status_name: String = row.try_get("status").store()?;
    let status = session_status_from_str(&status_name)?;
    let policy_value: serde_json::Value = row.try_get("policy").store()?;
    let policy =
        serde_json::from_value(policy_value).map_err(|err| StoreError::Backend(Box::new(err)))?;
    Ok(Session {
        id: SessionId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        project_id: ProjectId::from_uuid(row.try_get::<Uuid, _>("project_id").store()?),
        created_by: principal_from_columns(row)?,
        computer_id: row
            .try_get::<Option<Uuid>, _>("computer_id")
            .store()?
            .map(ComputerId::from_uuid),
        agent: row.try_get("agent").store()?,
        model: row.try_get("model").store()?,
        status,
        policy,
        title: row.try_get("title").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}

fn principal_from_columns(row: &PgRow) -> StoreResult<Principal> {
    let user_id = row
        .try_get::<Option<Uuid>, _>("created_by_user_id")
        .store()?;
    let service_account_id = row
        .try_get::<Option<Uuid>, _>("created_by_service_account_id")
        .store()?;
    match (user_id, service_account_id) {
        (Some(id), None) => Ok(Principal::User(UserId::from_uuid(id))),
        (None, Some(id)) => Ok(Principal::ServiceAccount(ServiceAccountId::from_uuid(id))),
        _ => Err(StoreError::Backend(Box::new(InvalidPrincipal))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sf_core::{
        compute::{ComputerState, EgressDefault, EgressPolicy, IsolationLevel, Resources},
        policy::{BoundaryRules, Decision},
        protected_paths::ProtectedPaths,
    };

    use super::*;
    use crate::computers::{Computers, NewComputer};
    use crate::tenancy::Tenancy;
    use crate::testing::{insert_test_pool, test_db};

    fn test_policy() -> Policy {
        Policy {
            allowed_models: Some(vec!["anthropic/claude".into()]),
            allowed_agents: Some(vec!["opencode".into()]),
            egress: Some(EgressPolicy {
                default: EgressDefault::Deny,
                allow_hosts: vec!["github.com".into()],
                deny_hosts: vec!["evil.example".into()],
            }),
            boundary: Some(BoundaryRules {
                git_push: Decision::Ask,
                credentialed_write: Decision::Deny,
                mcp_write: Decision::Allow,
            }),
            max_resources: Some(Resources {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 20,
            }),
            min_isolation: Some(IsolationLevel::MicroVm),
            max_session_cost_micros: Some(1_000_000),
            protected_paths: Some(ProtectedPaths::recommended()),
        }
    }

    async fn fixtures(db: &Db) -> (OrgId, ProjectId, UserId) {
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        (org.id, project.id, user.id)
    }

    fn new_session(org: OrgId, project: ProjectId, user: UserId) -> NewSession {
        NewSession {
            org_id: org,
            project_id: project,
            created_by: Principal::User(user),
            requested_by: None,
            instructions: String::new(),
            agent: "opencode".into(),
            model: "anthropic/claude".into(),
            policy: test_policy(),
            title: "Fix the bug".into(),
        }
    }

    async fn create_computer(db: &Db, org: OrgId, project: ProjectId, user: UserId) -> ComputerId {
        let pool = insert_test_pool(db, Some(org)).await;
        let spec = sf_core::compute::ComputerSpec {
            boot: sf_core::compute::BootSource::Oci {
                reference: "ghcr.io/acme/dev".into(),
                digest: "sha256:abc".into(),
            },
            resources: Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: 5,
            },
            retention: sf_core::compute::Retention::Ephemeral { ttl_secs: 60 },
            egress: EgressPolicy::default(),
            env: BTreeMap::new(),
            min_isolation: IsolationLevel::MicroVm,
            arch: None,
            node_selector: BTreeMap::new(),
        };
        Computers::new(db.clone())
            .create(NewComputer {
                org_id: org,
                project_id: project,
                pool_id: pool,
                name: None,
                spec,
                created_by: Principal::User(user),
                requested_by: None,
            })
            .await
            .expect("creates computer")
            .id
    }

    async fn set_created_at(db: &Db, id: SessionId, at: OffsetDateTime) {
        sqlx::query("UPDATE sessions SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(db.pool())
            .await
            .expect("sets created_at");
    }

    async fn ended_at(db: &Db, id: SessionId) -> Option<OffsetDateTime> {
        sqlx::query_scalar("SELECT ended_at FROM sessions WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads ended_at")
    }

    #[tokio::test]
    async fn create_and_get_round_trip_policy_and_principal() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());

        let policy = test_policy();
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");
        assert_eq!(session.org_id, org);
        assert_eq!(session.project_id, project);
        assert_eq!(session.created_by, Principal::User(user));
        assert_eq!(session.computer_id, None);
        assert_eq!(session.agent, "opencode");
        assert_eq!(session.model, "anthropic/claude");
        assert_eq!(session.status, SessionStatus::Starting);
        assert_eq!(session.policy, policy);
        assert_eq!(session.title, "Fix the bug");
        assert_eq!(
            sessions.get(session.id).await.expect("gets session"),
            Some(session)
        );
        assert_eq!(
            sessions
                .get(SessionId::new())
                .await
                .expect("gets missing session"),
            None
        );

        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(org.as_uuid())
            .bind("bot")
            .execute(db.pool())
            .await
            .expect("inserts service account");
        let bot_session = sessions
            .create(NewSession {
                org_id: org,
                project_id: project,
                created_by: Principal::ServiceAccount(service_account),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".into(),
                model: "anthropic/claude".into(),
                policy: Policy::default(),
                title: "Bot work".into(),
            })
            .await
            .expect("creates bot session");
        assert_eq!(
            bot_session.created_by,
            Principal::ServiceAccount(service_account)
        );
        assert_eq!(
            sessions
                .get(bot_session.id)
                .await
                .expect("gets bot session"),
            Some(bot_session)
        );
    }

    #[tokio::test]
    async fn list_for_project_is_newest_first_and_honours_limit() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let other_project = Tenancy::new(db.clone())
            .create_project(org, "other", "Other")
            .await
            .expect("creates other project")
            .id;
        let sessions = Sessions::new(db.clone());

        let first = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates first");
        let second = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates second");
        let third = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates third");
        sessions
            .create(new_session(org, other_project, user))
            .await
            .expect("creates other");
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&db, first.id, base).await;
        set_created_at(&db, second.id, base + time::Duration::seconds(10)).await;
        set_created_at(&db, third.id, base + time::Duration::seconds(20)).await;

        let listed = sessions
            .list_for_project(project, 10)
            .await
            .expect("lists sessions");
        assert_eq!(
            listed.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![third.id, second.id, first.id]
        );
        let limited = sessions
            .list_for_project(project, 2)
            .await
            .expect("lists limited");
        assert_eq!(
            limited.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![third.id, second.id]
        );
    }

    #[tokio::test]
    async fn attach_computer_links_the_session() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");
        let computer = create_computer(&db, org, project, user).await;

        assert!(
            sessions
                .attach_computer(session.id, computer)
                .await
                .expect("attaches computer")
        );
        let attached = sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(attached.computer_id, Some(computer));
        assert!(
            !sessions
                .attach_computer(SessionId::new(), computer)
                .await
                .expect("missing session is false")
        );
    }

    #[tokio::test]
    async fn terminal_session_ignores_later_status_changes() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");

        assert!(
            sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("sets running")
        );
        assert_eq!(ended_at(&db, session.id).await, None);
        assert!(
            sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("sets idle")
        );
        assert!(
            sessions
                .set_status(session.id, SessionStatus::Completed)
                .await
                .expect("completes")
        );
        let completed_at = ended_at(&db, session.id).await.expect("ended_at is set");
        assert_eq!(
            sessions
                .get(session.id)
                .await
                .expect("gets session")
                .expect("session exists")
                .status,
            SessionStatus::Completed
        );

        assert!(
            !sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("ignores running after completion")
        );
        assert!(
            !sessions
                .set_status(session.id, SessionStatus::Failed)
                .await
                .expect("ignores failed after completion")
        );
        assert_eq!(
            sessions
                .get(session.id)
                .await
                .expect("gets session")
                .expect("session exists")
                .status,
            SessionStatus::Completed
        );
        assert_eq!(ended_at(&db, session.id).await, Some(completed_at));

        let cancelled = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates cancelled session");
        assert!(
            sessions
                .set_status(cancelled.id, SessionStatus::Cancelled)
                .await
                .expect("cancels")
        );
        assert!(ended_at(&db, cancelled.id).await.is_some());
        assert!(
            !sessions
                .set_status(cancelled.id, SessionStatus::Idle)
                .await
                .expect("ignores idle after cancel")
        );
        assert!(
            !sessions
                .set_status(SessionId::new(), SessionStatus::Running)
                .await
                .expect("missing session is false")
        );
    }

    #[tokio::test]
    async fn list_active_on_computer_returns_only_non_terminal_attached_sessions() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let computer = create_computer(&db, org, project, user).await;
        let other_computer = create_computer(&db, org, project, user).await;

        let running = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates running");
        let completed = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates completed");
        let starting = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates starting");
        let elsewhere = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates elsewhere");
        for (session, target) in [
            (running.id, computer),
            (completed.id, computer),
            (starting.id, computer),
            (elsewhere.id, other_computer),
        ] {
            assert!(
                sessions
                    .attach_computer(session, target)
                    .await
                    .expect("attaches")
            );
        }
        sessions
            .set_status(running.id, SessionStatus::Running)
            .await
            .expect("sets running");
        sessions
            .set_status(completed.id, SessionStatus::Completed)
            .await
            .expect("completes");
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&db, running.id, base).await;
        set_created_at(&db, starting.id, base + time::Duration::seconds(10)).await;

        let active = sessions
            .list_active_on_computer(computer)
            .await
            .expect("lists active");
        assert_eq!(
            active.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![running.id, starting.id]
        );
    }

    #[tokio::test]
    async fn record_approval_is_idempotent_by_id() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");
        let id = ApprovalId::new();

        sessions
            .record_approval(session.id, id, "push to main")
            .await
            .expect("records approval");
        sessions
            .record_approval(session.id, id, "changed summary")
            .await
            .expect("ignores duplicate approval id");

        assert_eq!(
            sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![(id, "push to main".to_owned())]
        );
    }

    #[tokio::test]
    async fn decide_approval_works_once() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");

        let first = ApprovalId::new();
        let second = ApprovalId::new();
        sessions
            .record_approval(session.id, first, "push to main")
            .await
            .expect("records first approval");
        sessions
            .record_approval(session.id, second, "write to production")
            .await
            .expect("records second approval");
        assert_eq!(
            sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![
                (first, "push to main".to_owned()),
                (second, "write to production".to_owned())
            ]
        );

        assert!(
            sessions
                .decide_approval(first, true, user)
                .await
                .expect("decides first")
        );
        assert!(
            !sessions
                .decide_approval(first, false, user)
                .await
                .expect("second decision is rejected")
        );
        assert_eq!(
            sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![(second, "write to production".to_owned())]
        );
        let stored: (bool, Option<Uuid>, Option<OffsetDateTime>) = sqlx::query_as(
            "SELECT allowed, decided_by_user_id, decided_at FROM approvals WHERE id = $1",
        )
        .bind(first.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("reads approval");
        assert!(stored.0);
        assert_eq!(stored.1, Some(user.as_uuid()));
        assert!(stored.2.is_some());

        assert!(
            sessions
                .decide_approval(second, false, user)
                .await
                .expect("denies second")
        );
        assert!(
            sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending")
                .is_empty()
        );
        assert!(
            !sessions
                .decide_approval(ApprovalId::new(), true, user)
                .await
                .expect("missing approval is false")
        );
    }

    #[tokio::test]
    async fn artifacts_round_trip_every_kind() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");

        let kinds = [
            ArtifactKind::File,
            ArtifactKind::Diff,
            ArtifactKind::PullRequest,
            ArtifactKind::Link,
        ];
        let mut expected = Vec::new();
        for (index, kind) in kinds.into_iter().enumerate() {
            let name = format!("artifact-{index}");
            let location = format!("blobs/{index}");
            let id = sessions
                .add_artifact(session.id, kind, &name, &location)
                .await
                .expect("adds artifact");
            expected.push((id, kind, name, location));
        }

        assert_eq!(
            sessions
                .list_artifacts(session.id)
                .await
                .expect("lists artifacts"),
            expected
        );
    }

    #[tokio::test]
    async fn create_writes_requested_manifest_and_hashes_instructions_without_storing_them() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let computer = create_computer(&db, org, project, user).await;
        let marker = "INSTRUCTIONS-MARKER-never-store-this-text";
        let new = NewSession {
            org_id: org,
            project_id: project,
            created_by: Principal::User(user),
            requested_by: Some(user),
            instructions: marker.to_owned(),
            agent: "opencode".into(),
            model: "anthropic/claude".into(),
            policy: test_policy(),
            title: "Manifest test".into(),
        };
        let expected_instructions_sha = crate::audit::sha256_hex(marker.as_bytes());
        let session = sessions
            .create_attached(new, computer)
            .await
            .expect("creates attached session")
            .expect("computer is free");
        let manifest = sessions
            .manifest(session.id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        assert_eq!(manifest.resolved, None);
        assert_eq!(manifest.sha256, None);
        assert_eq!(manifest.resolved_at, None);
        let requested = &manifest.requested;
        assert_eq!(requested["model"], "anthropic/claude");
        assert_eq!(requested["agent"], "opencode");
        assert_eq!(requested["instructions_sha256"], expected_instructions_sha);
        assert_eq!(requested["requested_by"], user.to_string());
        assert!(
            requested["runs_as"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("usr_"))
        );
        assert_eq!(
            requested["computer"]["boot"]["reference"],
            "ghcr.io/acme/dev"
        );
        assert_eq!(requested["computer"]["resources"]["vcpus"], 1);
        assert_eq!(requested["computer"]["isolation"], "micro_vm");
        assert_eq!(requested["computer"]["egress"]["default"], "deny");
        assert!(
            !requested["control_plane_version"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );
        assert!(!requested.to_string().contains(marker));
        let stored: Value =
            sqlx::query_scalar("SELECT requested FROM session_manifests WHERE session_id = $1")
                .bind(session.id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads stored requested manifest");
        assert!(!stored.to_string().contains(marker));
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'session.created' AND target = $1",
        )
        .bind(session.id.to_string())
        .fetch_one(db.pool())
        .await
        .expect("reads session.created detail");
        assert_eq!(
            detail["manifest_requested_sha256"],
            crate::audit::sha256_hex(crate::audit::canonical_json(&manifest.requested).as_bytes())
        );
    }

    #[tokio::test]
    async fn failed_session_creation_leaves_no_manifest() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM session_manifests")
            .fetch_one(db.pool())
            .await
            .expect("counts manifests");
        let result = sessions
            .create_attached(new_session(org, project, user), ComputerId::new())
            .await;
        assert!(matches!(result, Err(StoreError::NotFound)));
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM session_manifests")
            .fetch_one(db.pool())
            .await
            .expect("counts manifests");
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn resolve_manifest_writes_once_and_records_differing_keys() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");
        let first = json!({
            "node_id": "nod_first",
            "kernel_sha256": "aaa",
        });
        sessions
            .resolve_manifest(session.id, first.clone())
            .await
            .expect("resolves first time");
        let manifest = sessions
            .manifest(session.id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        assert_eq!(manifest.resolved, Some(first.clone()));
        assert!(manifest.resolved_at.is_some());
        let both = json!({"requested": manifest.requested, "resolved": first});
        let expected_sha =
            crate::audit::sha256_bytes(crate::audit::canonical_json(&both).as_bytes());
        assert_eq!(manifest.sha256, Some(expected_sha));
        let changed_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'session.environment_changed'",
        )
        .fetch_one(db.pool())
        .await
        .expect("counts change events");
        sessions
            .resolve_manifest(session.id, manifest.resolved.clone().expect("resolved"))
            .await
            .expect("same resolved value is ignored");
        let changed_after_same: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'session.environment_changed'",
        )
        .fetch_one(db.pool())
        .await
        .expect("counts change events");
        assert_eq!(changed_after_same, changed_before);
        sessions
            .resolve_manifest(
                session.id,
                json!({
                    "kernel_sha256": "bbb",
                    "node_id": "nod_second",
                    "extra": "new",
                }),
            )
            .await
            .expect("records changed environment");
        let unchanged = sessions
            .manifest(session.id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        assert_eq!(unchanged.resolved, manifest.resolved);
        assert_eq!(unchanged.sha256, manifest.sha256);
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'session.environment_changed' AND target = $1",
        )
        .bind(session.id.to_string())
        .fetch_one(db.pool())
        .await
        .expect("reads environment_changed detail");
        assert_eq!(detail["keys"], json!(["extra", "kernel_sha256", "node_id"]));
    }

    #[test]
    fn unknown_enum_values_are_backend_errors() {
        assert!(matches!(
            session_status_from_str("unknown"),
            Err(StoreError::Backend(_))
        ));
        assert!(matches!(
            artifact_kind_from_str("unknown"),
            Err(StoreError::Backend(_))
        ));
    }

    fn base_time() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000)
    }

    fn at(base: OffsetDateTime, seconds: i64) -> OffsetDateTime {
        base + time::Duration::seconds(seconds)
    }

    async fn set_session_window(
        db: &Db,
        id: SessionId,
        created_at: OffsetDateTime,
        ended_at: Option<OffsetDateTime>,
    ) {
        sqlx::query("UPDATE sessions SET created_at = $2, ended_at = $3 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(created_at)
            .bind(ended_at)
            .execute(db.pool())
            .await
            .expect("sets session window");
    }

    async fn set_session_cost(db: &Db, id: SessionId, cost_micros: i64) {
        sqlx::query("UPDATE sessions SET cost_micros = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(cost_micros)
            .execute(db.pool())
            .await
            .expect("sets session cost");
    }

    async fn set_period_window(
        db: &Db,
        id: i64,
        started_at: OffsetDateTime,
        ended_at: Option<OffsetDateTime>,
    ) {
        sqlx::query(
            "UPDATE computer_state_periods
             SET started_at = $2, ended_at = $3
             WHERE id = $1",
        )
        .bind(id)
        .bind(started_at)
        .bind(ended_at)
        .execute(db.pool())
        .await
        .expect("updates period window");
    }

    #[tokio::test]
    async fn usage_clips_computer_periods_to_the_session_window() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let computers = Computers::new(db.clone());
        let base = base_time();
        let computer = create_computer(&db, org, project, user).await;
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(computer.as_uuid())
            .bind(base)
            .execute(db.pool())
            .await
            .expect("sets computer created_at");
        for state in [
            ComputerState::Running,
            ComputerState::Suspended,
            ComputerState::Running,
        ] {
            computers
                .set_state(computer, &state)
                .await
                .expect("sets computer state");
        }
        let period_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM computer_state_periods
             WHERE computer_id = $1
             ORDER BY id",
        )
        .bind(computer.as_uuid())
        .fetch_all(db.pool())
        .await
        .expect("lists periods");
        assert_eq!(period_ids.len(), 3);
        set_period_window(&db, period_ids[0], at(base, 10), Some(at(base, 20))).await;
        set_period_window(&db, period_ids[1], at(base, 20), Some(at(base, 30))).await;
        set_period_window(&db, period_ids[2], at(base, 30), Some(at(base, 50))).await;

        let first = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates first session");
        let second = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates second session");
        let shared = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates shared session");
        let unattached = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates unattached session");
        for session in [first.id, second.id, shared.id] {
            assert!(
                sessions
                    .attach_computer(session, computer)
                    .await
                    .expect("attaches computer")
            );
        }
        set_session_window(&db, first.id, base, Some(at(base, 40))).await;
        set_session_window(&db, second.id, at(base, 25), Some(at(base, 45))).await;
        set_session_window(&db, shared.id, base, Some(at(base, 40))).await;
        set_session_window(&db, unattached.id, base, Some(at(base, 40))).await;
        set_session_cost(&db, first.id, 1234).await;
        set_session_cost(&db, second.id, 50).await;
        set_session_cost(&db, unattached.id, 7).await;

        assert_eq!(
            sessions.usage(first.id).await.expect("reads first usage"),
            Some(SessionUsage {
                cost_micros: 1234,
                active_compute_ms: Some(20_000),
            })
        );
        assert_eq!(
            sessions.usage(second.id).await.expect("reads second usage"),
            Some(SessionUsage {
                cost_micros: 50,
                active_compute_ms: Some(15_000),
            })
        );
        assert_eq!(
            sessions.usage(shared.id).await.expect("reads shared usage"),
            Some(SessionUsage {
                cost_micros: 0,
                active_compute_ms: Some(20_000),
            })
        );
        assert_eq!(
            sessions
                .usage(unattached.id)
                .await
                .expect("reads unattached usage"),
            Some(SessionUsage {
                cost_micros: 7,
                active_compute_ms: None,
            })
        );
        assert_eq!(
            sessions
                .usage(SessionId::new())
                .await
                .expect("reads missing usage"),
            None
        );

        let batched = sessions
            .usage_for_sessions(&[first.id, second.id, shared.id, unattached.id])
            .await
            .expect("reads batched usage");
        assert_eq!(batched.len(), 4);
        assert_eq!(
            batched.get(&first.id),
            Some(&SessionUsage {
                cost_micros: 1234,
                active_compute_ms: Some(20_000),
            })
        );
        assert_eq!(
            batched.get(&second.id),
            Some(&SessionUsage {
                cost_micros: 50,
                active_compute_ms: Some(15_000),
            })
        );
        assert_eq!(
            batched.get(&shared.id),
            Some(&SessionUsage {
                cost_micros: 0,
                active_compute_ms: Some(20_000),
            })
        );
        assert_eq!(
            batched.get(&unattached.id),
            Some(&SessionUsage {
                cost_micros: 7,
                active_compute_ms: None,
            })
        );
    }

    #[tokio::test]
    async fn usage_is_null_for_a_session_on_a_pre_recording_computer() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let sessions = Sessions::new(db.clone());
        let computers = Computers::new(db.clone());
        let base = base_time();
        let legacy = create_computer(&db, org, project, user).await;
        sqlx::query("UPDATE computers SET created_at = $2, started_at = $2 WHERE id = $1")
            .bind(legacy.as_uuid())
            .bind(base)
            .execute(db.pool())
            .await
            .expect("sets legacy timestamps");
        assert!(
            computers
                .set_state(legacy, &ComputerState::Destroyed)
                .await
                .expect("destroys legacy")
        );
        let session = sessions
            .create(new_session(org, project, user))
            .await
            .expect("creates session");
        assert!(
            sessions
                .attach_computer(session.id, legacy)
                .await
                .expect("attaches legacy computer")
        );
        set_session_window(&db, session.id, base, Some(at(base, 40))).await;

        assert_eq!(
            sessions.usage(session.id).await.expect("reads usage"),
            Some(SessionUsage {
                cost_micros: 0,
                active_compute_ms: None,
            })
        );
    }
}
