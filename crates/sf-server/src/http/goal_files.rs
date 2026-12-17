//! Goal file HTTP handlers for people and the web API.

use std::sync::Arc;

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sf_core::{
    authz::{Permission, Principal},
    ids::{ComputerId, GoalFileObjectId, GoalId, OrgId, SessionId, UserId},
    store::{BlobStore, StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, GoalFileAuthor, GoalFileEntry, GoalFileError, GoalFileKind,
    GoalFileUsage, GoalRecord, GoalVisibility, MAX_GOAL_FILE_BYTES, MAX_LIST_LIMIT,
};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

const STREAM_CHUNK_BYTES: u64 = 1024 * 1024;

impl From<GoalFileError> for ApiError {
    fn from(error: GoalFileError) -> Self {
        match error {
            GoalFileError::NotFound => Self::NotFound,
            GoalFileError::Exists => Self::Conflict("exists".to_owned()),
            GoalFileError::NotEmpty => Self::Conflict("directory is not empty".to_owned()),
            GoalFileError::TooLarge => Self::PayloadTooLarge,
            GoalFileError::QuotaExceeded => Self::Conflict("quota exceeded".to_owned()),
            GoalFileError::BadRequest(message) => Self::BadRequest(message),
            GoalFileError::Conflict(message) => Self::Conflict(message),
            GoalFileError::Store(error) => Self::from(error),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct PathQuery {
    pub(crate) path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ListQuery {
    dir: Option<String>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct MkdirRequest {
    path: String,
    #[serde(default)]
    mode: Option<u32>,
}

#[derive(Deserialize)]
pub(super) struct RenameRequest {
    from: String,
    to: String,
    #[serde(default)]
    replace: bool,
}

#[derive(Serialize)]
pub(crate) struct ModifiedByResponse {
    #[serde(rename = "kind")]
    pub(crate) kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<UserId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    computer_id: Option<ComputerId>,
}

#[derive(Serialize)]
pub(crate) struct GoalFileEntryResponse {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) object_id: Option<GoalFileObjectId>,
    pub(crate) size: u64,
    pub(crate) sha256: Option<String>,
    pub(crate) mode: u32,
    pub(crate) version: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) modified_at: OffsetDateTime,
    pub(crate) modified_by: Option<ModifiedByResponse>,
}

#[derive(Serialize)]
pub(crate) struct GoalFileListResponse {
    pub(crate) entries: Vec<GoalFileEntryResponse>,
    pub(crate) next_cursor: Option<String>,
    pub(crate) usage: GoalFileUsageResponse,
}

#[derive(Serialize)]
pub(crate) struct GoalFileUsageResponse {
    pub(crate) used_bytes: u64,
    pub(crate) used_entries: u64,
    pub(crate) quota_bytes: u64,
    pub(crate) quota_entries: u64,
}

pub(crate) fn name_of(path: &str) -> String {
    if path == "/" {
        return "/".to_owned();
    }
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

pub(crate) fn modified_by_response(entry: &GoalFileEntry) -> Option<ModifiedByResponse> {
    if let Some(session_id) = entry.modified_by_session {
        return Some(ModifiedByResponse {
            kind: "agent",
            user_id: None,
            session_id: Some(session_id),
            task_number: entry.modified_by_task_number,
            computer_id: entry.modified_by_computer,
        });
    }
    if let Some(user_id) = entry.modified_by_user {
        return Some(ModifiedByResponse {
            kind: "user",
            user_id: Some(user_id),
            session_id: None,
            task_number: None,
            computer_id: None,
        });
    }
    entry
        .modified_by_computer
        .map(|computer_id| ModifiedByResponse {
            kind: "computer",
            user_id: None,
            session_id: None,
            task_number: None,
            computer_id: Some(computer_id),
        })
}

pub(crate) fn entry_response(entry: &GoalFileEntry) -> GoalFileEntryResponse {
    GoalFileEntryResponse {
        path: entry.path.clone(),
        name: name_of(&entry.path),
        kind: entry.kind.as_str(),
        object_id: entry.object_id,
        size: entry.size,
        sha256: entry.sha256.as_ref().map(hex::encode),
        mode: entry.mode,
        version: entry.version,
        modified_at: entry.modified_at,
        modified_by: modified_by_response(entry),
    }
}

pub(crate) fn usage_response(usage: GoalFileUsage) -> GoalFileUsageResponse {
    GoalFileUsageResponse {
        used_bytes: usage.used_bytes,
        used_entries: usage.used_entries,
        quota_bytes: usage.quota_bytes,
        quota_entries: usage.quota_entries,
    }
}

pub(crate) fn content_disposition(path: &str) -> String {
    let name = path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("file");
    let mut escaped = String::new();
    for byte in name.bytes() {
        match byte {
            b'"' | b'\\' => {
                escaped.push('\\');
                escaped.push(char::from(byte));
            }
            0x20..=0x7e => escaped.push(char::from(byte)),
            _ => escaped.push('_'),
        }
    }
    format!("attachment; filename=\"{escaped}\"")
}

pub(crate) fn safe_content_type(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, extension)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    match extension.to_ascii_lowercase().as_str() {
        "txt" | "log" | "md" | "markdown" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "tsv" => "text/tab-separated-values; charset=utf-8",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

pub(crate) fn parse_byte_range(
    value: Option<&str>,
    size: u64,
) -> Result<Option<(u64, u64)>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    let spec = value
        .strip_prefix("bytes=")
        .ok_or_else(|| ApiError::BadRequest("range must use bytes".to_owned()))?;
    if spec.contains(',') {
        return Err(ApiError::BadRequest(
            "multiple ranges are not supported".to_owned(),
        ));
    }
    let (start, end) = spec
        .split_once('-')
        .ok_or_else(|| ApiError::BadRequest("invalid range".to_owned()))?;
    if start.is_empty() {
        let suffix = end
            .parse::<u64>()
            .map_err(|_| ApiError::BadRequest("invalid range".to_owned()))?;
        if suffix == 0 || size == 0 {
            return Err(ApiError::RangeNotSatisfiable);
        }
        let start = size.saturating_sub(suffix);
        return Ok(Some((start, size)));
    }
    let start = start
        .parse::<u64>()
        .map_err(|_| ApiError::BadRequest("invalid range".to_owned()))?;
    if start >= size {
        return Err(ApiError::RangeNotSatisfiable);
    }
    let end_exclusive = if end.is_empty() {
        size
    } else {
        let parsed = end
            .parse::<u64>()
            .map_err(|_| ApiError::BadRequest("invalid range".to_owned()))?;
        if parsed < start {
            return Err(ApiError::BadRequest("invalid range".to_owned()));
        }
        parsed.saturating_add(1).min(size)
    };
    Ok(Some((start, end_exclusive)))
}

pub(crate) fn stream_object(
    blobs: Arc<dyn BlobStore>,
    key: String,
    start: u64,
    end_exclusive: u64,
) -> Body {
    let state = (blobs, key, start, end_exclusive);
    let stream = futures::stream::unfold(state, |(blobs, key, offset, end)| async move {
        if offset >= end {
            return None;
        }
        let chunk_end = offset.saturating_add(STREAM_CHUNK_BYTES).min(end);
        match blobs.get_range(&key, offset..chunk_end).await {
            Ok(bytes) if bytes.is_empty() => None,
            Ok(bytes) => {
                let next = offset.saturating_add(bytes.len() as u64);
                Some((Ok::<Bytes, std::io::Error>(bytes), (blobs, key, next, end)))
            }
            Err(error) => Some((
                Err(std::io::Error::other(error.to_string())),
                (blobs, key, end, end),
            )),
        }
    });
    Body::from_stream(stream)
}

pub(crate) fn body_stream(
    body: Body,
) -> impl futures::Stream<Item = StoreResult<Bytes>> + Send + 'static {
    body.into_data_stream()
        .map(|item| item.map_err(|error| StoreError::Backend(Box::new(error))))
}

async fn resolve_org(auth: &Auth) -> Result<OrgId, ApiError> {
    auth.0.org.ok_or(ApiError::NotFound)
}

fn is_goal_member(goal: &GoalRecord, auth: &Auth) -> bool {
    matches!(auth.0.principal, Principal::User(user) if goal.members.iter().any(|member| member.user == user))
}

fn can_view_goal(goal: &GoalRecord, auth: &Auth) -> bool {
    if auth
        .0
        .can(Permission::GoalsManageAll, Some(goal.project_id))
    {
        return true;
    }
    match goal.visibility {
        GoalVisibility::Private => {
            matches!(auth.0.principal, Principal::User(user) if user == goal.created_by)
        }
        GoalVisibility::Shared => {
            auth.0.can(Permission::GoalsViewAll, Some(goal.project_id))
                || is_goal_member(goal, auth)
        }
    }
}

fn can_change_goal(goal: &GoalRecord, auth: &Auth) -> bool {
    auth.0
        .can(Permission::GoalsManageAll, Some(goal.project_id))
        || is_goal_member(goal, auth)
}

async fn load_goal_visible(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(OrgId, GoalRecord), ApiError> {
    let org = resolve_org(auth).await?;
    let id = raw_id
        .parse::<GoalId>()
        .map_err(|_| ApiError::BadRequest("invalid goal id".to_owned()))?;
    let goal = state
        .goal_store()
        .get(org, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !can_view_goal(&goal, auth) {
        return Err(ApiError::NotFound);
    }
    Ok((org, goal))
}

pub(crate) async fn load_goal_for_write(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(OrgId, GoalRecord), ApiError> {
    let (org, goal) = load_goal_visible(state, auth, raw_id).await?;
    if !can_change_goal(&goal, auth) {
        return Err(ApiError::Forbidden);
    }
    Ok((org, goal))
}

pub(crate) fn author_from_auth(auth: &Auth) -> GoalFileAuthor {
    match auth.0.principal {
        Principal::User(user) => GoalFileAuthor::user(user),
        Principal::ServiceAccount(_) => GoalFileAuthor::default(),
    }
}

fn required_path(path: Option<String>) -> Result<String, ApiError> {
    path.ok_or_else(|| ApiError::BadRequest("path is required".to_owned()))
}

fn parse_mode(mode: Option<u32>, default: u32) -> Result<u32, ApiError> {
    let mode = mode.unwrap_or(default);
    if mode > 0o7777 {
        return Err(ApiError::BadRequest(
            "mode must be permission bits".to_owned(),
        ));
    }
    Ok(mode)
}

async fn goal_json_with_quotas(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<Json<Value>, ApiError> {
    let goal_id = raw_id
        .parse::<GoalId>()
        .map_err(|_| ApiError::BadRequest("invalid goal id".to_owned()))?;
    let response = super::goals::get(
        State(state.clone()),
        Auth(auth.0.clone(), auth.1.clone()),
        Path(raw_id.to_owned()),
    )
    .await?;
    let mut value =
        serde_json::to_value(response.0).map_err(|error| ApiError::Internal(Box::new(error)))?;
    let usage = state.goal_file_store().usage(goal_id).await?;
    if let Some(object) = value.as_object_mut() {
        object.insert("quota_bytes".to_owned(), json!(usage.quota_bytes));
        object.insert("quota_entries".to_owned(), json!(usage.quota_entries));
    }
    Ok(Json(value))
}

fn take_quota_field(value: &mut Value, name: &str) -> Result<Option<i64>, ApiError> {
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    let Some(raw) = object.remove(name) else {
        return Ok(None);
    };
    let parsed = raw
        .as_i64()
        .ok_or_else(|| ApiError::BadRequest(format!("{name} must be an integer")))?;
    if parsed < 0 {
        return Err(ApiError::BadRequest(format!("{name} must not be negative")));
    }
    Ok(Some(parsed))
}

/// Returns one goal with its storage quotas.
pub(super) async fn get_goal(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    goal_json_with_quotas(&state, &auth, &raw_id).await
}

/// Updates one goal, including its storage quotas.
pub(super) async fn update_goal(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(mut value) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let quota_bytes = take_quota_field(&mut value, "quota_bytes")?;
    let quota_entries = take_quota_field(&mut value, "quota_entries")?;
    let has_quota = quota_bytes.is_some() || quota_entries.is_some();
    let has_normal = value.as_object().is_some_and(|object| !object.is_empty());
    let mut quota_org = None;
    if has_quota {
        let (org, _) = load_goal_for_write(&state, &auth, &raw_id).await?;
        quota_org = Some(org);
    }
    if has_normal || !has_quota {
        let request: super::goals::UpdateGoalRequest = serde_json::from_value(value)
            .map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
        let _ = super::goals::update(
            State(state.clone()),
            Auth(auth.0.clone(), auth.1.clone()),
            Path(raw_id.clone()),
            Ok(Json(request)),
        )
        .await?;
    }
    if has_quota && let Some(org) = quota_org {
        let goal_id = raw_id
            .parse::<GoalId>()
            .map_err(|_| ApiError::BadRequest("invalid goal id".to_owned()))?;
        state
            .goal_file_store()
            .update_quotas_audited(
                org,
                goal_id,
                quota_bytes,
                quota_entries,
                AuditActor::from_principal(auth.0.principal),
                &auth.audit_context(None, None),
            )
            .await?;
    }
    goal_json_with_quotas(&state, &auth, &raw_id).await
}

/// Lists one directory of a goal and its usage against both quotas.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<ListQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<GoalFileListResponse>, ApiError> {
    let (_, goal) = load_goal_visible(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let dir = query.dir.unwrap_or_else(|| "/".to_owned());
    let store = state.goal_file_store();
    let page = store
        .list(goal.id, &dir, query.cursor.as_deref(), MAX_LIST_LIMIT)
        .await?;
    let usage = store.usage(goal.id).await?;
    Ok(Json(GoalFileListResponse {
        entries: page.entries.iter().map(entry_response).collect(),
        next_cursor: page.next_cursor,
        usage: usage_response(usage),
    }))
}

/// Streams a goal file with range support and attachment headers.
pub(super) async fn content(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<PathQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let (_, goal) = load_goal_visible(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    let entry = state.goal_file_store().stat(goal.id, &path).await?;
    if entry.kind != GoalFileKind::File {
        return Err(ApiError::BadRequest("path is not a file".to_owned()));
    }
    let range_header = match headers.get(header::RANGE) {
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| ApiError::BadRequest("invalid range header".to_owned()))?,
        ),
        None => None,
    };
    let byte_range = parse_byte_range(range_header, entry.size)?;
    let (start, end_exclusive) = byte_range.unwrap_or((0, entry.size));
    crate::audit::record_now(
        &state.audit,
        Some(goal.org_id),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::GoalFileDownloaded,
        &goal.id.to_string(),
        json!({"path": path, "size": entry.size}),
        &auth.audit_context(None, None),
    )
    .await?;
    let length = end_exclusive.saturating_sub(start);
    let status = if byte_range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, safe_content_type(&path))
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(header::CONTENT_DISPOSITION, content_disposition(&path))
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCEPT_RANGES, "bytes");
    if byte_range.is_some() {
        let last = end_exclusive.saturating_sub(1);
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{last}/{}", entry.size),
        );
    }
    let body = match entry.object_id {
        Some(object_id) if length > 0 => {
            let key = sf_db::goal_file_object_key(goal.id, object_id);
            stream_object(Arc::clone(&state.blob_store), key, start, end_exclusive)
        }
        _ => Body::empty(),
    };
    builder
        .body(body)
        .map_err(|error| ApiError::Internal(Box::new(error)))
}

/// Streams a request body into a file, creating missing parents.
pub(super) async fn upload(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<PathQuery>, axum::extract::rejection::QueryRejection>,
    body: Body,
) -> Result<Json<GoalFileEntryResponse>, ApiError> {
    let (_, goal) = load_goal_for_write(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    if let Some(value) = headers.get(header::CONTENT_LENGTH) {
        let length = value
            .to_str()
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or_else(|| ApiError::BadRequest("invalid content-length header".to_owned()))?;
        if length > MAX_GOAL_FILE_BYTES {
            return Err(ApiError::PayloadTooLarge);
        }
    }
    let author = author_from_auth(&auth);
    let entry = state
        .goal_file_store()
        .put_content_stream_audited(
            goal.id,
            &path,
            None,
            author,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
            body_stream(body).boxed(),
        )
        .await?;
    Ok(Json(entry_response(&entry)))
}

/// Creates a directory in a goal.
pub(super) async fn mkdir(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<MkdirRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<GoalFileEntryResponse>), ApiError> {
    let (_, goal) = load_goal_for_write(&state, &auth, &raw_id).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let mode = parse_mode(request.mode, sf_db::DEFAULT_DIR_MODE)?;
    let entry = state
        .goal_file_store()
        .mkdir_audited(
            goal.id,
            &request.path,
            mode,
            author_from_auth(&auth),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(entry_response(&entry))))
}

/// Renames a file or directory in a goal.
pub(super) async fn rename(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<RenameRequest>, JsonRejection>,
) -> Result<Json<GoalFileEntryResponse>, ApiError> {
    let (_, goal) = load_goal_for_write(&state, &auth, &raw_id).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let entry = state
        .goal_file_store()
        .rename_audited(
            goal.id,
            &request.from,
            &request.to,
            request.replace,
            author_from_auth(&auth),
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(entry_response(&entry)))
}

/// Deletes a file or an empty directory in a goal.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<PathQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<StatusCode, ApiError> {
    let (_, goal) = load_goal_for_write(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    state
        .goal_file_store()
        .remove_audited(
            goal.id,
            &path,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;
    use crate::http::test_support::{RouteEnv, request, send_json, test_env};

    fn encode(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                encoded.push(char::from(byte));
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    async fn default_minion(env: &RouteEnv) -> String {
        let (status, listed) =
            send_json(&env.state, "GET", "/v1/minions", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        listed["minions"]
            .as_array()
            .expect("minions")
            .iter()
            .find(|minion| minion["is_default"] == true)
            .expect("default minion")["id"]
            .as_str()
            .expect("minion id")
            .to_owned()
    }

    async fn create_goal(env: &RouteEnv, token: &str, body: Value) -> GoalId {
        let (status, goal) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(token),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {goal}");
        goal["id"]
            .as_str()
            .expect("goal id")
            .parse()
            .expect("goal id parses")
    }

    async fn put_bytes(
        state: &AppState,
        uri: &str,
        token: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body))
            .expect("request builds");
        let response = crate::http::router(state.clone())
            .oneshot(request)
            .await
            .expect("request succeeds");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    #[tokio::test]
    async fn web_routes_enforce_goal_authorisation_and_stream_content() {
        let Some(env) = test_env().await else { return };
        let minion = default_minion(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Shared files", "visibility": "shared", "minion": minion}),
        )
        .await;
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/members"),
            Some(&env.owner_key),
            Some(&json!({"user": env.member_user.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let content_uri = format!(
            "/v1/goals/{goal}/files/content?path={}",
            encode("/nested/dir/hello.txt")
        );
        let (status, entry) = put_bytes(
            &env.state,
            &content_uri,
            &env.member_key,
            b"hello world".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {entry}");
        assert_eq!(entry["path"], "/nested/dir/hello.txt");
        assert_eq!(entry["name"], "hello.txt");
        assert_eq!(entry["kind"], "file");
        assert_eq!(entry["size"], 11);
        assert_eq!(entry["modified_by"]["kind"], "user");
        assert_eq!(entry["modified_by"]["user_id"], env.member_user.to_string());

        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/files?dir=/nested/dir"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {listed}");
        assert_eq!(listed["entries"].as_array().expect("entries").len(), 1);
        assert_eq!(listed["entries"][0]["name"], "hello.txt");
        assert_eq!(listed["entries"][0]["modified_by"]["kind"], "user");
        assert_eq!(listed["usage"]["used_bytes"], 11);
        assert_eq!(listed["usage"]["used_entries"], 3);
        assert_eq!(listed["usage"]["quota_bytes"], 10_737_418_240_u64);
        assert_eq!(listed["usage"]["quota_entries"], 50_000);

        let response = request(
            &env.state,
            "GET",
            &content_uri,
            Some(&env.viewer_key),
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
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("11")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
            Some("attachment; filename=\"hello.txt\"")
        );
        assert_eq!(
            response
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        assert!(response.headers().get(header::LOCATION).is_none());
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .as_ref(),
            b"hello world"
        );

        let response = request(
            &env.state,
            "GET",
            &content_uri,
            Some(&env.viewer_key),
            None,
            &[("range", "bytes=0-4")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 0-4/11")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("5")
        );
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .as_ref(),
            b"hello"
        );

        let response = request(
            &env.state,
            "GET",
            &content_uri,
            Some(&env.viewer_key),
            None,
            &[("range", "bytes=100-200")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let (status, _) = put_bytes(
            &env.state,
            &format!(
                "/v1/goals/{goal}/files/content?path={}",
                encode("/viewer-write.txt")
            ),
            &env.viewer_key,
            b"no".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/files/mkdir"),
            Some(&env.viewer_key),
            Some(&json!({"path": "/viewer-dir"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/files/rename"),
            Some(&env.viewer_key),
            Some(&json!({"from": "/nested/dir/hello.txt", "to": "/x.txt"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!(
                "/v1/goals/{goal}/files?path={}",
                encode("/nested/dir/hello.txt")
            ),
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/files"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) =
            put_bytes(&env.state, &content_uri, &env.other_org_key, b"x".to_vec()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let private = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Private files", "visibility": "private"}),
        )
        .await;
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{private}/files"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = put_bytes(
            &env.state,
            &format!(
                "/v1/goals/{private}/files/content?path={}",
                encode("/x.txt")
            ),
            &env.member_key,
            b"x".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/files?dir=/../escape"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = put_bytes(
            &env.state,
            &format!("/v1/goals/{goal}/files/content?path={}", encode("relative")),
            &env.member_key,
            b"x".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, mkdir) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/files/mkdir"),
            Some(&env.member_key),
            Some(&json!({"path": "/empty"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {mkdir}");
        let (status, renamed) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/files/rename"),
            Some(&env.member_key),
            Some(&json!({"from": "/empty", "to": "/renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {renamed}");
        assert_eq!(renamed["path"], "/renamed");
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/goals/{goal}/files?path={}", encode("/renamed")),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn web_routes_use_safe_content_types_and_enforce_patch_quotas() {
        let Some(env) = test_env().await else { return };
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Quota files", "visibility": "private"}),
        )
        .await;
        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{goal}"),
            Some(&env.owner_key),
            Some(&json!({"quota_bytes": 5, "quota_entries": 4})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["quota_bytes"], 5);
        assert_eq!(updated["quota_entries"], 4);
        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["quota_bytes"], 5);
        assert_eq!(fetched["quota_entries"], 4);

        let (status, refused) = put_bytes(
            &env.state,
            &format!(
                "/v1/goals/{goal}/files/content?path={}",
                encode("/too-big.txt")
            ),
            &env.owner_key,
            b"123456".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("quota"))
        );

        let (status, refused) = put_bytes(
            &env.state,
            &format!(
                "/v1/goals/{goal}/files/content?path={}",
                encode("/page.html")
            ),
            &env.owner_key,
            b"<html></html>".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {refused}");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{goal}"),
            Some(&env.owner_key),
            Some(&json!({"quota_bytes": 100})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (path, body) in [
            ("/page.html", "<html></html>".as_bytes()),
            ("/vector.svg", b"<svg></svg>"),
        ] {
            let (status, _) = put_bytes(
                &env.state,
                &format!("/v1/goals/{goal}/files/content?path={}", encode(path)),
                &env.owner_key,
                body.to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let response = request(
                &env.state,
                "GET",
                &format!("/v1/goals/{goal}/files/content?path={}", encode(path)),
                Some(&env.owner_key),
                None,
                &[],
            )
            .await;
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some("application/octet-stream"),
                "path {path}"
            );
        }
    }
}
