//! Service account and service-account API key HTTP handlers.

use std::collections::BTreeSet;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::Permission,
    ids::{ApiKeyId, ServiceAccountId},
};
use sf_db::{Actor, ApiKeyRecord, AuditAction, AuditActor, ServiceAccountRecord};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

#[derive(Serialize)]
pub(super) struct ServiceAccountResponse {
    id: ServiceAccountId,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl From<ServiceAccountRecord> for ServiceAccountResponse {
    fn from(account: ServiceAccountRecord) -> Self {
        Self {
            id: account.id,
            name: account.name,
            created_at: account.created_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct ServiceAccountsResponse {
    service_accounts: Vec<ServiceAccountResponse>,
}

#[derive(Deserialize)]
pub(super) struct ServiceAccountNameRequest {
    name: String,
}

#[derive(Serialize)]
pub(super) struct ApiKeyResponse {
    id: ApiKeyId,
    name: String,
    prefix: String,
    scopes: Option<Vec<String>>,
    #[serde(with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl ApiKeyResponse {
    fn from_record(record: ApiKeyRecord) -> Self {
        Self {
            id: record.id,
            name: record.name,
            prefix: record.prefix,
            scopes: record.scopes,
            expires_at: record.expires_at,
            last_used_at: record.last_used_at,
            created_at: record.created_at,
            key: None,
        }
    }
}

#[derive(Serialize)]
pub(super) struct ApiKeysResponse {
    api_keys: Vec<ApiKeyResponse>,
}

#[derive(Deserialize)]
pub(super) struct CreateApiKeyRequest {
    name: String,
    #[serde(default)]
    scopes: Option<Vec<Permission>>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
}

/// Lists service accounts in the caller's org.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<ServiceAccountsResponse>, ApiError> {
    auth.require(Permission::ServiceAccountsManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let service_accounts = state
        .org_store()
        .list_service_accounts(org)
        .await?
        .into_iter()
        .map(ServiceAccountResponse::from)
        .collect();
    Ok(Json(ServiceAccountsResponse { service_accounts }))
}

/// Creates a service account in the caller's org.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<ServiceAccountNameRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ServiceAccountResponse>), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ServiceAccountsManage,
        AuditAction::ServiceAccountCreated,
        &org.to_string(),
    )
    .await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let account = state
        .org_store()
        .create_service_account_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            &request.name,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(ServiceAccountResponse::from(account)),
    ))
}

/// Renames a service account in the caller's org.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<ServiceAccountNameRequest>, JsonRejection>,
) -> Result<Json<ServiceAccountResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ServiceAccountsManage,
        AuditAction::ServiceAccountUpdated,
        &raw_id,
    )
    .await?;
    let id = parse_account(&raw_id)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let account = state
        .org_store()
        .rename_service_account_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            &request.name,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(ServiceAccountResponse::from(account)))
}

/// Deletes a service account in the caller's org.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ServiceAccountsManage,
        AuditAction::ServiceAccountDeleted,
        &raw_id,
    )
    .await?;
    let id = parse_account(&raw_id)?;
    state
        .org_store()
        .delete_service_account_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists active API keys for a service account.
pub(super) async fn list_keys(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<ApiKeysResponse>, ApiError> {
    auth.require(Permission::ApiKeysManageAll, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let id = parse_account(&raw_id)?;
    let api_keys = state
        .org_store()
        .list_service_account_keys(org, id)
        .await?
        .into_iter()
        .map(ApiKeyResponse::from_record)
        .collect();
    Ok(Json(ApiKeysResponse { api_keys }))
}

/// Creates an API key for a service account, returning the key once.
pub(super) async fn create_key(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<CreateApiKeyRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiKeyResponse>), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ApiKeysManageAll,
        AuditAction::ServiceAccountUpdated,
        &raw_id,
    )
    .await?;
    let id = parse_account(&raw_id)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let scopes = narrow_scopes(auth.key_scope_restriction(&state).await?, request.scopes)?;
    let created = state
        .org_store()
        .create_service_account_key_audited(
            org,
            Actor::new(auth.0.principal, auth.0.instance_admin),
            id,
            &request.name,
            scopes,
            request.expires_at,
            &auth.audit_context(None, None),
        )
        .await?;
    let mut response = ApiKeyResponse::from_record(created.record);
    response.key = Some(created.key);
    Ok((StatusCode::CREATED, Json(response)))
}

/// Revokes an API key for a service account.
pub(super) async fn revoke_key(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_account, raw_key)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ApiKeysManageAll,
        AuditAction::ServiceAccountUpdated,
        &raw_account,
    )
    .await?;
    let account = parse_account(&raw_account)?;
    let key = raw_key
        .parse::<ApiKeyId>()
        .map_err(|_| ApiError::BadRequest("invalid api key id".to_owned()))?;
    state
        .org_store()
        .revoke_service_account_key_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            account,
            key,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_account(raw: &str) -> Result<ServiceAccountId, ApiError> {
    raw.parse::<ServiceAccountId>()
        .map_err(|_| ApiError::BadRequest("invalid service account id".to_owned()))
}

fn narrow_scopes(
    caller: Option<BTreeSet<Permission>>,
    requested: Option<Vec<Permission>>,
) -> Result<Option<Vec<Permission>>, ApiError> {
    let Some(caller) = caller else {
        return Ok(requested);
    };
    match requested {
        None => Ok(Some(caller.into_iter().collect())),
        Some(requested) => {
            let requested: BTreeSet<Permission> = requested.into_iter().collect();
            if requested.is_subset(&caller) {
                Ok(Some(requested.into_iter().collect()))
            } else {
                Err(ApiError::Forbidden)
            }
        }
    }
}
