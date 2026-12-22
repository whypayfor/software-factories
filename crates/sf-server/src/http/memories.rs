//! Personal and organisation agent memory HTTP handlers.

use axum::{
    Json,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{
    authz::{Permission, Principal},
    ids::{MemoryId, OrgId, SessionId, UserId},
    store::StoreError,
};
use sf_db::{
    AuditAction, AuditActor, InstanceSettingsStore, MAX_MEMORY_LIST_LIMIT, MemoryAuthor,
    MemoryDigestError, MemoryDigestRun, MemoryDigestRunId, MemoryDigestStore, MemoryError,
    MemoryRecord, MemoryScope, MemoryStore,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{AppState, auth::Auth, error::ApiError};

const DEFAULT_LIST_LIMIT: u32 = 50;

/// Error returned by the memory HTTP handlers.
pub(super) enum MemoryHttpError {
    /// A standard API error.
    Api(ApiError),
    /// A memory-specific error code and message.
    Coded {
        status: StatusCode,
        code: &'static str,
        message: &'static str,
    },
}

impl From<ApiError> for MemoryHttpError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<StoreError> for MemoryHttpError {
    fn from(error: StoreError) -> Self {
        Self::Api(error.into())
    }
}

impl From<MemoryError> for MemoryHttpError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::NotFound => Self::Api(ApiError::NotFound),
            MemoryError::Duplicate => Self::Coded {
                status: StatusCode::CONFLICT,
                code: "memory_duplicate",
                message: "memory already exists",
            },
            MemoryError::LimitReached => Self::Coded {
                status: StatusCode::CONFLICT,
                code: "memory_limit_reached",
                message: "memory limit reached",
            },
            MemoryError::LooksLikeSecret => Self::Coded {
                status: StatusCode::BAD_REQUEST,
                code: "memory_looks_like_secret",
                message: "memory looks like a secret",
            },
            MemoryError::BadRequest(message) => Self::Api(ApiError::BadRequest(message)),
            MemoryError::Generated => Self::Coded {
                status: StatusCode::CONFLICT,
                code: "memory_generated",
                message: "generated memory cannot be edited",
            },
            MemoryError::Store(error) => Self::Api(error.into()),
        }
    }
}

impl IntoResponse for MemoryHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::Coded {
                status,
                code,
                message,
            } => (
                status,
                Json(json!({"error": {"code": code, "message": message}})),
            )
                .into_response(),
        }
    }
}

fn memories_disabled() -> MemoryHttpError {
    MemoryHttpError::Coded {
        status: StatusCode::CONFLICT,
        code: "memories_disabled",
        message: "memories are disabled",
    }
}

fn require_org(auth: &Auth) -> Result<OrgId, MemoryHttpError> {
    auth.0.org.ok_or(MemoryHttpError::Api(ApiError::NotFound))
}

fn require_user(auth: &Auth) -> Result<UserId, MemoryHttpError> {
    match auth.0.principal {
        Principal::User(id) => Ok(id),
        Principal::ServiceAccount(_) => Err(MemoryHttpError::Api(ApiError::NotFound)),
    }
}

fn parse_memory_id(raw: &str) -> Result<MemoryId, MemoryHttpError> {
    raw.parse::<MemoryId>()
        .map_err(|_| MemoryHttpError::Api(ApiError::BadRequest("invalid memory id".to_owned())))
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct MemoryListQuery {
    q: Option<String>,
    limit: Option<u32>,
    before: Option<String>,
}

struct ParsedListQuery {
    q: Option<String>,
    limit: u32,
    before: Option<OffsetDateTime>,
}

fn parse_list_query(query: MemoryListQuery) -> Result<ParsedListQuery, MemoryHttpError> {
    let limit = match query.limit {
        Some(0) => {
            return Err(MemoryHttpError::Api(ApiError::BadRequest(
                "limit must be positive".to_owned(),
            )));
        }
        Some(limit) => limit.min(MAX_MEMORY_LIST_LIMIT),
        None => DEFAULT_LIST_LIMIT,
    };
    let before = match query.before.as_deref() {
        Some(raw) => Some(OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| {
            MemoryHttpError::Api(ApiError::BadRequest("invalid before timestamp".to_owned()))
        })?),
        None => None,
    };
    let q = query.q.filter(|value| !value.is_empty());
    Ok(ParsedListQuery { q, limit, before })
}

/// Request body for creating or updating a memory.
#[derive(Debug, Deserialize)]
pub(super) struct MemoryTextRequest {
    text: String,
}

/// Request body for changing a memories switch.
#[derive(Debug, Deserialize)]
pub(super) struct SetMemoriesEnabledRequest {
    enabled: bool,
}

/// Request body for deleting every memory in a scope.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteAllMemoriesRequest {
    confirm: String,
}

/// Response returned after deleting every memory in a scope.
#[derive(Debug, Serialize)]
pub(super) struct DeleteAllMemoriesResponse {
    deleted: i64,
}

#[derive(Debug, Serialize)]
struct MemoryAuthorResponse {
    id: UserId,
    name: String,
}

/// One memory returned by the API.
#[derive(Debug, Serialize)]
pub(super) struct MemoryResponse {
    id: MemoryId,
    scope: &'static str,
    kind: &'static str,
    text: String,
    author: Option<MemoryAuthorResponse>,
    source_session_id: Option<sf_core::ids::SessionId>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
}

