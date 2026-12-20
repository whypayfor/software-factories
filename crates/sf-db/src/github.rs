//! Postgres-backed GitHub App, installation and link state storage.

use std::fmt;

use rand::{TryRng, rngs::SysRng};
use sf_core::{
    ids::{OrgId, SecretId, UserId},
    store::{StoreError, StoreResult},
};
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
    providers::SecretKey,
    secrets::Secrets,
};

const PRIVATE_KEY_AAD: u128 = 0x6769_7468_7562_5f61_7070_0000_0000_0001;
const CLIENT_SECRET_AAD: u128 = 0x6769_7468_7562_5f61_7070_0000_0000_0002;
const WEBHOOK_SECRET_AAD: u128 = 0x6769_7468_7562_5f61_7070_0000_0000_0003;
const STATE_BYTES: usize = 32;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// Whether a GitHub installation is on an organisation or a user account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GithubAccountKind {
    /// An organisation account.
    Organization,
    /// A personal user account.
    User,
}

impl GithubAccountKind {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Organization => "organization",
            Self::User => "user",
        }
    }

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "organization" => Ok(Self::Organization),
            "user" => Ok(Self::User),
            other => Err(StoreError::Backend(Box::new(UnknownAccountKind(
                other.to_owned(),
            )))),
        }
    }
}

/// What a single-use GitHub link state was created for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GithubLinkStatePurpose {
    /// Creating the instance's GitHub App from a manifest.
    CreateApp,
    /// Installing the GitHub App and linking the installation.
    Install,
    /// Linking an existing installation through OAuth.
    Link,
}

impl GithubLinkStatePurpose {
    /// The stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreateApp => "create_app",
            Self::Install => "install",
            Self::Link => "link",
        }
    }

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "create_app" => Ok(Self::CreateApp),
            "install" => Ok(Self::Install),
            "link" => Ok(Self::Link),
            other => Err(StoreError::Backend(Box::new(UnknownStatePurpose(
                other.to_owned(),
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown github account kind: {0}")]
struct UnknownAccountKind(String);

#[derive(Debug, thiserror::Error)]
#[error("unknown github link state purpose: {0}")]
struct UnknownStatePurpose(String);

/// Why a GitHub link state could not be consumed.
#[derive(Debug, thiserror::Error)]
pub enum GithubStateError {
    /// No state with that hash exists.
    #[error("github state not found")]
    NotFound,
    /// The state was already consumed.
    #[error("github state already used")]
    Used,
    /// The state is past its expiry.
    #[error("github state expired")]
    Expired,
    /// The storage backend failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The instance's GitHub App without its secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubApp {
    /// GitHub's numeric App id.
    pub app_id: i64,
    /// GitHub's App slug.
    pub slug: String,
    /// OAuth client id.
    pub client_id: String,
    /// Bot user id, used for commit identity.
    pub bot_user_id: i64,
    /// GitHub web base URL.
    pub web_url: String,
    /// GitHub API base URL.
    pub api_url: String,
    /// Whether webhooks are enabled for the App.
    pub webhooks_enabled: bool,
    /// User who created the App.
    pub created_by: UserId,
    /// Creation time.
    pub created_at: OffsetDateTime,
}

/// The instance's GitHub App with its decrypted secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct GithubAppCredentials {
    /// Non-secret App fields.
    pub app: GithubApp,
    /// Decrypted PKCS#1 private key PEM.
    pub private_key: String,
    /// Decrypted OAuth client secret.
    pub client_secret: String,
    /// Decrypted webhook secret.
    pub webhook_secret: String,
}

impl fmt::Debug for GithubAppCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubAppCredentials")
            .field("app", &self.app)
            .field("private_key", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .finish()
    }
}

/// Fields for storing a newly created GitHub App.
#[derive(Clone)]
pub struct NewGithubApp {
    /// GitHub's numeric App id.
    pub app_id: i64,
    /// GitHub's App slug.
    pub slug: String,
    /// OAuth client id.
    pub client_id: String,
    /// Bot user id.
    pub bot_user_id: i64,
    /// GitHub web base URL.
    pub web_url: String,
    /// GitHub API base URL.
    pub api_url: String,
    /// Private key PEM.
    pub private_key: String,
    /// OAuth client secret.
    pub client_secret: String,
    /// Webhook secret.
    pub webhook_secret: String,
    /// Whether webhooks are enabled.
    pub webhooks_enabled: bool,
    /// User who created the App.
    pub created_by: UserId,
}

/// A GitHub App installation linked to an organisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubInstallation {
    /// GitHub's installation id.
    pub installation_id: i64,
    /// Organisation that owns the link.
    pub org_id: OrgId,
    /// GitHub account id.
    pub account_id: i64,
    /// GitHub account login.
    pub account_login: String,
    /// Whether the account is an organisation or a user.
    pub account_kind: GithubAccountKind,
    /// When GitHub reported the installation suspended.
    pub suspended_at: Option<OffsetDateTime>,
    /// Local user who linked it.
    pub linked_by: UserId,
    /// When it was linked.
    pub linked_at: OffsetDateTime,
}

/// Fields for linking a GitHub App installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGithubInstallation {
    /// GitHub's installation id.
    pub installation_id: i64,
    /// Organisation that owns the link.
    pub org_id: OrgId,
    /// GitHub account id.
    pub account_id: i64,
    /// GitHub account login.
    pub account_login: String,
    /// Whether the account is an organisation or a user.
    pub account_kind: GithubAccountKind,
    /// When GitHub reported the installation suspended.
    pub suspended_at: Option<OffsetDateTime>,
    /// Local user who linked it.
    pub linked_by: UserId,
}

