//! Helpers for recording audit events outside a larger transaction.

use serde_json::Value;
use sf_core::{ids::OrgId, store::StoreResult};
use sf_db::{AuditAction, AuditActor, AuditContext, AuditLog, pool::store_error};

/// Records one audit event in its own transaction.
pub(crate) async fn record_now(
    audit: &AuditLog,
    org: Option<OrgId>,
    actor: AuditActor,
    action: AuditAction,
    target: &str,
    detail: Value,
    context: &AuditContext,
) -> StoreResult<i64> {
    let mut tx = audit.db().pool().begin().await.map_err(store_error)?;
    let id = audit
        .record(&mut tx, org, actor, action, target, detail, context)
        .await?;
    tx.commit().await.map_err(store_error)?;
    Ok(id)
}

/// Records a denied attempt to perform `action`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_denied(
    audit: &AuditLog,
    org: Option<OrgId>,
    actor: AuditActor,
    action: AuditAction,
    target: &str,
    context: &AuditContext,
    reason: &str,
) -> StoreResult<()> {
    record_now(
        audit,
        org,
        actor,
        action,
        target,
        sf_db::audit::denied_detail(reason),
        context,
    )
    .await
    .map(|_| ())
}

/// Records a failed action.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_failed(
    audit: &AuditLog,
    org: Option<OrgId>,
    actor: AuditActor,
    action: AuditAction,
    target: &str,
    context: &AuditContext,
    reason: &str,
) -> StoreResult<()> {
    record_now(
        audit,
        org,
        actor,
        action,
        target,
        sf_db::audit::failed_detail(reason),
        context,
    )
    .await
    .map(|_| ())
}
