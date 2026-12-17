//! Postgres-backed secrets with encrypted values and pure resolution.

use std::{collections::BTreeMap, fmt, net::IpAddr};

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use rand::{TryRng, rngs::SysRng};
use serde_json::Value;
use sf_core::{
    authz::Principal,
    ids::{ComputerId, OrgId, SecretId, ServiceAccountId, SessionId, UserId},
    store::{StoreError, StoreResult},
};
use sf_proto::node::SecretInjection;
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
    providers::SecretKey,
};

const NONCE_BYTES: usize = 24;
const MAX_VALUE_CHARS: usize = 10_000;
const MAX_HOSTS: usize = 32;
const FORBIDDEN_HEADERS: [&str; 4] = ["host", "content-length", "transfer-encoding", "connection"];
const PUBLIC_SUFFIXES: [&str; 24] = [
    "co.uk",
    "org.uk",
    "ac.uk",
    "gov.uk",
    "com.au",
    "net.au",
    "org.au",
    "edu.au",
    "co.jp",
    "ne.jp",
    "or.jp",
    "com.br",
    "com.cn",
    "com.mx",
    "co.in",
    "co.nz",
    "co.za",
    "com.sg",
    "com.hk",
    "com.tw",
    "co.kr",
    "github.io",
    "appspot.com",
    "herokuapp.com",
];

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("secret could not be decrypted")]
struct SecretDecryptionFailed;

#[derive(Debug, thiserror::Error)]
#[error("unknown secret owner kind: {0}")]
struct UnknownSecretOwnerKind(String);

/// The kind of principal that owns a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretOwnerKind {
    /// A user's personal secret.
    User,
    /// An organisation secret.
    Org,
    /// A service account's secret.
    ServiceAccount,
}

impl SecretOwnerKind {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Org => "org",
            Self::ServiceAccount => "service_account",
        }
    }

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "user" => Ok(Self::User),
            "org" => Ok(Self::Org),
            "service_account" => Ok(Self::ServiceAccount),
            other => Err(StoreError::Backend(Box::new(UnknownSecretOwnerKind(
                other.to_owned(),
            )))),
        }
    }
}

/// Who owns a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretOwner {
    /// A user's personal secrets.
    User(UserId),
    /// Organisation secrets.
    Org(OrgId),
    /// A service account's secrets.
    ServiceAccount(ServiceAccountId),
}

impl SecretOwner {
    /// The owner kind.
    #[must_use]
    pub const fn kind(self) -> SecretOwnerKind {
        match self {
            Self::User(_) => SecretOwnerKind::User,
            Self::Org(_) => SecretOwnerKind::Org,
            Self::ServiceAccount(_) => SecretOwnerKind::ServiceAccount,
        }
    }

    /// The owner id as its prefixed string.
    #[must_use]
    pub fn id_string(self) -> String {
        match self {
            Self::User(id) => id.to_string(),
            Self::Org(id) => id.to_string(),
            Self::ServiceAccount(id) => id.to_string(),
        }
    }

    fn id_uuid(self) -> Uuid {
        match self {
            Self::User(id) => id.as_uuid(),
            Self::Org(id) => id.as_uuid(),
            Self::ServiceAccount(id) => id.as_uuid(),
        }
    }

    fn from_columns(kind: &str, id: Uuid) -> StoreResult<Self> {
        match SecretOwnerKind::from_str(kind)? {
            SecretOwnerKind::User => Ok(Self::User(UserId::from_uuid(id))),
            SecretOwnerKind::Org => Ok(Self::Org(OrgId::from_uuid(id))),
            SecretOwnerKind::ServiceAccount => {
                Ok(Self::ServiceAccount(ServiceAccountId::from_uuid(id)))
            }
        }
    }
}

