//! Postgres-backed instance-wide settings.

use serde_json::json;
use sf_core::store::StoreResult;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
};

/// A store for the single instance settings row.
#[derive(Clone)]
pub struct InstanceSettingsStore {
    db: Db,
}

impl InstanceSettingsStore {
    /// Creates a store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns whether voice dictation is enabled on this instance.
    pub async fn voice_dictation_enabled(&self) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT voice_dictation_enabled FROM instance_settings WHERE singleton")
            .fetch_one(self.db.pool())
            .await
            .map_err(store_error)
    }

    /// Returns whether agent memories are enabled on this instance.
    pub async fn memories_enabled(&self) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT memories_enabled FROM instance_settings WHERE singleton")
            .fetch_one(self.db.pool())
            .await
            .map_err(store_error)
    }

    /// Returns whether personal nodes are enabled on this instance.
    pub async fn personal_nodes_enabled(&self) -> StoreResult<bool> {
        sqlx::query_scalar("SELECT personal_nodes_enabled FROM instance_settings WHERE singleton")
            .fetch_one(self.db.pool())
            .await
            .map_err(store_error)
    }

    /// Sets whether personal nodes are enabled on this instance and audits a change.
    ///
    /// Writes no audit row when the stored value already matches.
    pub async fn set_personal_nodes_enabled_audited(
        &self,
        enabled: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let current: bool = sqlx::query_scalar(
            "SELECT personal_nodes_enabled FROM instance_settings WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error)?;
        if current == enabled {
            tx.commit().await.map_err(store_error)?;
            return Ok(enabled);
        }
        sqlx::query(
            "UPDATE instance_settings
             SET personal_nodes_enabled = $1, updated_at = now()
             WHERE singleton",
        )
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::InstancePersonalNodesUpdated,
                "instance",
                json!({"enabled": enabled}),
                context,
            )
            .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(enabled)
    }

    /// Sets whether agent memories are enabled on this instance and audits a change.
    ///
    /// Writes no audit row when the stored value already matches.
    pub async fn set_memories_enabled_audited(
        &self,
        enabled: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let current: bool = sqlx::query_scalar(
            "SELECT memories_enabled FROM instance_settings WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error)?;
        if current == enabled {
            tx.commit().await.map_err(store_error)?;
            return Ok(enabled);
        }
        sqlx::query(
            "UPDATE instance_settings
             SET memories_enabled = $1, updated_at = now()
             WHERE singleton",
        )
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::InstanceMemoriesUpdated,
                "instance",
                json!({"enabled": enabled}),
                context,
            )
            .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(enabled)
    }

    /// Sets whether voice dictation is enabled and audits a change.
    ///
    /// Writes no audit row when the stored value already matches.
    pub async fn set_voice_dictation_enabled_audited(
        &self,
        enabled: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> StoreResult<bool> {
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let current: bool = sqlx::query_scalar(
            "SELECT voice_dictation_enabled FROM instance_settings WHERE singleton FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error)?;
        if current == enabled {
            tx.commit().await.map_err(store_error)?;
            return Ok(enabled);
        }
        sqlx::query(
            "UPDATE instance_settings
             SET voice_dictation_enabled = $1, updated_at = now()
             WHERE singleton",
        )
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                None,
                actor,
                AuditAction::InstanceVoiceUpdated,
                "instance",
                json!({"enabled": enabled}),
                context,
            )
            .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(enabled)
    }
}
