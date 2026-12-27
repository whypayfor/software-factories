//! Postgres-backed computer repository.

use sf_core::{
    authz::Principal,
    compute::{BootSource, ComputerSpec, ComputerState, EgressDefault, Retention},
    ids::{ComputerId, NodeId, OrgId, PoolId, ProjectId, ServiceAccountId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    goals::GoalId,
    pool::{Db, store_error},
    state_periods::COMPUTER_DURATION_COLUMNS,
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
#[error("unknown computer state: {0}")]
struct UnknownComputerState(String);

#[derive(Debug, thiserror::Error)]
#[error("row has an invalid created_by principal")]
struct InvalidPrincipal;

/// A computer row.
#[derive(Debug, Clone)]
pub struct ComputerRow {
    /// Identity.
    pub id: ComputerId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Pool the computer was created from.
    pub pool_id: PoolId,
    /// Node the computer is assigned to, if any.
    pub node_id: Option<NodeId>,
    /// Optional display name.
    pub name: Option<String>,
    /// What the backend needs to create the computer.
    pub spec: ComputerSpec,
    /// Whether the computer is persistent rather than ephemeral.
    pub persistent: bool,
    /// Current lifecycle state.
    pub state: ComputerState,
    /// Who created the computer.
    pub created_by: Principal,
    /// The person who requested it when it runs as a minion.
    pub requested_by: Option<UserId>,
    /// Goal the computer belongs to, when it is a goal computer.
    pub goal_id: Option<GoalId>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// When the computer first reached `running`.
    pub started_at: Option<OffsetDateTime>,
    /// When the computer was last suspended to a memory snapshot.
    pub suspended_at: Option<OffsetDateTime>,
    /// When the computer was destroyed.
    pub destroyed_at: Option<OffsetDateTime>,
    /// When a tunnel or Files API call last touched the computer.
    pub last_activity_at: Option<OffsetDateTime>,
    /// Running time over the computer's life in milliseconds, or `None` when
    /// it predates state period recording.
    pub active_compute_ms: Option<i64>,
    /// Suspended time over the computer's life in milliseconds, or `None` when
    /// it predates state period recording.
    pub suspended_ms: Option<i64>,
}

impl PartialEq for ComputerRow {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.org_id == other.org_id
            && self.project_id == other.project_id
            && self.pool_id == other.pool_id
            && self.node_id == other.node_id
            && self.name == other.name
            && self.spec == other.spec
            && self.persistent == other.persistent
            && self.state == other.state
            && self.created_by == other.created_by
            && self.requested_by == other.requested_by
            && self.goal_id == other.goal_id
            && self.created_at == other.created_at
            && self.started_at == other.started_at
            && self.suspended_at == other.suspended_at
            && self.destroyed_at == other.destroyed_at
            && self.last_activity_at == other.last_activity_at
    }
}

impl Eq for ComputerRow {}

/// Fields needed to create a computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewComputer {
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Pool the computer belongs to.
    pub pool_id: PoolId,
    /// Optional display name.
    pub name: Option<String>,
    /// What the backend needs to create the computer.
    pub spec: ComputerSpec,
    /// Who created the computer.
    pub created_by: Principal,
    /// The person who requested it when it runs as a minion.
    pub requested_by: Option<UserId>,
}

/// Decision made when recording a computer restart attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// The restart is allowed.
    Allowed {
        /// Restarts recorded in the current hour, including this one.
        count: u32,
    },
    /// The restart is refused because three restarts were already recorded in
    /// the current hour.
    Refused,
}

/// A Postgres-backed repository for computers.
pub struct Computers {
    db: Db,
}

impl Computers {
    /// Creates a computer repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns an audit log backed by the same database.
    #[must_use]
    pub fn audit_log(&self) -> AuditLog {
        AuditLog::new(self.db.clone())
    }

    /// Creates a computer in the `pending` state.
    pub async fn create(&self, new: NewComputer) -> StoreResult<ComputerRow> {
        self.create_inner(new, false, &AuditContext::default())
            .await
    }

    /// Creates a computer and records the request context.
    pub async fn create_audited(
        &self,
        new: NewComputer,
        context: &AuditContext,
    ) -> StoreResult<ComputerRow> {
        self.create_inner(new, false, context).await
    }

    /// Creates a computer owned by the session that requested it.
    pub async fn create_for_session(&self, new: NewComputer) -> StoreResult<ComputerRow> {
        self.create_inner(new, true, &AuditContext::default()).await
    }

    /// Creates a session-owned computer and records the request context.
    pub async fn create_for_session_audited(
        &self,
        new: NewComputer,
        context: &AuditContext,
    ) -> StoreResult<ComputerRow> {
        self.create_inner(new, true, context).await
    }