/// A single-use state row for a GitHub browser flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubLinkState {
    /// What the state was created for.
    pub purpose: GithubLinkStatePurpose,
    /// Organisation for install and link flows.
    pub org_id: Option<OrgId>,
    /// Local user who started the flow.
    pub user_id: UserId,
    /// GitHub web base URL captured when creating the App.
    pub web_url: Option<String>,
    /// GitHub API base URL captured when creating the App.
    pub api_url: Option<String>,
    /// Expiry time.
    pub expires_at: OffsetDateTime,
    /// When the state was consumed.
    pub used_at: Option<OffsetDateTime>,
}

/// A Postgres-backed repository for the GitHub App, installations and states.
#[derive(Clone)]
pub struct GithubStore {
    db: Db,
    secrets: Secrets,
}

impl GithubStore {
    /// Creates a GitHub store backed by `db` and the instance secret `key`.
    #[must_use]
    pub fn new(db: Db, key: SecretKey) -> Self {
        let secrets = Secrets::new(db.clone(), key);
        Self { db, secrets }
    }

    /// Creates a GitHub store sharing an existing secrets repository.
    #[must_use]
    pub fn from_secrets(db: Db, secrets: Secrets) -> Self {
        Self { db, secrets }
    }

    /// Returns the instance's GitHub App without its secrets, if configured.
    pub async fn app(&self) -> StoreResult<Option<GithubApp>> {
        read_app(&self.db).await
    }

    /// Returns the instance's GitHub App without its secrets using only `db`.
    pub async fn read_app(db: Db) -> StoreResult<Option<GithubApp>> {
        read_app(&db).await
    }

