//! Postgres-backed minions: non-human org identities backed by service accounts.

use std::{fmt, str::FromStr};

use serde_json::{Map, Value, json};
use sf_core::{
    authz::{BuiltinRole, Principal},
    compute::EgressPolicy,
    ids::{OrgId, ServiceAccountId, TeamId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
    tenancy::role_from_str,
};

const MAX_NAME_CHARS: usize = 64;
const MAX_INSTRUCTIONS_CHARS: usize = 20_000;
const MAX_EDITORS: usize = 50;
const MAX_MINIONS: usize = 500;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// Errors from minion operations.
#[derive(Debug, thiserror::Error)]
pub enum MinionError {
    /// The minion or a referenced subject does not exist in the org.
    #[error("not found")]
    NotFound,
    /// The action conflicts with current state.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The request is invalid.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for MinionError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Store(other),
        }
    }
}

/// A minion identifier with the `mnn_` string prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MinionId(Uuid);

impl MinionId {
    /// Prefix used in the string form.
    pub const PREFIX: &'static str = "mnn";

    /// Generates a new time-ordered minion id.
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

impl Default for MinionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MinionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}_{}", Self::PREFIX, self.0.simple())
    }
}

impl FromStr for MinionId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let rest = value
            .strip_prefix("mnn_")
            .ok_or_else(|| format!("invalid minion id: {value}"))?;
        Uuid::try_parse(rest)
            .map(Self)
            .map_err(|_| format!("invalid minion id: {value}"))
    }
}

/// Optional computer defaults stored on a minion.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MinionComputer {
    /// Default OCI image reference.
    pub image: Option<String>,
    /// Default resource fields.
    pub resources: Option<MinionResources>,
    /// Default outbound network policy.
    pub egress: Option<EgressPolicy>,
}

impl MinionComputer {
    /// Converts these computer defaults to their stored JSON form.
    pub fn to_json(&self) -> Result<Value, MinionError> {
        let mut object = Map::new();
        if let Some(image) = &self.image {
            object.insert("image".to_owned(), json!(image));
        }
        if let Some(resources) = &self.resources {
            let mut fields = Map::new();
            if let Some(vcpus) = resources.vcpus {
                fields.insert("vcpus".to_owned(), json!(vcpus));
            }
            if let Some(memory_mib) = resources.memory_mib {
                fields.insert("memory_mib".to_owned(), json!(memory_mib));
            }
            if let Some(disk_gib) = resources.disk_gib {
                fields.insert("disk_gib".to_owned(), json!(disk_gib));
            }
            object.insert("resources".to_owned(), Value::Object(fields));
        }
        if let Some(egress) = &self.egress {
            let value = serde_json::to_value(egress)
                .map_err(|error| MinionError::Store(StoreError::Backend(Box::new(error))))?;
            object.insert("egress".to_owned(), value);
        }
        Ok(Value::Object(object))
    }

    /// Parses computer defaults from stored JSON.
    pub fn from_json(value: &Value) -> Result<Self, MinionError> {
        let Some(object) = value.as_object() else {
            return Err(MinionError::BadRequest(
                "computer defaults must be an object".to_owned(),
            ));
        };
        let image = match object.get("image") {
            None | Some(Value::Null) => None,
            Some(Value::String(image)) => Some(image.clone()),
            Some(_) => {
                return Err(MinionError::BadRequest("image must be a string".to_owned()));
            }
        };
        let resources = match object.get("resources") {
            None | Some(Value::Null) => None,
            Some(Value::Object(fields)) => Some(MinionResources {
                vcpus: json_optional_i64(fields.get("vcpus"), "vcpus")?,
                memory_mib: json_optional_i64(fields.get("memory_mib"), "memory_mib")?,
                disk_gib: json_optional_i64(fields.get("disk_gib"), "disk_gib")?,
            }),
            Some(_) => {
                return Err(MinionError::BadRequest(
                    "resources must be an object".to_owned(),
                ));
            }
        };
        let egress = match object.get("egress") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                serde_json::from_value(value.clone())
                    .map_err(|error| MinionError::Store(StoreError::Backend(Box::new(error))))?,
            ),
        };
        Ok(Self {
            image,
            resources,
            egress,
        })
    }
}

