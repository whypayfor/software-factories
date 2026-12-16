//! Postgres-backed model providers, encrypted credentials and model prices.

use std::fmt;

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use rand::{TryRng, rngs::SysRng};
use sf_core::{
    ids::{OrgId, ProviderId},
    store::{StoreError, StoreResult},
};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
};

const NONCE_BYTES: usize = 24;
const SECRET_KEY_HEX_CHARS: usize = 64;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("secret key must be exactly 64 hex characters")]
struct InvalidSecretKey;

#[derive(Debug, thiserror::Error)]
#[error("provider credential could not be decrypted")]
struct CredentialDecryptionFailed;

#[derive(Debug, thiserror::Error)]
#[error("unknown provider kind: {0}")]
struct UnknownProviderKind(String);

fn to_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn to_i64(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

/// A 32-byte key used to encrypt provider credentials.
#[derive(Clone)]
pub struct SecretKey([u8; 32]);

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey(<redacted>)")
    }
}

impl SecretKey {
    /// Returns the raw 32 key bytes.
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses a key from exactly 64 hexadecimal characters.
    pub fn from_hex(value: &str) -> Result<Self, StoreError> {
        if value.len() != SECRET_KEY_HEX_CHARS {
            return Err(StoreError::Backend(Box::new(InvalidSecretKey)));
        }
        let bytes =
            hex::decode(value).map_err(|_| StoreError::Backend(Box::new(InvalidSecretKey)))?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| StoreError::Backend(Box::new(InvalidSecretKey)))?;
        Ok(Self(key))
    }
}

/// The wire API a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions API.
    OpenAi,
    /// Any endpoint compatible with the OpenAI Chat Completions API.
    OpenAiCompatible,
    /// Amazon Bedrock.
    Bedrock,
}

impl ProviderKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenAiCompatible => "openai_compatible",
            Self::Bedrock => "bedrock",
        }
    }

    fn from_str(value: &str) -> StoreResult<Self> {
        match value {
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "openai_compatible" => Ok(Self::OpenAiCompatible),
            "bedrock" => Ok(Self::Bedrock),
            other => Err(StoreError::Backend(Box::new(UnknownProviderKind(
                other.to_owned(),
            )))),
        }
    }
}

/// A provider row without its credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    /// Provider id.
    pub id: ProviderId,
    /// Owning org, or `None` for a platform provider.
    pub org_id: Option<OrgId>,
    /// Name used in model ids.
    pub name: String,
    /// Wire API kind.
    pub kind: ProviderKind,
    /// Optional base URL override.
    pub base_url: Option<String>,
    /// Whether the provider can be resolved.
    pub enabled: bool,
    /// When the provider was created.
    pub created_at: OffsetDateTime,
}

/// A provider with its decrypted credential.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    /// Provider id.
    pub id: ProviderId,
    /// Wire API kind.
    pub kind: ProviderKind,
    /// Optional base URL override.
    pub base_url: Option<String>,
    /// Decrypted provider credential.
    pub credential: String,
    /// Whether the provider is platform-owned.
    pub platform: bool,
}

impl fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("credential", &"<redacted>")
            .field("platform", &self.platform)
            .finish()
    }
}

/// Prices in micro-dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelPriceRow {
    /// Price for uncached input tokens.
    pub input_micros_per_mtok: u64,
    /// Price for cached input tokens.
    pub cached_input_micros_per_mtok: u64,
    /// Price for output tokens.
    pub output_micros_per_mtok: u64,
}

/// A Postgres-backed repository for providers and model prices.
#[derive(Clone)]
pub struct Providers {
    db: Db,
    key: SecretKey,
}

impl Providers {
    /// Creates a provider repository backed by `db` and `key`.
    #[must_use]
    pub fn new(db: Db, key: SecretKey) -> Self {
        Self { db, key }
    }

    /// Creates a provider and encrypts its credential.
    pub async fn create(
        &self,
        org: Option<OrgId>,
        name: &str,
        kind: ProviderKind,
        base_url: Option<&str>,
        credential: &str,
    ) -> StoreResult<ProviderId> {
        self.create_audited(
            org,
            name,
            kind,
            base_url,
            credential,
            &[],
            AuditActor::System,
            &AuditContext::default(),
        )
        .await
    }