impl MemoryResponse {
    fn from_record(record: MemoryRecord) -> Self {
        Self {
            id: record.id,
            scope: record.scope.as_str(),
            kind: record.kind.as_str(),
            text: record.text,
            author: record
                .author
                .map(|MemoryAuthor { id, name }| MemoryAuthorResponse { id, name }),
            source_session_id: record.source_session_id,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// The memory list response.
#[derive(Debug, Serialize)]
pub(super) struct MemoriesResponse {
    memories: Vec<MemoryResponse>,
}

#[derive(Debug, Serialize)]
struct MemoryExportItem {
    id: MemoryId,
    kind: &'static str,
    text: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    source_session_id: Option<SessionId>,
}

#[derive(Debug, Serialize)]
struct OrganisationMemoryExportItem {
    id: MemoryId,
    kind: &'static str,
    text: String,
    author: Option<MemoryAuthorResponse>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    source_session_id: Option<SessionId>,
}

#[derive(Debug, Serialize)]
struct MemoryExportResponse<T> {
    #[serde(with = "time::serde::rfc3339")]
    exported_at: OffsetDateTime,
    scope: &'static str,
    memories: Vec<T>,
}

fn export_response<T: Serialize>(
    payload: &MemoryExportResponse<T>,
    filename: &str,
) -> Result<Response, MemoryHttpError> {
    let body = serde_json::to_vec(payload)
        .map_err(|error| MemoryHttpError::Api(ApiError::Internal(Box::new(error))))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from(body))
        .map_err(|error| MemoryHttpError::Api(ApiError::Internal(Box::new(error))))
}

fn require_delete_all_confirmation(
    request: DeleteAllMemoriesRequest,
) -> Result<(), MemoryHttpError> {
    if request.confirm == "delete all" {
        Ok(())
    } else {
        Err(MemoryHttpError::Api(ApiError::BadRequest(
            "confirm must be \"delete all\"".to_owned(),
        )))
    }
}

/// The effective memories switches returned by the settings routes.
#[derive(Debug, Serialize)]
pub(super) struct MemorySettingsResponse {
    instance_enabled: bool,
    organisation_enabled: bool,
    enabled: bool,
}

async fn load_settings(
    state: &AppState,
    org: OrgId,
) -> Result<MemorySettingsResponse, MemoryHttpError> {
    let instance_enabled = InstanceSettingsStore::new(state.db.clone())
        .memories_enabled()
        .await?;
    let organisation_enabled = MemoryStore::new(state.db.clone())
        .org_memories_enabled(org)
        .await?;
    Ok(MemorySettingsResponse {
        instance_enabled,
        organisation_enabled,
        enabled: instance_enabled && organisation_enabled,
    })
}

async fn ensure_memories_enabled(state: &AppState, org: OrgId) -> Result<(), MemoryHttpError> {
    let settings = load_settings(state, org).await?;
    if settings.enabled {
        Ok(())
    } else {
        Err(memories_disabled())
    }
}

fn list_response(records: Vec<MemoryRecord>) -> Json<MemoriesResponse> {
    Json(MemoriesResponse {
        memories: records
            .into_iter()
            .map(MemoryResponse::from_record)
            .collect(),
    })
}

/// Lists the caller's personal memories.
pub(super) async fn list_personal(
    State(state): State<AppState>,
    auth: Auth,
    params: Result<Query<MemoryListQuery>, QueryRejection>,
) -> Result<Json<MemoriesResponse>, MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    let Query(query) =
        params.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let parsed = parse_list_query(query)?;
    let records = MemoryStore::new(state.db.clone())
        .list(
            org,
            MemoryScope::User,
            Some(user),
            parsed.q.as_deref(),
            parsed.limit,
            parsed.before,
        )
        .await?;
    Ok(list_response(records))
}

/// Creates one personal memory for the caller.
pub(super) async fn create_personal(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<MemoryTextRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MemoryResponse>), MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageOwn, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let record = MemoryStore::new(state.db.clone())
        .create_audited(
            org,
            MemoryScope::User,
            Some(user),
            Some(user),
            &request.text,
            None,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(MemoryResponse::from_record(record)),
    ))
}

/// Updates one of the caller's personal memories.
pub(super) async fn update_personal(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<MemoryTextRequest>, JsonRejection>,
) -> Result<Json<MemoryResponse>, MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageOwn, None)?;
    let id = parse_memory_id(&raw_id)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let record = MemoryStore::new(state.db.clone())
        .update_audited(
            org,
            MemoryScope::User,
            Some(user),
            id,
            &request.text,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(MemoryResponse::from_record(record)))
}

/// Deletes one of the caller's personal memories.
pub(super) async fn delete_personal(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageOwn, None)?;
    let id = parse_memory_id(&raw_id)?;
    MemoryStore::new(state.db.clone())
        .delete_audited(
            org,
            MemoryScope::User,
            Some(user),
            id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists organisation memories.
pub(super) async fn list_org(
    State(state): State<AppState>,
    auth: Auth,
    params: Result<Query<MemoryListQuery>, QueryRejection>,
) -> Result<Json<MemoriesResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesView, None)?;
    let Query(query) =
        params.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let parsed = parse_list_query(query)?;
    let records = MemoryStore::new(state.db.clone())
        .list(
            org,
            MemoryScope::Org,
            None,
            parsed.q.as_deref(),
            parsed.limit,
            parsed.before,
        )
        .await?;
    Ok(list_response(records))
}

/// Creates one organisation memory.
pub(super) async fn create_org(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<MemoryTextRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MemoryResponse>), MemoryHttpError> {
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let created_by = match auth.0.principal {
        Principal::User(id) => Some(id),
        Principal::ServiceAccount(_) => None,
    };
    let record = MemoryStore::new(state.db.clone())
        .create_audited(
            org,
            MemoryScope::Org,
            None,
            created_by,
            &request.text,
            None,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(MemoryResponse::from_record(record)),
    ))
}

/// Updates one organisation memory.
pub(super) async fn update_org(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<MemoryTextRequest>, JsonRejection>,
) -> Result<Json<MemoryResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let id = parse_memory_id(&raw_id)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let record = MemoryStore::new(state.db.clone())
        .update_audited(
            org,
            MemoryScope::Org,
            None,
            id,
            &request.text,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(MemoryResponse::from_record(record)))
}

