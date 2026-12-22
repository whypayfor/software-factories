//! Postgres-backed API key repository and resolution.

use std::collections::{BTreeMap, BTreeSet};

use rand::{TryRng, rngs::SysRng};
use sf_core::{
    authz::{AuthContext, Permission, Principal},
    ids::{ApiKeyId, OrgId, ProjectId, ServiceAccountId, UserId},
    store::{StoreError, StoreResult},
};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    org::{ApiKeyRecord, CreatedApiKey},
    pool::{Db, store_error},
    tenancy::role_from_str,
};

const KEY_PREFIX: &str = "sf_";
const PREFIX_CHARS: usize = 12;
const SECRET_CHARS: usize = 40;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("api key owner is invalid")]
struct InvalidOwner;

#[derive(Debug, thiserror::Error)]
#[error("unknown role: {0}")]
struct UnknownRole(String);

/// A Postgres-backed repository for API keys.
pub struct ApiKeys {
    db: Db,
}

impl ApiKeys {
    /// Creates an API key repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Issues a new API key owned by `owner` in `org`.
    ///
    /// Returns the key's id and the full key string. The secret is only
    /// returned here; only its hash is stored.
    pub async fn create(
        &self,
        org: OrgId,
        owner: Principal,
        name: &str,
        scopes: Option<Vec<Permission>>,
        expires_at: Option<OffsetDateTime>,
    ) -> StoreResult<(ApiKeyId, String)> {
        self.create_audited(
            org,
            owner,
            name,
            scopes,
            expires_at,
            AuditActor::from_principal(owner),
            &AuditContext::default(),
        )
        .await
    }

    /// Issues a new API key and records who created it.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        org: OrgId,
        owner: Principal,
        name: &str,
        scopes: Option<Vec<Permission>>,
        expires_at: Option<OffsetDateTime>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<(ApiKeyId, String)> {
        let owner_kind = match owner {
            Principal::User(_) => "user",
            Principal::ServiceAccount(_) => "service_account",
        };
        let owner_id = match owner {
            Principal::User(id) => id.to_string(),
            Principal::ServiceAccount(id) => id.to_string(),
        };
        let mut tx = self.db.pool().begin().await.store()?;
        let created = insert_api_key(&mut tx, org, owner, name, scopes, expires_at).await?;
        let detail = serde_json::json!({
            "name": name,
            "owner_kind": owner_kind,
            "owner_id": owner_id,
            "scopes": created.scope_strings,
            "expires_at": expires_at.map(|at| at.unix_timestamp()),
        });
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ApiKeyCreated,
                &created.id.to_string(),
                detail,
                context,
            )
            .await?;
        tx.commit().await.store()?;

