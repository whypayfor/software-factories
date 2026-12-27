//! Postgres-backed policy documents at instance and organisation scope.

use serde_json::{Value, json};
use sf_core::{
    ids::OrgId,
    policy::Decision,
    protected_paths::ProtectedPaths,
    store::{StoreError, StoreResult},
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
};

const MAX_PROTECTED_PATH_RULES: usize = 100;
const MAX_PROTECTED_PATH_PATTERN_CHARS: usize = 200;

/// Errors from policy validation and storage.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    /// The protected paths setting is invalid.
    #[error("{0}")]
    Invalid(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for PolicyError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// The protected paths in force for one organisation and whether it uses the default rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedPathsSettings {
    /// Rules in force after narrowing by the instance document.
    pub protected_paths: ProtectedPaths,
    /// Whether the organisation has not saved its own protected paths.
    pub is_default: bool,
}

/// A Postgres-backed repository for policy documents.
#[derive(Clone)]
pub struct PolicyStore {
    db: Db,
}

impl PolicyStore {
    /// Creates a policy store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns the protected paths in force for `org`, narrowed by the instance document.
    pub async fn protected_paths_for_org(&self, org: OrgId) -> StoreResult<ProtectedPaths> {
        Ok(self.settings_for_org(org).await?.protected_paths)
    }

    /// Returns the effective protected paths and whether the organisation uses the default rules.
    pub async fn protected_paths_settings(
        &self,
        org: OrgId,
    ) -> StoreResult<ProtectedPathsSettings> {
        self.settings_for_org(org).await
    }

    /// Returns the organisation's own protected paths, when it saved any.
    pub async fn org_protected_paths(&self, org: OrgId) -> StoreResult<Option<ProtectedPaths>> {
        read_protected_paths(self.db.pool(), "org", org.as_uuid()).await
    }

