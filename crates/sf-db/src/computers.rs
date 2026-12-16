//! Postgres-backed computer repository.

use sf_core::{
    authz::Principal,
    compute::{ComputerSpec, ComputerState, Retention},
    ids::{ComputerId, NodeId, OrgId, PoolId, ProjectId, ServiceAccountId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::{Row, postgres::PgRow};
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

#[derive(Debug, thiserror::Error)]
#[error("unknown computer state: {0}")]
struct UnknownComputerState(String);

#[derive(Debug, thiserror::Error)]
#[error("row has an invalid created_by principal")]
struct InvalidPrincipal;

/// A computer row.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// When the computer first reached `running`.
    pub started_at: Option<OffsetDateTime>,
    /// When the computer was destroyed.
    pub destroyed_at: Option<OffsetDateTime>,
}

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

    /// Creates a computer in the `pending` state.
    pub async fn create(&self, new: NewComputer) -> StoreResult<ComputerRow> {
        self.create_inner(new, false).await
    }

    /// Creates a computer owned by the session that requested it.
    pub async fn create_for_session(&self, new: NewComputer) -> StoreResult<ComputerRow> {
        self.create_inner(new, true).await
    }

    async fn create_inner(
        &self,
        new: NewComputer,
        session_owned: bool,
    ) -> StoreResult<ComputerRow> {
        let id = ComputerId::new();
        let persistent = matches!(new.spec.retention, Retention::Persistent { .. });
        let mut spec =
            serde_json::to_value(&new.spec).map_err(|err| StoreError::Backend(Box::new(err)))?;
        if session_owned && let Some(object) = spec.as_object_mut() {
            object.insert("session_owned".to_owned(), serde_json::Value::Bool(true));
        }
        let (user_id, service_account_id) = principal_columns(new.created_by);
        let row = sqlx::query(
            "INSERT INTO computers
             (id, org_id, project_id, pool_id, name, spec, persistent, state,
              created_by_user_id, created_by_service_account_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9)
             RETURNING id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                       state, state_reason, created_by_user_id, created_by_service_account_id,
                       created_at, started_at, destroyed_at",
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
        .fetch_one(self.db.pool())
        .await
        .store()?;
        computer_from_row(&row)
    }

    /// Returns the computer with `id`, if it exists.
    pub async fn get(&self, id: ComputerId) -> StoreResult<Option<ComputerRow>> {
        let row = sqlx::query(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    created_at, started_at, destroyed_at
             FROM computers
             WHERE id = $1",
        )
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
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    created_at, started_at, destroyed_at
             FROM computers
             WHERE project_id = $1 AND state <> 'destroyed'
             ORDER BY created_at DESC, id DESC
             LIMIT $2",
        )
        .bind(project.as_uuid())
        .bind(i64::from(limit))
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists up to `limit` pending computers, oldest first.
    pub async fn list_pending(&self, limit: u32) -> StoreResult<Vec<ComputerRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    created_at, started_at, destroyed_at
             FROM computers
             WHERE state = 'pending'
             ORDER BY created_at ASC, id ASC
             LIMIT $1",
        )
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
        let result = sqlx::query(
            "UPDATE computers
             SET state = $2,
                 state_reason = $3,
                 started_at = CASE
                     WHEN $2::text = 'running' THEN COALESCE(started_at, now())
                     ELSE started_at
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
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(result.rows_affected() > 0)
    }

    /// Lists ephemeral computers that are neither destroyed nor failed, oldest
    /// first.
    pub async fn list_live_ephemeral(&self) -> StoreResult<Vec<ComputerRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    created_at, started_at, destroyed_at
             FROM computers
             WHERE persistent = false AND state NOT IN ('destroyed', 'failed')
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Lists computers on `node` that are neither destroyed nor failed.
    pub async fn list_live_on_node(&self, node: NodeId) -> StoreResult<Vec<ComputerRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, pool_id, node_id, name, spec, persistent,
                    state, state_reason, created_by_user_id, created_by_service_account_id,
                    created_at, started_at, destroyed_at
             FROM computers
             WHERE node_id = $1 AND state NOT IN ('destroyed', 'failed')
             ORDER BY created_at ASC, id ASC",
        )
        .bind(node.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(computer_from_row).collect()
    }

    /// Marks every live computer on `node` as failed because the node was
    /// lost, returning their ids.
    pub async fn mark_node_lost(&self, node: NodeId) -> StoreResult<Vec<ComputerId>> {
        let rows = sqlx::query(
            "UPDATE computers
             SET state = 'failed', state_reason = 'node lost'
             WHERE node_id = $1 AND state NOT IN ('destroyed', 'failed')
             RETURNING id",
        )
        .bind(node.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| Ok(ComputerId::from_uuid(row.try_get::<Uuid, _>("id").store()?)))
            .collect()
    }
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
    }
}

fn state_reason(state: &ComputerState) -> Option<&str> {
    match state {
        ComputerState::Failed { reason } => Some(reason.as_str()),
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
        created_at: row.try_get("created_at").store()?,
        started_at: row.try_get("started_at").store()?,
        destroyed_at: row.try_get("destroyed_at").store()?,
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

    #[test]
    fn unknown_state_value_is_a_backend_error() {
        assert!(matches!(
            state_from_parts("unknown", None),
            Err(StoreError::Backend(_))
        ));
    }
}