/// Why a secret definition is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretValidationError {
    /// The name does not match the allowed pattern.
    #[error("name must match ^[A-Z_][A-Z0-9_]{{0,127}}$")]
    InvalidName,
    /// The value is empty or too long.
    #[error("value must be between 1 and 10000 characters")]
    InvalidValue,
    /// The host list is empty or too long.
    #[error("hosts must have between 1 and 32 entries")]
    InvalidHostCount,
    /// One host is not a lowercase exact name or valid wildcard.
    #[error("invalid host: {0}")]
    InvalidHost(String),
    /// The header name is not a valid lowercase HTTP token.
    #[error("header must be a valid lowercase token")]
    InvalidHeader,
    /// The header is one the egress proxy manages itself.
    #[error("header is not allowed: {0}")]
    ForbiddenHeader(String),
    /// The header prefix contains control characters.
    #[error("header prefix must not contain control characters")]
    InvalidHeaderPrefix,
}

/// Validates a secret name.
pub fn validate_secret_name(name: &str) -> Result<(), SecretValidationError> {
    let bytes = name.as_bytes();
    let Some(first) = bytes.first() else {
        return Err(SecretValidationError::InvalidName);
    };
    if bytes.len() > 128 || !(first.is_ascii_uppercase() || *first == b'_') {
        return Err(SecretValidationError::InvalidName);
    }
    if !bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
    {
        return Err(SecretValidationError::InvalidName);
    }
    Ok(())
}

/// Validates a secret value.
pub fn validate_secret_value(value: &str) -> Result<(), SecretValidationError> {
    let chars = value.chars().count();
    if !(1..=MAX_VALUE_CHARS).contains(&chars) {
        return Err(SecretValidationError::InvalidValue);
    }
    Ok(())
}

/// Validates the hosts a secret may be sent to.
pub fn validate_secret_hosts(hosts: &[String]) -> Result<(), SecretValidationError> {
    if hosts.is_empty() || hosts.len() > MAX_HOSTS {
        return Err(SecretValidationError::InvalidHostCount);
    }
    for host in hosts {
        if !is_valid_secret_host(host) {
            return Err(SecretValidationError::InvalidHost(host.clone()));
        }
    }
    Ok(())
}

fn is_valid_secret_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let hostname = match host.strip_prefix("*.") {
        Some(suffix) => {
            if !suffix.contains('.')
                || PUBLIC_SUFFIXES.contains(&suffix)
                || suffix.parse::<IpAddr>().is_ok()
            {
                return false;
            }
            suffix
        }
        None => {
            if host.contains('*') || host.parse::<IpAddr>().is_ok() {
                return false;
            }
            host
        }
    };
    if hostname.is_empty() || hostname.len() > 253 {
        return false;
    }
    hostname.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    })
}

/// Validates how a secret is injected into outbound requests.
pub fn validate_secret_injection(injection: &SecretInjection) -> Result<(), SecretValidationError> {
    match injection {
        SecretInjection::Header { header, prefix } => {
            if !is_valid_header_name(header) {
                return Err(SecretValidationError::InvalidHeader);
            }
            if FORBIDDEN_HEADERS.contains(&header.as_str()) {
                return Err(SecretValidationError::ForbiddenHeader(header.clone()));
            }
            if prefix.chars().any(char::is_control) {
                return Err(SecretValidationError::InvalidHeaderPrefix);
            }
            Ok(())
        }
        SecretInjection::BasicAuth { .. } => Ok(()),
    }
}

fn is_valid_header_name(header: &str) -> bool {
    !header.is_empty()
        && header.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Validates every field of a secret definition.
pub fn validate_secret(
    name: &str,
    value: &str,
    hosts: &[String],
    injection: &SecretInjection,
) -> Result<(), SecretValidationError> {
    validate_secret_name(name)?;
    validate_secret_value(value)?;
    validate_secret_hosts(hosts)?;
    validate_secret_injection(injection)?;
    Ok(())
}

/// A stored secret without its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRow {
    /// Secret id.
    pub id: SecretId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owner scope.
    pub owner: SecretOwner,
    /// Secret name.
    pub name: String,
    /// Hosts the secret may be sent to.
    pub hosts: Vec<String>,
    /// How the secret is attached to a request.
    pub injection: SecretInjection,
    /// Principal that created the secret.
    pub created_by: String,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last update time.
    pub updated_at: OffsetDateTime,
    /// When the secret was last reported used.
    pub last_used_at: Option<OffsetDateTime>,
}