    /// Returns the instance's GitHub App with decrypted secrets, if configured.
    pub async fn credentials(&self) -> StoreResult<Option<GithubAppCredentials>> {
        let row = sqlx::query(
            "SELECT app_id, slug, client_id, bot_user_id, web_url, api_url,
                    private_key_enc, client_secret_enc, webhook_secret_enc,
                    webhooks_enabled, created_by, created_at
             FROM github_app
             WHERE id = 1",
        )
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let app = app_from_row(&row)?;
        let private_key_enc: Vec<u8> = row.try_get("private_key_enc").store()?;
        let client_secret_enc: Vec<u8> = row.try_get("client_secret_enc").store()?;
        let webhook_secret_enc: Vec<u8> = row.try_get("webhook_secret_enc").store()?;
        let private_key = self.secrets.decrypt(
            SecretId::from_uuid(Uuid::from_u128(PRIVATE_KEY_AAD)),
            &private_key_enc,
        )?;
        let client_secret = self.secrets.decrypt(
            SecretId::from_uuid(Uuid::from_u128(CLIENT_SECRET_AAD)),
            &client_secret_enc,
        )?;
        let webhook_secret = self.secrets.decrypt(
            SecretId::from_uuid(Uuid::from_u128(WEBHOOK_SECRET_AAD)),
            &webhook_secret_enc,
        )?;
        Ok(Some(GithubAppCredentials {
            app,
            private_key,
            client_secret,
            webhook_secret,
        }))
    }

