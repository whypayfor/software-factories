//! Postgres-backed node registration storage.

use std::{collections::BTreeMap, fmt};

use async_trait::async_trait;
use serde::{Serialize, Serializer};
use sf_core::{
    compute::BackendCapabilities,
    ids::{NodeId, OrgId, PoolId, UserId},
    store::{StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, AuditLog, Db, InstanceSettingsStore, pool::store_error,
};
use sf_proto::node::Capacity;
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::nodes::registry::{NodeHello, NodeRecord, NodeRegistry, NodeStatus, sha256_bytes};

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// A join token's typed identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JoinTokenId(Uuid);

impl JoinTokenId {
    /// Creates a new time-ordered join token identifier.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wraps a raw UUID read from the database.
    #[must_use]
    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Returns the raw UUID for database queries.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for JoinTokenId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for JoinTokenId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "jnt_{}", self.0.simple())
    }
}

impl Serialize for JoinTokenId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A pool with its nodes and live computer counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSummary {
    /// Pool identity.
    pub id: PoolId,
    /// Owning org, or `None` for an instance-wide pool.
    pub org_id: Option<OrgId>,
    /// Pool name.
    pub name: String,
    /// Nodes in the pool, with their live computer counts.
    pub nodes: Vec<NodeSummary>,
}

/// The owner of a personal node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeOwner {
    /// User id.
    pub id: UserId,
    /// User email address.
    pub email: String,
}

/// One node in a pool as listed by the management API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSummary {
    /// Node identity.
    pub id: NodeId,
    /// Display name from the `name` label, falling back to the node id.
    pub name: String,
    /// Whether a node link is currently connected.
    pub online: bool,
    /// Node agent build version.
    pub agent_version: String,
    /// Last recorded heartbeat.
    pub last_heartbeat_at: Option<OffsetDateTime>,
    /// Backend capabilities reported by the node.
    pub capabilities: BackendCapabilities,
    /// Current capacity reported by the node.
    pub capacity: Capacity,
    /// Free-form labels for scheduling.
    pub labels: BTreeMap<String, String>,
    /// Number of computers on the node that are neither destroyed nor failed.
    pub live_computers: i64,
    /// Owner of the node's personal pool, or `None` for a shared node.
    pub owner: Option<NodeOwner>,
}

/// A pool row with its owning org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolRecord {
    /// Pool identity.
    pub id: PoolId,
    /// Owning org, or `None` for an instance-wide pool.
    pub org_id: Option<OrgId>,
    /// Pool name.
    pub name: String,
    /// Owner of a personal pool, or `None` for a shared pool.
    pub owner_user_id: Option<UserId>,
}

/// A user's personal pool in one organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonalPoolRecord {
    /// Pool identity.
    pub id: PoolId,
    /// Whether the owner prefers this pool over shared capacity.
    pub preferred: bool,
}

/// The newest node in a personal pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonalNodeSummary {
    /// Node identity.
    pub id: NodeId,
    /// Connection status.
    pub status: NodeStatus,
    /// Last recorded heartbeat.
    pub last_heartbeat_at: Option<OffsetDateTime>,
    /// Node agent build version.
    pub agent_version: String,
    /// Current capacity reported by the node.
    pub capacity: Capacity,
}

/// A newly issued one-time join token and its metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedJoinToken {
    /// Token identity.
    pub id: JoinTokenId,
    /// One-time token string; only its hash is stored.
    pub token: String,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Expiry time.
    pub expires_at: OffsetDateTime,
}

/// An unexpired, unused join token without its token string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTokenSummary {
    /// Token identity.
    pub id: JoinTokenId,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Expiry time.
    pub expires_at: OffsetDateTime,
}