    /// Creates a provider with its model prices and records the change.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        org: Option<OrgId>,
        name: &str,
        kind: ProviderKind,
        base_url: Option<&str>,
        credential: &str,
        prices: &[(String, ModelPriceRow)],
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<ProviderId> {
        let id = ProviderId::new();
        let (ciphertext, nonce) = self.encrypt(id, credential)?;
        let model_names: Vec<&str> = prices.iter().map(|(model, _)| model.as_str()).collect();
        let mut tx = self.db.pool().begin().await.store()?;
        sqlx::query(
            "INSERT INTO providers
             (id, org_id, name, kind, base_url, credential_ciphertext, credential_nonce)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id.as_uuid())
        .bind(org.map(|org| org.as_uuid()))
        .bind(name)
        .bind(kind.as_str())
        .bind(base_url)
        .bind(ciphertext)
        .bind(nonce.to_vec())
        .execute(&mut *tx)
        .await
        .store()?;
        insert_prices(&mut tx, Some(id), kind, prices).await?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                actor,
                AuditAction::ProviderCreated,
                &id.to_string(),
                serde_json::json!({
                    "name": name,
                    "kind": kind.as_str(),
                    "base_url": base_url,
                    "enabled": true,
                    "models": model_names,
                    "api_key": "set",
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(id)
    }

    /// Lists the org's providers and platform providers without credentials.
    pub async fn list(&self, org: OrgId) -> StoreResult<Vec<ProviderRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, name, kind, base_url, enabled, created_at
             FROM providers
             WHERE org_id = $1 OR org_id IS NULL
             ORDER BY name ASC, id ASC",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(provider_row_from_row).collect()
    }

    /// Lists the enabled providers usable by `org`, resolving name shadowing.
    pub async fn list_enabled(&self, org: OrgId) -> StoreResult<Vec<ProviderRow>> {
        let rows = sqlx::query(
            "SELECT DISTINCT ON (name)
                    id, org_id, name, kind, base_url, enabled, created_at
             FROM providers
             WHERE enabled AND (org_id = $1 OR org_id IS NULL)
             ORDER BY name ASC, (org_id IS NULL) ASC, id ASC",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(provider_row_from_row).collect()
    }

    /// Lists the providers owned by `org` without credentials.
    pub async fn list_for_org(&self, org: OrgId) -> StoreResult<Vec<ProviderRow>> {
        let rows = sqlx::query(
            "SELECT id, org_id, name, kind, base_url, enabled, created_at
             FROM providers
             WHERE org_id = $1
             ORDER BY name ASC, id ASC",
        )
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        rows.iter().map(provider_row_from_row).collect()
    }

    /// Returns one provider owned by `org`, without its credential.
    pub async fn get_for_org(
        &self,
        org: OrgId,
        id: ProviderId,
    ) -> StoreResult<Option<ProviderRow>> {
        let row = sqlx::query(
            "SELECT id, org_id, name, kind, base_url, enabled, created_at
             FROM providers
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        row.as_ref().map(provider_row_from_row).transpose()
    }

    /// Returns whether an enabled provider usable by `org` exists.
    pub async fn has_enabled_for_org(&self, org: OrgId) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM providers
                 WHERE enabled AND (org_id = $1 OR org_id IS NULL)
             )",
        )
        .bind(org.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()
    }

    /// Resolves an enabled provider by name, preferring the org's own provider.
    pub async fn resolve(&self, org: OrgId, name: &str) -> StoreResult<Option<ResolvedProvider>> {
        let row = sqlx::query(
            "SELECT id, org_id, kind, base_url, credential_ciphertext, credential_nonce
             FROM providers
             WHERE name = $2
               AND enabled
               AND (org_id = $1 OR org_id IS NULL)
             ORDER BY (org_id IS NULL) ASC, id ASC
             LIMIT 1",
        )
        .bind(org.as_uuid())
        .bind(name)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id = ProviderId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let org_id = row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid);
        let kind_name: String = row.try_get("kind").store()?;
        let kind = ProviderKind::from_str(&kind_name)?;
        let base_url: Option<String> = row.try_get("base_url").store()?;
        let ciphertext: Vec<u8> = row.try_get("credential_ciphertext").store()?;
        let nonce: Vec<u8> = row.try_get("credential_nonce").store()?;
        let credential = self.decrypt(id, &ciphertext, &nonce)?;
        Ok(Some(ResolvedProvider {
            id,
            kind,
            base_url,
            credential,
            platform: org_id.is_none(),
        }))
    }

    /// Resolves an org-owned provider by id, regardless of whether it is enabled.
    pub async fn resolve_by_id(
        &self,
        org: OrgId,
        id: ProviderId,
    ) -> StoreResult<Option<ResolvedProvider>> {
        let row = sqlx::query(
            "SELECT id, org_id, kind, base_url, credential_ciphertext, credential_nonce
             FROM providers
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
        let id = ProviderId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let org_id = row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid);
        let kind_name: String = row.try_get("kind").store()?;
        let kind = ProviderKind::from_str(&kind_name)?;
        let base_url: Option<String> = row.try_get("base_url").store()?;
        let ciphertext: Vec<u8> = row.try_get("credential_ciphertext").store()?;
        let nonce: Vec<u8> = row.try_get("credential_nonce").store()?;
        let credential = self.decrypt(id, &ciphertext, &nonce)?;
        Ok(Some(ResolvedProvider {
            id,
            kind,
            base_url,
            credential,
            platform: org_id.is_none(),
        }))
    }