    async fn create_inner(
        &self,
        new: NewComputer,
        session_owned: bool,
        context: &AuditContext,
    ) -> StoreResult<ComputerRow> {
        let id = ComputerId::new();
        let persistent = matches!(new.spec.retention, Retention::Persistent { .. });
        let detail = computer_created_detail(&new.spec, new.requested_by);
        let mut spec =
            serde_json::to_value(&new.spec).map_err(|err| StoreError::Backend(Box::new(err)))?;
        if session_owned && let Some(object) = spec.as_object_mut() {
            object.insert("session_owned".to_owned(), serde_json::Value::Bool(true));
        }
        let (user_id, service_account_id) = principal_columns(new.created_by);
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO computers
             (id, org_id, project_id, pool_id, name, spec, persistent, state,
              created_by_user_id, created_by_service_account_id, requested_by_user_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9, $10)
             RETURNING id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                       state, state_reason, created_by_user_id, created_by_service_account_id,
                       requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                       0::bigint AS active_compute_ms, 0::bigint AS suspended_ms",
        )
        .bind(id.as_uuid())
        .bind(new.org_id.as_uuid())
        .bind(new.project_id.as_uuid())
        .bind(new.pool_id.as_uuid())
        .bind(&new.name)
        .bind(spec)
        .bind(persistent)
        .bind(user_id)
        .bind(service_account_id)
        .bind(new.requested_by.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let mut audit_context = context.clone();
        audit_context.computer_id = Some(id);
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(new.org_id),
                AuditActor::from_principal(new.created_by),
                AuditAction::ComputerCreated,
                &id.to_string(),
                detail,
                &audit_context,
            )
            .await?;
        tx.commit().await.store()?;
        computer_from_row(&row)
    }

    /// Returns the computer with `id`, if it exists.
    pub async fn get(&self, id: ComputerId) -> StoreResult<Option<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE id = $1"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.as_uuid())
            .fetch_optional(self.db.pool())
            .await
            .store()?;
        row.as_ref().map(computer_from_row).transpose()
    }

    /// Returns whether `id` was created for a session that owns its lifetime.
    pub async fn is_session_owned(&self, id: ComputerId) -> StoreResult<bool> {
        let owned: Option<bool> = sqlx::query_scalar(
            "SELECT COALESCE((spec->>'session_owned')::boolean, false) FROM computers WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(owned.unwrap_or(false))
    }

    /// Lists up to `limit` non-destroyed computers in `project`, newest first.
    pub async fn list_for_project(
        &self,
        project: ProjectId,
        limit: u32,
    ) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE project_id = $1 AND state <> 'destroyed'
             ORDER BY created_at DESC, id DESC
             LIMIT $2"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(project.as_uuid())
            .bind(i64::from(limit))
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists up to `limit` pending computers, oldest first.
    pub async fn list_pending(&self, limit: u32) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE state = 'pending'
             ORDER BY created_at ASC, id ASC
             LIMIT $1"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(i64::from(limit))
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Assigns `node` to a still-pending computer and moves it to `creating`.
    ///
    /// Returns whether a row was updated.
    pub async fn assign_node(&self, id: ComputerId, node: NodeId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET node_id = $2, state = 'creating'
             WHERE id = $1 AND state = 'pending'",
        )
        .bind(id.as_uuid())
        .bind(node.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Applies a state reported by a node.
    ///
    /// Sets `started_at` on the first transition to `running` and
    /// `destroyed_at` when entering `destroyed`. A destroyed computer never
    /// changes state again. Returns whether a row was updated.
    pub async fn set_state(&self, id: ComputerId, state: &ComputerState) -> StoreResult<bool> {
        let state_name = state_as_str(state);
        let reason = state_reason(state);
        let mut tx = self.db.pool().begin().await.store()?;
        let existing = sqlx::query(
            "SELECT org_id, state FROM computers
             WHERE id = $1 FOR UPDATE",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(existing) = existing else {
            return Ok(false);
        };
        let org = OrgId::from_uuid(existing.try_get::<Uuid, _>("org_id").store()?);
        let previous_state: String = existing.try_get("state").store()?;
        let result = sqlx::query(
            "UPDATE computers
             SET state = $2,
                 state_reason = $3,
                 started_at = CASE
                     WHEN $2::text = 'running' THEN COALESCE(started_at, now())
                     ELSE started_at
                 END,
                 suspended_at = CASE
                     WHEN $2::text = 'running' THEN NULL
                     WHEN $2::text = 'suspended' THEN COALESCE(suspended_at, now())
                     ELSE suspended_at
                 END,
                 destroyed_at = CASE
                     WHEN $2::text = 'destroyed' THEN now()
                     ELSE destroyed_at
                 END
             WHERE id = $1 AND state <> 'destroyed'",
        )
        .bind(id.as_uuid())
        .bind(state_name)
        .bind(reason)
        .execute(&mut *tx)
        .await
        .store()?;
        let updated = result.rows_affected() > 0;
        if updated && state_name == "failed" && previous_state != "failed" {
            let context = AuditContext {
                computer_id: Some(id),
                ..AuditContext::default()
            };
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    AuditActor::System,
                    AuditAction::ComputerFailed,
                    &id.to_string(),
                    serde_json::json!({"reason": reason.unwrap_or("")}),
                    &context,
                )
                .await?;
        }
        tx.commit().await.store()?;
        Ok(updated)
    }

    /// Moves a suspended computer to `creating` to mark a resume in progress.
    ///
    /// Returns whether a row was updated, so exactly one caller wins the
    /// compare-and-set.
    pub async fn begin_resume(&self, id: ComputerId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET state = 'creating', state_reason = NULL
             WHERE id = $1 AND state = 'suspended'",
        )
        .bind(id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns a computer whose resume could not be started to `suspended`.
    pub async fn abort_resume(&self, id: ComputerId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET state = 'suspended', state_reason = NULL
             WHERE id = $1 AND state = 'creating'",
        )
        .bind(id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Moves a crashed computer to `creating` to claim its cold restart.
    ///
    /// Returns whether a row was updated, so exactly one caller restarts it.
    pub async fn begin_restart(&self, id: ComputerId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET state = 'creating', state_reason = NULL
             WHERE id = $1 AND state = 'crashed'",
        )
        .bind(id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Returns a computer whose restart could not be started to `crashed`.
    pub async fn abort_restart(&self, id: ComputerId, reason: &str) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET state = 'crashed', state_reason = $2
             WHERE id = $1 AND state = 'creating'",
        )
        .bind(id.as_uuid())
        .bind(reason)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Records a restart attempt for `id` at `now` and applies the hourly limit.
    ///
    /// A rolling window of one hour allows at most three restarts. A missing
    /// window, or one that started more than an hour before `now`, starts a new
    /// window with count 1. Otherwise the count is incremented while below 3.
    pub async fn record_restart(
        &self,
        id: ComputerId,
        now: OffsetDateTime,
    ) -> StoreResult<RestartDecision> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT restart_count, restart_window_started_at
             FROM computers
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let count: i32 = row.try_get("restart_count").store()?;
        let window_started: Option<OffsetDateTime> =
            row.try_get("restart_window_started_at").store()?;
        let hour = time::Duration::hours(1);
        let new_window = match window_started {
            Some(started) => now - started > hour,
            None => true,
        };
        let decision = if new_window {
            sqlx::query(
                "UPDATE computers
                 SET restart_count = 1, restart_window_started_at = $2
                 WHERE id = $1",
            )
            .bind(id.as_uuid())
            .bind(now)
            .execute(&mut *tx)
            .await
            .store()?;
            RestartDecision::Allowed { count: 1 }
        } else if count < 3 {
            let next = count + 1;
            sqlx::query(
                "UPDATE computers
                 SET restart_count = $2
                 WHERE id = $1",
            )
            .bind(id.as_uuid())
            .bind(next)
            .execute(&mut *tx)
            .await
            .store()?;
            RestartDecision::Allowed {
                count: u32::try_from(next).map_err(|error| StoreError::Backend(Box::new(error)))?,
            }
        } else {
            RestartDecision::Refused
        };
        tx.commit().await.store()?;
        Ok(decision)
    }

    /// Lists ephemeral computers that are neither destroyed nor failed, oldest
    /// first.
    pub async fn list_live_ephemeral(&self) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE persistent = false AND state NOT IN ('destroyed', 'failed')
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists running computers on `node`, oldest first.
    pub async fn list_running_on_node(&self, node: NodeId) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE node_id = $1 AND state = 'running'
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(node.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists running computers in `org`, oldest first.
    pub async fn list_running_for_org(&self, org: OrgId) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE org_id = $1 AND state = 'running'
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(org.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists running persistent computers, oldest first.
    pub async fn list_running_persistent(&self) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at,
                    destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE persistent = true AND state = 'running'
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Records activity on a live computer at the current time.
    pub async fn touch_activity(&self, id: ComputerId) -> StoreResult<bool> {
        let result = sqlx::query(
            "UPDATE computers
             SET last_activity_at = now()
             WHERE id = $1 AND state <> 'destroyed'",
        )
        .bind(id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Marks a running computer suspended, sets `suspended_at` and audits it.
    ///
    /// Returns whether the state changed and the audit event was written.
    pub async fn set_suspended(
        &self,
        id: ComputerId,
        detail: serde_json::Value,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT org_id FROM computers
             WHERE id = $1 FOR UPDATE",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(false);
        };
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let updated = sqlx::query(
            "UPDATE computers
             SET state = 'suspended',
                 state_reason = NULL,
                 suspended_at = now()
             WHERE id = $1 AND state IN ('running', 'suspended')",
        )
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if updated.rows_affected() == 0 {
            tx.rollback().await.store()?;
            return Ok(false);
        }
        let context = AuditContext {
            computer_id: Some(id),
            ..AuditContext::default()
        };
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                AuditActor::System,
                AuditAction::ComputerSuspended,
                &id.to_string(),
                detail,
                &context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Lists computers on `node` that are neither destroyed nor failed.
    pub async fn list_live_on_node(&self, node: NodeId) -> StoreResult<Vec<ComputerRow>> {
        let sql = format!(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    requested_by_user_id, goal_id, created_at, started_at, suspended_at, destroyed_at, last_activity_at,
                    {COMPUTER_DURATION_COLUMNS}
             FROM computers
             WHERE node_id = $1 AND state NOT IN ('destroyed', 'failed')
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(node.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists the nodes that hold at least one live computer.
    pub async fn nodes_with_live_computers(&self) -> StoreResult<Vec<NodeId>> {
        let nodes: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT node_id FROM computers
             WHERE node_id IS NOT NULL AND state NOT IN ('destroyed', 'failed')",
        )
        .fetch_all(self.db.pool())
        .await
        .store()?;
        Ok(nodes.into_iter().map(NodeId::from_uuid).collect())
    }

    /// Marks a computer destroyed and records the deletion in one transaction.
    ///
    /// The deletion is recorded even when the node's own report has already
    /// marked the computer destroyed, so callers must call this only after
    /// deciding to destroy a computer that was not yet destroyed.
    pub async fn delete_audited(
        &self,
        id: ComputerId,
        detail: serde_json::Value,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT org_id FROM computers
             WHERE id = $1 FOR UPDATE",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(false);
        };
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        sqlx::query(
            "UPDATE computers
             SET state = 'destroyed', state_reason = NULL,
                 destroyed_at = COALESCE(destroyed_at, now())
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        let mut audit_context = context.clone();
        audit_context.computer_id = Some(id);
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ComputerDeleted,
                &id.to_string(),
                detail,
                &audit_context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Marks live ephemeral computers on `node` as failed because the node
    /// was lost, returning every live computer on the node so callers can end
    /// their sessions.
    ///
    /// Persistent computers keep their state.
    pub async fn mark_node_lost(&self, node: NodeId) -> StoreResult<Vec<ComputerId>> {
        self.mark_node_lost_inner(node, false).await
    }

    /// Marks every live computer on `node` as failed, including persistent
    /// ones, and returns their ids.
    pub async fn mark_node_lost_all(&self, node: NodeId) -> StoreResult<Vec<ComputerId>> {
        self.mark_node_lost_inner(node, true).await
    }

    async fn mark_node_lost_inner(
        &self,
        node: NodeId,
        include_persistent: bool,
    ) -> StoreResult<Vec<ComputerId>> {
        let mut tx = self.db.pool().begin().await.store()?;
        let rows = sqlx::query(
            "SELECT id, org_id, persistent
             FROM computers
             WHERE node_id = $1 AND state NOT IN ('destroyed', 'failed')
             ORDER BY id
             FOR UPDATE",
        )
        .bind(node.as_uuid())
        .fetch_all(&mut *tx)
        .await
        .store()?;
        let mut ids = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = ComputerId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let persistent: bool = row.try_get("persistent").store()?;
            ids.push(id);
            if persistent && !include_persistent {
                continue;
            }
            let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
            sqlx::query(
                "UPDATE computers
                 SET state = 'failed', state_reason = 'node lost'
                 WHERE id = $1",
            )
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            let context = AuditContext {
                computer_id: Some(id),
                ..AuditContext::default()
            };
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    AuditActor::System,
                    AuditAction::ComputerFailed,
                    &id.to_string(),
                    serde_json::json!({"reason": "node lost"}),
                    &context,
                )
                .await?;
        }
        tx.commit().await.store()?;
        Ok(ids)
    }

    /// Returns the org that owns `pool`, when the pool is org-owned.
    pub async fn org_for_pool(&self, pool_id: PoolId) -> StoreResult<Option<OrgId>> {
        let org: Option<Option<Uuid>> =
            sqlx::query_scalar("SELECT org_id FROM pools WHERE id = $1")
                .bind(pool_id.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .store()?;
        Ok(org.flatten().map(OrgId::from_uuid))
    }

    /// Returns the org that owns the pool a node belongs to, when any.
    pub async fn org_for_node(&self, node_id: NodeId) -> StoreResult<Option<OrgId>> {
        let org: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT p.org_id
             FROM nodes n
             JOIN pools p ON p.id = n.pool_id
             WHERE n.id = $1",
        )
        .bind(node_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(org.flatten().map(OrgId::from_uuid))
    }
}

fn computer_created_detail(spec: &ComputerSpec, requested_by: Option<UserId>) -> serde_json::Value {
    let image = match &spec.boot {
        BootSource::Oci { reference, digest } => {
            if digest.is_empty() {
                reference.clone()
            } else {
                format!("{reference}@{digest}")
            }
        }
        BootSource::Snapshot { id } => id.to_string(),
    };
    let lifetime = match spec.retention {
        Retention::Ephemeral { ttl_secs } => {
            serde_json::json!({"persistent": false, "ttl_secs": ttl_secs})
        }
        Retention::Persistent { idle_suspend_secs } => {
            serde_json::json!({"persistent": true, "idle_suspend_secs": idle_suspend_secs})
        }
    };
    let egress_default = match spec.egress.default {
        EgressDefault::Allow => "allow",
        EgressDefault::Deny => "deny",
    };
    let env_names: Vec<&str> = spec.env.keys().map(String::as_str).collect();
    let mut detail = serde_json::json!({
        "image": image,
        "resources": {
            "vcpus": spec.resources.vcpus,
            "memory_mib": spec.resources.memory_mib,
            "disk_gib": spec.resources.disk_gib,
        },
        "lifetime": lifetime,
        "egress_default": egress_default,
        "allow_hosts_count": spec.egress.allow_hosts.len(),
        "deny_hosts_count": spec.egress.deny_hosts.len(),
        "env_names": env_names,
    });
    if let Some(user) = requested_by {
        detail["requested_by"] = serde_json::json!(user.to_string());
    }
    detail
}

fn principal_columns(principal: Principal) -> (Option<Uuid>, Option<Uuid>) {
    match principal {
        Principal::User(id) => (Some(id.as_uuid()), None),
        Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
    }
}

fn state_as_str(state: &ComputerState) -> &'static str {
    match state {
        ComputerState::Pending => "pending",
        ComputerState::Creating => "creating",
        ComputerState::Running => "running",
        ComputerState::Paused => "paused",
        ComputerState::Suspended => "suspended",
        ComputerState::Stopped => "stopped",
        ComputerState::Destroyed => "destroyed",
        ComputerState::Failed { .. } => "failed",
        ComputerState::Crashed { .. } => "crashed",
    }
}

fn state_reason(state: &ComputerState) -> Option<&str> {
    match state {
        ComputerState::Failed { reason } | ComputerState::Crashed { reason } => {
            Some(reason.as_str())
        }
        _ => None,
    }
}

fn state_from_parts(state: &str, reason: Option<String>) -> StoreResult<ComputerState> {
    match state {
        "pending" => Ok(ComputerState::Pending),
        "creating" => Ok(ComputerState::Creating),
        "running" => Ok(ComputerState::Running),
        "paused" => Ok(ComputerState::Paused),
        "suspended" => Ok(ComputerState::Suspended),
        "stopped" => Ok(ComputerState::Stopped),
        "destroyed" => Ok(ComputerState::Destroyed),
        "failed" => Ok(ComputerState::Failed {
            reason: reason.unwrap_or_default(),
        }),
        "crashed" => Ok(ComputerState::Crashed {
            reason: reason.unwrap_or_default(),
        }),
        other => Err(StoreError::Backend(Box::new(UnknownComputerState(
            other.to_owned(),
        )))),
    }
}

fn computer_from_row(row: &PgRow) -> StoreResult<ComputerRow> {
    let spec_value: serde_json::Value = row.try_get("spec").store()?;
    let spec: ComputerSpec =
        serde_json::from_value(spec_value).map_err(|err| StoreError::Backend(Box::new(err)))?;
    let state_name: String = row.try_get("state").store()?;
    let state_reason_value: Option<String> = row.try_get("state_reason").store()?;
    let state = state_from_parts(&state_name, state_reason_value)?;
    let created_by = principal_from_columns(row)?;
    Ok(ComputerRow {
        id: ComputerId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        project_id: ProjectId::from_uuid(row.try_get::<Uuid, _>("project_id").store()?),
        pool_id: PoolId::from_uuid(row.try_get::<Uuid, _>("pool_id").store()?),
        node_id: row
            .try_get::<Option<Uuid>, _>("node_id")
            .store()?
            .map(NodeId::from_uuid),
        name: row.try_get("name").store()?,
        spec,
        persistent: row.try_get("persistent").store()?,
        state,
        created_by,
        requested_by: row
            .try_get::<Option<Uuid>, _>("requested_by_user_id")
            .store()?
            .map(UserId::from_uuid),
        goal_id: row
            .try_get::<Option<Uuid>, _>("goal_id")
            .store()?
            .map(GoalId::from_uuid),
        created_at: row.try_get("created_at").store()?,
        started_at: row.try_get("started_at").store()?,
        suspended_at: row.try_get("suspended_at").store()?,
        destroyed_at: row.try_get("destroyed_at").store()?,
        last_activity_at: row.try_get("last_activity_at").store()?,
        active_compute_ms: row.try_get("active_compute_ms").store()?,
        suspended_ms: row.try_get("suspended_ms").store()?,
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

    use sf_core::compute::{
        Arch, BootSource, EgressDefault, EgressPolicy, IsolationLevel, Resources,
    };
    use sf_core::ids::SnapshotId;

    use super::*;
    use crate::tenancy::Tenancy;
    use crate::testing::{insert_test_node, insert_test_pool, test_db};

    fn test_spec() -> ComputerSpec {
        ComputerSpec {
            boot: BootSource::Oci {
                reference: "ghcr.io/acme/dev".into(),
                digest: "sha256:abc".into(),
            },
            resources: Resources {
                vcpus: 2,
                memory_mib: 1024,
                disk_gib: 10,
            },
            retention: Retention::Ephemeral { ttl_secs: 3600 },
            egress: EgressPolicy {
                default: EgressDefault::Deny,
                allow_hosts: vec!["github.com".into()],
                deny_hosts: vec!["evil.example".into()],
            },
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
            min_isolation: IsolationLevel::MicroVm,
            arch: Some(Arch::X86_64),
            node_selector: BTreeMap::from([("region".into(), "eu-west-1".into())]),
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

    fn new_computer(
        org: OrgId,
        project: ProjectId,
        pool: PoolId,
        user: UserId,
        spec: ComputerSpec,
    ) -> NewComputer {
        NewComputer {
            org_id: org,
            project_id: project,
            pool_id: pool,
            name: Some("dev".into()),
            spec,
            created_by: Principal::User(user),
            requested_by: None,
        }
    }

    async fn create_computer(
        computers: &Computers,
        org: OrgId,
        project: ProjectId,
        pool: PoolId,
        user: UserId,
    ) -> ComputerRow {
        computers
            .create(new_computer(org, project, pool, user, test_spec()))
            .await
            .expect("creates computer")
    }

    async fn set_created_at(db: &Db, id: ComputerId, at: OffsetDateTime) {
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(db.pool())
            .await
            .expect("sets created_at");
    }

    #[tokio::test]
    async fn create_and_get_round_trip_spec_and_principal() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());

        let spec = test_spec();
        let row = computers
            .create(new_computer(org, project, pool, user, spec.clone()))
            .await
            .expect("creates computer");
        assert_eq!(row.org_id, org);
        assert_eq!(row.project_id, project);
        assert_eq!(row.pool_id, pool);
        assert_eq!(row.node_id, None);
        assert_eq!(row.name.as_deref(), Some("dev"));
        assert_eq!(row.spec, spec);
        assert!(!row.persistent);
        assert_eq!(row.state, ComputerState::Pending);
        assert_eq!(row.created_by, Principal::User(user));
        assert_eq!(row.started_at, None);
        assert_eq!(row.destroyed_at, None);

        assert_eq!(
            computers.get(row.id).await.expect("gets computer"),
            Some(row)
        );
        assert_eq!(
            computers
                .get(ComputerId::new())
                .await
                .expect("gets missing computer"),
            None
        );

        let mut persistent_spec = test_spec();
        persistent_spec.boot = BootSource::Snapshot {
            id: SnapshotId::new(),
        };
        persistent_spec.retention = Retention::Persistent {
            idle_suspend_secs: 600,
        };
        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(org.as_uuid())
            .bind("bot")
            .execute(db.pool())
            .await
            .expect("inserts service account");
        let persistent = computers
            .create(NewComputer {
                org_id: org,
                project_id: project,
                pool_id: pool,
                name: None,
                spec: persistent_spec.clone(),
                created_by: Principal::ServiceAccount(service_account),
                requested_by: None,
            })
            .await
            .expect("creates persistent computer");
        assert!(persistent.persistent);
        assert_eq!(persistent.spec, persistent_spec);
        assert_eq!(
            persistent.created_by,
            Principal::ServiceAccount(service_account)
        );
        assert_eq!(persistent.name, None);
        assert_eq!(
            computers.get(persistent.id).await.expect("gets persistent"),
            Some(persistent)
        );
    }

    #[tokio::test]
    async fn list_for_project_is_newest_first_excludes_destroyed_and_honours_limit() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let other_project = Tenancy::new(db.clone())
            .create_project(org, "other", "Other")
            .await
            .expect("creates other project")
            .id;
        let computers = Computers::new(db.clone());

        let first = create_computer(&computers, org, project, pool, user).await;
        let second = create_computer(&computers, org, project, pool, user).await;
        let third = create_computer(&computers, org, project, pool, user).await;
        let _other = create_computer(&computers, org, other_project, pool, user).await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&db, first.id, base).await;
        set_created_at(&db, second.id, base + time::Duration::seconds(10)).await;
        set_created_at(&db, third.id, base + time::Duration::seconds(20)).await;
        assert!(
            computers
                .set_state(second.id, &ComputerState::Destroyed)
                .await
                .expect("destroys second")
        );

        let listed = computers
            .list_for_project(project, 10)
            .await
            .expect("lists project computers");
        assert_eq!(
            listed.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![third.id, first.id]
        );
        let limited = computers
            .list_for_project(project, 1)
            .await
            .expect("lists limited");
        assert_eq!(
            limited.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![third.id]
        );
    }

    #[tokio::test]
    async fn list_pending_is_oldest_first_and_honours_limit() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());

        let first = create_computer(&computers, org, project, pool, user).await;
        let second = create_computer(&computers, org, project, pool, user).await;
        let third = create_computer(&computers, org, project, pool, user).await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&db, first.id, base).await;
        set_created_at(&db, second.id, base + time::Duration::seconds(10)).await;
        set_created_at(&db, third.id, base + time::Duration::seconds(20)).await;
        assert!(
            computers
                .assign_node(second.id, node)
                .await
                .expect("assigns node")
        );

        let listed = computers.list_pending(10).await.expect("lists pending");
        assert_eq!(
            listed.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![first.id, third.id]
        );
        let limited = computers.list_pending(1).await.expect("lists limited");
        assert_eq!(
            limited.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![first.id]
        );
    }

    #[tokio::test]
    async fn assign_node_succeeds_once_and_fails_the_second_time() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let first_node = insert_test_node(&db, pool).await;
        let second_node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;

        assert!(
            computers
                .assign_node(computer.id, first_node)
                .await
                .expect("assigns first node")
        );
        let assigned = computers
            .get(computer.id)
            .await
            .expect("gets assigned")
            .expect("computer exists");
        assert_eq!(assigned.node_id, Some(first_node));
        assert_eq!(assigned.state, ComputerState::Creating);

        assert!(
            !computers
                .assign_node(computer.id, second_node)
                .await
                .expect("rejects second node")
        );
        let unchanged = computers
            .get(computer.id)
            .await
            .expect("gets unchanged")
            .expect("computer exists");
        assert_eq!(unchanged.node_id, Some(first_node));
        assert!(
            !computers
                .assign_node(ComputerId::new(), second_node)
                .await
                .expect("missing computer is false")
        );
    }

    #[tokio::test]
    async fn concurrent_assign_node_only_one_wins() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let first_node = insert_test_node(&db, pool).await;
        let second_node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;

        let first_handle = Computers::new(db.clone());
        let second_handle = Computers::new(db.clone());
        let (first_result, second_result) = tokio::join!(
            first_handle.assign_node(computer.id, first_node),
            second_handle.assign_node(computer.id, second_node),
        );
        let first_won = first_result.expect("first assign succeeds");
        let second_won = second_result.expect("second assign completes");
        assert_ne!(first_won, second_won);

        let winner = if first_won { first_node } else { second_node };
        let stored = computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(stored.node_id, Some(winner));
        assert_eq!(stored.state, ComputerState::Creating);
    }

    #[tokio::test]
    async fn set_state_sets_timestamps_once_and_destroyed_ignores_later_states() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;

        assert!(
            computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        let running = computers
            .get(computer.id)
            .await
            .expect("gets running")
            .expect("computer exists");
        let first_started = running.started_at.expect("started_at is set");
        assert_eq!(running.state, ComputerState::Running);
        assert_eq!(running.destroyed_at, None);

        let earlier = first_started - time::Duration::seconds(60);
        sqlx::query("UPDATE computers SET started_at = $2 WHERE id = $1")
            .bind(computer.id.as_uuid())
            .bind(earlier)
            .execute(db.pool())
            .await
            .expect("sets earlier started_at");
        assert!(
            computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running again")
        );
        let still_running = computers
            .get(computer.id)
            .await
            .expect("gets running")
            .expect("computer exists");
        assert_eq!(still_running.started_at, Some(earlier));

        assert!(
            computers
                .set_state(computer.id, &ComputerState::Destroyed)
                .await
                .expect("destroys")
        );
        let destroyed = computers
            .get(computer.id)
            .await
            .expect("gets destroyed")
            .expect("computer exists");
        assert_eq!(destroyed.state, ComputerState::Destroyed);
        assert!(destroyed.destroyed_at.is_some());

        assert!(
            !computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("ignores running after destroy")
        );
        assert!(
            !computers
                .set_state(
                    computer.id,
                    &ComputerState::Failed {
                        reason: "late".into()
                    }
                )
                .await
                .expect("ignores failed after destroy")
        );
        assert_eq!(
            computers
                .get(computer.id)
                .await
                .expect("gets destroyed")
                .expect("computer exists"),
            destroyed
        );
        assert!(
            !computers
                .set_state(ComputerId::new(), &ComputerState::Running)
                .await
                .expect("missing computer is false")
        );
    }

    #[tokio::test]
    async fn failed_reason_round_trips() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;

        assert!(
            computers
                .set_state(
                    computer.id,
                    &ComputerState::Failed {
                        reason: "out of memory".into()
                    }
                )
                .await
                .expect("sets failed")
        );
        let failed = computers
            .get(computer.id)
            .await
            .expect("gets failed")
            .expect("computer exists");
        assert_eq!(
            failed.state,
            ComputerState::Failed {
                reason: "out of memory".into()
            }
        );
        assert_eq!(failed.destroyed_at, None);
    }

    #[test]
    fn computer_report_round_trips_crashed_state() {
        let report = sf_proto::node::ComputerReport {
            computer_id: ComputerId::new(),
            state: ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".into(),
            },
        };
        let json = serde_json::to_value(&report).expect("serializes");
        assert_eq!(json["state"], "crashed");
        assert_eq!(json["reason"], "firecracker exited unexpectedly");
        let back: sf_proto::node::ComputerReport =
            serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, report);
    }

    #[tokio::test]
    async fn crashed_reason_round_trips() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;

        assert!(
            computers
                .set_state(
                    computer.id,
                    &ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".into()
                    }
                )
                .await
                .expect("sets crashed")
        );
        let crashed = computers
            .get(computer.id)
            .await
            .expect("gets crashed")
            .expect("computer exists");
        assert_eq!(
            crashed.state,
            ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".into()
            }
        );
        assert_eq!(crashed.destroyed_at, None);
    }

    #[tokio::test]
    async fn record_restart_allows_three_in_a_rolling_hour() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);

        assert_eq!(
            computers
                .record_restart(computer.id, base)
                .await
                .expect("records first restart"),
            RestartDecision::Allowed { count: 1 }
        );
        assert_eq!(
            computers
                .record_restart(computer.id, base + time::Duration::minutes(10))
                .await
                .expect("records second restart"),
            RestartDecision::Allowed { count: 2 }
        );
        assert_eq!(
            computers
                .record_restart(computer.id, base + time::Duration::minutes(20))
                .await
                .expect("records third restart"),
            RestartDecision::Allowed { count: 3 }
        );
        assert_eq!(
            computers
                .record_restart(computer.id, base + time::Duration::minutes(30))
                .await
                .expect("refuses fourth restart"),
            RestartDecision::Refused
        );
        assert_eq!(
            computers
                .record_restart(computer.id, base + time::Duration::minutes(60))
                .await
                .expect("keeps window at exactly an hour"),
            RestartDecision::Refused
        );
        let restart_at = base + time::Duration::minutes(61);
        assert_eq!(
            computers
                .record_restart(computer.id, restart_at)
                .await
                .expect("starts new window after an hour"),
            RestartDecision::Allowed { count: 1 }
        );
        let row = sqlx::query(
            "SELECT restart_count, restart_window_started_at
             FROM computers
             WHERE id = $1",
        )
        .bind(computer.id.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("reads restart counters");
        assert_eq!(row.get::<i32, _>("restart_count"), 1);
        assert_eq!(
            row.get::<Option<OffsetDateTime>, _>("restart_window_started_at"),
            Some(restart_at)
        );
    }

    #[tokio::test]
    async fn concurrent_record_restart_allows_exactly_three() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);

        let handles: Vec<_> = (0..20)
            .map(|_| {
                let computers = Computers::new(db.clone());
                let computer_id = computer.id;
                tokio::spawn(async move { computers.record_restart(computer_id, now).await })
            })
            .collect();
        let mut decisions = Vec::with_capacity(handles.len());
        for handle in handles {
            decisions.push(
                handle
                    .await
                    .expect("task joins")
                    .expect("records restart attempt"),
            );
        }
        let mut allowed_counts: Vec<u32> = decisions
            .iter()
            .filter_map(|decision| match decision {
                RestartDecision::Allowed { count } => Some(*count),
                RestartDecision::Refused => None,
            })
            .collect();
        let refused = decisions
            .iter()
            .filter(|decision| matches!(decision, RestartDecision::Refused))
            .count();
        allowed_counts.sort_unstable();
        assert_eq!(allowed_counts, vec![1, 2, 3]);
        assert_eq!(refused, 17);
    }

    #[tokio::test]
    async fn list_live_on_node_excludes_destroyed_and_failed() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let node = insert_test_node(&db, pool).await;
        let other_node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());

        let live = create_computer(&computers, org, project, pool, user).await;
        let failed = create_computer(&computers, org, project, pool, user).await;
        let destroyed = create_computer(&computers, org, project, pool, user).await;
        let elsewhere = create_computer(&computers, org, project, pool, user).await;
        for computer in [live.id, failed.id, destroyed.id, elsewhere.id] {
            assert!(
                computers
                    .assign_node(
                        computer,
                        if computer == elsewhere.id {
                            other_node
                        } else {
                            node
                        }
                    )
                    .await
                    .expect("assigns node")
            );
        }
        computers
            .set_state(live.id, &ComputerState::Running)
            .await
            .expect("sets live running");
        computers
            .set_state(
                failed.id,
                &ComputerState::Failed {
                    reason: "boom".into(),
                },
            )
            .await
            .expect("sets failed");
        computers
            .set_state(destroyed.id, &ComputerState::Destroyed)
            .await
            .expect("destroys");

        let listed = computers.list_live_on_node(node).await.expect("lists live");
        assert_eq!(
            listed.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![live.id]
        );
    }

    #[tokio::test]
    async fn mark_node_lost_only_touches_live_computers_on_that_node() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let node = insert_test_node(&db, pool).await;
        let other_node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());

        let pending = create_computer(&computers, org, project, pool, user).await;
        let running = create_computer(&computers, org, project, pool, user).await;
        let failed = create_computer(&computers, org, project, pool, user).await;
        let destroyed = create_computer(&computers, org, project, pool, user).await;
        let elsewhere = create_computer(&computers, org, project, pool, user).await;

        for computer in [pending.id, running.id, failed.id, destroyed.id] {
            assert!(
                computers
                    .assign_node(computer, node)
                    .await
                    .expect("assigns node")
            );
        }
        assert!(
            computers
                .assign_node(elsewhere.id, other_node)
                .await
                .expect("assigns other node")
        );
        computers
            .set_state(running.id, &ComputerState::Running)
            .await
            .expect("sets running");
        computers
            .set_state(
                failed.id,
                &ComputerState::Failed {
                    reason: "old reason".into(),
                },
            )
            .await
            .expect("sets failed");
        computers
            .set_state(destroyed.id, &ComputerState::Destroyed)
            .await
            .expect("destroys");
        let running_before = computers
            .get(running.id)
            .await
            .expect("gets running")
            .expect("computer exists");
        let destroyed_before = computers
            .get(destroyed.id)
            .await
            .expect("gets destroyed")
            .expect("computer exists");

        let mut lost = computers
            .mark_node_lost(node)
            .await
            .expect("marks node lost");
        lost.sort();
        let mut expected = vec![pending.id, running.id];
        expected.sort();
        assert_eq!(lost, expected);

        for id in [pending.id, running.id] {
            let row = computers
                .get(id)
                .await
                .expect("gets lost computer")
                .expect("computer exists");
            assert_eq!(
                row.state,
                ComputerState::Failed {
                    reason: "node lost".into()
                }
            );
            assert_eq!(row.node_id, Some(node));
            assert_eq!(row.destroyed_at, None);
        }
        let running_after = computers
            .get(running.id)
            .await
            .expect("gets running")
            .expect("computer exists");
        assert_eq!(running_after.started_at, running_before.started_at);
        assert_eq!(running_after.spec, running_before.spec);

        let failed_after = computers
            .get(failed.id)
            .await
            .expect("gets failed")
            .expect("computer exists");
        assert_eq!(
            failed_after.state,
            ComputerState::Failed {
                reason: "old reason".into()
            }
        );
        assert_eq!(
            computers
                .get(destroyed.id)
                .await
                .expect("gets destroyed")
                .expect("computer exists"),
            destroyed_before
        );
        let elsewhere_after = computers
            .get(elsewhere.id)
            .await
            .expect("gets elsewhere")
            .expect("computer exists");
        assert_eq!(elsewhere_after.state, ComputerState::Creating);
    }

    #[tokio::test]
    async fn mark_node_lost_spares_persistent_until_all_are_failed() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let node = insert_test_node(&db, pool).await;
        let computers = Computers::new(db.clone());
        let mut persistent_spec = test_spec();
        persistent_spec.retention = Retention::Persistent {
            idle_suspend_secs: 60,
        };

        let ephemeral = create_computer(&computers, org, project, pool, user).await;
        let running = computers
            .create(new_computer(
                org,
                project,
                pool,
                user,
                persistent_spec.clone(),
            ))
            .await
            .expect("creates running persistent");
        let suspended = computers
            .create(new_computer(
                org,
                project,
                pool,
                user,
                persistent_spec.clone(),
            ))
            .await
            .expect("creates suspended persistent");
        let stopped = computers
            .create(new_computer(org, project, pool, user, persistent_spec))
            .await
            .expect("creates stopped persistent");
        for id in [ephemeral.id, running.id, suspended.id, stopped.id] {
            assert!(computers.assign_node(id, node).await.expect("assigns node"));
        }
        for (id, state) in [
            (ephemeral.id, ComputerState::Running),
            (running.id, ComputerState::Running),
            (suspended.id, ComputerState::Suspended),
            (stopped.id, ComputerState::Stopped),
        ] {
            assert!(computers.set_state(id, &state).await.expect("sets state"));
        }

        let mut live = computers.mark_node_lost(node).await.expect("marks lost");
        live.sort();
        let mut expected = vec![ephemeral.id, running.id, suspended.id, stopped.id];
        expected.sort();
        assert_eq!(live, expected);

        let ephemeral_after = computers
            .get(ephemeral.id)
            .await
            .expect("gets ephemeral")
            .expect("computer exists");
        assert_eq!(
            ephemeral_after.state,
            ComputerState::Failed {
                reason: "node lost".into()
            }
        );
        for (id, state) in [
            (running.id, ComputerState::Running),
            (suspended.id, ComputerState::Suspended),
            (stopped.id, ComputerState::Stopped),
        ] {
            let row = computers
                .get(id)
                .await
                .expect("gets persistent")
                .expect("computer exists");
            assert_eq!(row.state, state);
        }

        let failed = computers
            .mark_node_lost_all(node)
            .await
            .expect("marks all lost");
        let mut failed_sorted = failed.clone();
        failed_sorted.sort();
        let mut expected_persistent = vec![running.id, suspended.id, stopped.id];
        expected_persistent.sort();
        assert_eq!(failed_sorted, expected_persistent);
        for id in [running.id, suspended.id, stopped.id] {
            let row = computers
                .get(id)
                .await
                .expect("gets persistent")
                .expect("computer exists");
            assert_eq!(
                row.state,
                ComputerState::Failed {
                    reason: "node lost".into()
                }
            );
            assert_eq!(row.destroyed_at, None);
        }
    }

    #[test]
    fn unknown_state_value_is_a_backend_error() {
        assert!(matches!(
            state_from_parts("unknown", None),
            Err(StoreError::Backend(_))
        ));
    }

    fn base_time() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000)
    }

    fn at(base: OffsetDateTime, seconds: i64) -> OffsetDateTime {
        base + time::Duration::seconds(seconds)
    }

    async fn period_ids(db: &Db, computer: ComputerId) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT id FROM computer_state_periods
             WHERE computer_id = $1
             ORDER BY id",
        )
        .bind(computer.as_uuid())
        .fetch_all(db.pool())
        .await
        .expect("lists period ids")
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

    async fn period_states(db: &Db, computer: ComputerId) -> Vec<(String, Option<OffsetDateTime>)> {
        sqlx::query_as(
            "SELECT state, ended_at
             FROM computer_state_periods
             WHERE computer_id = $1
             ORDER BY id",
        )
        .bind(computer.as_uuid())
        .fetch_all(db.pool())
        .await
        .expect("lists period states")
    }

    async fn assert_single_closed_running_period(db: &Db, computer: ComputerId) {
        let periods = period_states(db, computer).await;
        assert_eq!(periods.len(), 1);
        assert_eq!(periods[0].0, "running");
        assert!(periods[0].1.is_some());
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM computer_state_periods
             WHERE computer_id = $1 AND ended_at IS NULL",
        )
        .bind(computer.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("counts open periods");
        assert_eq!(open, 0);
    }

    #[tokio::test]
    async fn state_periods_sum_exact_active_and_suspended_time() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let base = base_time();
        let computer = create_computer(&computers, org, project, pool, user).await;
        set_created_at(&db, computer.id, base).await;

        for state in [
            ComputerState::Running,
            ComputerState::Running,
            ComputerState::Suspended,
            ComputerState::Running,
            ComputerState::Destroyed,
        ] {
            assert!(
                computers
                    .set_state(computer.id, &state)
                    .await
                    .expect("sets state")
            );
        }

        let states = period_states(&db, computer.id).await;
        assert_eq!(
            states
                .iter()
                .map(|(state, _)| state.as_str())
                .collect::<Vec<_>>(),
            vec!["running", "suspended", "running"]
        );
        let ids = period_ids(&db, computer.id).await;
        assert_eq!(ids.len(), 3, "repeating a state adds no period");
        set_period_window(&db, ids[0], base, Some(at(base, 10))).await;
        set_period_window(&db, ids[1], at(base, 10), Some(at(base, 25))).await;
        set_period_window(&db, ids[2], at(base, 25), Some(at(base, 45))).await;

        let row = computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.active_compute_ms, Some(30_000));
        assert_eq!(row.suspended_ms, Some(15_000));
        assert!(states.iter().all(|(_, ended_at)| ended_at.is_some()));
    }

    #[tokio::test]
    async fn suspended_computer_keeps_active_time_frozen() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let base = base_time();
        let computer = create_computer(&computers, org, project, pool, user).await;
        set_created_at(&db, computer.id, base).await;

        for state in [
            ComputerState::Running,
            ComputerState::Suspended,
            ComputerState::Suspended,
        ] {
            assert!(
                computers
                    .set_state(computer.id, &state)
                    .await
                    .expect("sets state")
            );
        }
        let ids = period_ids(&db, computer.id).await;
        assert_eq!(ids.len(), 2, "repeating suspended adds no period");
        set_period_window(&db, ids[0], base, Some(at(base, 10))).await;
        set_period_window(&db, ids[1], at(base, 10), None).await;

        let row = computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.active_compute_ms, Some(10_000));
        assert!(row.suspended_ms.expect("suspended time") >= 10_000);

        let listed = computers
            .list_for_project(project, 10)
            .await
            .expect("lists computers");
        let found = listed
            .iter()
            .find(|candidate| candidate.id == computer.id)
            .expect("computer is listed");
        assert_eq!(found.active_compute_ms, Some(10_000));
        assert!(found.suspended_ms.expect("suspended time") >= 10_000);
    }

    #[tokio::test]
    async fn begin_resume_and_abort_resume_count_suspended_apart_from_gap() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let base = base_time();
        let computer = create_computer(&computers, org, project, pool, user).await;
        set_created_at(&db, computer.id, base).await;

        computers
            .set_state(computer.id, &ComputerState::Running)
            .await
            .expect("sets running");
        computers
            .set_state(computer.id, &ComputerState::Suspended)
            .await
            .expect("sets suspended");
        assert!(
            computers
                .begin_resume(computer.id)
                .await
                .expect("begins resume")
        );
        assert!(
            computers
                .abort_resume(computer.id)
                .await
                .expect("aborts resume")
        );

        let states = period_states(&db, computer.id).await;
        assert_eq!(
            states
                .iter()
                .map(|(state, _)| state.as_str())
                .collect::<Vec<_>>(),
            vec!["running", "suspended", "suspended"]
        );
        let ids = period_ids(&db, computer.id).await;
        set_period_window(&db, ids[0], base, Some(at(base, 10))).await;
        set_period_window(&db, ids[1], at(base, 10), Some(at(base, 20))).await;
        set_period_window(&db, ids[2], at(base, 25), Some(at(base, 40))).await;

        let row = computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.active_compute_ms, Some(10_000));
        assert_eq!(row.suspended_ms, Some(25_000));
    }

    #[tokio::test]
    async fn crash_node_lost_and_delete_close_the_open_period() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());

        let crashed = create_computer(&computers, org, project, pool, user).await;
        computers
            .set_state(crashed.id, &ComputerState::Running)
            .await
            .expect("sets crashed running");
        computers
            .set_state(
                crashed.id,
                &ComputerState::Crashed {
                    reason: "boom".into(),
                },
            )
            .await
            .expect("crashes");
        assert_single_closed_running_period(&db, crashed.id).await;

        let node = insert_test_node(&db, pool).await;
        let lost = create_computer(&computers, org, project, pool, user).await;
        assert!(
            computers
                .assign_node(lost.id, node)
                .await
                .expect("assigns node")
        );
        computers
            .set_state(lost.id, &ComputerState::Running)
            .await
            .expect("sets lost running");
        let lost_ids = computers.mark_node_lost(node).await.expect("marks lost");
        assert_eq!(lost_ids, vec![lost.id]);
        assert_single_closed_running_period(&db, lost.id).await;

        let deleted = create_computer(&computers, org, project, pool, user).await;
        computers
            .set_state(deleted.id, &ComputerState::Running)
            .await
            .expect("sets deleted running");
        assert!(
            computers
                .delete_audited(
                    deleted.id,
                    serde_json::json!({"reason": "test"}),
                    AuditActor::System,
                    &AuditContext::default(),
                )
                .await
                .expect("deletes")
        );
        assert_single_closed_running_period(&db, deleted.id).await;
    }

    #[tokio::test]
    async fn pre_recording_computer_reports_null_durations() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let base = base_time();

        let fresh = create_computer(&computers, org, project, pool, user).await;
        assert_eq!(fresh.active_compute_ms, Some(0));
        assert_eq!(fresh.suspended_ms, Some(0));

        let legacy = create_computer(&computers, org, project, pool, user).await;
        set_created_at(&db, legacy.id, base).await;
        sqlx::query("UPDATE computers SET started_at = $2 WHERE id = $1")
            .bind(legacy.id.as_uuid())
            .bind(base)
            .execute(db.pool())
            .await
            .expect("sets legacy started_at");
        assert!(
            computers
                .set_state(legacy.id, &ComputerState::Destroyed)
                .await
                .expect("destroys legacy")
        );
        let row = computers
            .get(legacy.id)
            .await
            .expect("gets legacy")
            .expect("legacy exists");
        assert_eq!(row.active_compute_ms, None);
        assert_eq!(row.suspended_ms, None);
        assert!(period_ids(&db, legacy.id).await.is_empty());
    }

    #[tokio::test]
    async fn unique_open_period_is_enforced() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let computers = Computers::new(db.clone());
        let computer = create_computer(&computers, org, project, pool, user).await;
        computers
            .set_state(computer.id, &ComputerState::Running)
            .await
            .expect("sets running");

        let duplicate = sqlx::query(
            "INSERT INTO computer_state_periods (computer_id, state, started_at)
             VALUES ($1, 'running', now())",
        )
        .bind(computer.id.as_uuid())
        .execute(db.pool())
        .await;
        assert!(duplicate.is_err(), "second open period is rejected");
        assert_eq!(period_ids(&db, computer.id).await.len(), 1);
    }
}
