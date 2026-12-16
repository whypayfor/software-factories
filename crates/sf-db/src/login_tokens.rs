//! Postgres-backed login token repository and email/password sign-in.

use rand::{TryRng, rngs::SysRng};
use sf_core::{
    authz::AuthContext,
    ids::{OrgId, UserId},
    store::{StoreError, StoreResult},
};
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    api_keys::resolve_context,
    passwords::{self, DUMMY_PASSWORD_HASH},
    pool::{Db, store_error},
    tenancy::Org,
};

const TOKEN_PREFIX: &str = "sfl_";
const TOKEN_BYTES: usize = 32;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// A login token issued for one user and org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginSession {
    /// The raw bearer token; returned only once.
    pub token: String,
    /// When the token expires.
    pub expires_at: OffsetDateTime,
    /// The org the token is scoped to.
    pub org: Org,
}

/// The result of checking an email and password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// The credentials were valid and a login token was issued.
    Success(LoginSession),
    /// The email, password or org membership was invalid.
    InvalidCredentials,
    /// The user belongs to more than one org and must pass `org`.
    OrgRequired,
}

/// A Postgres-backed repository for login tokens.
pub struct LoginTokens {
    db: Db,
}

impl LoginTokens {
    /// Creates a login token repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Checks `email` and `password` and issues a login token scoped to an org.
    ///
    /// When `org_slug` is `None`, the user must belong to exactly one org.
    /// Every failed credential check takes the same Argon2 verification path.
    pub async fn login(
        &self,
        email: &str,
        password: &str,
        org_slug: Option<&str>,
        ttl: time::Duration,
    ) -> StoreResult<LoginOutcome> {
        let user_row = sqlx::query(
            "SELECT id, password_hash
             FROM users
             WHERE lower(email) = lower($1)",
        )
        .bind(email)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(user_row) = user_row else {
            let _ = verify_password(password, DUMMY_PASSWORD_HASH).await?;
            return Ok(LoginOutcome::InvalidCredentials);
        };
        let user_id = UserId::from_uuid(user_row.try_get::<Uuid, _>("id").store()?);
        let password_hash: Option<String> = user_row.try_get("password_hash").store()?;
        let Some(password_hash) = password_hash else {
            let _ = verify_password(password, DUMMY_PASSWORD_HASH).await?;
            return Ok(LoginOutcome::InvalidCredentials);
        };
        if !verify_password(password, &password_hash).await? {
            return Ok(LoginOutcome::InvalidCredentials);
        }

        let org = match org_slug {
            Some(slug) => {
                let row = sqlx::query(
                    "SELECT o.id, o.slug, o.name, o.credit_micros
                     FROM orgs o
                     WHERE o.slug = $1
                       AND EXISTS (
                           SELECT 1
                           FROM role_bindings rb
                           WHERE rb.org_id = o.id
                             AND (rb.user_id = $2
                                  OR rb.team_id IN (
                                      SELECT tm.team_id
                                      FROM team_members tm
                                      WHERE tm.user_id = $2
                                  ))
                       )",
                )
                .bind(slug)
                .bind(user_id.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .store()?;
                let Some(row) = row else {
                    return Ok(LoginOutcome::InvalidCredentials);
                };
                org_from_row(&row)?
            }
            None => {
                let rows = sqlx::query(
                    "SELECT DISTINCT o.id, o.slug, o.name, o.credit_micros
                     FROM orgs o
                     JOIN role_bindings rb ON rb.org_id = o.id
                     LEFT JOIN team_members tm ON tm.team_id = rb.team_id
                     WHERE rb.user_id = $1 OR tm.user_id = $1
                     ORDER BY o.slug",
                )
                .bind(user_id.as_uuid())
                .fetch_all(self.db.pool())
                .await
                .store()?;
                if rows.len() != 1 {
                    return Ok(LoginOutcome::OrgRequired);
                }
                org_from_row(&rows[0])?
            }
        };

        let token = generate_token()?;
        let token_hash = token_hash(&token);
        let expires_at = OffsetDateTime::now_utc() + ttl;
        sqlx::query(
            "INSERT INTO login_tokens
             (id, user_id, org_id, token_sha256, expires_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(Uuid::now_v7())
        .bind(user_id.as_uuid())
        .bind(org.id.as_uuid())
        .bind(token_hash)
        .bind(expires_at)
        .execute(self.db.pool())
        .await
        .store()?;

        Ok(LoginOutcome::Success(LoginSession {
            token,
            expires_at,
            org,
        }))
    }

    /// Resolves a presented login token to an [`AuthContext`].
    ///
    /// Returns `None` for malformed, unknown, revoked and expired tokens.
    pub async fn resolve(&self, token: &str) -> StoreResult<Option<AuthContext>> {
        if parse_token(token).is_none() {
            return Ok(None);
        }
        let hash = token_hash(token);
        let row = sqlx::query(
            "SELECT id, user_id, org_id, expires_at, revoked_at
             FROM login_tokens
             WHERE token_sha256 = $1",
        )
        .bind(hash)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let revoked_at: Option<OffsetDateTime> = row.try_get("revoked_at").store()?;
        if revoked_at.is_some() {
            return Ok(None);
        }
        let expires_at: OffsetDateTime = row.try_get("expires_at").store()?;
        if expires_at <= OffsetDateTime::now_utc() {
            return Ok(None);
        }

        let id: Uuid = row.try_get("id").store()?;
        sqlx::query("UPDATE login_tokens SET last_used_at = now() WHERE id = $1")
            .bind(id)
            .execute(self.db.pool())
            .await
            .store()?;

        let user_id = UserId::from_uuid(row.try_get::<Uuid, _>("user_id").store()?);
        let org_id = OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?);
        resolve_context(
            &self.db,
            org_id,
            sf_core::authz::Principal::User(user_id),
            None,
        )
        .await
        .map(Some)
    }

    /// Revokes the login token string `token`.
    pub async fn revoke(&self, token: &str) -> StoreResult<()> {
        let hash = token_hash(token);
        let result = sqlx::query(
            "UPDATE login_tokens
             SET revoked_at = now()
             WHERE token_sha256 = $1 AND revoked_at IS NULL",
        )
        .bind(hash)
        .execute(self.db.pool())
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }
}

async fn verify_password(password: &str, phc: &str) -> StoreResult<bool> {
    let password = password.to_owned();
    let phc = phc.to_owned();
    tokio::task::spawn_blocking(move || passwords::verify_password(&password, &phc))
        .await
        .map_err(|error| StoreError::Backend(Box::new(error)))
}

fn generate_token() -> StoreResult<String> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut bytes)
        .map_err(|err| StoreError::Backend(Box::new(err)))?;
    Ok(format!("{TOKEN_PREFIX}{}", hex::encode(bytes)))
}

fn parse_token(token: &str) -> Option<&str> {
    let secret = token.strip_prefix(TOKEN_PREFIX)?;
    if secret.len() != TOKEN_BYTES * 2 {
        return None;
    }
    if !secret
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(secret)
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn org_from_row(row: &PgRow) -> StoreResult<Org> {
    Ok(Org {
        id: OrgId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        slug: row.try_get("slug").store()?,
        name: row.try_get("name").store()?,
        credit_micros: row.try_get("credit_micros").store()?,
    })
}