    /// Enables or disables a provider.
    pub async fn set_enabled(&self, id: ProviderId, enabled: bool) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query("SELECT org_id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?
            .ok_or(StoreError::NotFound)?;
        let org = row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid);
        sqlx::query("UPDATE providers SET enabled = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(enabled)
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                AuditActor::System,
                AuditAction::ProviderUpdated,
                &id.to_string(),
                serde_json::json!({"enabled": enabled}),
                &AuditContext::default(),
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Replaces a provider's encrypted credential.
    pub async fn set_credential(&self, id: ProviderId, credential: &str) -> StoreResult<()> {
        let (ciphertext, nonce) = self.encrypt(id, credential)?;
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query("SELECT org_id FROM providers WHERE id = $1 FOR UPDATE")
            .bind(id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?
            .ok_or(StoreError::NotFound)?;
        let org = row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid);
        sqlx::query(
            "UPDATE providers
             SET credential_ciphertext = $2, credential_nonce = $3
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(ciphertext)
        .bind(nonce.to_vec())
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                org,
                AuditActor::System,
                AuditAction::ProviderUpdated,
                &id.to_string(),
                serde_json::json!({"api_key": "changed"}),
                &AuditContext::default(),
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Applies an update to one org-owned provider and records it.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_audited(
        &self,
        org: OrgId,
        id: ProviderId,
        enabled: Option<bool>,
        credential: Option<&str>,
        prices: Option<&[(String, ModelPriceRow)]>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<()> {
        let encrypted = match credential {
            Some(credential) => Some(self.encrypt(id, credential)?),
            None => None,
        };
        let mut tx = self.db.pool().begin().await.store()?;
        let row =
            sqlx::query("SELECT kind FROM providers WHERE id = $1 AND org_id = $2 FOR UPDATE")
                .bind(id.as_uuid())
                .bind(org.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .store()?
                .ok_or(StoreError::NotFound)?;
        let kind_name: String = row.try_get("kind").store()?;
        let kind = ProviderKind::from_str(&kind_name)?;
        let mut detail = serde_json::Map::new();
        if let Some(enabled) = enabled {
            sqlx::query("UPDATE providers SET enabled = $2 WHERE id = $1")
                .bind(id.as_uuid())
                .bind(enabled)
                .execute(&mut *tx)
                .await
                .store()?;
            detail.insert("enabled".to_owned(), serde_json::json!(enabled));
        }
        if let Some((ciphertext, nonce)) = encrypted {
            sqlx::query(
                "UPDATE providers
                 SET credential_ciphertext = $2, credential_nonce = $3
                 WHERE id = $1",
            )
            .bind(id.as_uuid())
            .bind(ciphertext)
            .bind(nonce.to_vec())
            .execute(&mut *tx)
            .await
            .store()?;
            detail.insert("api_key".to_owned(), serde_json::json!("changed"));
        }
        if let Some(prices) = prices {
            sqlx::query("DELETE FROM model_prices WHERE provider_id = $1")
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await
                .store()?;
            insert_prices(&mut tx, Some(id), kind, prices).await?;
            let models: Vec<&str> = prices.iter().map(|(model, _)| model.as_str()).collect();
            detail.insert("models".to_owned(), serde_json::json!(models));
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::ProviderUpdated,
                &id.to_string(),
                serde_json::Value::Object(detail),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Deletes a provider.
    pub async fn delete(&self, id: ProviderId) -> StoreResult<()> {
        self.delete_audited(None, id, AuditActor::System, &AuditContext::default())
            .await
    }

    /// Deletes a provider, optionally scoped to `org`, and records it.
    pub async fn delete_audited(
        &self,
        org: Option<OrgId>,
        id: ProviderId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = match org {
            Some(org) => sqlx::query(
                "SELECT org_id, name, kind FROM providers
                 WHERE id = $1 AND org_id = $2 FOR UPDATE",
            )
            .bind(id.as_uuid())
            .bind(org.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?,
            None => {
                sqlx::query("SELECT org_id, name, kind FROM providers WHERE id = $1 FOR UPDATE")
                    .bind(id.as_uuid())
                    .fetch_optional(&mut *tx)
                    .await
                    .store()?
            }
        };
        let Some(row) = row else {
            return Err(StoreError::NotFound);
        };
        let row_org = row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid);
        let name: String = row.try_get("name").store()?;
        let kind: String = row.try_get("kind").store()?;
        sqlx::query("DELETE FROM providers WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                row_org,
                actor,
                AuditAction::ProviderDeleted,
                &id.to_string(),
                serde_json::json!({"name": name, "kind": kind}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Inserts or replaces the instance-wide default price for `kind` and `model`.
    pub async fn set_price(
        &self,
        kind: ProviderKind,
        model: &str,
        price: ModelPriceRow,
    ) -> StoreResult<()> {
        self.set_price_audited(
            kind,
            model,
            price,
            AuditActor::System,
            &AuditContext::default(),
        )
        .await
    }

    /// Inserts or replaces a default price and records who set it.
    pub async fn set_price_audited(
        &self,
        kind: ProviderKind,
        model: &str,
        price: ModelPriceRow,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        sqlx::query(
            "INSERT INTO model_prices
             (provider_kind, model, input_micros_per_mtok,
              cached_input_micros_per_mtok, output_micros_per_mtok)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (provider_kind, model) WHERE provider_id IS NULL DO UPDATE SET
                 input_micros_per_mtok = EXCLUDED.input_micros_per_mtok,
                 cached_input_micros_per_mtok = EXCLUDED.cached_input_micros_per_mtok,
                 output_micros_per_mtok = EXCLUDED.output_micros_per_mtok",
        )
        .bind(kind.as_str())
        .bind(model)
        .bind(to_i64(price.input_micros_per_mtok)?)
        .bind(to_i64(price.cached_input_micros_per_mtok)?)
        .bind(to_i64(price.output_micros_per_mtok)?)
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::PriceSet,
                model,
                serde_json::json!({
                    "kind": kind.as_str(),
                    "model": model,
                    "input_micros_per_mtok": price.input_micros_per_mtok,
                    "cached_input_micros_per_mtok": price.cached_input_micros_per_mtok,
                    "output_micros_per_mtok": price.output_micros_per_mtok,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Lists the instance-wide default model prices for `kind`, ordered by model.
    pub async fn prices_for_kind(
        &self,
        kind: ProviderKind,
    ) -> StoreResult<Vec<(String, ModelPriceRow)>> {
        let rows = sqlx::query(
            "SELECT model, input_micros_per_mtok, cached_input_micros_per_mtok,
                    output_micros_per_mtok
             FROM model_prices
             WHERE provider_kind = $1 AND provider_id IS NULL
             ORDER BY model ASC",
        )
        .bind(kind.as_str())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut prices = Vec::with_capacity(rows.len());
        for row in rows {
            prices.push((
                row.try_get("model").store()?,
                ModelPriceRow {
                    input_micros_per_mtok: to_u64(row.try_get("input_micros_per_mtok").store()?)?,
                    cached_input_micros_per_mtok: to_u64(
                        row.try_get("cached_input_micros_per_mtok").store()?,
                    )?,
                    output_micros_per_mtok: to_u64(row.try_get("output_micros_per_mtok").store()?)?,
                },
            ));
        }
        Ok(prices)
    }

    /// Lists the model prices belonging to `provider_id`, ordered by model.
    pub async fn prices_for_provider(
        &self,
        provider_id: ProviderId,
    ) -> StoreResult<Vec<(String, ModelPriceRow)>> {
        let rows = sqlx::query(
            "SELECT model, input_micros_per_mtok, cached_input_micros_per_mtok,
                    output_micros_per_mtok
             FROM model_prices
             WHERE provider_id = $1
             ORDER BY model ASC",
        )
        .bind(provider_id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut prices = Vec::with_capacity(rows.len());
        for row in rows {
            prices.push((
                row.try_get("model").store()?,
                ModelPriceRow {
                    input_micros_per_mtok: to_u64(row.try_get("input_micros_per_mtok").store()?)?,
                    cached_input_micros_per_mtok: to_u64(
                        row.try_get("cached_input_micros_per_mtok").store()?,
                    )?,
                    output_micros_per_mtok: to_u64(row.try_get("output_micros_per_mtok").store()?)?,
                },
            ));
        }
        Ok(prices)
    }

    /// Replaces all model prices belonging to `provider_id`.
    pub async fn replace_provider_prices(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        prices: &[(String, ModelPriceRow)],
    ) -> StoreResult<()> {
        let mut tx = self.db.pool().begin().await.store()?;
        sqlx::query("DELETE FROM model_prices WHERE provider_id = $1")
            .bind(provider_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        for (model, price) in prices {
            sqlx::query(
                "INSERT INTO model_prices
                 (provider_id, provider_kind, model, input_micros_per_mtok,
                  cached_input_micros_per_mtok, output_micros_per_mtok)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(provider_id.as_uuid())
            .bind(kind.as_str())
            .bind(model)
            .bind(to_i64(price.input_micros_per_mtok)?)
            .bind(to_i64(price.cached_input_micros_per_mtok)?)
            .bind(to_i64(price.output_micros_per_mtok)?)
            .execute(&mut *tx)
            .await
            .store()?;
        }
        tx.commit().await.store()?;
        Ok(())
    }

    /// Returns the instance-wide default price for `kind` and `model`, if configured.
    pub async fn price(
        &self,
        kind: ProviderKind,
        model: &str,
    ) -> StoreResult<Option<ModelPriceRow>> {
        let row = sqlx::query(
            "SELECT input_micros_per_mtok, cached_input_micros_per_mtok,
                    output_micros_per_mtok
             FROM model_prices
             WHERE provider_kind = $1 AND model = $2 AND provider_id IS NULL",
        )
        .bind(kind.as_str())
        .bind(model)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(ModelPriceRow {
            input_micros_per_mtok: to_u64(row.try_get("input_micros_per_mtok").store()?)?,
            cached_input_micros_per_mtok: to_u64(
                row.try_get("cached_input_micros_per_mtok").store()?,
            )?,
            output_micros_per_mtok: to_u64(row.try_get("output_micros_per_mtok").store()?)?,
        }))
    }

    /// Returns the price for `provider_id` and `model`, falling back to the instance-wide default.
    pub async fn price_for_provider(
        &self,
        provider_id: ProviderId,
        kind: ProviderKind,
        model: &str,
    ) -> StoreResult<Option<ModelPriceRow>> {
        let row = sqlx::query(
            "SELECT input_micros_per_mtok, cached_input_micros_per_mtok,
                    output_micros_per_mtok
             FROM model_prices
             WHERE model = $3
               AND (provider_id = $1 OR (provider_id IS NULL AND provider_kind = $2))
             ORDER BY (provider_id IS NULL) ASC
             LIMIT 1",
        )
        .bind(provider_id.as_uuid())
        .bind(kind.as_str())
        .bind(model)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(ModelPriceRow {
            input_micros_per_mtok: to_u64(row.try_get("input_micros_per_mtok").store()?)?,
            cached_input_micros_per_mtok: to_u64(
                row.try_get("cached_input_micros_per_mtok").store()?,
            )?,
            output_micros_per_mtok: to_u64(row.try_get("output_micros_per_mtok").store()?)?,
        }))
    }

    fn encrypt(&self, id: ProviderId, credential: &str) -> StoreResult<(Vec<u8>, [u8; 24])> {
        let cipher =
            XChaCha20Poly1305::new_from_slice(&self.key.0).expect("secret key is always 32 bytes");
        let mut nonce_bytes = [0_u8; NONCE_BYTES];
        let mut rng = SysRng;
        rng.try_fill_bytes(&mut nonce_bytes)
            .map_err(|err| StoreError::Backend(Box::new(err)))?;
        let nonce = XNonce::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: credential.as_bytes(),
                    aad: id.as_uuid().as_bytes(),
                },
            )
            .map_err(|err| StoreError::Backend(Box::new(err)))?;
        Ok((ciphertext, nonce_bytes))
    }

    fn decrypt(
        &self,
        id: ProviderId,
        ciphertext: &[u8],
        nonce_bytes: &[u8],
    ) -> StoreResult<String> {
        let nonce = XNonce::try_from(nonce_bytes)
            .map_err(|_| StoreError::Backend(Box::new(CredentialDecryptionFailed)))?;
        let cipher =
            XChaCha20Poly1305::new_from_slice(&self.key.0).expect("secret key is always 32 bytes");
        let plaintext = cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad: id.as_uuid().as_bytes(),
                },
            )
            .map_err(|_| StoreError::Backend(Box::new(CredentialDecryptionFailed)))?;
        String::from_utf8(plaintext)
            .map_err(|_| StoreError::Backend(Box::new(CredentialDecryptionFailed)))
    }
}

async fn insert_prices(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: Option<ProviderId>,
    kind: ProviderKind,
    prices: &[(String, ModelPriceRow)],
) -> StoreResult<()> {
    for (model, price) in prices {
        if let Some(provider_id) = provider_id {
            sqlx::query(
                "INSERT INTO model_prices
                 (provider_id, provider_kind, model, input_micros_per_mtok,
                  cached_input_micros_per_mtok, output_micros_per_mtok)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(provider_id.as_uuid())
            .bind(kind.as_str())
            .bind(model)
            .bind(to_i64(price.input_micros_per_mtok)?)
            .bind(to_i64(price.cached_input_micros_per_mtok)?)
            .bind(to_i64(price.output_micros_per_mtok)?)
            .execute(&mut **tx)
            .await
            .store()?;
        } else {
            sqlx::query(
                "INSERT INTO model_prices
                 (provider_kind, model, input_micros_per_mtok,
                  cached_input_micros_per_mtok, output_micros_per_mtok)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (provider_kind, model) WHERE provider_id IS NULL DO UPDATE SET
                     input_micros_per_mtok = EXCLUDED.input_micros_per_mtok,
                     cached_input_micros_per_mtok = EXCLUDED.cached_input_micros_per_mtok,
                     output_micros_per_mtok = EXCLUDED.output_micros_per_mtok",
            )
            .bind(kind.as_str())
            .bind(model)
            .bind(to_i64(price.input_micros_per_mtok)?)
            .bind(to_i64(price.cached_input_micros_per_mtok)?)
            .bind(to_i64(price.output_micros_per_mtok)?)
            .execute(&mut **tx)
            .await
            .store()?;
        }
    }
    Ok(())
}

fn provider_row_from_row(row: &sqlx::postgres::PgRow) -> StoreResult<ProviderRow> {
    let kind_name: String = row.try_get("kind").store()?;
    Ok(ProviderRow {
        id: ProviderId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: row
            .try_get::<Option<Uuid>, _>("org_id")
            .store()?
            .map(OrgId::from_uuid),
        name: row.try_get("name").store()?,
        kind: ProviderKind::from_str(&kind_name)?,
        base_url: row.try_get("base_url").store()?,
        enabled: row.try_get("enabled").store()?,
        created_at: row.try_get("created_at").store()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenancy::Tenancy;
    use crate::testing::test_db;

    const KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_KEY_HEX: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn key() -> SecretKey {
        SecretKey::from_hex(KEY_HEX).expect("valid key")
    }

    async fn org(db: &Db, slug: &str) -> OrgId {
        Tenancy::new(db.clone())
            .create_org(slug, slug)
            .await
            .expect("creates org")
            .id
    }

    #[test]
    fn secret_key_requires_64_hex_characters_and_redacts_debug() {
        let secret = key();
        assert_eq!(format!("{secret:?}"), "SecretKey(<redacted>)");
        assert!(SecretKey::from_hex(&"0".repeat(63)).is_err());
        assert!(SecretKey::from_hex(&"0".repeat(65)).is_err());
        assert!(SecretKey::from_hex(&format!("{}g", "0".repeat(63))).is_err());
    }

    #[tokio::test]
    async fn create_and_resolve_round_trips_the_credential() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db.clone(), key());
        let id = providers
            .create(
                Some(org),
                "anthropic",
                ProviderKind::Anthropic,
                None,
                "sk-ant-secret",
            )
            .await
            .expect("creates provider");

        let resolved = providers
            .resolve(org, "anthropic")
            .await
            .expect("resolves")
            .expect("provider exists");
        assert_eq!(resolved.id, id);
        assert_eq!(resolved.kind, ProviderKind::Anthropic);
        assert_eq!(resolved.base_url, None);
        assert_eq!(resolved.credential, "sk-ant-secret");
        assert!(!resolved.platform);

        let row_json: String =
            sqlx::query_scalar("SELECT row_to_json(p)::text FROM providers p WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_one(db.pool())
                .await
                .expect("reads row json");
        assert!(!row_json.contains("sk-ant-secret"));
    }

    #[tokio::test]
    async fn credential_cannot_be_decrypted_with_a_different_key() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db.clone(), key());
        providers
            .create(
                Some(org),
                "anthropic",
                ProviderKind::Anthropic,
                None,
                "secret",
            )
            .await
            .expect("creates provider");

        let other = Providers::new(
            db,
            SecretKey::from_hex(OTHER_KEY_HEX).expect("valid other key"),
        );
        let error = other
            .resolve(org, "anthropic")
            .await
            .expect_err("wrong key cannot decrypt");
        assert!(matches!(error, StoreError::Backend(_)));
        assert!(!error.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn tampered_ciphertext_or_nonce_fails_to_resolve() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db.clone(), key());
        let ciphertext_id = providers
            .create(
                Some(org),
                "cipher",
                ProviderKind::Anthropic,
                None,
                "secret-a",
            )
            .await
            .expect("creates provider");
        let nonce_id = providers
            .create(
                Some(org),
                "nonce",
                ProviderKind::Anthropic,
                None,
                "secret-b",
            )
            .await
            .expect("creates provider");

        sqlx::query(
            "UPDATE providers
             SET credential_ciphertext = set_byte(credential_ciphertext, 0,
                 (get_byte(credential_ciphertext, 0) + 1) % 256)
             WHERE id = $1",
        )
        .bind(ciphertext_id.as_uuid())
        .execute(db.pool())
        .await
        .expect("tampers ciphertext");
        let ciphertext_error = providers
            .resolve(org, "cipher")
            .await
            .expect_err("tampered ciphertext is rejected");
        assert!(matches!(ciphertext_error, StoreError::Backend(_)));

        sqlx::query(
            "UPDATE providers
             SET credential_nonce = set_byte(credential_nonce, 0,
                 (get_byte(credential_nonce, 0) + 1) % 256)
             WHERE id = $1",
        )
        .bind(nonce_id.as_uuid())
        .execute(db.pool())
        .await
        .expect("tampers nonce");
        let nonce_error = providers
            .resolve(org, "nonce")
            .await
            .expect_err("tampered nonce is rejected");
        assert!(matches!(nonce_error, StoreError::Backend(_)));
    }

    #[tokio::test]
    async fn org_provider_shadows_platform_provider_with_same_name() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db, key());
        let platform_id = providers
            .create(None, "shared", ProviderKind::OpenAi, None, "platform-key")
            .await
            .expect("creates platform provider");
        let org_id = providers
            .create(
                Some(org),
                "shared",
                ProviderKind::OpenAiCompatible,
                Some("https://example.test"),
                "org-key",
            )
            .await
            .expect("creates org provider");

        let resolved = providers
            .resolve(org, "shared")
            .await
            .expect("resolves")
            .expect("provider exists");
        assert_eq!(resolved.id, org_id);
        assert_eq!(resolved.credential, "org-key");
        assert!(!resolved.platform);

        providers
            .delete(org_id)
            .await
            .expect("deletes org provider");
        let fallback = providers
            .resolve(org, "shared")
            .await
            .expect("resolves")
            .expect("platform provider remains");
        assert_eq!(fallback.id, platform_id);
        assert_eq!(fallback.credential, "platform-key");
        assert!(fallback.platform);
    }

    #[tokio::test]
    async fn disabled_provider_does_not_resolve() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db, key());
        let id = providers
            .create(
                Some(org),
                "anthropic",
                ProviderKind::Anthropic,
                None,
                "secret",
            )
            .await
            .expect("creates provider");

        providers
            .set_enabled(id, false)
            .await
            .expect("disables provider");
        assert_eq!(
            providers.resolve(org, "anthropic").await.expect("resolves"),
            None
        );

        providers
            .set_enabled(id, true)
            .await
            .expect("enables provider");
        assert!(
            providers
                .resolve(org, "anthropic")
                .await
                .expect("resolves")
                .is_some()
        );
    }

    #[tokio::test]
    async fn list_returns_org_and_platform_providers_without_credentials() {
        let Some(db) = test_db().await else { return };
        let org_id_value = org(&db, "acme").await;
        let other = org(&db, "other").await;
        let providers = Providers::new(db, key());
        let org_id = providers
            .create(
                Some(org_id_value),
                "mine",
                ProviderKind::OpenAi,
                Some("https://mine.test"),
                "org-secret",
            )
            .await
            .expect("creates org provider");
        let platform_id = providers
            .create(
                None,
                "platform",
                ProviderKind::Anthropic,
                None,
                "platform-secret",
            )
            .await
            .expect("creates platform provider");
        providers
            .create(
                Some(other),
                "theirs",
                ProviderKind::Anthropic,
                None,
                "other-secret",
            )
            .await
            .expect("creates other provider");

        let listed = providers.list(org_id_value).await.expect("lists providers");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, org_id);
        assert_eq!(listed[0].org_id, Some(org_id_value));
        assert_eq!(listed[0].name, "mine");
        assert_eq!(listed[0].kind, ProviderKind::OpenAi);
        assert_eq!(listed[0].base_url, Some("https://mine.test".to_owned()));
        assert!(listed[0].enabled);
        assert_eq!(listed[1].id, platform_id);
        assert_eq!(listed[1].org_id, None);
        assert_eq!(listed[1].name, "platform");
        assert_eq!(listed[1].kind, ProviderKind::Anthropic);
        assert_eq!(listed[1].base_url, None);
        assert!(listed[1].enabled);
    }

    #[tokio::test]
    async fn duplicate_names_in_the_same_scope_conflict() {
        let Some(db) = test_db().await else { return };
        let org = org(&db, "acme").await;
        let providers = Providers::new(db, key());
        providers
            .create(Some(org), "dup", ProviderKind::OpenAi, None, "one")
            .await
            .expect("creates first org provider");
        let duplicate = providers
            .create(Some(org), "dup", ProviderKind::Anthropic, None, "two")
            .await
            .expect_err("duplicate org provider conflicts");
        assert!(matches!(duplicate, StoreError::Conflict(_)));

        providers
            .create(None, "platform-dup", ProviderKind::OpenAi, None, "one")
            .await
            .expect("creates first platform provider");
        let platform_duplicate = providers
            .create(None, "platform-dup", ProviderKind::OpenAi, None, "two")
            .await
            .expect_err("duplicate platform provider conflicts");
        assert!(matches!(platform_duplicate, StoreError::Conflict(_)));
    }

    #[tokio::test]
    async fn prices_upsert_by_kind_and_model() {
        let Some(db) = test_db().await else { return };
        let providers = Providers::new(db, key());
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads missing price"),
            None
        );

        providers
            .set_price(
                ProviderKind::Anthropic,
                "claude",
                ModelPriceRow {
                    input_micros_per_mtok: 3_000_000,
                    cached_input_micros_per_mtok: 300_000,
                    output_micros_per_mtok: 15_000_000,
                },
            )
            .await
            .expect("sets price");
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads price"),
            Some(ModelPriceRow {
                input_micros_per_mtok: 3_000_000,
                cached_input_micros_per_mtok: 300_000,
                output_micros_per_mtok: 15_000_000,
            })
        );

        providers
            .set_price(
                ProviderKind::Anthropic,
                "claude",
                ModelPriceRow {
                    input_micros_per_mtok: 1_000_000,
                    cached_input_micros_per_mtok: 100_000,
                    output_micros_per_mtok: 2_000_000,
                },
            )
            .await
            .expect("updates price");
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads updated price"),
            Some(ModelPriceRow {
                input_micros_per_mtok: 1_000_000,
                cached_input_micros_per_mtok: 100_000,
                output_micros_per_mtok: 2_000_000,
            })
        );
        assert_eq!(
            providers
                .price(ProviderKind::OpenAi, "claude")
                .await
                .expect("reads other kind price"),
            None
        );
    }

    #[tokio::test]
    async fn provider_prices_are_isolated_from_other_providers_and_defaults() {
        let Some(db) = test_db().await else { return };
        let acme = org(&db, "acme").await;
        let other = org(&db, "other").await;
        let providers = Providers::new(db, key());
        let default_price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 100_000,
            output_micros_per_mtok: 2_000_000,
        };
        providers
            .set_price(ProviderKind::Anthropic, "claude", default_price)
            .await
            .expect("sets default price");

        let acme_id = providers
            .create(
                Some(acme),
                "shared",
                ProviderKind::Anthropic,
                None,
                "acme-key",
            )
            .await
            .expect("creates acme provider");
        let other_id = providers
            .create(
                Some(other),
                "shared",
                ProviderKind::Anthropic,
                None,
                "other-key",
            )
            .await
            .expect("creates other provider");
        let acme_price = ModelPriceRow {
            input_micros_per_mtok: 3_000_000,
            cached_input_micros_per_mtok: 300_000,
            output_micros_per_mtok: 15_000_000,
        };
        let other_price = ModelPriceRow {
            input_micros_per_mtok: 4_000_000,
            cached_input_micros_per_mtok: 400_000,
            output_micros_per_mtok: 16_000_000,
        };
        providers
            .replace_provider_prices(
                acme_id,
                ProviderKind::Anthropic,
                &[("claude".to_owned(), acme_price)],
            )
            .await
            .expect("sets acme prices");
        providers
            .replace_provider_prices(
                other_id,
                ProviderKind::Anthropic,
                &[("claude".to_owned(), other_price)],
            )
            .await
            .expect("sets other prices");

        assert_eq!(
            providers
                .price_for_provider(acme_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves acme price"),
            Some(acme_price)
        );
        assert_eq!(
            providers
                .price_for_provider(other_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves other price"),
            Some(other_price)
        );
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads default price"),
            Some(default_price)
        );
        assert_eq!(
            providers
                .prices_for_kind(ProviderKind::Anthropic)
                .await
                .expect("lists defaults"),
            vec![("claude".to_owned(), default_price)]
        );
        assert_eq!(
            providers
                .prices_for_provider(acme_id)
                .await
                .expect("lists acme prices"),
            vec![("claude".to_owned(), acme_price)]
        );

        let bare_id = providers
            .create(
                Some(acme),
                "bare",
                ProviderKind::Anthropic,
                None,
                "bare-key",
            )
            .await
            .expect("creates provider without own prices");
        assert_eq!(
            providers
                .price_for_provider(bare_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves fallback price"),
            Some(default_price)
        );
        assert!(
            providers
                .prices_for_provider(bare_id)
                .await
                .expect("lists bare prices")
                .is_empty()
        );

        let other_new_price = ModelPriceRow {
            input_micros_per_mtok: 5_000_000,
            cached_input_micros_per_mtok: 500_000,
            output_micros_per_mtok: 17_000_000,
        };
        providers
            .replace_provider_prices(
                other_id,
                ProviderKind::Anthropic,
                &[("claude".to_owned(), other_new_price)],
            )
            .await
            .expect("updates other prices");
        assert_eq!(
            providers
                .price_for_provider(acme_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves acme price after other update"),
            Some(acme_price)
        );
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads default price after other update"),
            Some(default_price)
        );
        assert_eq!(
            providers
                .price_for_provider(other_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves other new price"),
            Some(other_new_price)
        );

        providers
            .delete(acme_id)
            .await
            .expect("deletes acme provider");
        assert!(
            providers
                .prices_for_provider(acme_id)
                .await
                .expect("lists deleted provider prices")
                .is_empty()
        );
        assert_eq!(
            providers
                .price_for_provider(other_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves other price after delete"),
            Some(other_new_price)
        );
        assert_eq!(
            providers
                .price(ProviderKind::Anthropic, "claude")
                .await
                .expect("reads default price after delete"),
            Some(default_price)
        );
        assert_eq!(
            providers
                .price_for_provider(bare_id, ProviderKind::Anthropic, "claude")
                .await
                .expect("resolves fallback after delete"),
            Some(default_price)
        );
    }
}