/// A resolved secret with its decrypted value, for node delivery only.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretMaterial {
    /// Secret id.
    pub id: SecretId,
    /// Owner scope.
    pub owner: SecretOwner,
    /// Secret name.
    pub name: String,
    /// Hosts the secret may be sent to.
    pub hosts: Vec<String>,
    /// How the secret is attached to a request.
    pub injection: SecretInjection,
    /// Decrypted secret value.
    pub value: String,
}

impl fmt::Debug for SecretMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretMaterial")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("name", &self.name)
            .field("hosts", &self.hosts)
            .field("injection", &self.injection)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Selects the secrets that apply to `principal` in `org_id`.
///
/// Organisation secrets apply to every principal in the org; personal and
/// service-account secrets apply only to their owner. A principal's secret
/// overrides an organisation secret with the same name. Results are sorted by
/// name.
#[must_use]
pub fn resolve_secret_materials(
    org_id: OrgId,
    principal: Principal,
    candidates: Vec<SecretMaterial>,
) -> Vec<SecretMaterial> {
    let mut org_scoped = BTreeMap::new();
    let mut principal_scoped = BTreeMap::new();
    for candidate in candidates {
        let applies_org = candidate.owner == SecretOwner::Org(org_id);
        let applies_principal = match principal {
            Principal::User(id) => candidate.owner == SecretOwner::User(id),
            Principal::ServiceAccount(id) => candidate.owner == SecretOwner::ServiceAccount(id),
        };
        if applies_org {
            org_scoped.insert(candidate.name.clone(), candidate);
        } else if applies_principal {
            principal_scoped.insert(candidate.name.clone(), candidate);
        }
    }
    for (name, candidate) in org_scoped {
        principal_scoped.entry(name).or_insert(candidate);
    }
    principal_scoped.into_values().collect()
}

/// A Postgres-backed repository for encrypted secrets.
#[derive(Clone)]
pub struct Secrets {
    db: Db,
    key: SecretKey,
}

impl Secrets {
    /// Creates a secret repository backed by `db` and `key`.
    #[must_use]
    pub fn new(db: Db, key: SecretKey) -> Self {
        Self { db, key }
    }

    /// Returns an audit log backed by the same database.
    #[must_use]
    pub fn audit_log(&self) -> AuditLog {
        AuditLog::new(self.db.clone())
    }

    /// Creates a secret and records the change.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        org: OrgId,
        owner: SecretOwner,
        name: &str,
        hosts: Vec<String>,
        injection: SecretInjection,
        value: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<SecretRow> {
        validate_secret(name, value, &hosts, &injection)
            .map_err(|error| StoreError::Conflict(error.to_string()))?;
        let id = SecretId::new();
        let encrypted = self.encrypt(id, value)?;
        let injection_json = serde_json::to_value(&injection)
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let created_by = actor_string(actor);
        let detail = serde_json::json!({
            "name": name,
            "owner_kind": owner.kind().as_str(),
            "owner_id": owner.id_string(),
            "hosts": hosts,
            "injection": injection_json,
        });
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO secrets
             (id, org_id, owner_kind, owner_id, name, hosts, injection,
              value_encrypted, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING id, org_id, owner_kind, owner_id, name, hosts, injection,
                       created_by, created_at, updated_at, last_used_at",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(owner.kind().as_str())
        .bind(owner.id_uuid())
        .bind(name)
        .bind(&hosts)
        .bind(injection_json)
        .bind(encrypted)
        .bind(&created_by)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::SecretCreated,
                &id.to_string(),
                detail,
                context,
            )
            .await?;
        tx.commit().await.store()?;
        secret_row_from_row(&row)
    }