/// Deletes one organisation memory.
pub(super) async fn delete_org(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, MemoryHttpError> {
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let id = parse_memory_id(&raw_id)?;
    MemoryStore::new(state.db.clone())
        .delete_audited(
            org,
            MemoryScope::Org,
            None,
            id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes all of the caller's personal memories.
pub(super) async fn delete_all_personal(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<DeleteAllMemoriesRequest>, JsonRejection>,
) -> Result<Json<DeleteAllMemoriesResponse>, MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesManageOwn, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    require_delete_all_confirmation(request)?;
    let deleted = MemoryStore::new(state.db.clone())
        .delete_all_audited(
            org,
            MemoryScope::User,
            Some(user),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(DeleteAllMemoriesResponse { deleted }))
}

/// Deletes all organisation memories.
pub(super) async fn delete_all_org(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<DeleteAllMemoriesRequest>, JsonRejection>,
) -> Result<Json<DeleteAllMemoriesResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    require_delete_all_confirmation(request)?;
    let deleted = MemoryStore::new(state.db.clone())
        .delete_all_audited(
            org,
            MemoryScope::Org,
            None,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(DeleteAllMemoriesResponse { deleted }))
}

/// Exports all of the caller's personal memories as JSON.
pub(super) async fn export_personal(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Response, MemoryHttpError> {
    let user = require_user(&auth)?;
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    let records = MemoryStore::new(state.db.clone())
        .list_all(org, MemoryScope::User, Some(user))
        .await?;
    let count = records.len();
    let memories = records
        .into_iter()
        .map(|record| MemoryExportItem {
            id: record.id,
            kind: record.kind.as_str(),
            text: record.text,
            created_at: record.created_at,
            updated_at: record.updated_at,
            source_session_id: record.source_session_id,
        })
        .collect();
    crate::audit::record_now(
        &state.audit,
        Some(org),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::MemoriesExported,
        &user.to_string(),
        json!({"scope": "user", "count": count}),
        &auth.audit_context(None, None),
    )
    .await?;
    export_response(
        &MemoryExportResponse {
            exported_at: OffsetDateTime::now_utc(),
            scope: "user",
            memories,
        },
        "memories.json",
    )
}

/// Exports all organisation memories as JSON.
pub(super) async fn export_org(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Response, MemoryHttpError> {
    let org = require_org(&auth)?;
    ensure_memories_enabled(&state, org).await?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let records = MemoryStore::new(state.db.clone())
        .list_all(org, MemoryScope::Org, None)
        .await?;
    let count = records.len();
    let memories = records
        .into_iter()
        .map(|record| OrganisationMemoryExportItem {
            id: record.id,
            kind: record.kind.as_str(),
            text: record.text,
            author: record
                .author
                .map(|MemoryAuthor { id, name }| MemoryAuthorResponse { id, name }),
            created_at: record.created_at,
            updated_at: record.updated_at,
            source_session_id: record.source_session_id,
        })
        .collect();
    crate::audit::record_now(
        &state.audit,
        Some(org),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::MemoriesExported,
        &org.to_string(),
        json!({"scope": "organisation", "count": count}),
        &auth.audit_context(None, None),
    )
    .await?;
    export_response(
        &MemoryExportResponse {
            exported_at: OffsetDateTime::now_utc(),
            scope: "organisation",
            memories,
        },
        "organisation-memories.json",
    )
}

/// Returns the instance and organisation memories switches and their effective state.
pub(super) async fn get_settings(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<MemorySettingsResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    Ok(Json(load_settings(&state, org).await?))
}

/// Changes the organisation memories switch.
pub(super) async fn set_org_settings(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetMemoriesEnabledRequest>, JsonRejection>,
) -> Result<Json<MemorySettingsResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    MemoryStore::new(state.db.clone())
        .set_org_memories_enabled_audited(
            org,
            request.enabled,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(load_settings(&state, org).await?))
}

/// Changes the instance memories switch for instance admins.
pub(super) async fn set_instance_settings(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetMemoriesEnabledRequest>, JsonRejection>,
) -> Result<Json<MemorySettingsResponse>, MemoryHttpError> {
    if !auth.0.instance_admin {
        return Err(MemoryHttpError::Api(ApiError::NotFound));
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let instance_enabled = InstanceSettingsStore::new(state.db.clone())
        .set_memories_enabled_audited(
            request.enabled,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    let organisation_enabled = match auth.0.org {
        Some(org) => {
            MemoryStore::new(state.db.clone())
                .org_memories_enabled(org)
                .await?
        }
        None => false,
    };
    Ok(Json(MemorySettingsResponse {
        instance_enabled,
        organisation_enabled,
        enabled: instance_enabled && organisation_enabled,
    }))
}

/// Request body for changing the organisation memory digest setting.
#[derive(Debug, Deserialize)]
pub(super) struct SetDigestRequest {
    enabled: bool,
    model: Option<String>,
}

fn serialize_run_id<S>(id: &MemoryDigestRunId, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.collect_str(id)
}

#[derive(Debug, Serialize)]
pub(super) struct DigestRunResponse {
    #[serde(serialize_with = "serialize_run_id")]
    id: MemoryDigestRunId,
    status: &'static str,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    finished_at: Option<OffsetDateTime>,
    memories_written: i32,
    detail: Option<String>,
    session_id: Option<SessionId>,
}

impl DigestRunResponse {
    fn from_record(run: MemoryDigestRun) -> Self {
        Self {
            id: run.id,
            status: run.status.as_str(),
            started_at: run.started_at,
            finished_at: run.finished_at,
            memories_written: run.memories_written,
            detail: run.detail,
            session_id: run.session_id,
        }
    }
}

/// The digest setting and newest run returned by the digest routes.
#[derive(Debug, Serialize)]
pub(super) struct DigestSettingsResponse {
    enabled: bool,
    model: Option<String>,
    last_run: Option<DigestRunResponse>,
}

fn digest_error_to_http(error: MemoryDigestError) -> MemoryHttpError {
    match error {
        MemoryDigestError::NotFound => MemoryHttpError::Api(ApiError::NotFound),
        MemoryDigestError::Disabled => MemoryHttpError::Coded {
            status: StatusCode::CONFLICT,
            code: "digest_disabled",
            message: "digest is disabled",
        },
        MemoryDigestError::Running => MemoryHttpError::Coded {
            status: StatusCode::CONFLICT,
            code: "digest_running",
            message: "digest run already in progress",
        },
        MemoryDigestError::AlreadyPublished | MemoryDigestError::NotRunning => {
            MemoryHttpError::Api(ApiError::Conflict(error.to_string()))
        }
        MemoryDigestError::Store(error) => MemoryHttpError::Api(ApiError::from(error)),
    }
}

async fn load_digest_settings(
    state: &AppState,
    org: OrgId,
) -> Result<DigestSettingsResponse, MemoryHttpError> {
    let store = MemoryDigestStore::new(state.db.clone());
    let settings = store.settings(org).await.map_err(digest_error_to_http)?;
    let last_run = store.last_run(org).await.map_err(digest_error_to_http)?;
    Ok(DigestSettingsResponse {
        enabled: settings.enabled,
        model: settings.model,
        last_run: last_run.map(DigestRunResponse::from_record),
    })
}

/// Returns the organisation memory digest setting and newest run.
pub(super) async fn get_digest(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<DigestSettingsResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesView, None)?;
    Ok(Json(load_digest_settings(&state, org).await?))
}

/// Changes the organisation memory digest setting.
pub(super) async fn set_digest(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetDigestRequest>, JsonRejection>,
) -> Result<Json<DigestSettingsResponse>, MemoryHttpError> {
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let requested_model = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    if request.enabled && requested_model.is_none() {
        return Err(MemoryHttpError::Api(ApiError::BadRequest(
            "model is required when enabling the digest".to_owned(),
        )));
    }
    let model = match requested_model {
        Some(model) if request.enabled => {
            let available = crate::goals::models::available_models(&state, org)
                .await
                .map_err(MemoryHttpError::from)?;
            let normalized = crate::goals::models::validate_model(model, &available)
                .map_err(ApiError::BadRequest)?;
            Some(normalized)
        }
        Some(model) => Some(model.to_owned()),
        None => None,
    };
    MemoryDigestStore::new(state.db.clone())
        .set_settings_audited(
            org,
            request.enabled,
            model,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await
        .map_err(digest_error_to_http)?;
    Ok(Json(load_digest_settings(&state, org).await?))
}

/// Starts a manual organisation memory digest run now.
pub(super) async fn run_digest(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<(StatusCode, Json<DigestRunResponse>), MemoryHttpError> {
    let org = require_org(&auth)?;
    auth.require(Permission::MemoriesManageAll, None)?;
    let runner = crate::memories::DigestRunner::new(state.clone());
    let run = runner
        .start_now(
            org,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await
        .map_err(|error| match error {
            crate::memories::DigestRunError::Disabled => MemoryHttpError::Coded {
                status: StatusCode::CONFLICT,
                code: "digest_disabled",
                message: "digest is disabled",
            },
            crate::memories::DigestRunError::Running => MemoryHttpError::Coded {
                status: StatusCode::CONFLICT,
                code: "digest_running",
                message: "digest run already in progress",
            },
            crate::memories::DigestRunError::Store(error) => digest_error_to_http(error),
        })?;
    Ok((
        StatusCode::CREATED,
        Json(DigestRunResponse::from_record(run)),
    ))
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        ids::{ServiceAccountId, UserId},
    };
    use sf_db::{
        ApiKeys, AuditActor, AuditContext, MemoryScope, MemoryStore, ModelPriceRow, ProviderKind,
    };

    use crate::http::test_support::{RouteEnv, request, send_json, test_env};

    async fn create_user_with_role(
        env: &RouteEnv,
        email: &str,
        name: &str,
        role: BuiltinRole,
    ) -> (UserId, String) {
        let user = env
            .state
            .tenancy
            .create_user(email, name, false)
            .await
            .expect("creates user");
        env.state
            .tenancy
            .bind_role(env.org, None, Principal::User(user.id), role)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(user.id), "test", None, None)
            .await
            .expect("creates key");
        (user.id, key)
    }

    async fn make_instance_admin(env: &RouteEnv) -> (UserId, String) {
        let user = env
            .state
            .tenancy
            .create_user("instance-memories@example.com", "Instance Admin", true)
            .await
            .expect("creates instance admin");
        env.state
            .tenancy
            .bind_role(env.org, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(user.id),
                "instance-admin",
                None,
                None,
            )
            .await
            .expect("creates instance admin key");
        (user.id, key)
    }

    async fn create_personal(env: &RouteEnv, key: &str, text: &str) -> Value {
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/memories",
            Some(key),
            Some(&json!({"text": text})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        body
    }

    async fn create_org(env: &RouteEnv, key: &str, text: &str) -> Value {
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories",
            Some(key),
            Some(&json!({"text": text})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        body
    }

    async fn audit_count(env: &RouteEnv, action: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = $1")
            .bind(action)
            .fetch_one(env.db.pool())
            .await
            .expect("counts audit rows")
    }

    #[tokio::test]
    async fn personal_and_org_memories_round_trip_and_enforce_isolation_and_roles() {
        let Some(env) = test_env().await else {
            return;
        };
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/memories",
            Some(&env.member_key),
            Some(&json!({"text": "  Prefers Rust for new services  "})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert_eq!(created["text"], "Prefers Rust for new services");
        assert_eq!(created["scope"], "user");
        assert_eq!(
            created["author"],
            json!({"id": env.member_user.to_string(), "name": "Member"})
        );
        assert!(created["source_session_id"].is_null());
        assert!(created["created_at"].is_string());
        assert!(created["updated_at"].is_string());
        let memory_id = created["id"].as_str().expect("memory id").to_owned();
        assert!(memory_id.starts_with("mem_"));

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {listed}");
        assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);
        assert_eq!(listed["memories"][0]["id"], memory_id);

        let (status, owner_list) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(owner_list, json!({"memories": []}));

        for (key, method, body) in [
            (&env.owner_key, "PATCH", Some(json!({"text": "Taken over"}))),
            (&env.owner_key, "DELETE", None),
            (
                &env.other_org_key,
                "PATCH",
                Some(json!({"text": "Taken over"})),
            ),
            (&env.other_org_key, "DELETE", None),
        ] {
            let (status, response) = send_json(
                &env.state,
                method,
                &format!("/v1/memories/{memory_id}"),
                Some(key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {response}");
        }

        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");
        let (_, service_account_key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::ServiceAccount(service_account),
                "bot",
                None,
                None,
            )
            .await
            .expect("creates service account key");
        for (method, path, body) in [
            ("GET", "/v1/memories".to_owned(), None),
            ("GET", "/v1/memories/export".to_owned(), None),
            (
                "POST",
                "/v1/memories".to_owned(),
                Some(json!({"text": "Service account memory"})),
            ),
            (
                "PATCH",
                format!("/v1/memories/{memory_id}"),
                Some(json!({"text": "Service account edit"})),
            ),
            ("DELETE", format!("/v1/memories/{memory_id}"), None),
            (
                "DELETE",
                "/v1/memories".to_owned(),
                Some(json!({"confirm": "delete all"})),
            ),
        ] {
            let (status, response) = send_json(
                &env.state,
                method,
                &path,
                Some(&service_account_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {response}");
        }

        let org_memory = create_org(&env, &env.owner_key, "Org convention").await;
        assert_eq!(org_memory["scope"], "org");
        assert_eq!(
            org_memory["author"],
            json!({"id": env.owner_user.to_string(), "name": "Owner"})
        );
        let org_memory_id = org_memory["id"].as_str().expect("org memory id").to_owned();

        for key in [&env.member_key, &env.viewer_key] {
            let (status, listed) = send_json(
                &env.state,
                "GET",
                "/v1/organisation/memories",
                Some(key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "response was {listed}");
            assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);
            assert_eq!(listed["memories"][0]["id"], org_memory_id);
        }

        for (key, method, path, body) in [
            (
                &env.member_key,
                "POST",
                "/v1/organisation/memories".to_owned(),
                Some(json!({"text": "Member org write"})),
            ),
            (
                &env.member_key,
                "PATCH",
                format!("/v1/organisation/memories/{org_memory_id}"),
                Some(json!({"text": "Member org edit"})),
            ),
            (
                &env.member_key,
                "DELETE",
                format!("/v1/organisation/memories/{org_memory_id}"),
                None,
            ),
            (
                &env.viewer_key,
                "POST",
                "/v1/organisation/memories".to_owned(),
                Some(json!({"text": "Viewer org write"})),
            ),
            (
                &env.viewer_key,
                "PATCH",
                format!("/v1/organisation/memories/{org_memory_id}"),
                Some(json!({"text": "Viewer org edit"})),
            ),
            (
                &env.viewer_key,
                "DELETE",
                format!("/v1/organisation/memories/{org_memory_id}"),
                None,
            ),
        ] {
            let (status, response) =
                send_json(&env.state, method, &path, Some(key), body.as_ref()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {response}");
        }

        let (_admin_id, admin_key) = create_user_with_role(
            &env,
            "admin-memories@example.com",
            "Admin",
            BuiltinRole::Admin,
        )
        .await;
        let admin_memory = create_org(&env, &admin_key, "Admin org memory").await;
        let admin_memory_id = admin_memory["id"].as_str().expect("admin memory id");
        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/organisation/memories/{admin_memory_id}"),
            Some(&admin_key),
            Some(&json!({"text": "Admin org memory edited"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["text"], "Admin org memory edited");
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/organisation/memories/{admin_memory_id}"),
            Some(&admin_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/organisation/memories/{org_memory_id}"),
            Some(&env.owner_key),
            Some(&json!({"text": "Org convention updated"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["text"], "Org convention updated");

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/memories/{org_memory_id}"),
            Some(&env.owner_key),
            Some(&json!({"text": "Personal route org memory"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/organisation/memories/{memory_id}"),
            Some(&env.owner_key),
            Some(&json!({"text": "Org route personal memory"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, other_list) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other_list, json!({"memories": []}));
        for (method, body) in [
            ("PATCH", Some(json!({"text": "Cross org edit"}))),
            ("DELETE", None),
        ] {
            let (status, response) = send_json(
                &env.state,
                method,
                &format!("/v1/organisation/memories/{org_memory_id}"),
                Some(&env.other_org_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method}: {response}");
        }

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/memories/{memory_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, json!({"memories": []}));
    }

    #[tokio::test]
    async fn memory_search_pages_deduplicates_and_validates_text() {
        let Some(env) = test_env().await else {
            return;
        };
        let first =
            create_personal(&env, &env.member_key, "Alpha backend decision about rust").await;
        let second =
            create_personal(&env, &env.member_key, "Beta frontend choice about react").await;
        let third = create_personal(
            &env,
            &env.member_key,
            "Gamma deployment note about kubernetes",
        )
        .await;
        let first_id = first["id"].as_str().expect("first id");
        let second_id = second["id"].as_str().expect("second id");
        let third_id = third["id"].as_str().expect("third id");

        for (query, expected) in [
            ("rust", Some(first_id)),
            ("react", Some(second_id)),
            ("missingword", None),
        ] {
            let (status, body) = send_json(
                &env.state,
                "GET",
                &format!("/v1/memories?q={query}"),
                Some(&env.member_key),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "response was {body}");
            let memories = body["memories"].as_array().expect("memories");
            if let Some(expected) = expected {
                assert_eq!(memories.len(), 1, "query {query}: {body}");
                assert_eq!(memories[0]["id"], expected);
            } else {
                assert!(memories.is_empty(), "query {query}: {body}");
            }
        }

        let (status, page) = send_json(
            &env.state,
            "GET",
            "/v1/memories?limit=2",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {page}");
        let ids: Vec<&str> = page["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![third_id, second_id]);

        let before = second["created_at"]
            .as_str()
            .expect("created_at")
            .replace('+', "%2B");
        let (status, next_page) = send_json(
            &env.state,
            "GET",
            &format!("/v1/memories?limit=2&before={before}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {next_page}");
        let ids: Vec<&str> = next_page["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![first_id]);

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/memories?limit=0",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/memories?before=not-a-timestamp",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let duplicate = create_personal(&env, &env.member_key, "Duplicate   Spaced Text").await;
        assert_eq!(duplicate["text"], "Duplicate   Spaced Text");
        let (status, response) = send_json(
            &env.state,
            "POST",
            "/v1/memories",
            Some(&env.member_key),
            Some(&json!({"text": "  duplicate spaced text "})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert_eq!(response["error"]["code"], "memory_duplicate");
        create_personal(&env, &env.owner_key, "Duplicate Spaced Text").await;
        create_org(&env, &env.owner_key, "Duplicate Spaced Text").await;

        let update_one = create_personal(&env, &env.member_key, "Update target one").await;
        let update_two = create_personal(&env, &env.member_key, "Update target two").await;
        let (status, response) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/memories/{}", update_one["id"].as_str().expect("id")),
            Some(&env.member_key),
            Some(&json!({"text": " update   TARGET two "})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert_eq!(response["error"]["code"], "memory_duplicate");
        let update_two_id = update_two["id"].as_str().expect("id");
        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/memories/{update_two_id}"),
            Some(&env.member_key),
            Some(&json!({"text": "Update target two"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");

        for text in ["   ", &"a".repeat(2001)] {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/memories",
                Some(&env.member_key),
                Some(&json!({"text": text})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "response was {response}");
        }
        let longest = "b".repeat(2000);
        let created = create_personal(&env, &env.member_key, &longest).await;
        assert_eq!(created["text"].as_str().expect("text").len(), 2000);

        for secret in [
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow",
            "key sk-1234567890abcdef",
            "ghp_1234567890abcdef",
            "gho_1234567890abcdef",
            "ghs_1234567890abcdef",
            "github_pat_1234567890abcdef",
            "xoxb-1234567890-abcdef",
            "xoxp-1234567890-abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "password=supersecret123",
            "passwd: supersecret123",
            "secret = supersecret123",
            "token: supersecret123",
            "api_key=supersecret123",
            "{\"password\":\"supersecret123\"}",
            "{\"api_key\": \"supersecret123\"}",
            "client_secret: supersecret123",
            "access_token=supersecret123",
            "secret_key = supersecret123",
            "apiKey: supersecret123",
            "x-api-key: supersecret123",
        ] {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/memories",
                Some(&env.member_key),
                Some(&json!({"text": secret})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{secret}: {response}");
            assert_eq!(response["error"]["code"], "memory_looks_like_secret");
            assert!(!response.to_string().contains("supersecret123"));
        }
        for sentence in [
            "The password for staging rotates monthly.",
            "Ask for a token before calling the API.",
            "The secret lives in the vault, not in code.",
        ] {
            create_personal(&env, &env.member_key, sentence).await;
        }

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/memories?limit=500",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn memory_quotas_refuse_with_limit_reached() {
        let Some(env) = test_env().await else {
            return;
        };
        let (user, user_key) = create_user_with_role(
            &env,
            "quota-user@example.com",
            "Quota User",
            BuiltinRole::Member,
        )
        .await;
        sqlx::query(
            "INSERT INTO memories
             (id, org_id, scope, owner_user_id, text, created_by_user_id)
             SELECT md5($3 || '-' || n::text)::uuid, $1, 'user', $2,
                    'user filler ' || n, $2
             FROM generate_series(1, 500) AS series(n)",
        )
        .bind(env.org.as_uuid())
        .bind(user.as_uuid())
        .bind("quota-user-filler")
        .execute(env.db.pool())
        .await
        .expect("inserts user memories");
        let (status, response) = send_json(
            &env.state,
            "POST",
            "/v1/memories",
            Some(&user_key),
            Some(&json!({"text": "One personal memory too many"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert_eq!(response["error"]["code"], "memory_limit_reached");

        sqlx::query(
            "INSERT INTO memories
             (id, org_id, scope, owner_user_id, text, created_by_user_id)
             SELECT md5($3 || '-' || n::text)::uuid, $1, 'org', NULL,
                    'org filler ' || n, $2
             FROM generate_series(1, 2000) AS series(n)",
        )
        .bind(env.org.as_uuid())
        .bind(env.owner_user.as_uuid())
        .bind("quota-org-filler")
        .execute(env.db.pool())
        .await
        .expect("inserts org memories");
        let (status, response) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories",
            Some(&env.owner_key),
            Some(&json!({"text": "One organisation memory too many"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert_eq!(response["error"]["code"], "memory_limit_reached");
    }

    #[tokio::test]
    async fn switches_disable_memory_routes_and_restore_rows() {
        let Some(env) = test_env().await else {
            return;
        };
        let personal = create_personal(&env, &env.member_key, "Member private memory").await;
        let personal_id = personal["id"].as_str().expect("personal id").to_owned();
        let org_memory = create_org(&env, &env.owner_key, "Org shared memory").await;
        let org_id = org_memory["id"].as_str().expect("org id").to_owned();

        let (status, settings) = send_json(
            &env.state,
            "GET",
            "/v1/memories/settings",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {settings}");
        assert_eq!(
            settings,
            json!({
                "instance_enabled": true,
                "organisation_enabled": true,
                "enabled": true,
            })
        );

        for key in [&env.member_key, &env.viewer_key] {
            let (status, _) = send_json(
                &env.state,
                "PUT",
                "/v1/organisation/memories/settings",
                Some(key),
                Some(&json!({"enabled": false})),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["instance_enabled"], true);
        assert_eq!(body["organisation_enabled"], false);
        assert_eq!(body["enabled"], false);
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'memories.organisation_setting_updated'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads org setting audit");
        assert_eq!(detail, json!({"enabled": false}));
        assert_eq!(
            audit_count(&env, "memories.organisation_setting_updated").await,
            1
        );
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            audit_count(&env, "memories.organisation_setting_updated").await,
            1
        );

        for (key, method, path, body) in [
            (&env.member_key, "GET", "/v1/memories".to_owned(), None),
            (
                &env.member_key,
                "POST",
                "/v1/memories".to_owned(),
                Some(json!({"text": "Disabled create"})),
            ),
            (
                &env.member_key,
                "PATCH",
                format!("/v1/memories/{personal_id}"),
                Some(json!({"text": "Disabled edit"})),
            ),
            (
                &env.member_key,
                "DELETE",
                format!("/v1/memories/{personal_id}"),
                None,
            ),
            (
                &env.member_key,
                "GET",
                "/v1/organisation/memories".to_owned(),
                None,
            ),
            (
                &env.owner_key,
                "POST",
                "/v1/organisation/memories".to_owned(),
                Some(json!({"text": "Disabled org create"})),
            ),
            (
                &env.owner_key,
                "PATCH",
                format!("/v1/organisation/memories/{org_id}"),
                Some(json!({"text": "Disabled org edit"})),
            ),
            (
                &env.owner_key,
                "DELETE",
                format!("/v1/organisation/memories/{org_id}"),
                None,
            ),
        ] {
            let (status, response) =
                send_json(&env.state, method, &path, Some(key), body.as_ref()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {path}: {response}");
            assert_eq!(response["error"]["code"], "memories_disabled");
        }
        let (status, settings) = send_json(
            &env.state,
            "GET",
            "/v1/memories/settings",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {settings}");
        assert_eq!(settings["instance_enabled"], true);
        assert_eq!(settings["organisation_enabled"], false);
        assert_eq!(settings["enabled"], false);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(
            audit_count(&env, "memories.organisation_setting_updated").await,
            2
        );
        let (_, listed) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);
        let (_, listed) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);

        let (_admin_id, admin_key) = make_instance_admin(&env).await;
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/memories",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/memories",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["instance_enabled"], false);
        assert_eq!(body["organisation_enabled"], true);
        assert_eq!(body["enabled"], false);
        let (detail, org_id_row): (Value, Option<uuid::Uuid>) = sqlx::query_as(
            "SELECT detail, org_id FROM audit_events
             WHERE action = 'instance.memories_updated'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads instance setting audit");
        assert_eq!(detail, json!({"enabled": false}));
        assert_eq!(org_id_row, None);
        assert_eq!(audit_count(&env, "instance.memories_updated").await, 1);
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/memories",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(audit_count(&env, "instance.memories_updated").await, 1);

        let (status, response) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert_eq!(response["error"]["code"], "memories_disabled");
        let (status, settings) = send_json(
            &env.state,
            "GET",
            "/v1/memories/settings",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {settings}");
        assert_eq!(settings["instance_enabled"], false);
        assert_eq!(settings["organisation_enabled"], true);
        assert_eq!(settings["enabled"], false);
        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], false);
        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            audit_count(&env, "memories.organisation_setting_updated").await,
            4
        );

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/memories",
            Some(&admin_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(audit_count(&env, "instance.memories_updated").await, 2);
        let (_, listed) = send_json(
            &env.state,
            "GET",
            "/v1/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);
        let (_, listed) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(listed["memories"].as_array().expect("memories").len(), 1);
    }

    #[tokio::test]
    async fn memory_audit_omits_text_and_deletes_cascade() {
        let Some(env) = test_env().await else {
            return;
        };
        let marker_one = "MEMORY-TEXT-MARKER-ONE-7f3a";
        let marker_two = "MEMORY-TEXT-MARKER-TWO-9c2b";
        let created = create_personal(&env, &env.member_key, marker_one).await;
        let id = created["id"].as_str().expect("memory id").to_owned();
        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memory.created'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads created audit");
        assert_eq!(target, id);
        assert_eq!(detail, json!({"memory_id": id, "scope": "user"}));

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/memories/{id}"),
            Some(&env.member_key),
            Some(&json!({"text": marker_two})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memory.updated'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads updated audit");
        assert_eq!(target, id);
        assert_eq!(detail, json!({"memory_id": id, "scope": "user"}));

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/memories/{id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memory.deleted'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads deleted audit");
        assert_eq!(target, id);
        assert_eq!(detail, json!({"memory_id": id, "scope": "user"}));

        let rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit rows");
        for row in rows {
            assert!(!row.contains(marker_one), "audit leaked text: {row}");
            assert!(!row.contains(marker_two), "audit leaked text: {row}");
        }

        let store = MemoryStore::new(env.db.clone());
        let user = env
            .state
            .tenancy
            .create_user("cascade-user@example.com", "Cascade User", false)
            .await
            .expect("creates cascade user");
        let user_memory = store
            .create_audited(
                env.org,
                MemoryScope::User,
                Some(user.id),
                Some(user.id),
                "Owned by a user that will be deleted",
                None,
                AuditActor::User(user.id),
                &AuditContext::default(),
            )
            .await
            .expect("creates user memory");
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user.id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("deletes user");
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM memories WHERE id = $1")
            .bind(user_memory.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts user memories");
        assert_eq!(remaining, 0);

        let cascade_org = env
            .state
            .tenancy
            .create_org("memory-cascade", "Memory Cascade")
            .await
            .expect("creates cascade org");
        let org_memory = store
            .create_audited(
                cascade_org.id,
                MemoryScope::Org,
                None,
                Some(env.owner_user),
                "Owned by an org that will be deleted",
                None,
                AuditActor::User(env.owner_user),
                &AuditContext::default(),
            )
            .await
            .expect("creates org memory");
        sqlx::query("DELETE FROM orgs WHERE id = $1")
            .bind(cascade_org.id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("deletes org");
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM memories WHERE id = $1")
            .bind(org_memory.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts org memories");
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn memory_export_returns_scoped_rows_in_order_with_header_and_audit() {
        let Some(env) = test_env().await else {
            return;
        };
        let first = create_personal(&env, &env.member_key, "Member export first").await;
        let second = create_personal(&env, &env.member_key, "Member export second").await;
        let first_id = first["id"].as_str().expect("first id");
        let second_id = second["id"].as_str().expect("second id");
        create_personal(&env, &env.owner_key, "Owner export private").await;
        create_personal(&env, &env.other_org_key, "Other org export private").await;

        let response = request(
            &env.state,
            "GET",
            "/v1/memories/export",
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
            Some("attachment; filename=\"memories.json\"")
        );
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("collects export body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("export is json");
        assert_eq!(body["scope"], "user");
        let exported_at = body["exported_at"].as_str().expect("exported_at");
        time::OffsetDateTime::parse(exported_at, &time::format_description::well_known::Rfc3339)
            .expect("exported_at is rfc3339");
        let memories = body["memories"].as_array().expect("memories");
        assert_eq!(memories.len(), 2);
        assert_eq!(memories[0]["id"], first_id);
        assert_eq!(memories[1]["id"], second_id);
        assert_eq!(memories[0]["text"], "Member export first");
        assert_eq!(memories[1]["text"], "Member export second");
        for memory in memories {
            let mut keys: Vec<&str> = memory
                .as_object()
                .expect("memory object")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                vec![
                    "created_at",
                    "id",
                    "kind",
                    "source_session_id",
                    "text",
                    "updated_at"
                ]
            );
        }
        let personal_text = body.to_string();
        assert!(!personal_text.contains("Owner export private"));
        assert!(!personal_text.contains("Other org export private"));

        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memories.exported'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads personal export audit");
        assert_eq!(target, env.member_user.to_string());
        assert_eq!(detail, json!({"scope": "user", "count": 2}));

        let response = request(
            &env.state,
            "GET",
            "/v1/organisation/memories/export",
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let org_memory = create_org(&env, &env.owner_key, "Org export shared").await;
        let org_memory_id = org_memory["id"].as_str().expect("org memory id");
        create_org(&env, &env.other_org_key, "Other org export shared").await;
        let response = request(
            &env.state,
            "GET",
            "/v1/organisation/memories/export",
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
            Some("attachment; filename=\"organisation-memories.json\"")
        );
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("collects org export body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("org export is json");
        assert_eq!(body["scope"], "organisation");
        let memories = body["memories"].as_array().expect("org memories");
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0]["id"], org_memory_id);
        assert_eq!(memories[0]["text"], "Org export shared");
        assert_eq!(
            memories[0]["author"],
            json!({"id": env.owner_user.to_string(), "name": "Owner"})
        );
        let mut keys: Vec<&str> = memories[0]
            .as_object()
            .expect("org memory object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "author",
                "created_at",
                "id",
                "kind",
                "source_session_id",
                "text",
                "updated_at"
            ]
        );
        let org_text = body.to_string();
        assert!(!org_text.contains("Member export"));
        assert!(!org_text.contains("Other org export"));

        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memories.exported'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads org export audit");
        assert_eq!(target, env.org.to_string());
        assert_eq!(detail, json!({"scope": "organisation", "count": 1}));
    }

    #[tokio::test]
    async fn memory_delete_all_scopes_owner_confirms_audits_and_works_when_disabled() {
        let Some(env) = test_env().await else {
            return;
        };
        let marker_member_one = "DELETE-ALL-MARKER-MEMBER-ONE-5d1a";
        let marker_member_two = "DELETE-ALL-MARKER-MEMBER-TWO-6e2b";
        let marker_owner = "DELETE-ALL-MARKER-OWNER-7f3c";
        let marker_org_one = "DELETE-ALL-MARKER-ORG-ONE-8a4d";
        let marker_org_two = "DELETE-ALL-MARKER-ORG-TWO-9b5e";
        let marker_other = "DELETE-ALL-MARKER-OTHER-0c6f";
        create_personal(&env, &env.member_key, marker_member_one).await;
        create_personal(&env, &env.member_key, marker_member_two).await;
        create_personal(&env, &env.owner_key, marker_owner).await;
        create_personal(&env, &env.other_org_key, marker_other).await;
        create_org(&env, &env.owner_key, marker_org_one).await;
        create_org(&env, &env.owner_key, marker_org_two).await;
        create_org(&env, &env.other_org_key, marker_other).await;

        let invalid_bodies = [
            None,
            Some(json!({})),
            Some(json!({"confirm": "delete"})),
            Some(json!({"confirm": "delete all "})),
            Some(json!({"confirm": "delete all", "extra": true})),
        ];
        for body in &invalid_bodies {
            let (status, response) = send_json(
                &env.state,
                "DELETE",
                "/v1/memories",
                Some(&env.member_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}: {response}");
        }

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            "/v1/memories",
            Some(&env.viewer_key),
            Some(&json!({"confirm": "delete all"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            "/v1/organisation/memories",
            Some(&env.member_key),
            Some(&json!({"confirm": "delete all"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            "/v1/organisation/memories",
            Some(&env.viewer_key),
            Some(&json!({"confirm": "delete all"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/settings",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        for (key, path) in [
            (&env.member_key, "/v1/memories/export"),
            (&env.owner_key, "/v1/organisation/memories/export"),
        ] {
            let (status, response) = send_json(&env.state, "GET", path, Some(key), None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{path}: {response}");
            assert_eq!(response["error"]["code"], "memories_disabled");
        }

        let (status, body) = send_json(
            &env.state,
            "DELETE",
            "/v1/memories",
            Some(&env.member_key),
            Some(&json!({"confirm": "delete all"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body, json!({"deleted": 2}));
        assert_eq!(audit_count(&env, "memories.deleted_all").await, 1);
        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memories.deleted_all'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads personal delete-all audit");
        assert_eq!(target, env.member_user.to_string());
        assert_eq!(detail, json!({"scope": "user", "count": 2}));

        let (status, body) = send_json(
            &env.state,
            "DELETE",
            "/v1/organisation/memories",
            Some(&env.owner_key),
            Some(&json!({"confirm": "delete all"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body, json!({"deleted": 2}));
        assert_eq!(audit_count(&env, "memories.deleted_all").await, 2);
        let (target, detail): (String, Value) = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'memories.deleted_all'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads org delete-all audit");
        assert_eq!(target, env.org.to_string());
        assert_eq!(detail, json!({"scope": "organisation", "count": 2}));

        let remaining_member: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM memories
             WHERE org_id = $1 AND scope = 'user' AND owner_user_id = $2",
        )
        .bind(env.org.as_uuid())
        .bind(env.member_user.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("counts member memories");
        assert_eq!(remaining_member, 0);
        let remaining_owner: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM memories
             WHERE org_id = $1 AND scope = 'user' AND owner_user_id = $2",
        )
        .bind(env.org.as_uuid())
        .bind(env.owner_user.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("counts owner memories");
        assert_eq!(remaining_owner, 1);
        let remaining_other_personal: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM memories
             WHERE org_id = $1 AND scope = 'user' AND owner_user_id = $2",
        )
        .bind(env.other_org.as_uuid())
        .bind(env.other_user.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("counts other org personal memories");
        assert_eq!(remaining_other_personal, 1);
        let remaining_org: i64 =
            sqlx::query_scalar("SELECT count(*) FROM memories WHERE org_id = $1 AND scope = 'org'")
                .bind(env.org.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("counts org memories");
        assert_eq!(remaining_org, 0);
        let remaining_other_org: i64 =
            sqlx::query_scalar("SELECT count(*) FROM memories WHERE org_id = $1 AND scope = 'org'")
                .bind(env.other_org.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("counts other org memories");
        assert_eq!(remaining_other_org, 1);

        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT row_to_json(a)::text FROM audit_events a
             WHERE action = 'memories.deleted_all'",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads delete-all audit rows");
        assert_eq!(rows.len(), 2);
        for row in rows {
            for marker in [
                marker_member_one,
                marker_member_two,
                marker_owner,
                marker_org_one,
                marker_org_two,
                marker_other,
            ] {
                assert!(!row.contains(marker), "audit leaked text: {row}");
            }
        }
    }

    #[tokio::test]
    async fn digest_routes_enforce_permissions_validate_model_and_audit() {
        let Some(env) = test_env().await else {
            return;
        };
        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories/digest",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({"enabled": false, "model": null, "last_run": null})
        );
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.member_key),
            Some(&json!({"enabled": true, "model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories/digest/run",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.owner_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let provider_id = env
            .state
            .providers
            .create(
                Some(env.org),
                "test",
                ProviderKind::OpenAiCompatible,
                Some("http://example.test/v1"),
                "secret",
            )
            .await
            .expect("creates provider");
        let price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        };
        env.state
            .providers
            .replace_provider_prices(
                provider_id,
                ProviderKind::OpenAiCompatible,
                &[("model".to_owned(), price)],
            )
            .await
            .expect("stores price");
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.owner_key),
            Some(&json!({"enabled": true, "model": "missing/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.owner_key),
            Some(&json!({"enabled": true, "model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["model"], "test/model");
        assert!(body["last_run"].is_null());
        let (detail, target): (Value, String) = sqlx::query_as(
            "SELECT detail, target FROM audit_events
             WHERE action = 'memories.digest_setting_updated'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads setting audit");
        assert_eq!(detail, json!({"enabled": true, "model": "test/model"}));
        assert_eq!(target, env.org.to_string());

        let (status, run) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories/digest/run",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {run}");
        assert_eq!(run["status"], "skipped");
        assert_eq!(run["memories_written"], 0);
        assert!(run["detail"].is_null());
        assert!(run["session_id"].is_null());
        assert!(run["id"].as_str().expect("run id").starts_with("mdig_"));
        assert!(run["started_at"].is_string());
        assert!(run["finished_at"].is_string());
        let (detail,): (Value,) = sqlx::query_as(
            "SELECT detail FROM audit_events
             WHERE action = 'memories.digest_run_started'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads run started audit");
        assert_eq!(detail, json!({"run_id": run["id"], "trigger": "manual"}));

        let (status, settings) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories/digest",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {settings}");
        assert_eq!(settings["last_run"], run);

        let running_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO memory_digest_runs (id, org_id, started_at, status)
             VALUES ($1, $2, now() + interval '1 second', 'running')",
        )
        .bind(running_id)
        .bind(env.org.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("inserts running run");
        let (status, conflict) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories/digest/run",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {conflict}");
        assert_eq!(conflict["error"]["code"], "digest_running");

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.owner_key),
            Some(&json!({"enabled": false, "model": "removed/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["model"], "removed/model");

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/organisation/memories/digest",
            Some(&env.owner_key),
            Some(&json!({"enabled": false, "model": null})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], false);
        assert!(body["model"].is_null());
        let (detail,): (Value,) = sqlx::query_as(
            "SELECT detail FROM audit_events
             WHERE action = 'memories.digest_setting_updated'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads disable audit");
        assert_eq!(detail, json!({"enabled": false, "model": null}));
        let (status, disabled) = send_json(
            &env.state,
            "POST",
            "/v1/organisation/memories/digest/run",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {disabled}");
        assert_eq!(disabled["error"]["code"], "digest_disabled");
    }

    #[tokio::test]
    async fn generated_memories_return_kind_refuse_patch_and_skip_the_org_limit() {
        let Some(env) = test_env().await else {
            return;
        };
        let generated_id = sf_core::ids::MemoryId::new();
        sqlx::query(
            "INSERT INTO memories
             (id, org_id, scope, owner_user_id, text, created_by_user_id, kind)
             VALUES ($1, $2, 'org', NULL, 'Generated organisation fact', NULL, 'generated')",
        )
        .bind(generated_id.as_uuid())
        .bind(env.org.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("inserts generated memory");
        create_org(&env, &env.owner_key, "Manual organisation fact").await;

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/organisation/memories",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {listed}");
        let memories = listed["memories"].as_array().expect("memories");
        assert_eq!(memories.len(), 2);
        let generated = memories
            .iter()
            .find(|memory| memory["id"] == generated_id.to_string())
            .expect("generated memory listed");
        assert_eq!(generated["kind"], "generated");
        let manual = memories
            .iter()
            .find(|memory| memory["text"] == "Manual organisation fact")
            .expect("manual memory listed");
        assert_eq!(manual["kind"], "manual");

        let (status, conflict) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/organisation/memories/{generated_id}"),
            Some(&env.owner_key),
            Some(&json!({"text": "Edited generated fact"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {conflict}");
        assert_eq!(conflict["error"]["code"], "memory_generated");

        let response = request(
            &env.state,
            "GET",
            "/v1/organisation/memories/export",
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("collects export body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("export is json");
        let exported = body["memories"].as_array().expect("exported memories");
        let generated = exported
            .iter()
            .find(|memory| memory["id"] == generated_id.to_string())
            .expect("generated memory exported");
        assert_eq!(generated["kind"], "generated");

        sqlx::query(
            "INSERT INTO memories
             (id, org_id, scope, owner_user_id, text, created_by_user_id, kind)
             SELECT md5('generated-filler-' || n::text)::uuid, $1, 'org', NULL,
                    'generated filler ' || n, NULL, 'generated'
             FROM generate_series(1, 2000) AS series(n)",
        )
        .bind(env.org.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("inserts generated fillers");
        create_org(&env, &env.owner_key, "Manual memory past generated rows").await;

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/organisation/memories/{generated_id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