fn to_json<T: serde::Serialize>(value: &T) -> StoreResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn from_json<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> StoreResult<T> {
    serde_json::from_value(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

#[derive(Debug, thiserror::Error)]
#[error("unknown node status: {0}")]
struct UnknownNodeStatus(String);

fn node_status_from_str(value: &str) -> StoreResult<NodeStatus> {
    NodeStatus::parse(value)
        .ok_or_else(|| StoreError::Backend(Box::new(UnknownNodeStatus(value.to_owned()))))
}

fn node_from_row(row: &PgRow, owner_user_id: Option<UserId>) -> StoreResult<NodeRecord> {
    let node_id = NodeId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
    let pool_id = PoolId::from_uuid(row.try_get::<Uuid, _>("pool_id").store()?);
    let agent_version: String = row.try_get("agent_version").store()?;
    let capabilities = from_json(
        row.try_get::<serde_json::Value, _>("capabilities")
            .store()?,
    )?;
    let capacity = from_json(row.try_get::<serde_json::Value, _>("capacity").store()?)?;
    let labels: BTreeMap<String, String> =
        from_json(row.try_get::<serde_json::Value, _>("labels").store()?)?;
    let status: String = row.try_get("status").store()?;
    let last_heartbeat_at: Option<OffsetDateTime> = row.try_get("last_heartbeat_at").store()?;
    Ok(NodeRecord {
        node_id,
        pool_id,
        owner_user_id,
        agent_version,
        capabilities,
        capacity,
        labels,
        online: status == "online",
        last_heartbeat_at,
    })
}

async fn ensure_personal_pool_tx(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    owner: UserId,
) -> StoreResult<PoolId> {
    let id = PoolId::new();
    let name = format!("personal-{owner}");
    let pool: Uuid = sqlx::query_scalar(
        "INSERT INTO pools (id, org_id, name, owner_user_id)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, owner_user_id) WHERE owner_user_id IS NOT NULL
         DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id
         RETURNING id",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(name)
    .bind(owner.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    Ok(PoolId::from_uuid(pool))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (left, right) in a.iter().zip(b) {
        difference |= left ^ right;
    }
    difference == 0
}

/// A Postgres implementation of [`NodeRegistry`].
pub struct PgNodeRegistry {
    db: Db,
}

impl PgNodeRegistry {
    /// Creates a node registry backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Creates a pool, optionally owned by `org`.
    pub async fn create_pool(&self, org: Option<OrgId>, name: &str) -> StoreResult<PoolId> {
        let id = PoolId::new();
        sqlx::query("INSERT INTO pools (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(id.as_uuid())
            .bind(org.map(|org| org.as_uuid()))
            .bind(name)
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(id)
    }

    /// Returns the org's default shared pool: its oldest pool, else the oldest
    /// instance-level pool.
    pub async fn default_pool_for_org(&self, org: OrgId) -> StoreResult<Option<PoolId>> {
        let row = sqlx::query(
            "SELECT id
             FROM pools
             WHERE owner_user_id IS NULL
               AND (org_id = $1 OR org_id IS NULL)
             ORDER BY CASE WHEN org_id = $1 THEN 0 ELSE 1 END, created_at ASC, id ASC
             LIMIT 1",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.map(|row| row.try_get::<Uuid, _>("id").map(PoolId::from_uuid).store())
            .transpose()
    }

    /// Returns `owner`'s personal pool in `org`, creating it when missing.
    pub async fn ensure_personal_pool(&self, org: OrgId, owner: UserId) -> StoreResult<PoolId> {
        let mut tx = self.db.pool().begin().await.store()?;
        let pool_id = ensure_personal_pool_tx(&mut tx, org, owner).await?;
        tx.commit().await.store()?;
        Ok(pool_id)
    }

    /// Returns `owner`'s personal pool in `org`, when one exists.
    pub async fn personal_pool(
        &self,
        org: OrgId,
        owner: UserId,
    ) -> StoreResult<Option<PersonalPoolRecord>> {
        let row: Option<(Uuid, bool)> = sqlx::query_as(
            "SELECT id, preferred
             FROM pools
             WHERE org_id = $1 AND owner_user_id = $2",
        )
        .bind(org.as_uuid())
        .bind(owner.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(row.map(|(id, preferred)| PersonalPoolRecord {
            id: PoolId::from_uuid(id),
            preferred,
        }))
    }

    /// Returns the newest node in `pool`, when any node is registered.
    pub async fn newest_personal_node(
        &self,
        pool: PoolId,
    ) -> StoreResult<Option<PersonalNodeSummary>> {
        let row = sqlx::query(
            "SELECT id, status, last_heartbeat_at, agent_version, capacity
             FROM nodes
             WHERE pool_id = $1
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )
        .bind(pool.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref()
            .map(|row| {
                let status_value: String = row.try_get("status").store()?;
                Ok(PersonalNodeSummary {
                    id: NodeId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    status: node_status_from_str(&status_value)?,
                    last_heartbeat_at: row.try_get("last_heartbeat_at").store()?,
                    agent_version: row.try_get("agent_version").store()?,
                    capacity: from_json(row.try_get::<serde_json::Value, _>("capacity").store()?)?,
                })
            })
            .transpose()
    }

    /// Issues a one-time join token for `owner`'s personal pool in `org`.
    ///
    /// Creates the personal pool when missing and invalidates unused earlier
    /// tokens for that pool.
    pub async fn create_personal_join_token_audited(
        &self,
        org: OrgId,
        owner: UserId,
        ttl: Duration,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<CreatedJoinToken> {
        let id = JoinTokenId::new();
        let mut bytes = [0_u8; 32];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        let token_sha256 = sha256_bytes(&token).to_vec();
        let expires_at = OffsetDateTime::now_utc() + ttl;
        let mut tx = self.db.pool().begin().await.store()?;
        let pool_id = ensure_personal_pool_tx(&mut tx, org, owner).await?;
        sqlx::query(
            "UPDATE node_join_tokens
             SET used_at = now()
             WHERE pool_id = $1 AND used_at IS NULL",
        )
        .bind(pool_id.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        let row = sqlx::query(
            "INSERT INTO node_join_tokens (id, pool_id, token_sha256, expires_at)
             VALUES ($1, $2, $3, $4)
             RETURNING created_at",
        )
        .bind(id.as_uuid())
        .bind(pool_id.as_uuid())
        .bind(token_sha256)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PersonalNodeJoinTokenCreated,
                &owner.to_string(),
                serde_json::json!({
                    "pool_id": pool_id.to_string(),
                    "ttl_seconds": ttl.whole_seconds(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(CreatedJoinToken {
            id,
            token,
            created_at,
            expires_at,
        })
    }

    /// Sets whether `owner` prefers their personal pool and audits a change.
    ///
    /// Returns `None` when the owner has no personal pool in `org`. Writes no
    /// audit row when the stored value already matches.
    pub async fn set_personal_preferred_audited(
        &self,
        org: OrgId,
        owner: UserId,
        preferred: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<Option<bool>> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT id, preferred
             FROM pools
             WHERE org_id = $1 AND owner_user_id = $2
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .bind(owner.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            tx.commit().await.store()?;
            return Ok(None);
        };
        let pool_id = PoolId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let current: bool = row.try_get("preferred").store()?;
        if current == preferred {
            tx.commit().await.store()?;
            return Ok(Some(preferred));
        }
        sqlx::query("UPDATE pools SET preferred = $2 WHERE id = $1")
            .bind(pool_id.as_uuid())
            .bind(preferred)
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PersonalNodePreferenceUpdated,
                &owner.to_string(),
                serde_json::json!({
                    "pool_id": pool_id.to_string(),
                    "preferred": preferred,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(Some(preferred))
    }

    /// Lists the ids of every node in `pool`, oldest first.
    pub async fn list_nodes_in_pool(&self, pool: PoolId) -> StoreResult<Vec<NodeId>> {
        let rows = sqlx::query(
            "SELECT id
             FROM nodes
             WHERE pool_id = $1
             ORDER BY created_at ASC, id ASC",
        )
        .bind(pool.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| Ok(NodeId::from_uuid(row.try_get::<Uuid, _>("id").store()?)))
            .collect()
    }

    /// Deletes `owner`'s personal pool and its nodes and audits the removal.
    ///
    /// Returns `None` when the owner has no personal pool in `org`.
    pub async fn delete_personal_pool_audited(
        &self,
        org: OrgId,
        owner: UserId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<Option<PoolId>> {
        let mut tx = self.db.pool().begin().await.store()?;
        let pool: Option<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM pools
             WHERE org_id = $1 AND owner_user_id = $2
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .bind(owner.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(pool) = pool else {
            tx.commit().await.store()?;
            return Ok(None);
        };
        let pool_id = PoolId::from_uuid(pool);
        let nodes: i64 = sqlx::query_scalar("SELECT count(*) FROM nodes WHERE pool_id = $1")
            .bind(pool_id.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .store()?;
        sqlx::query("DELETE FROM pools WHERE id = $1")
            .bind(pool_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::PersonalNodeRemoved,
                &owner.to_string(),
                serde_json::json!({
                    "pool_id": pool_id.to_string(),
                    "nodes_removed": nodes,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(Some(pool_id))
    }

    /// Issues a one-time join token for `pool` that expires after `ttl`.
    ///
    /// Returns the token string; only its SHA-256 is stored.
    pub async fn create_join_token(&self, pool: PoolId, ttl: Duration) -> StoreResult<String> {
        self.create_join_token_audited(pool, ttl, AuditActor::System, &AuditContext::default())
            .await
    }

    /// Issues a one-time join token and records who created it.
    pub async fn create_join_token_audited(
        &self,
        pool: PoolId,
        ttl: Duration,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<String> {
        Ok(self
            .create_join_token_with_metadata_audited(pool, ttl, actor, context)
            .await?
            .token)
    }

    /// Issues a one-time join token and returns its id, secret and expiry.
    pub async fn create_join_token_with_metadata_audited(
        &self,
        pool: PoolId,
        ttl: Duration,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<CreatedJoinToken> {
        let id = JoinTokenId::new();
        let mut bytes = [0_u8; 32];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        let token_sha256 = sha256_bytes(&token).to_vec();
        let expires_at = OffsetDateTime::now_utc() + ttl;
        let mut tx = self.db.pool().begin().await.store()?;
        let org: Option<Option<Uuid>> =
            sqlx::query_scalar("SELECT org_id FROM pools WHERE id = $1")
                .bind(pool.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .store()?;
        let org = org.flatten().map(OrgId::from_uuid);
        let row = sqlx::query(
            "INSERT INTO node_join_tokens (id, pool_id, token_sha256, expires_at)
             VALUES ($1, $2, $3, $4)
             RETURNING created_at",
        )
        .bind(id.as_uuid())
        .bind(pool.as_uuid())
        .bind(token_sha256)
        .bind(expires_at)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                actor,
                AuditAction::NodeJoinTokenCreated,
                &pool.to_string(),
                serde_json::json!({
                    "pool_id": pool.to_string(),
                    "org_id": org.map(|id| id.to_string()),
                    "ttl_seconds": ttl.whole_seconds(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(CreatedJoinToken {
            id,
            token,
            created_at,
            expires_at,
        })
    }

    /// Returns a pool with its owning org, or `None` when it does not exist.
    pub async fn get_pool(&self, pool: PoolId) -> StoreResult<Option<PoolRecord>> {
        let row = sqlx::query("SELECT id, org_id, name, owner_user_id FROM pools WHERE id = $1")
            .bind(pool.as_uuid())
            .fetch_optional(self.db.pool())
            .await
            .store()?;
        row.as_ref()
            .map(|row| {
                let id = PoolId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
                let org_id: Option<Uuid> = row.try_get("org_id").store()?;
                let name: String = row.try_get("name").store()?;
                let owner_user_id: Option<Uuid> = row.try_get("owner_user_id").store()?;
                Ok(PoolRecord {
                    id,
                    org_id: org_id.map(OrgId::from_uuid),
                    name,
                    owner_user_id: owner_user_id.map(UserId::from_uuid),
                })
            })
            .transpose()
    }

    /// Lists the org's pools and instance-wide pools with their nodes.
    ///
    /// Personal pools are visible to their owner and to instance admins.
    pub async fn list_pools_with_nodes(
        &self,
        org: OrgId,
        viewer: Option<UserId>,
        instance_admin: bool,
    ) -> StoreResult<Vec<PoolSummary>> {
        let rows = sqlx::query(
            "SELECT p.id AS pool_id, p.org_id AS pool_org_id, p.name AS pool_name,
                    p.owner_user_id AS pool_owner_id, owner.email AS pool_owner_email,
                    n.id AS node_id, n.agent_version, n.capabilities, n.capacity, n.labels,
                    n.status, n.last_heartbeat_at,
                    (SELECT count(*)
                     FROM computers c
                     WHERE c.node_id = n.id
                       AND c.state NOT IN ('destroyed', 'failed')) AS live_computers
             FROM pools p
             LEFT JOIN users owner ON owner.id = p.owner_user_id
             LEFT JOIN nodes n ON n.pool_id = p.id
             WHERE (p.org_id = $1 OR p.org_id IS NULL)
               AND (p.owner_user_id IS NULL OR $2 OR p.owner_user_id = $3)
             ORDER BY p.created_at ASC, p.id ASC, n.created_at ASC, n.id ASC",
        )
        .bind(org.as_uuid())
        .bind(instance_admin)
        .bind(viewer.map(|id| id.as_uuid()))
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut pools: Vec<PoolSummary> = Vec::new();
        for row in rows {
            let pool_id = PoolId::from_uuid(row.try_get::<Uuid, _>("pool_id").store()?);
            let pool_org_id: Option<Uuid> = row.try_get("pool_org_id").store()?;
            if pools.last().map(|pool| pool.id) != Some(pool_id) {
                pools.push(PoolSummary {
                    id: pool_id,
                    org_id: pool_org_id.map(OrgId::from_uuid),
                    name: row.try_get("pool_name").store()?,
                    nodes: Vec::new(),
                });
            }
            let Some(node_uuid) = row.try_get::<Option<Uuid>, _>("node_id").store()? else {
                continue;
            };
            let node_id = NodeId::from_uuid(node_uuid);
            let labels: BTreeMap<String, String> =
                from_json(row.try_get::<serde_json::Value, _>("labels").store()?)?;
            let name = labels
                .get("name")
                .cloned()
                .unwrap_or_else(|| node_id.to_string());
            let status: String = row.try_get("status").store()?;
            let owner_id: Option<Uuid> = row.try_get("pool_owner_id").store()?;
            let owner_email: Option<String> = row.try_get("pool_owner_email").store()?;
            let owner = match (owner_id, owner_email) {
                (Some(id), Some(email)) => Some(NodeOwner {
                    id: UserId::from_uuid(id),
                    email,
                }),
                _ => None,
            };
            let summary = NodeSummary {
                id: node_id,
                name,
                online: status == "online",
                agent_version: row.try_get("agent_version").store()?,
                last_heartbeat_at: row.try_get("last_heartbeat_at").store()?,
                capabilities: from_json(
                    row.try_get::<serde_json::Value, _>("capabilities")
                        .store()?,
                )?,
                capacity: from_json(row.try_get::<serde_json::Value, _>("capacity").store()?)?,
                labels,
                live_computers: row
                    .try_get::<Option<i64>, _>("live_computers")
                    .store()?
                    .unwrap_or(0),
                owner,
            };
            if let Some(pool) = pools.last_mut() {
                pool.nodes.push(summary);
            }
        }
        Ok(pools)
    }

    /// Lists unexpired, unused join tokens for `pool` without their secrets.
    pub async fn list_join_tokens(&self, pool: PoolId) -> StoreResult<Vec<JoinTokenSummary>> {
        let rows = sqlx::query(
            "SELECT id, created_at, expires_at
             FROM node_join_tokens
             WHERE pool_id = $1 AND used_at IS NULL AND expires_at > now()
             ORDER BY created_at ASC, id ASC",
        )
        .bind(pool.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                Ok(JoinTokenSummary {
                    id: JoinTokenId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    created_at: row.try_get("created_at").store()?,
                    expires_at: row.try_get("expires_at").store()?,
                })
            })
            .collect()
    }
}

#[async_trait]
impl NodeRegistry for PgNodeRegistry {
    async fn redeem_join_token(
        &self,
        token: &str,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>> {
        let token_sha256 = sha256_bytes(token).to_vec();
        let mut tx = self.db.pool().begin().await.store()?;
        let token_row = sqlx::query(
            "SELECT t.pool_id, p.owner_user_id
             FROM node_join_tokens t
             JOIN pools p ON p.id = t.pool_id
             WHERE t.token_sha256 = $1 AND t.used_at IS NULL AND t.expires_at > now()
             FOR UPDATE OF t",
        )
        .bind(&token_sha256)
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(token_row) = token_row else {
            return Ok(None);
        };
        let pool_id = PoolId::from_uuid(token_row.try_get::<Uuid, _>("pool_id").store()?);
        let owner_user_id: Option<Uuid> = token_row.try_get("owner_user_id").store()?;
        if owner_user_id.is_some() {
            let personal_enabled: bool = sqlx::query_scalar(
                "SELECT personal_nodes_enabled FROM instance_settings WHERE singleton",
            )
            .fetch_one(&mut *tx)
            .await
            .store()?;
            if !personal_enabled {
                tx.commit().await.store()?;
                return Ok(None);
            }
        }
        sqlx::query("UPDATE node_join_tokens SET used_at = now() WHERE token_sha256 = $1")
            .bind(&token_sha256)
            .execute(&mut *tx)
            .await
            .store()?;

        let node_id = NodeId::new();
        let row = sqlx::query(
            "INSERT INTO nodes
             (id, pool_id, secret_sha256, agent_version, capabilities, capacity, labels, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'offline')
             RETURNING id, pool_id, agent_version, capabilities, capacity, labels, status,
                       last_heartbeat_at",
        )
        .bind(node_id.as_uuid())
        .bind(pool_id.as_uuid())
        .bind(secret_sha256.to_vec())
        .bind(&hello.agent_version)
        .bind(to_json(&hello.capabilities)?)
        .bind(to_json(&hello.capacity)?)
        .bind(to_json(&hello.labels)?)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(Some(node_from_row(
            &row,
            owner_user_id.map(UserId::from_uuid),
        )?))
    }

    async fn authenticate(
        &self,
        node_id: NodeId,
        secret_sha256: [u8; 32],
        hello: &NodeHello,
    ) -> StoreResult<Option<NodeRecord>> {
        let stored = sqlx::query(
            "SELECT n.secret_sha256, p.owner_user_id
             FROM nodes n
             JOIN pools p ON p.id = n.pool_id
             WHERE n.id = $1",
        )
        .bind(node_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        let stored_secret: Vec<u8> = stored.try_get("secret_sha256").store()?;
        if !constant_time_eq(&stored_secret, &secret_sha256) {
            return Ok(None);
        }
        let owner_user_id: Option<Uuid> = stored.try_get("owner_user_id").store()?;
        let owner_user_id = owner_user_id.map(UserId::from_uuid);

        let row = sqlx::query(
            "UPDATE nodes
             SET agent_version = $2, capabilities = $3, capacity = $4, labels = $5
             WHERE id = $1
             RETURNING id, pool_id, agent_version, capabilities, capacity, labels, status,
                       last_heartbeat_at",
        )
        .bind(node_id.as_uuid())
        .bind(&hello.agent_version)
        .bind(to_json(&hello.capabilities)?)
        .bind(to_json(&hello.capacity)?)
        .bind(to_json(&hello.labels)?)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref()
            .map(|row| node_from_row(row, owner_user_id))
            .transpose()
    }

    async fn set_online(&self, node_id: NodeId, online: bool) -> StoreResult<()> {
        let status = if online { "online" } else { "offline" };
        sqlx::query("UPDATE nodes SET status = $2 WHERE id = $1")
            .bind(node_id.as_uuid())
            .bind(status)
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(())
    }

    async fn heartbeat(&self, node_id: NodeId, capacity: Capacity) -> StoreResult<()> {
        sqlx::query("UPDATE nodes SET capacity = $2, last_heartbeat_at = now() WHERE id = $1")
            .bind(node_id.as_uuid())
            .bind(to_json(&capacity)?)
            .execute(self.db.pool())
            .await
            .store()?;
        Ok(())
    }

    async fn list(&self) -> StoreResult<Vec<NodeRecord>> {
        let rows = sqlx::query(
            "SELECT n.id, n.pool_id, p.owner_user_id, n.agent_version, n.capabilities,
                    n.capacity, n.labels, n.status, n.last_heartbeat_at
             FROM nodes n
             JOIN pools p ON p.id = n.pool_id
             ORDER BY n.id ASC",
        )
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter()
            .map(|row| {
                let owner_user_id: Option<Uuid> = row.try_get("owner_user_id").store()?;
                node_from_row(row, owner_user_id.map(UserId::from_uuid))
            })
            .collect()
    }

    async fn personal_nodes_enabled(&self) -> StoreResult<bool> {
        InstanceSettingsStore::new(self.db.clone())
            .personal_nodes_enabled()
            .await
    }

    async fn join_token_is_personal(&self, token: &str) -> StoreResult<bool> {
        let token_sha256 = sha256_bytes(token).to_vec();
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM node_join_tokens t
                 JOIN pools p ON p.id = t.pool_id
                 WHERE t.token_sha256 = $1
                   AND t.used_at IS NULL
                   AND t.expires_at > now()
                   AND p.owner_user_id IS NOT NULL
             )",
        )
        .bind(token_sha256)
        .fetch_one(self.db.pool())
        .await
        .store()
    }
}

#[cfg(test)]
mod tests {
    use sf_core::compute::{Arch, BackendCapabilities, IsolationLevel};
    use sf_db::{Tenancy, test_db};

    use super::*;

    fn capabilities(backend: &str) -> BackendCapabilities {
        BackendCapabilities {
            backend: backend.to_owned(),
            isolation: IsolationLevel::MicroVm,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: false,
            docker_in_guest: false,
        }
    }

    fn capacity(vcpus_free: u32) -> Capacity {
        Capacity {
            vcpus_total: 8,
            vcpus_free,
            memory_mib_total: 16384,
            memory_mib_free: 8192,
            disk_gib_total: 100,
            disk_gib_free: 80,
        }
    }

    fn hello(agent_version: &str, vcpus_free: u32) -> NodeHello {
        NodeHello {
            agent_version: agent_version.to_owned(),
            capabilities: capabilities("fake"),
            capacity: capacity(vcpus_free),
            labels: BTreeMap::from([("region".to_owned(), "home".to_owned())]),
        }
    }

    async fn pool_and_token(registry: &PgNodeRegistry) -> (PoolId, String) {
        let pool = registry
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let token = registry
            .create_join_token(pool, Duration::minutes(5))
            .await
            .expect("creates join token");
        (pool, token)
    }

    #[tokio::test]
    async fn create_pool_supports_org_and_instance_scope() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db.clone());
        let org = Tenancy::new(db.clone())
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let instance_pool = registry
            .create_pool(None, "shared")
            .await
            .expect("creates instance pool");
        let org_pool = registry
            .create_pool(Some(org.id), "private")
            .await
            .expect("creates org pool");
        assert_ne!(instance_pool, org_pool);
        let stored_org: Option<Uuid> = sqlx::query_scalar("SELECT org_id FROM pools WHERE id = $1")
            .bind(org_pool.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("reads pool");
        assert_eq!(stored_org, Some(org.id.as_uuid()));
        let instance_org: Option<Uuid> =
            sqlx::query_scalar("SELECT org_id FROM pools WHERE id = $1")
                .bind(instance_pool.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads pool");
        assert_eq!(instance_org, None);
    }

    #[tokio::test]
    async fn default_pool_for_org_prefers_oldest_org_pool_then_oldest_instance_pool() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db.clone());
        let tenancy = Tenancy::new(db.clone());
        let acme = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates acme");
        let globex = tenancy
            .create_org("globex", "Globex")
            .await
            .expect("creates globex");
        let user = tenancy
            .create_user("personal-default@example.com", "Personal", false)
            .await
            .expect("creates user");
        assert_eq!(
            registry
                .default_pool_for_org(acme.id)
                .await
                .expect("reads default pool"),
            None
        );
        let personal_pool = registry
            .ensure_personal_pool(acme.id, user.id)
            .await
            .expect("creates personal pool");

        let old_instance = registry
            .create_pool(None, "shared-old")
            .await
            .expect("creates old instance pool");
        let new_instance = registry
            .create_pool(None, "shared-new")
            .await
            .expect("creates new instance pool");
        let org_pool = registry
            .create_pool(Some(acme.id), "acme-private")
            .await
            .expect("creates org pool");
        let newer_org_pool = registry
            .create_pool(Some(acme.id), "acme-newer")
            .await
            .expect("creates newer org pool");
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        for (id, offset) in [
            (personal_pool, -10),
            (old_instance, 0),
            (new_instance, 10),
            (org_pool, 20),
            (newer_org_pool, 30),
        ] {
            sqlx::query("UPDATE pools SET created_at = $2 WHERE id = $1")
                .bind(id.as_uuid())
                .bind(base + time::Duration::seconds(offset))
                .execute(db.pool())
                .await
                .expect("sets pool created_at");
        }

        assert_eq!(
            registry
                .default_pool_for_org(acme.id)
                .await
                .expect("reads acme default pool"),
            Some(org_pool)
        );
        assert_eq!(
            registry
                .default_pool_for_org(globex.id)
                .await
                .expect("reads globex default pool"),
            Some(old_instance)
        );
    }

    #[tokio::test]
    async fn redeem_works_once_and_second_redeem_is_refused() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let (pool, token) = pool_and_token(&registry).await;
        let secret = "secret-one";
        let record = registry
            .redeem_join_token(&token, sha256_bytes(secret), &hello("1.0.0", 8))
            .await
            .expect("redeems")
            .expect("token is valid");
        assert_eq!(record.pool_id, pool);
        assert_eq!(record.agent_version, "1.0.0");
        assert_eq!(record.capabilities, capabilities("fake"));
        assert_eq!(record.capacity, capacity(8));
        assert_eq!(
            record.labels,
            BTreeMap::from([("region".into(), "home".into())])
        );
        assert!(!record.online);
        assert_eq!(record.last_heartbeat_at, None);

        let second = registry
            .redeem_join_token(&token, sha256_bytes("secret-two"), &hello("1.0.0", 8))
            .await
            .expect("redeem runs");
        assert_eq!(second, None);
        assert_eq!(registry.list().await.expect("lists").len(), 1);
    }

    #[tokio::test]
    async fn expired_token_is_refused() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let pool = registry
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let token = registry
            .create_join_token(pool, Duration::seconds(-1))
            .await
            .expect("creates join token");
        let result = registry
            .redeem_join_token(&token, sha256_bytes("secret"), &hello("1.0.0", 8))
            .await
            .expect("redeem runs");
        assert_eq!(result, None);
        assert!(registry.list().await.expect("lists").is_empty());
    }

    #[tokio::test]
    async fn authenticate_with_right_secret_updates_hello_fields() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let (_, token) = pool_and_token(&registry).await;
        let secret = "right-secret";
        let registered = registry
            .redeem_join_token(&token, sha256_bytes(secret), &hello("1.0.0", 8))
            .await
            .expect("redeems")
            .expect("token is valid");

        let updated_hello = NodeHello {
            agent_version: "2.0.0".to_owned(),
            capabilities: capabilities("firecracker"),
            capacity: capacity(4),
            labels: BTreeMap::from([("zone".to_owned(), "eu".to_owned())]),
        };
        let updated = registry
            .authenticate(registered.node_id, sha256_bytes(secret), &updated_hello)
            .await
            .expect("authenticates")
            .expect("secret is right");
        assert_eq!(updated.agent_version, "2.0.0");
        assert_eq!(updated.capabilities, capabilities("firecracker"));
        assert_eq!(updated.capacity, capacity(4));
        assert_eq!(
            updated.labels,
            BTreeMap::from([("zone".to_owned(), "eu".to_owned())])
        );

        let listed = registry.list().await.expect("lists");
        assert_eq!(listed, vec![updated]);
    }

    #[tokio::test]
    async fn authenticate_refuses_wrong_secret_and_unknown_node() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let (_, token) = pool_and_token(&registry).await;
        let registered = registry
            .redeem_join_token(&token, sha256_bytes("right-secret"), &hello("1.0.0", 8))
            .await
            .expect("redeems")
            .expect("token is valid");

        let wrong = registry
            .authenticate(
                registered.node_id,
                sha256_bytes("wrong-secret"),
                &hello("2.0.0", 4),
            )
            .await
            .expect("authenticate runs");
        assert_eq!(wrong, None);
        let unknown = registry
            .authenticate(
                NodeId::new(),
                sha256_bytes("right-secret"),
                &hello("2.0.0", 4),
            )
            .await
            .expect("authenticate runs");
        assert_eq!(unknown, None);

        let listed = registry.list().await.expect("lists");
        assert_eq!(listed[0].agent_version, "1.0.0");
        assert_eq!(listed[0].capacity, capacity(8));
    }

    #[tokio::test]
    async fn set_online_and_heartbeat_are_reflected_by_list() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let (_, token) = pool_and_token(&registry).await;
        let registered = registry
            .redeem_join_token(&token, sha256_bytes("secret"), &hello("1.0.0", 8))
            .await
            .expect("redeems")
            .expect("token is valid");

        registry
            .set_online(registered.node_id, true)
            .await
            .expect("sets online");
        let node = &registry.list().await.expect("lists")[0];
        assert!(node.online);

        registry
            .heartbeat(registered.node_id, capacity(3))
            .await
            .expect("records heartbeat");
        let node = &registry.list().await.expect("lists")[0];
        assert_eq!(node.capacity, capacity(3));
        assert!(node.last_heartbeat_at.is_some());

        registry
            .set_online(registered.node_id, false)
            .await
            .expect("sets offline");
        let node = &registry.list().await.expect("lists")[0];
        assert!(!node.online);
    }

    #[tokio::test]
    async fn concurrent_redeems_of_one_token_create_exactly_one_node() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db);
        let (_, token) = pool_and_token(&registry).await;
        let first_hello = hello("1.0.0", 8);
        let second_hello = hello("1.0.0", 4);

        let (first, second) = tokio::join!(
            registry.redeem_join_token(&token, sha256_bytes("secret-a"), &first_hello),
            registry.redeem_join_token(&token, sha256_bytes("secret-b"), &second_hello),
        );
        let first = first.expect("first redeem runs");
        let second = second.expect("second redeem runs");
        assert!(first.is_some() ^ second.is_some());
        assert_eq!(registry.list().await.expect("lists").len(), 1);
    }

    #[tokio::test]
    async fn database_stores_neither_token_nor_secret_in_clear_text() {
        let Some(db) = test_db().await else { return };
        let registry = PgNodeRegistry::new(db.clone());
        let (_, token) = pool_and_token(&registry).await;
        let secret = "node-secret-value";
        let record = registry
            .redeem_join_token(&token, sha256_bytes(secret), &hello("1.0.0", 8))
            .await
            .expect("redeems")
            .expect("token is valid");

        let token_row: String =
            sqlx::query_scalar("SELECT row_to_json(t)::text FROM node_join_tokens t")
                .fetch_one(db.pool())
                .await
                .expect("reads token row");
        assert!(!token_row.contains(&token));
        assert!(!token_row.contains(secret));

        let node_row: String =
            sqlx::query_scalar("SELECT row_to_json(n)::text FROM nodes n WHERE id = $1")
                .bind(record.node_id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads node row");
        assert!(!node_row.contains(&token));
        assert!(!node_row.contains(secret));

        let stored_token_hash: Vec<u8> =
            sqlx::query_scalar("SELECT token_sha256 FROM node_join_tokens")
                .fetch_one(db.pool())
                .await
                .expect("reads token hash");
        assert_eq!(stored_token_hash, sha256_bytes(&token).to_vec());
        let stored_secret_hash: Vec<u8> =
            sqlx::query_scalar("SELECT secret_sha256 FROM nodes WHERE id = $1")
                .bind(record.node_id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads secret hash");
        assert_eq!(stored_secret_hash, sha256_bytes(secret).to_vec());
    }
}