fn json_optional_i64(value: Option<&Value>, field: &str) -> Result<Option<i64>, MinionError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| MinionError::BadRequest(format!("{field} must be an integer"))),
        Some(_) => Err(MinionError::BadRequest(format!(
            "{field} must be an integer"
        ))),
    }
}

/// Partial computer resource defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MinionResources {
    /// Virtual CPUs.
    pub vcpus: Option<i64>,
    /// Memory in MiB.
    pub memory_mib: Option<i64>,
    /// Disk in GiB.
    pub disk_gib: Option<i64>,
}

/// A subject that may use a minion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MinionSubject {
    /// A user.
    User(UserId),
    /// A team.
    Team(TeamId),
}

impl MinionSubject {
    /// The stored subject kind.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Team(_) => "team",
        }
    }

    /// The stored subject UUID.
    #[must_use]
    pub const fn id_uuid(self) -> Uuid {
        match self {
            Self::User(id) => id.as_uuid(),
            Self::Team(id) => id.as_uuid(),
        }
    }

    /// The subject id as its prefixed string.
    #[must_use]
    pub fn id_string(self) -> String {
        match self {
            Self::User(id) => id.to_string(),
            Self::Team(id) => id.to_string(),
        }
    }

    /// Builds a subject from its stored kind and UUID.
    pub fn from_columns(kind: &str, id: Uuid) -> Result<Self, MinionError> {
        match kind {
            "user" => Ok(Self::User(UserId::from_uuid(id))),
            "team" => Ok(Self::Team(TeamId::from_uuid(id))),
            other => Err(MinionError::Store(StoreError::Backend(Box::new(
                UnknownSubjectKind(other.to_owned()),
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown minion subject kind: {0}")]
struct UnknownSubjectKind(String);

/// One access entry with its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinionAccessRecord {
    /// Subject allowed to use the minion.
    pub subject: MinionSubject,
    /// User display name or team name.
    pub display_name: String,
}

/// One editor with their display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinionEditorRecord {
    /// Editor user.
    pub user: UserId,
    /// User display name.
    pub display_name: String,
}

/// A minion row with its access list and editors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinionRecord {
    /// Minion id.
    pub id: MinionId,
    /// Owning org.
    pub org_id: OrgId,
    /// Backing service account.
    pub service_account_id: ServiceAccountId,
    /// Display name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Default model as `provider/model`.
    pub default_model: Option<String>,
    /// Standing instructions.
    pub instructions: String,
    /// Defaults for computers started as this minion.
    pub computer: MinionComputer,
    /// Whether only editors and owners may change it.
    pub locked: bool,
    /// Whether this is the org's built-in default minion.
    pub is_default: bool,
    /// User who created it, when one did.
    pub created_by: Option<UserId>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last update time.
    pub updated_at: OffsetDateTime,
    /// Users and teams allowed to use it.
    pub access: Vec<MinionAccessRecord>,
    /// Users who may edit it.
    pub editors: Vec<MinionEditorRecord>,
}

/// Fields needed to create a minion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMinion {
    /// Display name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Default model as `provider/model`.
    pub default_model: Option<String>,
    /// Standing instructions.
    pub instructions: String,
    /// Computer defaults.
    pub computer: MinionComputer,
    /// Whether only editors and owners may change it.
    pub locked: bool,
}

/// Fields to replace on an existing minion. Omitted fields stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateMinion {
    /// New display name.
    pub name: Option<String>,
    /// New description.
    pub description: Option<String>,
    /// New default model; `Some(None)` clears it.
    pub default_model: Option<Option<String>>,
    /// New standing instructions.
    pub instructions: Option<String>,
    /// New computer defaults.
    pub computer: Option<MinionComputer>,
    /// New locked flag.
    pub locked: Option<bool>,
}

/// A Postgres-backed repository for minions.
#[derive(Clone)]
pub struct MinionStore {
    db: Db,
}

impl MinionStore {
    /// Creates a minion repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Lists minions in `org` ordered by name.
    pub async fn list(&self, org: OrgId) -> Result<Vec<MinionRecord>, MinionError> {
        let rows = sqlx::query(
            "SELECT id, org_id, service_account_id, name, description, default_model,
                    instructions, computer, locked, is_default, created_by,
                    created_at, updated_at
             FROM minions
             WHERE org_id = $1
             ORDER BY is_default DESC, lower(name), id",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut minions = Vec::with_capacity(rows.len());
        for row in &rows {
            minions.push(self.record_from_row(row).await?);
        }
        Ok(minions)
    }

    /// Returns one minion in `org`, or `None` when it does not exist there.
    pub async fn get(&self, org: OrgId, id: MinionId) -> Result<Option<MinionRecord>, MinionError> {
        let row = sqlx::query(
            "SELECT id, org_id, service_account_id, name, description, default_model,
                    instructions, computer, locked, is_default, created_by,
                    created_at, updated_at
             FROM minions
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(self.record_from_row(&row).await?))
    }

    /// Returns the minion backed by `service_account_id` in `org`, if any.
    pub async fn get_by_service_account(
        &self,
        org: OrgId,
        service_account_id: ServiceAccountId,
    ) -> Result<Option<MinionRecord>, MinionError> {
        let row = sqlx::query(
            "SELECT id, org_id, service_account_id, name, description, default_model,
                    instructions, computer, locked, is_default, created_by,
                    created_at, updated_at
             FROM minions
             WHERE service_account_id = $1 AND org_id = $2",
        )
        .bind(service_account_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(self.record_from_row(&row).await?))
    }

    /// Returns the effective org role for `principal`.
    pub async fn org_role(
        &self,
        org: OrgId,
        principal: Principal,
    ) -> Result<Option<BuiltinRole>, MinionError> {
        let rows = match principal {
            Principal::User(user) => sqlx::query(
                "SELECT rb.role
                 FROM role_bindings rb
                 WHERE rb.org_id = $1
                   AND rb.project_id IS NULL
                   AND (rb.user_id = $2
                        OR rb.team_id IN (
                            SELECT tm.team_id
                            FROM team_members tm
                            WHERE tm.user_id = $2
                        ))",
            )
            .bind(org.as_uuid())
            .bind(user.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?,
            Principal::ServiceAccount(account) => sqlx::query(
                "SELECT rb.role
                 FROM role_bindings rb
                 WHERE rb.org_id = $1
                   AND rb.project_id IS NULL
                   AND rb.service_account_id = $2",
            )
            .bind(org.as_uuid())
            .bind(account.as_uuid())
            .fetch_all(self.db.pool())
            .await
            .store()?,
        };
        let mut best: Option<BuiltinRole> = None;
        for row in rows {
            let name: String = row.try_get("role").store()?;
            let Some(role) = role_from_str(&name) else {
                return Err(MinionError::Store(StoreError::Backend(Box::new(
                    UnknownRole(name),
                ))));
            };
            if best.is_none_or(|current| role_rank(role) > role_rank(current)) {
                best = Some(role);
            }
        }
        Ok(best)
    }

    /// Lists teams in `org` that `user` belongs to.
    pub async fn user_team_ids(
        &self,
        org: OrgId,
        user: UserId,
    ) -> Result<Vec<TeamId>, MinionError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t.id
             FROM teams t
             JOIN team_members tm ON tm.team_id = t.id
             WHERE t.org_id = $1 AND tm.user_id = $2",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        Ok(ids.into_iter().map(TeamId::from_uuid).collect())
    }

    /// Creates a minion with a backing service account and records it.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        created_by: Option<UserId>,
        new: NewMinion,
        context: &AuditContext,
    ) -> Result<MinionRecord, MinionError> {
        let name = validate_name(&new.name)?;
        validate_default_model(new.default_model.as_deref())?;
        validate_instructions(&new.instructions)?;
        let service_account_id = ServiceAccountId::new();
        let minion_id = MinionId::new();
        let computer_value = new.computer.to_json()?;
        let mut tx = self.db.pool().begin().await.store()?;
        lock_org(&mut tx, org).await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM minions WHERE org_id = $1")
            .bind(org.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .store()?;
        if count >= MAX_MINIONS as i64 {
            return Err(MinionError::Conflict("minion limit reached".to_owned()));
        }
        sqlx::query(
            "INSERT INTO service_accounts (id, org_id, name)
             VALUES ($1, $2, $3)",
        )
        .bind(service_account_id.as_uuid())
        .bind(org.as_uuid())
        .bind(&name)
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "INSERT INTO minions
             (id, org_id, service_account_id, name, description, default_model,
              instructions, computer, locked, is_default, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, false, $10)",
        )
        .bind(minion_id.as_uuid())
        .bind(org.as_uuid())
        .bind(service_account_id.as_uuid())
        .bind(&name)
        .bind(&new.description)
        .bind(&new.default_model)
        .bind(&new.instructions)
        .bind(&computer_value)
        .bind(new.locked)
        .bind(created_by.map(|id| id.as_uuid()))
        .execute(&mut *tx)
        .await
        .store()?;
        let creator_access = match created_by {
            Some(user) => {
                sqlx::query(
                    "INSERT INTO minion_access (minion_id, subject_kind, subject_id)
                     VALUES ($1, 'user', $2)",
                )
                .bind(minion_id.as_uuid())
                .bind(user.as_uuid())
                .execute(&mut *tx)
                .await
                .store()?;
                json!({
                    "subject_kind": "user",
                    "subject_id": user.to_string(),
                })
            }
            None => Value::Null,
        };
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionCreated,
                &minion_id.to_string(),
                json!({
                    "name": name,
                    "description": new.description,
                    "default_model": new.default_model,
                    "computer": computer_value,
                    "locked": new.locked,
                    "service_account_id": service_account_id.to_string(),
                    "creator_access": creator_access,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get(org, minion_id).await?.ok_or(MinionError::NotFound)
    }

    /// Replaces the provided fields of a minion and records the changed ones.
    pub async fn update_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        update: UpdateMinion,
        context: &AuditContext,
    ) -> Result<MinionRecord, MinionError> {
        if let Some(name) = &update.name {
            validate_name(name)?;
        }
        if let Some(model) = update.default_model.as_ref().and_then(Option::as_deref) {
            validate_default_model(Some(model))?;
        }
        if let Some(instructions) = &update.instructions {
            validate_instructions(instructions)?;
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT id, org_id, service_account_id, name, description, default_model,
                    instructions, computer, locked, is_default, created_by,
                    created_at, updated_at
             FROM minions
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(MinionError::NotFound)?;
        let existing = Self::record_base_from_row(&row)?;
        let new_name = match &update.name {
            Some(name) => validate_name(name)?.to_owned(),
            None => existing.name.clone(),
        };
        if existing.is_default && new_name != existing.name {
            return Err(MinionError::Conflict(
                "default minion cannot be renamed".to_owned(),
            ));
        }
        let new_description = update
            .description
            .clone()
            .unwrap_or_else(|| existing.description.clone());
        let new_default_model = match &update.default_model {
            Some(value) => value.clone(),
            None => existing.default_model.clone(),
        };
        let new_instructions = update
            .instructions
            .clone()
            .unwrap_or_else(|| existing.instructions.clone());
        let new_computer = update
            .computer
            .clone()
            .unwrap_or_else(|| existing.computer.clone());
        let new_locked = update.locked.unwrap_or(existing.locked);
        let mut changed = Vec::new();
        if new_name != existing.name {
            changed.push("name");
        }
        if new_description != existing.description {
            changed.push("description");
        }
        if new_default_model != existing.default_model {
            changed.push("default_model");
        }
        if new_instructions != existing.instructions {
            changed.push("instructions");
        }
        if new_computer != existing.computer {
            changed.push("computer");
        }
        if new_locked != existing.locked {
            changed.push("locked");
        }
        if changed.is_empty() {
            tx.commit().await.store()?;
            return Ok(existing);
        }
        let new_computer_value = new_computer.to_json()?;
        sqlx::query(
            "UPDATE minions
             SET name = $2,
                 description = $3,
                 default_model = $4,
                 instructions = $5,
                 computer = $6,
                 locked = $7,
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(&new_name)
        .bind(&new_description)
        .bind(&new_default_model)
        .bind(&new_instructions)
        .bind(&new_computer_value)
        .bind(new_locked)
        .execute(&mut *tx)
        .await
        .store()?;
        if new_name != existing.name {
            sqlx::query(
                "UPDATE service_accounts
                 SET name = $2
                 WHERE id = $1 AND org_id = $3",
            )
            .bind(existing.service_account_id.as_uuid())
            .bind(&new_name)
            .bind(org.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        }
        let mut before = serde_json::Map::new();
        let mut after = serde_json::Map::new();
        if new_name != existing.name {
            before.insert("name".to_owned(), json!(existing.name));
            after.insert("name".to_owned(), json!(new_name));
        }
        if new_default_model != existing.default_model {
            before.insert("default_model".to_owned(), json!(existing.default_model));
            after.insert("default_model".to_owned(), json!(new_default_model));
        }
        if new_locked != existing.locked {
            before.insert("locked".to_owned(), json!(existing.locked));
            after.insert("locked".to_owned(), json!(new_locked));
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionUpdated,
                &id.to_string(),
                json!({
                    "changed": changed,
                    "before": Value::Object(before),
                    "after": Value::Object(after),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get(org, id).await?.ok_or(MinionError::NotFound)
    }

    /// Deletes a minion, revokes its service account keys and deletes the
    /// service account, recording the deletion.
    pub async fn delete_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        context: &AuditContext,
    ) -> Result<(), MinionError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT service_account_id, is_default
             FROM minions
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(MinionError::NotFound)?;
        let is_default: bool = row.try_get("is_default").store()?;
        if is_default {
            return Err(MinionError::Conflict(
                "default minion cannot be deleted".to_owned(),
            ));
        }
        let service_account_id =
            ServiceAccountId::from_uuid(row.try_get::<Uuid, _>("service_account_id").store()?);
        let running: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM sessions
                 WHERE created_by_service_account_id = $1
                   AND status NOT IN ('completed', 'cancelled', 'failed')
             )",
        )
        .bind(service_account_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if running {
            return Err(MinionError::Conflict(
                "minion has running sessions".to_owned(),
            ));
        }
        sqlx::query(
            "UPDATE api_keys
             SET revoked_at = now()
             WHERE service_account_id = $1 AND revoked_at IS NULL",
        )
        .bind(service_account_id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query("DELETE FROM minions WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        sqlx::query("DELETE FROM service_accounts WHERE id = $1")
            .bind(service_account_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionDeleted,
                &id.to_string(),
                json!({}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Grants `subject` access to a minion. Returns whether the grant was new.
    pub async fn grant_access_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        subject: MinionSubject,
        context: &AuditContext,
    ) -> Result<bool, MinionError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let minion = lock_minion(&mut tx, org, id).await?;
        if minion.is_default {
            return Err(MinionError::Conflict(
                "default minion access cannot be changed".to_owned(),
            ));
        }
        ensure_subject_in_org(&mut tx, org, subject).await?;
        let result = sqlx::query(
            "INSERT INTO minion_access (minion_id, subject_kind, subject_id)
             VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
        )
        .bind(id.as_uuid())
        .bind(subject.kind())
        .bind(subject.id_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        let inserted = result.rows_affected() > 0;
        if inserted {
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    actor,
                    AuditAction::MinionAccessGranted,
                    &id.to_string(),
                    json!({
                        "subject_kind": subject.kind(),
                        "subject_id": subject.id_string(),
                    }),
                    context,
                )
                .await?;
        }
        tx.commit().await.store()?;
        Ok(inserted)
    }

    /// Revokes a subject's access to a minion.
    pub async fn revoke_access_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        subject: MinionSubject,
        context: &AuditContext,
    ) -> Result<(), MinionError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let minion = lock_minion(&mut tx, org, id).await?;
        if minion.is_default {
            return Err(MinionError::Conflict(
                "default minion access cannot be changed".to_owned(),
            ));
        }
        let result = sqlx::query(
            "DELETE FROM minion_access
             WHERE minion_id = $1 AND subject_kind = $2 AND subject_id = $3",
        )
        .bind(id.as_uuid())
        .bind(subject.kind())
        .bind(subject.id_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(MinionError::NotFound);
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionAccessRevoked,
                &id.to_string(),
                json!({
                    "subject_kind": subject.kind(),
                    "subject_id": subject.id_string(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Adds a member as a minion editor. Returns whether the editor was new.
    pub async fn add_editor_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        user: UserId,
        context: &AuditContext,
    ) -> Result<bool, MinionError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_minion(&mut tx, org, id).await?;
        ensure_user_member(&mut tx, org, user).await?;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM minion_editors WHERE minion_id = $1")
                .bind(id.as_uuid())
                .fetch_one(&mut *tx)
                .await
                .store()?;
        let already: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM minion_editors WHERE minion_id = $1 AND user_id = $2
             )",
        )
        .bind(id.as_uuid())
        .bind(user.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if already {
            tx.commit().await.store()?;
            return Ok(false);
        }
        if count >= MAX_EDITORS as i64 {
            return Err(MinionError::Conflict(
                "minion editor limit reached".to_owned(),
            ));
        }
        sqlx::query(
            "INSERT INTO minion_editors (minion_id, user_id)
             VALUES ($1, $2)",
        )
        .bind(id.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionEditorAdded,
                &id.to_string(),
                json!({"user": user.to_string()}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Removes a minion editor.
    pub async fn remove_editor_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: MinionId,
        user: UserId,
        context: &AuditContext,
    ) -> Result<(), MinionError> {
        let mut tx = self.db.pool().begin().await.store()?;
        lock_minion(&mut tx, org, id).await?;
        let result = sqlx::query(
            "DELETE FROM minion_editors
             WHERE minion_id = $1 AND user_id = $2",
        )
        .bind(id.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(MinionError::NotFound);
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MinionEditorRemoved,
                &id.to_string(),
                json!({"user": user.to_string()}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    async fn record_from_row(&self, row: &PgRow) -> Result<MinionRecord, MinionError> {
        let mut record = Self::record_base_from_row(row)?;
        record.access = self.access_for(record.id).await?;
        record.editors = self.editors_for(record.id).await?;
        Ok(record)
    }

    fn record_base_from_row(row: &PgRow) -> Result<MinionRecord, MinionError> {
        let computer_value: Value = row.try_get("computer").store()?;
        let computer = MinionComputer::from_json(&computer_value)?;
        Ok(MinionRecord {
            id: MinionId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
            org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
            service_account_id: ServiceAccountId::from_uuid(
                row.try_get::<Uuid, _>("service_account_id").store()?,
            ),
            name: row.try_get("name").store()?,
            description: row.try_get("description").store()?,
            default_model: row.try_get("default_model").store()?,
            instructions: row.try_get("instructions").store()?,
            computer,
            locked: row.try_get("locked").store()?,
            is_default: row.try_get("is_default").store()?,
            created_by: row
                .try_get::<Option<Uuid>, _>("created_by")
                .store()?
                .map(UserId::from_uuid),
            created_at: row.try_get("created_at").store()?,
            updated_at: row.try_get("updated_at").store()?,
            access: Vec::new(),
            editors: Vec::new(),
        })
    }

    async fn access_for(&self, minion: MinionId) -> Result<Vec<MinionAccessRecord>, MinionError> {
        let rows = sqlx::query(
            "SELECT ma.subject_kind,
                    ma.subject_id,
                    CASE WHEN ma.subject_kind = 'user'
                         THEN COALESCE(u.display_name, ma.subject_id::text)
                         ELSE COALESCE(t.name, ma.subject_id::text)
                    END AS display_name
             FROM minion_access ma
             LEFT JOIN users u ON ma.subject_kind = 'user' AND u.id = ma.subject_id
             LEFT JOIN teams t ON ma.subject_kind = 'team' AND t.id = ma.subject_id
             WHERE ma.minion_id = $1
             ORDER BY ma.subject_kind, display_name, ma.subject_id",
        )
        .bind(minion.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let kind: String = row.try_get("subject_kind").store()?;
            let id: Uuid = row.try_get("subject_id").store()?;
            let subject = MinionSubject::from_columns(&kind, id)?;
            records.push(MinionAccessRecord {
                subject,
                display_name: row.try_get("display_name").store()?,
            });
        }
        Ok(records)
    }

    async fn editors_for(&self, minion: MinionId) -> Result<Vec<MinionEditorRecord>, MinionError> {
        let rows = sqlx::query(
            "SELECT me.user_id, u.display_name
             FROM minion_editors me
             JOIN users u ON u.id = me.user_id
             WHERE me.minion_id = $1
             ORDER BY u.display_name, me.user_id",
        )
        .bind(minion.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            records.push(MinionEditorRecord {
                user: UserId::from_uuid(row.try_get::<Uuid, _>("user_id").store()?),
                display_name: row.try_get("display_name").store()?,
            });
        }
        Ok(records)
    }
}

/// Inserts the built-in default minion and its backing service account for `org`.
pub(crate) async fn insert_default_minion(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
) -> StoreResult<()> {
    let service_account_id = ServiceAccountId::new();
    let minion_id = MinionId::new();
    sqlx::query(
        "INSERT INTO service_accounts (id, org_id, name)
         VALUES ($1, $2, 'Default')",
    )
    .bind(service_account_id.as_uuid())
    .bind(org.as_uuid())
    .execute(&mut **tx)
    .await
    .store()?;
    sqlx::query(
        "INSERT INTO minions
         (id, org_id, service_account_id, name, description, is_default)
         VALUES ($1, $2, $3, 'Default', '', true)",
    )
    .bind(minion_id.as_uuid())
    .bind(org.as_uuid())
    .bind(service_account_id.as_uuid())
    .execute(&mut **tx)
    .await
    .store()?;
    Ok(())
}

struct LockedMinion {
    is_default: bool,
}

async fn lock_minion(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    id: MinionId,
) -> Result<LockedMinion, MinionError> {
    let row = sqlx::query(
        "SELECT is_default
         FROM minions
         WHERE id = $1 AND org_id = $2
         FOR UPDATE",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?
    .ok_or(MinionError::NotFound)?;
    Ok(LockedMinion {
        is_default: row.try_get("is_default").store()?,
    })
}

async fn lock_org(tx: &mut Transaction<'_, Postgres>, org: OrgId) -> Result<(), MinionError> {
    let row = sqlx::query("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
        .bind(org.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?;
    if row.is_none() {
        return Err(MinionError::NotFound);
    }
    Ok(())
}

async fn ensure_user_member(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    user: UserId,
) -> Result<(), MinionError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))
         )
         OR EXISTS (
             SELECT 1
             FROM team_members tm
             JOIN teams t ON t.id = tm.team_id
             WHERE t.org_id = $1 AND tm.user_id = $2
         )",
    )
    .bind(org.as_uuid())
    .bind(user.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    if !exists {
        return Err(MinionError::NotFound);
    }
    Ok(())
}

async fn ensure_subject_in_org(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    subject: MinionSubject,
) -> Result<(), MinionError> {
    match subject {
        MinionSubject::User(user) => ensure_user_member(tx, org, user).await,
        MinionSubject::Team(team) => {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM teams WHERE id = $1 AND org_id = $2)",
            )
            .bind(team.as_uuid())
            .bind(org.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
            if exists {
                Ok(())
            } else {
                Err(MinionError::NotFound)
            }
        }
    }
}

fn role_rank(role: BuiltinRole) -> u8 {
    match role {
        BuiltinRole::Viewer => 1,
        BuiltinRole::Member => 2,
        BuiltinRole::Admin => 3,
        BuiltinRole::Owner => 4,
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown role: {0}")]
struct UnknownRole(String);

fn validate_name(name: &str) -> Result<String, MinionError> {
    let trimmed = name.trim();
    let chars = trimmed.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS {
        return Err(MinionError::BadRequest(
            "name must be between 1 and 64 characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_instructions(instructions: &str) -> Result<(), MinionError> {
    if instructions.chars().count() > MAX_INSTRUCTIONS_CHARS {
        return Err(MinionError::BadRequest(
            "instructions must be at most 20000 characters".to_owned(),
        ));
    }
    Ok(())
}

/// Validates a `provider/model` default model string.
pub fn validate_default_model(model: Option<&str>) -> Result<(), MinionError> {
    let Some(model) = model else {
        return Ok(());
    };
    let Some((provider, name)) = model.split_once('/') else {
        return Err(MinionError::BadRequest(
            "default_model must be provider/model".to_owned(),
        ));
    };
    let provider_valid = !provider.is_empty()
        && provider.len() <= 63
        && provider
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    let name_valid =
        !name.is_empty() && !name.chars().any(char::is_whitespace) && name.len() <= 256;
    if !provider_valid || !name_valid {
        return Err(MinionError::BadRequest(
            "default_model must be provider/model".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::{
        audit::{AuditAction, AuditActor, AuditContext},
        tenancy::Tenancy,
        testing::test_db,
    };

    fn new_minion(name: &str) -> NewMinion {
        NewMinion {
            name: name.to_owned(),
            description: String::new(),
            default_model: None,
            instructions: String::new(),
            computer: MinionComputer::default(),
            locked: false,
        }
    }

    #[tokio::test]
    async fn creating_a_minion_grants_and_records_creator_access() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let store = MinionStore::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        let record = store
            .create_audited(
                org.id,
                AuditActor::User(user.id),
                Some(user.id),
                new_minion("builder"),
                &AuditContext::default(),
            )
            .await
            .expect("creates minion");
        assert_eq!(
            record.access,
            vec![MinionAccessRecord {
                subject: MinionSubject::User(user.id),
                display_name: "Owner".to_owned(),
            }]
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM minion_access
             WHERE minion_id = $1 AND subject_kind = 'user' AND subject_id = $2",
        )
        .bind(record.id.as_uuid())
        .bind(user.id.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("counts access rows");
        assert_eq!(rows, 1);
        let detail: Value =
            sqlx::query_scalar("SELECT detail FROM audit_events WHERE action = $1 AND target = $2")
                .bind(AuditAction::MinionCreated.as_str())
                .bind(record.id.to_string())
                .fetch_one(db.pool())
                .await
                .expect("reads audit detail");
        assert_eq!(detail["creator_access"]["subject_kind"], "user");
        assert_eq!(detail["creator_access"]["subject_id"], user.id.to_string());
    }

    #[tokio::test]
    async fn creating_a_minion_without_a_user_creator_adds_no_access() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let store = MinionStore::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let record = store
            .create_audited(
                org.id,
                AuditActor::Cli,
                None,
                new_minion("automation"),
                &AuditContext::default(),
            )
            .await
            .expect("creates minion");
        assert!(record.access.is_empty());
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM minion_access WHERE minion_id = $1")
                .bind(record.id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("counts access rows");
        assert_eq!(rows, 0);
        let detail: Value =
            sqlx::query_scalar("SELECT detail FROM audit_events WHERE action = $1 AND target = $2")
                .bind(AuditAction::MinionCreated.as_str())
                .bind(record.id.to_string())
                .fetch_one(db.pool())
                .await
                .expect("reads audit detail");
        assert!(detail["creator_access"].is_null());
    }
}