    /// Replaces the organisation's protected paths and audits a change.
    pub async fn set_org_protected_paths_audited(
        &self,
        org: OrgId,
        protected_paths: ProtectedPaths,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<ProtectedPathsSettings, PolicyError> {
        validate_protected_paths(&protected_paths).map_err(PolicyError::Invalid)?;
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let existing = sqlx::query(
            "SELECT document FROM policies
             WHERE scope_kind = 'org' AND scope_id = $1
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let old = match existing {
            Some(row) => {
                let document: Value = row.try_get("document").map_err(store_error)?;
                protected_paths_from_document(&document)?
            }
            None => None,
        };
        if old.as_ref() != Some(&protected_paths) {
            let mut document = match sqlx::query_scalar::<_, Value>(
                "SELECT document FROM policies
                 WHERE scope_kind = 'org' AND scope_id = $1",
            )
            .bind(org.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .map_err(store_error)?
            {
                Some(Value::Object(object)) => Value::Object(object),
                _ => Value::Object(serde_json::Map::new()),
            };
            if let Some(object) = document.as_object_mut() {
                object.insert(
                    "protected_paths".to_owned(),
                    serde_json::to_value(&protected_paths)
                        .map_err(|error| StoreError::Backend(Box::new(error)))?,
                );
            }
            sqlx::query(
                "INSERT INTO policies (scope_kind, scope_id, document, updated_at)
                 VALUES ('org', $1, $2, now())
                 ON CONFLICT (scope_kind, scope_id)
                 DO UPDATE SET document = EXCLUDED.document, updated_at = now()",
            )
            .bind(org.as_uuid())
            .bind(&document)
            .execute(&mut *tx)
            .await
            .map_err(store_error)?;
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    actor,
                    AuditAction::GithubProtectedPathsUpdated,
                    &org.to_string(),
                    json!({
                        "rules": protected_paths.rules,
                        "on_match": decision_name(protected_paths.on_match),
                        "is_default": false,
                    }),
                    context,
                )
                .await?;
        }
        tx.commit().await.map_err(store_error)?;
        Ok(self.settings_for_org(org).await?)
    }

    /// Removes the organisation's protected paths so the recommended rules apply, and audits a change.
    pub async fn reset_org_protected_paths_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<ProtectedPathsSettings, PolicyError> {
        let mut tx = self.db.pool().begin().await.map_err(store_error)?;
        let existing = sqlx::query(
            "SELECT document FROM policies
             WHERE scope_kind = 'org' AND scope_id = $1
             FOR UPDATE",
        )
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let old = match existing {
            Some(row) => {
                let document: Value = row.try_get("document").map_err(store_error)?;
                protected_paths_from_document(&document)?
            }
            None => None,
        };
        if old.is_some() {
            let document = sqlx::query_scalar::<_, Value>(
                "SELECT document FROM policies
                 WHERE scope_kind = 'org' AND scope_id = $1",
            )
            .bind(org.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .map_err(store_error)?;
            let mut document = document;
            if let Some(object) = document.as_object_mut() {
                object.remove("protected_paths");
            }
            if document.as_object().is_some_and(serde_json::Map::is_empty) {
                sqlx::query("DELETE FROM policies WHERE scope_kind = 'org' AND scope_id = $1")
                    .bind(org.as_uuid())
                    .execute(&mut *tx)
                    .await
                    .map_err(store_error)?;
            } else {
                sqlx::query(
                    "UPDATE policies
                     SET document = $2, updated_at = now()
                     WHERE scope_kind = 'org' AND scope_id = $1",
                )
                .bind(org.as_uuid())
                .bind(&document)
                .execute(&mut *tx)
                .await
                .map_err(store_error)?;
            }
            let recommended = ProtectedPaths::recommended();
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    actor,
                    AuditAction::GithubProtectedPathsUpdated,
                    &org.to_string(),
                    json!({
                        "rules": recommended.rules,
                        "on_match": decision_name(recommended.on_match),
                        "is_default": true,
                    }),
                    context,
                )
                .await?;
        }
        tx.commit().await.map_err(store_error)?;
        Ok(self.settings_for_org(org).await?)
    }

    async fn settings_for_org(&self, org: OrgId) -> StoreResult<ProtectedPathsSettings> {
        let org_paths = read_protected_paths(self.db.pool(), "org", org.as_uuid()).await?;
        let instance_paths = read_protected_paths(self.db.pool(), "instance", Uuid::nil()).await?;
        let is_default = org_paths.is_none();
        let org_base = org_paths.unwrap_or_else(ProtectedPaths::recommended);
        let protected_paths = match instance_paths {
            Some(instance) => instance.narrow(org_base),
            None => org_base,
        };
        Ok(ProtectedPathsSettings {
            protected_paths,
            is_default,
        })
    }
}

fn validate_protected_paths(paths: &ProtectedPaths) -> Result<(), String> {
    if paths.rules.len() > MAX_PROTECTED_PATH_RULES {
        return Err(format!(
            "protected paths can have at most {MAX_PROTECTED_PATH_RULES} rules"
        ));
    }
    for rule in &paths.rules {
        let length = rule.pattern.chars().count();
        if rule.pattern.trim().is_empty() {
            return Err("protected path patterns must not be empty".to_owned());
        }
        if length > MAX_PROTECTED_PATH_PATTERN_CHARS {
            return Err(format!(
                "protected path patterns must be at most {MAX_PROTECTED_PATH_PATTERN_CHARS} characters"
            ));
        }
        if rule.pattern.starts_with('/') {
            return Err("protected path patterns must not start with /".to_owned());
        }
    }
    Ok(())
}

fn protected_paths_from_document(document: &Value) -> StoreResult<Option<ProtectedPaths>> {
    let value = document
        .get("protected_paths")
        .cloned()
        .unwrap_or(Value::Null);
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|error| StoreError::Backend(Box::new(error)))
}

async fn read_protected_paths(
    pool: &sqlx::PgPool,
    scope_kind: &str,
    scope_id: Uuid,
) -> StoreResult<Option<ProtectedPaths>> {
    let document = sqlx::query_scalar::<_, Value>(
        "SELECT document FROM policies WHERE scope_kind = $1 AND scope_id = $2",
    )
    .bind(scope_kind)
    .bind(scope_id)
    .fetch_optional(pool)
    .await
    .map_err(store_error)?;
    match document {
        Some(document) => protected_paths_from_document(&document),
        None => Ok(None),
    }
}

fn decision_name(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
        Decision::Deny => "deny",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::test_db;
    use sf_core::{policy::Policy, protected_paths::ProtectedPath};

    fn rule(pattern: &str, allow_additions: bool) -> ProtectedPath {
        ProtectedPath {
            pattern: pattern.to_owned(),
            allow_additions,
        }
    }

    #[tokio::test]
    async fn stored_rules_apply_to_one_org_only_and_instance_rules_narrow_them() {
        let Some(db) = test_db().await else {
            return;
        };
        let store = PolicyStore::new(db.clone());
        let acme = OrgId::new();
        let other = OrgId::new();
        let empty = store
            .protected_paths_settings(acme)
            .await
            .expect("defaults");
        assert!(empty.is_default);
        assert_eq!(empty.protected_paths, ProtectedPaths::recommended());

        let custom = ProtectedPaths {
            rules: vec![rule("docs/**", false)],
            on_match: Decision::Allow,
        };
        let saved = store
            .set_org_protected_paths_audited(
                acme,
                custom.clone(),
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("saves rules");
        assert!(!saved.is_default);
        assert_eq!(saved.protected_paths, custom);
        assert_eq!(
            store
                .protected_paths_for_org(other)
                .await
                .expect("other org"),
            ProtectedPaths::recommended()
        );

        let instance_document = serde_json::to_value(Policy {
            protected_paths: Some(ProtectedPaths {
                rules: vec![rule("docs/**", true), rule("ci/**", false)],
                on_match: Decision::Deny,
            }),
            ..Policy::default()
        })
        .expect("serializes policy");
        sqlx::query(
            "INSERT INTO policies (scope_kind, scope_id, document)
             VALUES ('instance', $1, $2)",
        )
        .bind(Uuid::nil())
        .bind(instance_document)
        .execute(db.pool())
        .await
        .expect("stores instance policy");
        let narrowed = store.protected_paths_for_org(acme).await.expect("narrowed");
        assert_eq!(narrowed.on_match, Decision::Deny);
        assert!(narrowed.rules.contains(&rule("docs/**", false)));
        assert!(narrowed.rules.contains(&rule("ci/**", false)));

        let reset = store
            .reset_org_protected_paths_audited(acme, AuditActor::System, &AuditContext::default())
            .await
            .expect("resets rules");
        assert!(reset.is_default);
        assert!(reset.protected_paths.rules.contains(&rule("ci/**", false)));
        assert!(
            store
                .org_protected_paths(acme)
                .await
                .expect("reads org")
                .is_none()
        );
    }

    #[tokio::test]
    async fn invalid_rules_are_refused() {
        let Some(db) = test_db().await else {
            return;
        };
        let store = PolicyStore::new(db);
        let org = OrgId::new();
        let mut too_many = ProtectedPaths {
            rules: (0..101)
                .map(|index| rule(&format!("f{index}"), false))
                .collect(),
            on_match: Decision::Ask,
        };
        let err = store
            .set_org_protected_paths_audited(
                org,
                too_many.clone(),
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect_err("too many rules");
        assert!(err.to_string().contains("at most 100"));
        too_many.rules.truncate(1);
        for bad in [
            ProtectedPaths {
                rules: vec![rule("", false)],
                on_match: Decision::Ask,
            },
            ProtectedPaths {
                rules: vec![rule("/abs", false)],
                on_match: Decision::Ask,
            },
            ProtectedPaths {
                rules: vec![rule(&"x".repeat(201), false)],
                on_match: Decision::Ask,
            },
        ] {
            let err = store
                .set_org_protected_paths_audited(
                    org,
                    bad,
                    AuditActor::System,
                    &AuditContext::default(),
                )
                .await
                .expect_err("invalid rules");
            assert!(matches!(err, PolicyError::Invalid(_)));
        }
    }
}