        Ok((created.id, created.key))
    }

    /// Issues a new API key owned by a user and returns its record with the key once.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_user_key_audited(
        &self,
        org: OrgId,
        user: UserId,
        name: &str,
        scopes: Option<Vec<Permission>>,
        expires_at: Option<OffsetDateTime>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<CreatedApiKey> {
        let owner = Principal::User(user);
        let mut tx = self.db.pool().begin().await.store()?;
        let created = insert_api_key(&mut tx, org, owner, name, scopes, expires_at).await?;
        let row = sqlx::query(
            "SELECT id, name, prefix, scopes, expires_at, last_used_at, created_at
             FROM api_keys
             WHERE id = $1",
        )
        .bind(created.id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let record = api_key_from_row(&row)?;
        let detail = serde_json::json!({
            "name": name,
            "owner_kind": "user",
            "owner_id": user.to_string(),
            "scopes": created.scope_strings,
            "expires_at": expires_at.map(|at| at.unix_timestamp()),
        });
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ApiKeyCreated,
                &created.id.to_string(),
                detail,
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(CreatedApiKey {
            record,
            key: created.key,
        })
    }

    /// Returns the API key record with `id` in `org`, including revoked keys.
    pub async fn get_in_org(&self, org: OrgId, id: ApiKeyId) -> StoreResult<Option<ApiKeyRecord>> {
        let row = sqlx::query(
            "SELECT id, name, prefix, scopes, expires_at, last_used_at, created_at
             FROM api_keys
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(api_key_from_row).transpose()
    }

    /// Lists active API keys owned by `user` in `org`.
    pub async fn list_for_user(&self, org: OrgId, user: UserId) -> StoreResult<Vec<ApiKeyRecord>> {
        let rows = sqlx::query(
            "SELECT id, name, prefix, scopes, expires_at, last_used_at, created_at
             FROM api_keys
             WHERE org_id = $1
               AND user_id = $2
               AND revoked_at IS NULL
             ORDER BY created_at DESC",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(api_key_from_row).collect()
    }

    /// Revokes a user-owned API key and records the change.
    pub async fn revoke_owned_audited(
        &self,
        org: OrgId,
        user: UserId,
        id: ApiKeyId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "UPDATE api_keys
             SET revoked_at = now()
             WHERE id = $1
               AND org_id = $2
               AND user_id = $3
               AND revoked_at IS NULL
             RETURNING name",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Err(StoreError::NotFound);
        };
        let name: String = row.try_get("name").store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ApiKeyRevoked,
                &id.to_string(),
                serde_json::json!({"name": name}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Revokes the API key with `id`.
    pub async fn revoke(&self, id: ApiKeyId) -> StoreResult<()> {
        let Some((_, owner)) = self.key_owner(id).await? else {
            return Err(StoreError::NotFound);
        };
        self.revoke_audited(
            id,
            AuditActor::from_principal(owner),
            &AuditContext::default(),
        )
        .await
    }

    /// Revokes the API key with `id` and records who revoked it.
    pub async fn revoke_audited(
        &self,
        id: ApiKeyId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT org_id, name, user_id, service_account_id
             FROM api_keys
             WHERE id = $1 AND revoked_at IS NULL
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Err(StoreError::NotFound);
        };
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let name: String = row.try_get("name").store()?;
        sqlx::query("UPDATE api_keys SET revoked_at = now() WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ApiKeyRevoked,
                &id.to_string(),
                serde_json::json!({"name": name}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    async fn key_owner(&self, id: ApiKeyId) -> StoreResult<Option<(OrgId, Principal)>> {
        let row =
            sqlx::query("SELECT org_id, user_id, service_account_id FROM api_keys WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let org = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let user_id = row.try_get::<Option<Uuid>, _>("user_id").store()?;
        let service_account_id = row
            .try_get::<Option<Uuid>, _>("service_account_id")
            .store()?;
        let principal = match (user_id, service_account_id) {
            (Some(id), None) => Principal::User(UserId::from_uuid(id)),
            (None, Some(id)) => Principal::ServiceAccount(ServiceAccountId::from_uuid(id)),
            _ => return Err(StoreError::Backend(Box::new(InvalidOwner))),
        };
        Ok(Some((org, principal)))
    }

    /// Resolves a presented API key to an [`AuthContext`].
    ///
    /// Returns `None` for malformed keys, unknown prefixes, a wrong secret,
    /// revoked keys and expired keys.
    pub async fn resolve(&self, key: &str) -> StoreResult<Option<AuthContext>> {
        Ok(self.resolve_with_id(key).await?.map(|(context, _)| context))
    }

    /// Resolves a presented API key to an [`AuthContext`] and the key's id.
    ///
    /// Returns `None` for malformed keys, unknown prefixes, a wrong secret,
    /// revoked keys and expired keys.
    pub async fn resolve_with_id(&self, key: &str) -> StoreResult<Option<(AuthContext, ApiKeyId)>> {
        let Some((prefix, secret)) = parse_key(key) else {
            return Ok(None);
        };
        let row = sqlx::query(
            "SELECT id, org_id, user_id, service_account_id, secret_sha256,
                    scopes, expires_at, revoked_at
             FROM api_keys
             WHERE prefix = $1",
        )
        .bind(prefix)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };

        let stored_hash: Vec<u8> = row.try_get("secret_sha256").store()?;
        let candidate_hash = secret_hash(secret);
        if !constant_time_eq(&stored_hash, &candidate_hash) {
            return Ok(None);
        }
        let revoked_at: Option<OffsetDateTime> = row.try_get("revoked_at").store()?;
        if revoked_at.is_some() {
            return Ok(None);
        }
        let expires_at: Option<OffsetDateTime> = row.try_get("expires_at").store()?;
        if expires_at.is_some_and(|expiry| expiry <= OffsetDateTime::now_utc()) {
            return Ok(None);
        }

        let key_id = ApiKeyId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE id = $1")
            .bind(key_id.as_uuid())
            .execute(self.db.pool())
            .await
            .store()?;

        let org_id = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        let user_id = row.try_get::<Option<Uuid>, _>("user_id").store()?;
        let service_account_id = row
            .try_get::<Option<Uuid>, _>("service_account_id")
            .store()?;
        let scopes: Option<Vec<String>> = row.try_get("scopes").store()?;

        let principal = match (user_id, service_account_id) {
            (Some(user_id), None) => Principal::User(UserId::from_uuid(user_id)),
            (None, Some(service_account_id)) => {
                Principal::ServiceAccount(ServiceAccountId::from_uuid(service_account_id))
            }
            _ => return Err(StoreError::Backend(Box::new(InvalidOwner))),
        };

        Ok(Some((
            resolve_context(&self.db, org_id, principal, scopes).await?,
            key_id,
        )))
    }
}

fn api_key_from_row(row: &PgRow) -> StoreResult<ApiKeyRecord> {
    Ok(ApiKeyRecord {
        id: ApiKeyId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        name: row.try_get("name").store()?,
        prefix: row.try_get("prefix").store()?,
        scopes: row.try_get("scopes").store()?,
        expires_at: row.try_get("expires_at").store()?,
        last_used_at: row.try_get("last_used_at").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}

/// A newly inserted API key before its audit event is written.
pub(crate) struct NewApiKey {
    /// Key id.
    pub id: ApiKeyId,
    /// Full key string returned only once.
    pub key: String,
    /// Stored permission scopes.
    pub scope_strings: Option<Vec<String>>,
}

/// Inserts an API key row inside `tx` without writing an audit event.
pub(crate) async fn insert_api_key(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    owner: Principal,
    name: &str,
    scopes: Option<Vec<Permission>>,
    expires_at: Option<OffsetDateTime>,
) -> StoreResult<NewApiKey> {
    let prefix = generate_hex(6)?;
    let secret = generate_hex(20)?;
    let hash = secret_hash(&secret);
    let id = ApiKeyId::new();
    let (user_id, service_account_id) = match owner {
        Principal::User(id) => (Some(id.as_uuid()), None),
        Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
    };
    let scope_strings = scopes.map(|permissions| {
        permissions
            .into_iter()
            .map(|permission| permission.as_str().to_owned())
            .collect::<Vec<_>>()
    });
    sqlx::query(
        "INSERT INTO api_keys
         (id, org_id, user_id, service_account_id, name, prefix, secret_sha256, scopes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(user_id)
    .bind(service_account_id)
    .bind(name)
    .bind(&prefix)
    .bind(hash)
    .bind(&scope_strings)
    .bind(expires_at)
    .execute(&mut **tx)
    .await
    .store()?;
    Ok(NewApiKey {
        id,
        key: format!("{KEY_PREFIX}{prefix}_{secret}"),
        scope_strings,
    })
}

/// Resolves the role bindings for `principal` in `org_id` to an auth context.
///
/// When `scopes` is set, permissions are narrowed to those strings.
pub(crate) async fn resolve_context(
    db: &Db,
    org_id: OrgId,
    principal: Principal,
    scopes: Option<Vec<String>>,
) -> StoreResult<AuthContext> {
    let instance_admin = match principal {
        Principal::User(user_id) => {
            sqlx::query_scalar("SELECT instance_admin FROM users WHERE id = $1")
                .bind(user_id.as_uuid())
                .fetch_one(db.pool())
                .await
                .store()?
        }
        Principal::ServiceAccount(_) => false,
    };

    let mut org_permissions = BTreeSet::new();
    let mut project_permissions: BTreeMap<ProjectId, BTreeSet<Permission>> = BTreeMap::new();
    let binding_rows = match principal {
        Principal::User(user_id) => sqlx::query(
            "SELECT project_id, role
                 FROM role_bindings
                 WHERE org_id = $1
                   AND (user_id = $2
                        OR team_id IN (SELECT team_id FROM team_members WHERE user_id = $2))",
        )
        .bind(org_id.as_uuid())
        .bind(user_id.as_uuid())
        .fetch_all(db.pool())
        .await
        .store()?,
        Principal::ServiceAccount(service_account_id) => sqlx::query(
            "SELECT project_id, role
                 FROM role_bindings
                 WHERE org_id = $1 AND service_account_id = $2",
        )
        .bind(org_id.as_uuid())
        .bind(service_account_id.as_uuid())
        .fetch_all(db.pool())
        .await
        .store()?,
    };

    for row in binding_rows {
        let role_name: String = row.try_get("role").store()?;
        let role = role_from_str(&role_name)
            .ok_or_else(|| StoreError::Backend(Box::new(UnknownRole(role_name.clone()))))?;
        let project_id = row
            .try_get::<Option<Uuid>, _>("project_id")
            .store()?
            .map(ProjectId::from_uuid);
        match project_id {
            None => org_permissions.extend(role.permissions()),
            Some(project_id) => project_permissions
                .entry(project_id)
                .or_default()
                .extend(role.permissions()),
        }
    }

    if let Some(scope_strings) = scopes {
        let allowed: BTreeSet<Permission> = scope_strings
            .iter()
            .filter_map(|scope| scope.parse::<Permission>().ok())
            .collect();
        org_permissions.retain(|permission| allowed.contains(permission));
        for permissions in project_permissions.values_mut() {
            permissions.retain(|permission| allowed.contains(permission));
        }
    }

    Ok(AuthContext {
        principal,
        org: Some(org_id),
        instance_admin,
        org_permissions,
        project_permissions: project_permissions.into_iter().collect(),
    })
}

fn parse_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(KEY_PREFIX)?;
    let (prefix, secret) = rest.split_once('_')?;
    if prefix.len() != PREFIX_CHARS || secret.len() != SECRET_CHARS {
        return None;
    }
    if !is_lower_hex(prefix) || !is_lower_hex(secret) {
        return None;
    }
    Some((prefix, secret))
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn generate_hex(byte_len: usize) -> StoreResult<String> {
    let mut bytes = vec![0_u8; byte_len];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes)
        .map_err(|err| StoreError::Backend(Box::new(err)))?;
    Ok(hex::encode(bytes))
}

fn secret_hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenancy::Tenancy;
    use crate::testing::test_db;
    use sf_core::{authz::BuiltinRole, ids::TeamId};
    use time::Duration;

    #[tokio::test]
    async fn created_key_resolves_to_owner_permissions() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds owner");

        let (id, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        let (prefix, secret) = parse_key(&key).expect("key has the expected format");
        assert_eq!(prefix.len(), 12);
        assert_eq!(secret.len(), 40);
        assert_eq!(key, format!("sf_{prefix}_{secret}"));

        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(context.principal, Principal::User(user.id));
        assert_eq!(context.org, Some(org.id));
        assert!(!context.instance_admin);
        assert_eq!(context.org_permissions, BuiltinRole::Owner.permissions());
        assert!(context.project_permissions.is_empty());

        let last_used: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT last_used_at FROM api_keys WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads last_used_at");
        assert!(last_used.is_some());
    }

    #[tokio::test]
    async fn scoped_key_resolves_to_exactly_its_scopes() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds owner");

        let scopes = vec![Permission::SessionsCreate, Permission::ProjectsManage];
        let (_, key) = keys
            .create(org.id, Principal::User(user.id), "ci", Some(scopes), None)
            .await
            .expect("creates key");
        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(
            context.org_permissions,
            BTreeSet::from([Permission::SessionsCreate, Permission::ProjectsManage])
        );
    }

    #[tokio::test]
    async fn project_scope_admin_appears_only_under_project_permissions() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("member@example.com", "Member", false)
            .await
            .expect("creates user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("creates project");
        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Member)
            .await
            .expect("binds member");
        tenancy
            .bind_role(
                org.id,
                Some(project.id),
                Principal::User(user.id),
                BuiltinRole::Admin,
            )
            .await
            .expect("binds project admin");

        let (_, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(context.org_permissions, BuiltinRole::Member.permissions());
        assert!(!context.org_permissions.contains(&Permission::MembersManage));
        assert_eq!(
            context.project_permissions,
            vec![(project.id, BuiltinRole::Admin.permissions())]
        );
    }

    #[tokio::test]
    async fn team_binding_is_included_in_permissions() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("member@example.com", "Member", false)
            .await
            .expect("creates user");
        let team_id = TeamId::new();
        sqlx::query("INSERT INTO teams (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(team_id.as_uuid())
            .bind(org.id.as_uuid())
            .bind("platform")
            .execute(db.pool())
            .await
            .expect("inserts team");
        sqlx::query("INSERT INTO team_members (team_id, user_id) VALUES ($1, $2)")
            .bind(team_id.as_uuid())
            .bind(user.id.as_uuid())
            .execute(db.pool())
            .await
            .expect("adds member");
        sqlx::query(
            "INSERT INTO role_bindings (id, org_id, team_id, role)
             VALUES ($1, $2, $3, 'admin')",
        )
        .bind(Uuid::now_v7())
        .bind(org.id.as_uuid())
        .bind(team_id.as_uuid())
        .execute(db.pool())
        .await
        .expect("binds team");

        let (_, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(context.org_permissions, BuiltinRole::Admin.permissions());
    }

    #[tokio::test]
    async fn revoked_key_does_not_resolve() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        let (id, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        assert!(keys.resolve(&key).await.expect("resolves").is_some());
        keys.revoke(id).await.expect("revokes");
        assert_eq!(keys.resolve(&key).await.expect("resolves"), None);
    }

    #[tokio::test]
    async fn expired_key_does_not_resolve() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");

        let (_, expired_key) = keys
            .create(
                org.id,
                Principal::User(user.id),
                "expired",
                None,
                Some(OffsetDateTime::now_utc() - Duration::hours(1)),
            )
            .await
            .expect("creates expired key");
        assert_eq!(keys.resolve(&expired_key).await.expect("resolves"), None);

        let (_, future_key) = keys
            .create(
                org.id,
                Principal::User(user.id),
                "future",
                None,
                Some(OffsetDateTime::now_utc() + Duration::hours(1)),
            )
            .await
            .expect("creates future key");
        assert!(keys.resolve(&future_key).await.expect("resolves").is_some());
    }

    #[tokio::test]
    async fn wrong_secret_with_valid_prefix_does_not_resolve() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db);
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        let (_, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        let (prefix, secret) = parse_key(&key).expect("key has expected format");
        let wrong_secret = if secret == "0".repeat(40) {
            "1".repeat(40)
        } else {
            "0".repeat(40)
        };
        let wrong_key = format!("sf_{prefix}_{wrong_secret}");
        assert_eq!(keys.resolve(&wrong_key).await.expect("resolves"), None);
    }

    #[tokio::test]
    async fn malformed_keys_do_not_resolve() {
        let Some(db) = test_db().await else { return };
        let keys = ApiKeys::new(db);
        let malformed = [
            String::new(),
            "not-a-key".to_owned(),
            "sf_".to_owned(),
            "sf_0123456789ab_short".to_owned(),
            format!("sf_0123456789ab_{}", "g".repeat(40)),
            format!("sf_0123456789ab_{}_extra", "0".repeat(40)),
            format!("SF_0123456789ab_{}", "0".repeat(40)),
            format!("sf_0123456789AB_{}", "0".repeat(40)),
        ];
        for key in malformed {
            assert_eq!(
                keys.resolve(&key).await.expect("resolves"),
                None,
                "key {key:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn stored_row_does_not_contain_the_secret() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        let (id, key) = keys
            .create(org.id, Principal::User(user.id), "ci", None, None)
            .await
            .expect("creates key");
        let (prefix, secret) = parse_key(&key).expect("key has expected format");

        let row_json: String =
            sqlx::query_scalar("SELECT row_to_json(k)::text FROM api_keys k WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads row json");
        assert!(!row_json.contains(secret));
        assert!(row_json.contains(prefix));

        let stored_hash: Vec<u8> =
            sqlx::query_scalar("SELECT secret_sha256 FROM api_keys WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads hash");
        assert_eq!(stored_hash, Sha256::digest(secret.as_bytes()).to_vec());
    }

    #[tokio::test]
    async fn service_account_key_resolves_with_service_account_principal() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let service_account_id = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account_id.as_uuid())
            .bind(org.id.as_uuid())
            .bind("bot")
            .execute(db.pool())
            .await
            .expect("inserts service account");
        tenancy
            .bind_role(
                org.id,
                None,
                Principal::ServiceAccount(service_account_id),
                BuiltinRole::Viewer,
            )
            .await
            .expect("binds viewer");

        let (_, key) = keys
            .create(
                org.id,
                Principal::ServiceAccount(service_account_id),
                "bot",
                None,
                None,
            )
            .await
            .expect("creates key");
        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(
            context.principal,
            Principal::ServiceAccount(service_account_id)
        );
        assert_eq!(context.org, Some(org.id));
        assert!(!context.instance_admin);
        assert_eq!(context.org_permissions, BuiltinRole::Viewer.permissions());
        assert!(context.project_permissions.is_empty());
    }

    #[tokio::test]
    async fn unknown_scope_strings_in_database_are_ignored() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let org = tenancy
            .create_org("acme", "Acme")
            .await
            .expect("creates org");
        let user = tenancy
            .create_user("owner@example.com", "Owner", false)
            .await
            .expect("creates user");
        tenancy
            .bind_role(org.id, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds owner");
        let (id, key) = keys
            .create(
                org.id,
                Principal::User(user.id),
                "ci",
                Some(vec![Permission::SessionsCreate]),
                None,
            )
            .await
            .expect("creates key");
        sqlx::query("UPDATE api_keys SET scopes = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(vec![
                "future.permission".to_owned(),
                "sessions.create".to_owned(),
            ])
            .execute(db.pool())
            .await
            .expect("updates scopes");

        let context = keys
            .resolve(&key)
            .await
            .expect("resolves")
            .expect("key is valid");
        assert_eq!(
            context.org_permissions,
            BTreeSet::from([Permission::SessionsCreate])
        );
    }
}