    /// Stores the instance's GitHub App and records its creation.
    pub async fn create_app_audited(
        &self,
        app: NewGithubApp,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<GithubApp> {
        let private_key_enc = self.secrets.encrypt(
            SecretId::from_uuid(Uuid::from_u128(PRIVATE_KEY_AAD)),
            &app.private_key,
        )?;
        let client_secret_enc = self.secrets.encrypt(
            SecretId::from_uuid(Uuid::from_u128(CLIENT_SECRET_AAD)),
            &app.client_secret,
        )?;
        let webhook_secret_enc = self.secrets.encrypt(
            SecretId::from_uuid(Uuid::from_u128(WEBHOOK_SECRET_AAD)),
            &app.webhook_secret,
        )?;
        let now = OffsetDateTime::now_utc();
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO github_app
             (id, app_id, slug, client_id, bot_user_id, web_url, api_url,
              private_key_enc, client_secret_enc, webhook_secret_enc,
              webhooks_enabled, created_by, created_at)
             VALUES (1, $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             RETURNING app_id, slug, client_id, bot_user_id, web_url, api_url,
                       webhooks_enabled, created_by, created_at",
        )
        .bind(app.app_id)
        .bind(&app.slug)
        .bind(&app.client_id)
        .bind(app.bot_user_id)
        .bind(&app.web_url)
        .bind(&app.api_url)
        .bind(private_key_enc)
        .bind(client_secret_enc)
        .bind(webhook_secret_enc)
        .bind(app.webhooks_enabled)
        .bind(app.created_by.as_uuid())
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::GithubAppCreated,
                &app.app_id.to_string(),
                serde_json::json!({
                    "app_id": app.app_id,
                    "slug": app.slug,
                    "web_url": app.web_url,
                    "api_url": app.api_url,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        app_from_row(&row)
    }

    /// Deletes the stored App, every linked installation and every link state, and records the removal.
    pub async fn remove_app_audited(
        &self,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<(GithubApp, Vec<GithubInstallation>)> {
        let mut tx = self.db.pool().begin().await.store()?;
        let app_row = sqlx::query(
            "SELECT app_id, slug, client_id, bot_user_id, web_url, api_url,
                    webhooks_enabled, created_by, created_at
             FROM github_app
             WHERE id = 1
             FOR UPDATE",
        )
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let app = app_from_row(&app_row)?;
        let installation_rows = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by, linked_at
             FROM github_installations
             ORDER BY installation_id ASC
             FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await
        .store()?;
        let installations = installation_rows
            .iter()
            .map(installation_from_row)
            .collect::<StoreResult<Vec<_>>>()?;
        sqlx::query("DELETE FROM github_installations")
            .execute(&mut *tx)
            .await
            .store()?;
        sqlx::query("DELETE FROM github_link_states")
            .execute(&mut *tx)
            .await
            .store()?;
        sqlx::query("DELETE FROM github_app WHERE id = 1")
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::GithubAppRemoved,
                &app.app_id.to_string(),
                serde_json::json!({
                    "app_id": app.app_id,
                    "slug": app.slug,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok((app, installations))
    }

    /// Generates and stores a single-use state, returning its raw value.
    pub async fn create_state(
        &self,
        purpose: GithubLinkStatePurpose,
        org_id: Option<OrgId>,
        user_id: UserId,
        web_url: Option<&str>,
        api_url: Option<&str>,
        ttl: time::Duration,
    ) -> StoreResult<String> {
        let mut bytes = [0_u8; STATE_BYTES];
        let mut rng = SysRng;
        rng.try_fill_bytes(&mut bytes)
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let state = hex::encode(bytes);
        let state_hash = Sha256::digest(state.as_bytes()).to_vec();
        let expires_at = OffsetDateTime::now_utc() + ttl;
        sqlx::query(
            "INSERT INTO github_link_states
             (state_hash, purpose, org_id, user_id, web_url, api_url, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(state_hash)
        .bind(purpose.as_str())
        .bind(org_id.map(|org| org.as_uuid()))
        .bind(user_id.as_uuid())
        .bind(web_url)
        .bind(api_url)
        .bind(expires_at)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(state)
    }

    /// Atomically consumes a single-use state if it exists, is unused and is unexpired.
    pub async fn consume_state(
        &self,
        raw_state: &str,
    ) -> Result<GithubLinkState, GithubStateError> {
        let state_hash = Sha256::digest(raw_state.as_bytes()).to_vec();
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let row = sqlx::query(
            "SELECT purpose, org_id, user_id, web_url, api_url, expires_at, used_at
             FROM github_link_states
             WHERE state_hash = $1
             FOR UPDATE",
        )
        .bind(&state_hash)
        .fetch_optional(&mut *tx)
        .await
        .store()
        .map_err(GithubStateError::from)?;
        let Some(row) = row else {
            return Err(GithubStateError::NotFound);
        };
        let state = state_from_row(&row).map_err(GithubStateError::from)?;
        if state.used_at.is_some() {
            return Err(GithubStateError::Used);
        }
        let now = OffsetDateTime::now_utc();
        if state.expires_at <= now {
            return Err(GithubStateError::Expired);
        }
        sqlx::query("UPDATE github_link_states SET used_at = $2 WHERE state_hash = $1")
            .bind(&state_hash)
            .bind(now)
            .execute(&mut *tx)
            .await
            .store()
            .map_err(GithubStateError::from)?;
        tx.commit().await.map_err(store_error)?;
        Ok(GithubLinkState {
            used_at: Some(now),
            ..state
        })
    }

    /// Returns the installation linked to `org`, if any.
    pub async fn installation_for_org(
        &self,
        org: OrgId,
    ) -> StoreResult<Option<GithubInstallation>> {
        let row = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by, linked_at
             FROM github_installations
             WHERE org_id = $1",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(installation_from_row).transpose()
    }

    /// Lists every linked GitHub App installation.
    pub async fn list_installations(&self) -> StoreResult<Vec<GithubInstallation>> {
        let rows = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by, linked_at
             FROM github_installations
             ORDER BY installation_id ASC",
        )
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(installation_from_row).collect()
    }

    /// Returns whether `user` is a member of any goal in `org`.
    pub async fn user_is_goal_member_in_org(&self, org: OrgId, user: UserId) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM goal_members m
                 JOIN goals g ON g.id = m.goal_id
                 WHERE g.org_id = $1 AND m.user_id = $2
             )",
        )
        .bind(org.as_uuid())
        .bind(user.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()
    }

    /// Returns the installation with `installation_id`, if linked anywhere.
    pub async fn installation_by_id(
        &self,
        installation_id: i64,
    ) -> StoreResult<Option<GithubInstallation>> {
        let row = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by, linked_at
             FROM github_installations
             WHERE installation_id = $1",
        )
        .bind(installation_id)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(installation_from_row).transpose()
    }

    /// Links an installation to an organisation and records the link.
    pub async fn link_installation_audited(
        &self,
        installation: NewGithubInstallation,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<GithubInstallation> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "INSERT INTO github_installations
             (installation_id, org_id, account_id, account_login, account_kind,
              suspended_at, linked_by, linked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             RETURNING installation_id, org_id, account_id, account_login, account_kind,
                       suspended_at, linked_by, linked_at",
        )
        .bind(installation.installation_id)
        .bind(installation.org_id.as_uuid())
        .bind(installation.account_id)
        .bind(&installation.account_login)
        .bind(installation.account_kind.as_str())
        .bind(installation.suspended_at)
        .bind(installation.linked_by.as_uuid())
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(installation.org_id),
                actor,
                AuditAction::GithubInstallationLinked,
                &installation.installation_id.to_string(),
                serde_json::json!({
                    "org_id": installation.org_id.to_string(),
                    "account_id": installation.account_id,
                    "account_login": installation.account_login,
                    "account_kind": installation.account_kind.as_str(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        installation_from_row(&row)
    }

    /// Unlinks the installation owned by `org` and records the change.
    pub async fn unlink_installation_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<GithubInstallation> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by, linked_at
             FROM github_installations
             WHERE org_id = $1
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(StoreError::NotFound)?;
        let installation = installation_from_row(&row)?;
        sqlx::query("DELETE FROM github_installations WHERE installation_id = $1")
            .bind(installation.installation_id)
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GithubInstallationUnlinked,
                &installation.installation_id.to_string(),
                serde_json::json!({
                    "account_id": installation.account_id,
                    "account_login": installation.account_login,
                    "account_kind": installation.account_kind.as_str(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(installation)
    }
}

async fn read_app(db: &Db) -> StoreResult<Option<GithubApp>> {
    let row = sqlx::query(
        "SELECT app_id, slug, client_id, bot_user_id, web_url, api_url,
                webhooks_enabled, created_by, created_at
         FROM github_app
         WHERE id = 1",
    )
    .fetch_optional(db.pool())
    .await
    .store()?;
    row.as_ref().map(app_from_row).transpose()
}

fn app_from_row(row: &PgRow) -> StoreResult<GithubApp> {
    Ok(GithubApp {
        app_id: row.try_get("app_id").store()?,
        slug: row.try_get("slug").store()?,
        client_id: row.try_get("client_id").store()?,
        bot_user_id: row.try_get("bot_user_id").store()?,
        web_url: row.try_get("web_url").store()?,
        api_url: row.try_get("api_url").store()?,
        webhooks_enabled: row.try_get("webhooks_enabled").store()?,
        created_by: UserId::from_uuid(row.try_get::<Uuid, _>("created_by").store()?),
        created_at: row.try_get("created_at").store()?,
    })
}

fn installation_from_row(row: &PgRow) -> StoreResult<GithubInstallation> {
    let account_kind: String = row.try_get("account_kind").store()?;
    Ok(GithubInstallation {
        installation_id: row.try_get("installation_id").store()?,
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        account_id: row.try_get("account_id").store()?,
        account_login: row.try_get("account_login").store()?,
        account_kind: GithubAccountKind::from_str(&account_kind)?,
        suspended_at: row.try_get("suspended_at").store()?,
        linked_by: UserId::from_uuid(row.try_get::<Uuid, _>("linked_by").store()?),
        linked_at: row.try_get("linked_at").store()?,
    })
}

fn state_from_row(row: &PgRow) -> StoreResult<GithubLinkState> {
    let purpose: String = row.try_get("purpose").store()?;
    Ok(GithubLinkState {
        purpose: GithubLinkStatePurpose::from_str(&purpose)?,
        org_id: row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid),
        user_id: UserId::from_uuid(row.try_get::<Uuid, _>("user_id").store()?),
        web_url: row.try_get("web_url").store()?,
        api_url: row.try_get("api_url").store()?,
        expires_at: row.try_get("expires_at").store()?,
        used_at: row.try_get("used_at").store()?,
    })
}