    /// Lists the secrets for one owner, ordered by name.
    pub async fn list_for_owner(
        &self,
        org: OrgId,
        owner: SecretOwner,
    ) -> StoreResult<Vec<SecretRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, owner_kind, owner_id, name, hosts, injection,
                    created_by, created_at, updated_at, last_used_at
             FROM secrets
             WHERE org_id = $1 AND owner_kind = $2 AND owner_id = $3
             ORDER BY name ASC, id ASC",
        )
        .bind(org.as_uuid())
        .bind(owner.kind().as_str())
        .bind(owner.id_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(secret_row_from_row).collect()
    }

    /// Returns one secret in `org` without its value.
    pub async fn get(&self, org: OrgId, id: SecretId) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query(
            "SELECT id, org_id, owner_kind, owner_id, name, hosts, injection,
                    created_by, created_at, updated_at, last_used_at
             FROM secrets
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(secret_row_from_row).transpose()
    }

    /// Replaces the provided fields of a secret and records which changed.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_audited(
        &self,
        org: OrgId,
        id: SecretId,
        value: Option<&str>,
        hosts: Option<Vec<String>>,
        injection: Option<SecretInjection>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<SecretRow> {
        if let Some(value) = value {
            validate_secret_value(value)
                .map_err(|error| StoreError::Conflict(error.to_string()))?;
        }
        if let Some(hosts) = &hosts {
            validate_secret_hosts(hosts)
                .map_err(|error| StoreError::Conflict(error.to_string()))?;
        }
        if let Some(injection) = &injection {
            validate_secret_injection(injection)
                .map_err(|error| StoreError::Conflict(error.to_string()))?;
        }
        let encrypted = match value {
            Some(value) => Some(self.encrypt(id, value)?),
            None => None,
        };
        let injection_json = match &injection {
            Some(injection) => Some(
                serde_json::to_value(injection)
                    .map_err(|error| StoreError::Backend(Box::new(error)))?,
            ),
            None => None,
        };
        let mut tx = self.db.pool().begin().await.store()?;
        let existing = sqlx::query(
            "SELECT id, org_id, owner_kind, owner_id, name, hosts, injection,
                    created_by, created_at, updated_at, last_used_at
             FROM secrets
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let existing_row = secret_row_from_row(&existing)?;
        let mut changed = Vec::new();
        if encrypted.is_some() {
            changed.push("value");
        }
        let hosts_changed = hosts
            .as_ref()
            .is_some_and(|hosts| *hosts != existing_row.hosts);
        if hosts_changed {
            changed.push("hosts");
        }
        let injection_changed = injection
            .as_ref()
            .is_some_and(|injection| *injection != existing_row.injection);
        if injection_changed {
            changed.push("injection");
        }
        if changed.is_empty() {
            return Ok(existing_row);
        }
        let update_hosts = hosts_changed.then_some(hosts).flatten();
        let update_injection = injection_changed.then_some(injection_json).flatten();
        let row = sqlx::query(
            "UPDATE secrets
             SET value_encrypted = COALESCE($2, value_encrypted),
                 hosts = COALESCE($3, hosts),
                 injection = COALESCE($4, injection),
                 updated_at = now()
             WHERE id = $1
             RETURNING id, org_id, owner_kind, owner_id, name, hosts, injection,
                       created_by, created_at, updated_at, last_used_at",
        )
        .bind(id.as_uuid())
        .bind(encrypted)
        .bind(update_hosts)
        .bind(update_injection)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::SecretUpdated,
                &id.to_string(),
                serde_json::json!({"changed": changed}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        secret_row_from_row(&row)
    }

    /// Deletes a secret in `org` and records it, returning the deleted row.
    pub async fn delete_audited(
        &self,
        org: OrgId,
        id: SecretId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<SecretRow> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT id, org_id, owner_kind, owner_id, name, hosts, injection,
                    created_by, created_at, updated_at, last_used_at
             FROM secrets
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let secret = secret_row_from_row(&row)?;
        sqlx::query("DELETE FROM secrets WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::SecretDeleted,
                &id.to_string(),
                serde_json::json!({
                    "name": secret.name,
                    "owner_kind": secret.owner.kind().as_str(),
                    "owner_id": secret.owner.id_string(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(secret)
    }

    /// Resolves and decrypts the secrets that apply to `principal` in `org`.
    ///
    /// The returned material is for delivery to a node and must never be
    /// returned from an API.
    pub async fn resolve_for_principal(
        &self,
        org: OrgId,
        principal: Principal,
    ) -> StoreResult<Vec<SecretMaterial>> {
        let (owner_kind, owner_id) = match principal {
            Principal::User(id) => (SecretOwnerKind::User.as_str(), id.as_uuid()),
            Principal::ServiceAccount(id) => {
                (SecretOwnerKind::ServiceAccount.as_str(), id.as_uuid())
            }
        };
        let rows = sqlx::query(
            "SELECT id, org_id, owner_kind, owner_id, name, hosts, injection, value_encrypted
             FROM secrets
             WHERE org_id = $1
               AND ((owner_kind = 'org' AND owner_id = $1)
                    OR (owner_kind = $2 AND owner_id = $3))
             ORDER BY name ASC, id ASC",
        )
        .bind(org.as_uuid())
        .bind(owner_kind)
        .bind(owner_id)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = SecretId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let owner_kind_name: String = row.try_get("owner_kind").store()?;
            let owner_id_value: Uuid = row.try_get("owner_id").store()?;
            let injection_value: Value = row.try_get("injection").store()?;
            let injection: SecretInjection = serde_json::from_value(injection_value)
                .map_err(|error| StoreError::Backend(Box::new(error)))?;
            let encrypted: Vec<u8> = row.try_get("value_encrypted").store()?;
            candidates.push(SecretMaterial {
                id,
                owner: SecretOwner::from_columns(&owner_kind_name, owner_id_value)?,
                name: row.try_get("name").store()?,
                hosts: row.try_get("hosts").store()?,
                injection,
                value: self.decrypt(id, &encrypted)?,
            });
        }
        Ok(resolve_secret_materials(org, principal, candidates))
    }

    /// Bumps a secret's `last_used_at` and records the use in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_use_audited(
        &self,
        org: OrgId,
        secret_id: SecretId,
        computer_id: ComputerId,
        session_id: Option<SessionId>,
        name: &str,
        host: &str,
        count: u64,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.store()?;
        let result = sqlx::query(
            "UPDATE secrets
             SET last_used_at = now()
             WHERE id = $1 AND org_id = $2",
        )
        .bind(secret_id.as_uuid())
        .bind(org.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::SecretUsed,
                &secret_id.to_string(),
                serde_json::json!({
                    "computer_id": computer_id.to_string(),
                    "session_id": session_id.map(|id| id.to_string()),
                    "name": name,
                    "host": host,
                    "count": count,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    pub(crate) fn encrypt(&self, id: SecretId, value: &str) -> StoreResult<Vec<u8>> {
        let cipher = XChaCha20Poly1305::new_from_slice(self.key.as_bytes())
            .expect("secret key is always 32 bytes");
        let mut nonce_bytes = [0_u8; NONCE_BYTES];
        let mut rng = SysRng;
        rng.try_fill_bytes(&mut nonce_bytes)
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let nonce = XNonce::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: value.as_bytes(),
                    aad: id.as_uuid().as_bytes(),
                },
            )
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let mut encrypted = Vec::with_capacity(NONCE_BYTES + ciphertext.len());
        encrypted.extend_from_slice(&nonce_bytes);
        encrypted.extend_from_slice(&ciphertext);
        Ok(encrypted)
    }

    pub(crate) fn decrypt(&self, id: SecretId, encrypted: &[u8]) -> StoreResult<String> {
        if encrypted.len() < NONCE_BYTES {
            return Err(StoreError::Backend(Box::new(SecretDecryptionFailed)));
        }
        let (nonce_bytes, ciphertext) = encrypted.split_at(NONCE_BYTES);
        let nonce = XNonce::try_from(nonce_bytes)
            .map_err(|_| StoreError::Backend(Box::new(SecretDecryptionFailed)))?;
        let cipher = XChaCha20Poly1305::new_from_slice(self.key.as_bytes())
            .expect("secret key is always 32 bytes");
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad: id.as_uuid().as_bytes(),
                },
            )
            .map_err(|_| StoreError::Backend(Box::new(SecretDecryptionFailed)))?;
        String::from_utf8(plaintext)
            .map_err(|_| StoreError::Backend(Box::new(SecretDecryptionFailed)))
    }
}

fn actor_string(actor: AuditActor) -> String {
    match actor {
        AuditActor::User(id) => id.to_string(),
        AuditActor::ServiceAccount(id) => id.to_string(),
        AuditActor::System => "system".to_owned(),
        AuditActor::Cli => "cli".to_owned(),
        AuditActor::Agent(id) => id.to_string(),
    }
}

fn secret_row_from_row(row: &PgRow) -> StoreResult<SecretRow> {
    let owner_kind: String = row.try_get("owner_kind").store()?;
    let owner_id: Uuid = row.try_get("owner_id").store()?;
    let injection_value: Value = row.try_get("injection").store()?;
    let injection: SecretInjection = serde_json::from_value(injection_value)
        .map_err(|error| StoreError::Backend(Box::new(error)))?;
    Ok(SecretRow {
        id: SecretId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        owner: SecretOwner::from_columns(&owner_kind, owner_id)?,
        name: row.try_get("name").store()?,
        hosts: row.try_get("hosts").store()?,
        injection,
        created_by: row.try_get("created_by").store()?,
        created_at: row.try_get("created_at").store()?,
        updated_at: row.try_get("updated_at").store()?,
        last_used_at: row.try_get("last_used_at").store()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audit::AuditFilter, tenancy::Tenancy, testing::test_db};

    const KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_KEY_HEX: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn key() -> SecretKey {
        SecretKey::from_hex(KEY_HEX).expect("valid key")
    }

    fn bearer(prefix: &str) -> SecretInjection {
        SecretInjection::Header {
            header: "authorization".to_owned(),
            prefix: prefix.to_owned(),
        }
    }

    async fn org(db: &Db, slug: &str) -> OrgId {
        Tenancy::new(db.clone())
            .create_org(slug, slug)
            .await
            .expect("creates org")
            .id
    }

    #[test]
    fn name_value_hosts_and_injection_validation_rules() {
        for good in ["A", "_X", "API_KEY_2", &"A".repeat(128)] {
            assert!(validate_secret_name(good).is_ok(), "{good}");
        }
        for bad in ["", "a", "1A", "A-B", "A B", &"A".repeat(129)] {
            assert!(validate_secret_name(bad).is_err(), "{bad}");
        }
        assert!(validate_secret_value("x").is_ok());
        assert!(validate_secret_value(&"x".repeat(10_000)).is_ok());
        assert!(validate_secret_value("").is_err());
        assert!(validate_secret_value(&"x".repeat(10_001)).is_err());

        let host = |value: &str| vec![value.to_owned()];
        for good in [
            "example.com",
            "api.example.com",
            "*.example.com",
            "localhost",
        ] {
            assert!(validate_secret_hosts(&host(good)).is_ok(), "{good}");
        }
        for bad in [
            "",
            "*",
            "*.",
            "*.com",
            "*.co.uk",
            "*.example",
            "*.example.com/path",
            "https://example.com",
            "example.com:443",
            "example.com/path",
            "EXAMPLE.com",
            "bad host",
            "-bad.example",
            "bad-.example",
            "a..b",
            "10.0.0.1",
            "*.10.0.0.1",
        ] {
            assert!(validate_secret_hosts(&host(bad)).is_err(), "{bad}");
        }
        assert!(validate_secret_hosts(&[]).is_err());
        let too_many = (0..33).map(|i| format!("h{i}.example")).collect::<Vec<_>>();
        assert!(validate_secret_hosts(&too_many).is_err());

        assert!(validate_secret_injection(&bearer("Bearer ")).is_ok());
        assert!(
            validate_secret_injection(&SecretInjection::Header {
                header: "x-api-key".to_owned(),
                prefix: String::new(),
            })
            .is_ok()
        );
        assert!(
            validate_secret_injection(&SecretInjection::BasicAuth {
                username: "git".to_owned(),
            })
            .is_ok()
        );
        for bad_header in [
            "",
            "Authorization",
            "bad header",
            "host",
            "content-length",
            "connection",
            "transfer-encoding",
        ] {
            assert!(
                validate_secret_injection(&SecretInjection::Header {
                    header: bad_header.to_owned(),
                    prefix: "Bearer ".to_owned(),
                })
                .is_err(),
                "{bad_header}"
            );
        }
        assert!(
            validate_secret_injection(&SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer\r\nX-Evil: 1".to_owned(),
            })
            .is_err()
        );
    }

    #[test]
    fn resolution_table_selects_principal_and_org_secrets_with_precedence() {
        let org_id = OrgId::new();
        let other_org = OrgId::new();
        let user_id = UserId::new();
        let other_user = UserId::new();
        let service_account = ServiceAccountId::new();
        let other_service_account = ServiceAccountId::new();

        let material = |owner: SecretOwner, name: &str, value: &str| SecretMaterial {
            id: SecretId::new(),
            owner,
            name: name.to_owned(),
            hosts: vec!["api.example.com".to_owned()],
            injection: bearer("Bearer "),
            value: value.to_owned(),
        };
        let candidates = || {
            vec![
                material(SecretOwner::Org(org_id), "SHARED", "org-shared"),
                material(SecretOwner::Org(org_id), "ONLY_ORG", "org-only"),
                material(SecretOwner::Org(other_org), "OTHER_ORG", "other-org"),
                material(SecretOwner::User(user_id), "SHARED", "user-shared"),
                material(SecretOwner::User(user_id), "PERSONAL", "user-personal"),
                material(SecretOwner::User(other_user), "OTHER_USER", "other-user"),
                material(
                    SecretOwner::ServiceAccount(service_account),
                    "SHARED",
                    "sa-shared",
                ),
                material(
                    SecretOwner::ServiceAccount(service_account),
                    "BOT",
                    "sa-bot",
                ),
                material(
                    SecretOwner::ServiceAccount(other_service_account),
                    "OTHER_BOT",
                    "other-bot",
                ),
            ]
        };

        let cases: Vec<(Principal, Vec<(&str, &str)>)> = vec![
            (
                Principal::User(user_id),
                vec![
                    ("ONLY_ORG", "org-only"),
                    ("PERSONAL", "user-personal"),
                    ("SHARED", "user-shared"),
                ],
            ),
            (
                Principal::User(other_user),
                vec![
                    ("ONLY_ORG", "org-only"),
                    ("OTHER_USER", "other-user"),
                    ("SHARED", "org-shared"),
                ],
            ),
            (
                Principal::ServiceAccount(service_account),
                vec![
                    ("BOT", "sa-bot"),
                    ("ONLY_ORG", "org-only"),
                    ("SHARED", "sa-shared"),
                ],
            ),
            (
                Principal::ServiceAccount(other_service_account),
                vec![
                    ("ONLY_ORG", "org-only"),
                    ("OTHER_BOT", "other-bot"),
                    ("SHARED", "org-shared"),
                ],
            ),
        ];
        for (principal, expected) in cases {
            let resolved = resolve_secret_materials(org_id, principal, candidates());
            let actual: Vec<(&str, &str)> = resolved
                .iter()
                .map(|secret| (secret.name.as_str(), secret.value.as_str()))
                .collect();
            assert_eq!(actual, expected, "{principal:?}");
        }
        assert!(resolve_secret_materials(org_id, Principal::User(user_id), Vec::new()).is_empty());
    }

    #[tokio::test]
    async fn stored_values_are_encrypted_write_only_and_resolve_for_delivery() {
        let Some(db) = test_db().await else { return };
        let org_id = org(&db, "acme").await;
        let user = Tenancy::new(db.clone())
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");
        let secrets = Secrets::new(db.clone(), key());
        let marker = "MARKER-secret-value-4c1d";
        let row = secrets
            .create_audited(
                org_id,
                SecretOwner::User(user.id),
                "API_KEY",
                vec!["api.example.com".to_owned()],
                bearer("Bearer "),
                marker,
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect("creates secret");
        assert_eq!(row.name, "API_KEY");
        assert_eq!(row.last_used_at, None);

        let listed = secrets
            .list_for_owner(org_id, SecretOwner::User(user.id))
            .await
            .expect("lists secrets");
        assert_eq!(listed, vec![row.clone()]);
        let row_json: String =
            sqlx::query_scalar("SELECT row_to_json(s)::text FROM secrets s WHERE id = $1")
                .bind(row.id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads row json");
        assert!(!row_json.contains(marker));
        assert!(!row_json.contains("API_KEY\":\"MARKER"));

        let resolved = secrets
            .resolve_for_principal(org_id, Principal::User(user.id))
            .await
            .expect("resolves");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].value, marker);

        let other = Secrets::new(
            db.clone(),
            SecretKey::from_hex(OTHER_KEY_HEX).expect("valid other key"),
        );
        let error = other
            .resolve_for_principal(org_id, Principal::User(user.id))
            .await
            .expect_err("wrong key cannot decrypt");
        assert!(!error.to_string().contains(marker));

        let duplicate = secrets
            .create_audited(
                org_id,
                SecretOwner::User(user.id),
                "API_KEY",
                vec!["api.example.com".to_owned()],
                bearer("Bearer "),
                "another",
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect_err("duplicate conflicts");
        assert!(matches!(duplicate, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn update_records_changed_fields_and_use_bumps_last_used_at() {
        let Some(db) = test_db().await else { return };
        let org_id = org(&db, "acme").await;
        let user = Tenancy::new(db.clone())
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("creates user");
        let secrets = Secrets::new(db.clone(), key());
        let row = secrets
            .create_audited(
                org_id,
                SecretOwner::Org(org_id),
                "TOKEN",
                vec!["api.example.com".to_owned()],
                bearer("Bearer "),
                "first-value",
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect("creates secret");
        let updated = secrets
            .update_audited(
                org_id,
                row.id,
                Some("second-value"),
                Some(vec!["other.example.com".to_owned()]),
                Some(SecretInjection::BasicAuth {
                    username: "git".to_owned(),
                }),
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect("updates secret");
        assert_eq!(updated.hosts, vec!["other.example.com".to_owned()]);
        assert_eq!(
            updated.injection,
            SecretInjection::BasicAuth {
                username: "git".to_owned()
            }
        );
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.updated' AND target = $1",
        )
        .bind(row.id.to_string())
        .fetch_one(db.pool())
        .await
        .expect("reads audit detail");
        assert_eq!(
            detail["changed"],
            serde_json::json!(["value", "hosts", "injection"])
        );
        assert!(!detail.to_string().contains("second-value"));

        let computer = ComputerId::new();
        let session = SessionId::new();
        let recorded = secrets
            .record_use_audited(
                org_id,
                row.id,
                computer,
                Some(session),
                "TOKEN",
                "other.example.com",
                3,
                AuditActor::System,
                &AuditContext {
                    computer_id: Some(computer),
                    session_id: Some(session),
                    ..AuditContext::default()
                },
            )
            .await
            .expect("records use");
        assert!(recorded);
        let used = secrets
            .get(org_id, row.id)
            .await
            .expect("gets secret")
            .expect("secret exists");
        assert!(used.last_used_at.is_some());
        let page = secrets
            .audit_log()
            .list(
                org_id,
                &AuditFilter {
                    action: Some("secret.used".to_owned()),
                    ..AuditFilter::default()
                },
                10,
            )
            .await
            .expect("lists audit");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].detail["count"], 3);
        assert_eq!(page.events[0].detail["session_id"], session.to_string());

        let deleted = secrets
            .delete_audited(
                org_id,
                row.id,
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect("deletes secret");
        assert_eq!(deleted.id, row.id);
        assert_eq!(
            secrets.get(org_id, row.id).await.expect("gets deleted"),
            None
        );
    }
}
