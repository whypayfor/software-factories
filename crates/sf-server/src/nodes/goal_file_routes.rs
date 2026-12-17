//! Node-facing goal file routes authenticated with the node credential.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{get, post, put},
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sf_core::ids::{ComputerId, GoalFileObjectId, GoalId, GoalUploadId, NodeId, SessionId};
use sf_db::{
    AuditActor, AuditContext, ComputerRow, GoalFileAuthor, NewGoalUpload, PRESIGN_TTL,
    goal_file_object_key,
};

use crate::{
    http::{
        AppState,
        error::ApiError,
        goal_files::{
            GoalFileEntryResponse, GoalFileListResponse, PathQuery, body_stream,
            content_disposition, entry_response, parse_byte_range, stream_object, usage_response,
        },
    },
    nodes::registry::sha256_bytes,
};

#[derive(Deserialize)]
struct NodeListQuery {
    #[serde(alias = "dir")]
    path: Option<String>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct BeginUploadRequest {
    path: String,
    size: u64,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    base_version: Option<u64>,
    #[serde(default)]
    session_id: Option<SessionId>,
}

#[derive(Serialize)]
struct BeginUploadResponse {
    upload_id: GoalUploadId,
    object_id: GoalFileObjectId,
    size: u64,
    put_url: Option<String>,
    direct: bool,
}

#[derive(Serialize)]
struct PutUploadResponse {
    upload_id: GoalUploadId,
    object_id: GoalFileObjectId,
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct CommitRequest {
    upload_id: GoalUploadId,
    #[serde(default)]
    base_version: Option<u64>,
    #[serde(default)]
    session_id: Option<SessionId>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum OpsRequest {
    Create {
        path: String,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        exclusive: bool,
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    Mkdir {
        path: String,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    Remove {
        path: String,
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    Rename {
        from: String,
        to: String,
        #[serde(default)]
        replace: bool,
        #[serde(default)]
        session_id: Option<SessionId>,
    },
}

struct ResolvedWrite {
    author: GoalFileAuthor,
    actor: AuditActor,
    context: AuditContext,
}

/// Builds the router serving node goal file routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/node/computers/{computer_id}/goal-files/stat",
            get(stat),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/list",
            get(list),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/open",
            get(open),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/objects/{object_id}",
            get(object),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/uploads",
            post(begin_upload),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/uploads/{upload_id}",
            put(put_upload),
        )
        .route(
            "/v1/node/computers/{computer_id}/goal-files/commit",
            post(commit),
        )
        .route("/v1/node/computers/{computer_id}/goal-files/ops", post(ops))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

async fn authenticate_node(state: &AppState, headers: &HeaderMap) -> Result<NodeId, ApiError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    if let Some((raw_id, secret)) = token.split_once(':') {
        let node_id = raw_id
            .parse::<NodeId>()
            .map_err(|_| ApiError::Unauthorized)?;
        let stored: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT secret_sha256 FROM nodes WHERE id = $1")
                .bind(node_id.as_uuid())
                .fetch_optional(state.db.pool())
                .await
                .map_err(|error| ApiError::from(sf_db::pool::store_error(error)))?;
        let stored = stored.ok_or(ApiError::Unauthorized)?;
        let candidate = sha256_bytes(secret);
        if constant_time_eq(&stored, &candidate) {
            return Ok(node_id);
        }
        return Err(ApiError::Unauthorized);
    }
    let candidate = sha256_bytes(token);
    let node_id: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM nodes WHERE secret_sha256 = $1 ORDER BY id LIMIT 1")
            .bind(candidate.to_vec())
            .fetch_optional(state.db.pool())
            .await
            .map_err(|error| ApiError::from(sf_db::pool::store_error(error)))?;
    node_id.map(NodeId::from_uuid).ok_or(ApiError::Unauthorized)
}

async fn authorize_computer(
    state: &AppState,
    headers: &HeaderMap,
    raw_computer: &str,
) -> Result<(ComputerRow, GoalId), ApiError> {
    let node_id = authenticate_node(state, headers).await?;
    let computer_id = raw_computer
        .parse::<ComputerId>()
        .map_err(|_| ApiError::NotFound)?;
    let computer = state
        .computers
        .get(computer_id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if computer.node_id != Some(node_id) {
        return Err(ApiError::NotFound);
    }
    let goal_id = computer.goal_id.ok_or(ApiError::NotFound)?;
    Ok((computer, goal_id))
}

async fn resolve_write(
    state: &AppState,
    computer: &ComputerRow,
    session_id: Option<SessionId>,
) -> Result<ResolvedWrite, ApiError> {
    let mut context = AuditContext {
        computer_id: Some(computer.id),
        ..AuditContext::default()
    };
    if let Some(session_id) = session_id {
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM sessions
                 WHERE id = $1 AND computer_id = $2
                   AND status NOT IN ('completed', 'cancelled', 'failed')
             )",
        )
        .bind(session_id.as_uuid())
        .bind(computer.id.as_uuid())
        .fetch_one(state.db.pool())
        .await
        .map_err(|error| ApiError::from(sf_db::pool::store_error(error)))?;
        if live {
            context.session_id = Some(session_id);
            return Ok(ResolvedWrite {
                author: GoalFileAuthor::session(session_id, computer.id),
                actor: AuditActor::Agent(session_id),
                context,
            });
        }
    }
    Ok(ResolvedWrite {
        author: GoalFileAuthor::computer(computer.id),
        actor: AuditActor::System,
        context,
    })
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

fn parse_sha256(raw: Option<String>) -> Result<Option<[u8; 32]>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let bytes = hex::decode(&raw)
        .map_err(|_| ApiError::BadRequest("sha256 must be 64 hex characters".to_owned()))?;
    let digest: [u8; 32] = bytes
        .try_into()
        .map_err(|_| ApiError::BadRequest("sha256 must be 64 hex characters".to_owned()))?;
    Ok(Some(digest))
}

fn query_path(query: PathQuery) -> Result<String, ApiError> {
    query
        .path
        .ok_or_else(|| ApiError::BadRequest("path is required".to_owned()))
}

async fn stat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Result<Json<GoalFileEntryResponse>, ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = query_path(query)?;
    let entry = state.goal_file_store().stat(goal_id, &path).await?;
    Ok(Json(entry_response(&entry)))
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    query: Result<Query<NodeListQuery>, QueryRejection>,
) -> Result<Json<GoalFileListResponse>, ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let dir = query.path.unwrap_or_else(|| "/".to_owned());
    let store = state.goal_file_store();
    let page = store
        .list(
            goal_id,
            &dir,
            query.cursor.as_deref(),
            sf_db::MAX_LIST_LIMIT,
        )
        .await?;
    let usage = store.usage(goal_id).await?;
    Ok(Json(GoalFileListResponse {
        entries: page.entries.iter().map(entry_response).collect(),
        next_cursor: page.next_cursor,
        usage: usage_response(usage),
    }))
}

async fn open(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Result<Json<GoalFileEntryResponse>, ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = query_path(query)?;
    let entry = state.goal_file_store().stat(goal_id, &path).await?;
    Ok(Json(entry_response(&entry)))
}

async fn object(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_computer, raw_object)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let object_id = raw_object
        .parse::<GoalFileObjectId>()
        .map_err(|_| ApiError::NotFound)?;
    if !state
        .goal_file_store()
        .object_belongs_to_goal(goal_id, object_id)
        .await?
    {
        return Err(ApiError::NotFound);
    }
    let key = goal_file_object_key(goal_id, object_id);
    if let Some(url) = state.blob_store.presign_get(&key, PRESIGN_TTL).await? {
        return Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header(header::LOCATION, url)
            .body(Body::empty())
            .map_err(|error| ApiError::Internal(Box::new(error)));
    }
    let size = state.blob_store.size(&key).await?;
    let range_header = match headers.get(header::RANGE) {
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| ApiError::BadRequest("invalid range header".to_owned()))?,
        ),
        None => None,
    };
    let byte_range = parse_byte_range(range_header, size)?;
    let (start, end_exclusive) = byte_range.unwrap_or((0, size));
    let length = end_exclusive.saturating_sub(start);
    let status = if byte_range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition(&raw_object),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCEPT_RANGES, "bytes");
    if byte_range.is_some() {
        let last = end_exclusive.saturating_sub(1);
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{last}/{size}"),
        );
    }
    let body = if length > 0 {
        stream_object(Arc::clone(&state.blob_store), key, start, end_exclusive)
    } else {
        Body::empty()
    };
    builder
        .body(body)
        .map_err(|error| ApiError::Internal(Box::new(error)))
}

async fn begin_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    payload: Result<Json<BeginUploadRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<BeginUploadResponse>), ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let sha256 = parse_sha256(request.sha256)?;
    let started = state
        .goal_file_store()
        .begin_upload(
            goal_id,
            NewGoalUpload {
                path: request.path,
                size: request.size,
                sha256,
                mode: request.mode,
                base_version: request.base_version,
                session_id: request.session_id,
            },
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(BeginUploadResponse {
            upload_id: started.upload_id,
            object_id: started.object_id,
            size: started.size,
            direct: started.put_url.is_none(),
            put_url: started.put_url,
        }),
    ))
}

async fn put_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((raw_computer, raw_upload)): Path<(String, String)>,
    body: Body,
) -> Result<Json<PutUploadResponse>, ApiError> {
    let (_, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let upload_id = raw_upload
        .parse::<GoalUploadId>()
        .map_err(|_| ApiError::NotFound)?;
    let record = state
        .goal_file_store()
        .put_upload_stream(goal_id, upload_id, body_stream(body).boxed())
        .await?;
    Ok(Json(PutUploadResponse {
        upload_id: record.upload_id,
        object_id: record.object_id,
        path: record.path,
        size: record.size,
        sha256: hex::encode(record.sha256),
    }))
}

async fn commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    payload: Result<Json<CommitRequest>, JsonRejection>,
) -> Result<Json<GoalFileEntryResponse>, ApiError> {
    let (computer, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let session_id = match request.session_id {
        Some(session_id) => Some(session_id),
        None => {
            state
                .goal_file_store()
                .upload_session_id(goal_id, request.upload_id)
                .await?
        }
    };
    let resolved = resolve_write(&state, &computer, session_id).await?;
    let entry = state
        .goal_file_store()
        .commit_upload_audited(
            goal_id,
            request.upload_id,
            request.base_version,
            resolved.author,
            resolved.actor,
            &resolved.context,
        )
        .await?;
    Ok(Json(entry_response(&entry)))
}

async fn ops(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_computer): Path<String>,
    payload: Result<Json<OpsRequest>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let (computer, goal_id) = authorize_computer(&state, &headers, &raw_computer).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    match request {
        OpsRequest::Create {
            path,
            mode,
            exclusive,
            session_id,
        } => {
            let resolved = resolve_write(&state, &computer, session_id).await?;
            let mode = parse_mode(mode, sf_db::DEFAULT_FILE_MODE)?;
            let entry = state
                .goal_file_store()
                .create_audited(
                    goal_id,
                    &path,
                    mode,
                    exclusive,
                    resolved.author,
                    resolved.actor,
                    &resolved.context,
                )
                .await?;
            Ok(Json(
                serde_json::to_value(entry_response(&entry))
                    .map_err(|error| ApiError::Internal(Box::new(error)))?,
            ))
        }
        OpsRequest::Mkdir {
            path,
            mode,
            session_id,
        } => {
            let resolved = resolve_write(&state, &computer, session_id).await?;
            let mode = parse_mode(mode, sf_db::DEFAULT_DIR_MODE)?;
            let entry = state
                .goal_file_store()
                .mkdir_audited(
                    goal_id,
                    &path,
                    mode,
                    resolved.author,
                    resolved.actor,
                    &resolved.context,
                )
                .await?;
            Ok(Json(
                serde_json::to_value(entry_response(&entry))
                    .map_err(|error| ApiError::Internal(Box::new(error)))?,
            ))
        }
        OpsRequest::Remove { path, session_id } => {
            let resolved = resolve_write(&state, &computer, session_id).await?;
            state
                .goal_file_store()
                .remove_audited(goal_id, &path, resolved.actor, &resolved.context)
                .await?;
            Ok(Json(json!({"removed": true})))
        }
        OpsRequest::Rename {
            from,
            to,
            replace,
            session_id,
        } => {
            let resolved = resolve_write(&state, &computer, session_id).await?;
            let entry = state
                .goal_file_store()
                .rename_audited(
                    goal_id,
                    &from,
                    &to,
                    replace,
                    resolved.author,
                    resolved.actor,
                    &resolved.context,
                )
                .await?;
            Ok(Json(
                serde_json::to_value(entry_response(&entry))
                    .map_err(|error| ApiError::Internal(Box::new(error)))?,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::{
        body::{Body, Bytes},
        http::{Method, Request, StatusCode, header},
    };
    use futures::stream::BoxStream;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{
        authz::Principal,
        ids::{ComputerId, GoalId, GoalTaskId, GoalUploadId, NodeId, SessionId},
        memory::MemoryBlobStore,
        policy::Policy,
        session::SessionStatus,
        store::{BlobStore, StoreResult},
    };
    use sf_db::{NewSession, insert_test_node};
    use sha2::{Digest, Sha256};
    use sqlx::Row;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        http::{
            AppState,
            test_support::{RouteEnv, send_json, test_env},
        },
        nodes::registry::sha256_bytes,
    };

    struct NodeFixture {
        env: RouteEnv,
        node: NodeId,
        node_secret: String,
        other_node: NodeId,
        other_secret: String,
        goal: GoalId,
        computer: ComputerId,
        no_goal_computer: ComputerId,
        valid_session: SessionId,
        ended_session: SessionId,
        foreign_session: SessionId,
    }

    impl NodeFixture {
        fn token(&self) -> String {
            format!("{}:{}", self.node, self.node_secret)
        }

        fn other_token(&self) -> String {
            format!("{}:{}", self.other_node, self.other_secret)
        }
    }

    async fn create_computer(env: &RouteEnv) -> ComputerId {
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses")
    }

    async fn create_session(
        env: &RouteEnv,
        computer: ComputerId,
        goal: GoalId,
        task: Option<GoalTaskId>,
        status: SessionStatus,
    ) -> SessionId {
        let session = env
            .state
            .sessions
            .create(NewSession {
                org_id: env.org,
                project_id: env.project,
                created_by: Principal::User(env.owner_user),
                requested_by: None,
                instructions: String::new(),
                agent: "opencode".to_owned(),
                model: "test/model".to_owned(),
                policy: Policy::default(),
                title: "Node file session".to_owned(),
            })
            .await
            .expect("session");
        sqlx::query(
            "UPDATE sessions
             SET computer_id = $2, goal_id = $3, goal_role = 'agent', goal_task_id = $4
             WHERE id = $1",
        )
        .bind(session.id.as_uuid())
        .bind(computer.as_uuid())
        .bind(goal.as_uuid())
        .bind(task.map(|id| id.as_uuid()))
        .execute(env.db.pool())
        .await
        .expect("updates session computer");
        env.state
            .sessions
            .set_status(session.id, status)
            .await
            .expect("sets session status");
        session.id
    }

    async fn setup() -> Option<NodeFixture> {
        let env = test_env().await?;
        let pool = env
            .state
            .pools
            .create_pool(None, "default")
            .await
            .expect("pool");
        let node = insert_test_node(&env.db, pool).await;
        let other_node = insert_test_node(&env.db, pool).await;
        let node_secret = "node-secret".to_owned();
        let other_secret = "other-secret".to_owned();
        sqlx::query("UPDATE nodes SET secret_sha256 = $2 WHERE id = $1")
            .bind(node.as_uuid())
            .bind(sha256_bytes(&node_secret).to_vec())
            .execute(env.db.pool())
            .await
            .expect("sets node secret");
        sqlx::query("UPDATE nodes SET secret_sha256 = $2 WHERE id = $1")
            .bind(other_node.as_uuid())
            .bind(sha256_bytes(&other_secret).to_vec())
            .execute(env.db.pool())
            .await
            .expect("sets other node secret");
        let (status, goal) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.owner_key),
            Some(&json!({"name": "Node files", "visibility": "private"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {goal}");
        let goal: GoalId = goal["id"]
            .as_str()
            .expect("goal id")
            .parse()
            .expect("goal id parses");
        let (status, task) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/tasks"),
            Some(&env.owner_key),
            Some(&json!({"title": "Write files"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {task}");
        let task: GoalTaskId = task["id"]
            .as_str()
            .expect("task id")
            .parse()
            .expect("task id parses");
        let computer = create_computer(&env).await;
        assert!(
            env.state
                .computers
                .assign_node(computer, node)
                .await
                .expect("assign node")
        );
        sqlx_set_goal(&env, computer, Some(goal)).await;
        let no_goal_computer = create_computer(&env).await;
        assert!(
            env.state
                .computers
                .assign_node(no_goal_computer, node)
                .await
                .expect("assign node")
        );
        let other_computer = create_computer(&env).await;
        assert!(
            env.state
                .computers
                .assign_node(other_computer, other_node)
                .await
                .expect("assign other node")
        );
        sqlx_set_goal(&env, other_computer, Some(goal)).await;
        let valid_session =
            create_session(&env, computer, goal, Some(task), SessionStatus::Running).await;
        let ended_session =
            create_session(&env, computer, goal, None, SessionStatus::Completed).await;
        let foreign_session =
            create_session(&env, other_computer, goal, None, SessionStatus::Running).await;
        Some(NodeFixture {
            env,
            node,
            node_secret,
            other_node,
            other_secret,
            goal,
            computer,
            no_goal_computer,
            valid_session,
            ended_session,
            foreign_session,
        })
    }

    async fn sqlx_set_goal(env: &RouteEnv, computer: ComputerId, goal: Option<GoalId>) {
        sqlx::query("UPDATE computers SET goal_id = $2 WHERE id = $1")
            .bind(computer.as_uuid())
            .bind(goal.map(|id| id.as_uuid()))
            .execute(env.db.pool())
            .await
            .expect("sets goal");
    }

    async fn send_node(
        state: &AppState,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Vec<u8>>,
        extra_headers: &[(&str, &str)],
    ) -> axum::response::Response {
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(body.map_or_else(Body::empty, Body::from))
            .expect("request builds");
        crate::http::router(state.clone())
            .oneshot(request)
            .await
            .expect("request succeeds")
    }

    async fn node_json(
        state: &AppState,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let bytes = body.map(|value| value.to_string().into_bytes());
        let mut headers = extra_headers.to_vec();
        if bytes.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let response = send_node(state, method, uri, token, bytes, &headers).await;
        let status = response.status();
        let raw = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw).unwrap_or(Value::Null)
        };
        (status, value)
    }

    #[tokio::test]
    async fn node_cannot_reach_unhosted_or_non_goal_computers() {
        let Some(fixture) = setup().await else { return };
        let base = format!(
            "/v1/node/computers/{}/goal-files/stat?path=/",
            fixture.computer
        );
        let (status, _) = node_json(&fixture.env.state, "GET", &base, None, None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let wrong = format!("{}:wrong-secret", fixture.node);
        let (status, _) =
            node_json(&fixture.env.state, "GET", &base, Some(&wrong), None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = node_json(
            &fixture.env.state,
            "GET",
            &base,
            Some(&fixture.other_token()),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let no_goal = format!(
            "/v1/node/computers/{}/goal-files/stat?path=/",
            fixture.no_goal_computer
        );
        let (status, _) = node_json(
            &fixture.env.state,
            "GET",
            &no_goal,
            Some(&fixture.token()),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = node_json(
            &fixture.env.state,
            "GET",
            &base,
            Some(&fixture.token()),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn node_file_workflow_attributes_authors_and_serves_ranges() {
        let Some(fixture) = setup().await else { return };
        let token = fixture.token();
        let prefix = format!("/v1/node/computers/{}/goal-files", fixture.computer);
        let (status, dir) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "mkdir",
                "path": "/dir",
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {dir}");
        let (status, created) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "create",
                "path": "/dir/claim",
                "exclusive": true,
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {created}");
        let (status, _) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "create",
                "path": "/dir/claim",
                "exclusive": true,
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let data = b"hello";
        let sha = hex::encode(Sha256::digest(data));
        let (status, started) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/uploads"),
            Some(&token),
            Some(json!({
                "path": "/dir/up.txt",
                "size": data.len(),
                "sha256": sha,
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {started}");
        assert_eq!(started["direct"], true);
        assert!(started["put_url"].is_null());
        let upload_id: GoalUploadId = started["upload_id"]
            .as_str()
            .expect("upload id")
            .parse()
            .expect("upload id parses");
        let response = send_node(
            &fixture.env.state,
            "PUT",
            &format!("{prefix}/uploads/{upload_id}"),
            Some(&token),
            Some(data.to_vec()),
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let (status, committed) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/commit"),
            Some(&token),
            Some(json!({
                "upload_id": upload_id.to_string(),
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {committed}");
        let version = committed["version"].as_u64().expect("version");
        let object_id = committed["object_id"]
            .as_str()
            .expect("object id")
            .to_owned();
        let (status, retried) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/commit"),
            Some(&token),
            Some(json!({
                "upload_id": upload_id.to_string(),
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {retried}");
        assert_eq!(retried["version"].as_u64(), Some(version));

        let (status, opened) = node_json(
            &fixture.env.state,
            "GET",
            &format!("{prefix}/open?path=/dir/up.txt"),
            Some(&token),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(opened["object_id"], object_id);
        assert_eq!(opened["modified_by"]["kind"], "agent");
        assert_eq!(
            opened["modified_by"]["session_id"],
            fixture.valid_session.to_string()
        );
        assert_eq!(opened["modified_by"]["task_number"], 1);

        let (status, listed) = node_json(
            &fixture.env.state,
            "GET",
            &format!("{prefix}/list?path=/dir"),
            Some(&token),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["entries"].as_array().expect("entries").len(), 2);

        let response = send_node(
            &fixture.env.state,
            "GET",
            &format!("{prefix}/objects/{object_id}"),
            Some(&token),
            None,
            &[("range", "bytes=1-3")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 1-3/5")
        );
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .as_ref(),
            b"ell"
        );

        let (status, created) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "create",
                "path": "/dir/ended.txt",
                "session_id": fixture.ended_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {created}");
        let row = sqlx::query(
            "SELECT actor_kind, actor_session_id, computer_id
             FROM audit_events
             WHERE action = 'goal_file.written' AND target = $1
             ORDER BY id DESC LIMIT 1",
        )
        .bind(fixture.goal.to_string())
        .fetch_one(fixture.env.db.pool())
        .await
        .expect("audit row");
        let actor_kind: String = row.try_get("actor_kind").expect("actor kind");
        assert_eq!(actor_kind, "system");
        let actor_session: Option<uuid::Uuid> =
            row.try_get("actor_session_id").expect("actor session");
        assert_eq!(actor_session, None);
        let computer_id: Option<uuid::Uuid> = row.try_get("computer_id").expect("computer");
        assert_eq!(computer_id, Some(fixture.computer.as_uuid()));
        let file_row = sqlx::query(
            "SELECT modified_by_session, modified_by_computer
             FROM goal_files
             WHERE goal_id = $1 AND path = $2",
        )
        .bind(fixture.goal.as_uuid())
        .bind("/dir/ended.txt")
        .fetch_one(fixture.env.db.pool())
        .await
        .expect("file row");
        let modified_session: Option<uuid::Uuid> =
            file_row.try_get("modified_by_session").expect("session");
        assert_eq!(modified_session, None);
        let modified_computer: Option<uuid::Uuid> =
            file_row.try_get("modified_by_computer").expect("computer");
        assert_eq!(modified_computer, Some(fixture.computer.as_uuid()));

        let (status, created) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "create",
                "path": "/dir/foreign.txt",
                "session_id": fixture.foreign_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {created}");
        let row = sqlx::query(
            "SELECT actor_kind, actor_session_id
             FROM audit_events
             WHERE action = 'goal_file.written' AND target = $1
             ORDER BY id DESC LIMIT 1",
        )
        .bind(fixture.goal.to_string())
        .fetch_one(fixture.env.db.pool())
        .await
        .expect("foreign audit row");
        let actor_kind: String = row.try_get("actor_kind").expect("actor kind");
        assert_eq!(actor_kind, "system");
        let actor_session: Option<uuid::Uuid> =
            row.try_get("actor_session_id").expect("actor session");
        assert_eq!(actor_session, None);

        let (status, renamed) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "rename",
                "from": "/dir/up.txt",
                "to": "/dir/renamed.txt",
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {renamed}");
        assert_eq!(renamed["path"], "/dir/renamed.txt");
        let (status, _) = node_json(
            &fixture.env.state,
            "GET",
            &format!("{prefix}/stat?path=/dir/up.txt"),
            Some(&token),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "remove",
                "path": "/dir",
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, removed) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/ops"),
            Some(&token),
            Some(json!({
                "op": "remove",
                "path": "/dir/renamed.txt",
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {removed}");
        let _ = (fixture.other_node, fixture.other_secret);
    }

    struct PresignBlobStore {
        inner: MemoryBlobStore,
    }

    #[async_trait]
    impl BlobStore for PresignBlobStore {
        async fn put(&self, key: &str, data: Bytes) -> StoreResult<()> {
            self.inner.put(key, data).await
        }

        async fn get(&self, key: &str) -> StoreResult<Bytes> {
            self.inner.get(key).await
        }

        async fn delete(&self, key: &str) -> StoreResult<()> {
            self.inner.delete(key).await
        }

        async fn get_range(&self, key: &str, range: std::ops::Range<u64>) -> StoreResult<Bytes> {
            self.inner.get_range(key, range).await
        }

        async fn put_stream(
            &self,
            key: &str,
            body: BoxStream<'static, StoreResult<Bytes>>,
        ) -> StoreResult<()> {
            self.inner.put_stream(key, body).await
        }

        async fn size(&self, key: &str) -> StoreResult<u64> {
            self.inner.size(key).await
        }

        async fn presign_get(
            &self,
            key: &str,
            _ttl: std::time::Duration,
        ) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/get/{key}")))
        }

        async fn presign_put(
            &self,
            key: &str,
            _ttl: std::time::Duration,
        ) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/put/{key}")))
        }
    }

    #[tokio::test]
    async fn node_routes_redirect_objects_and_refuse_direct_put_when_presigning() {
        let Some(mut fixture) = setup().await else {
            return;
        };
        fixture.env.state.blob_store = Arc::new(PresignBlobStore {
            inner: MemoryBlobStore::default(),
        });
        let token = fixture.token();
        let prefix = format!("/v1/node/computers/{}/goal-files", fixture.computer);
        let data = b"presigned";
        let (status, started) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/uploads"),
            Some(&token),
            Some(json!({
                "path": "/presigned.txt",
                "size": data.len(),
                "sha256": hex::encode(Sha256::digest(data)),
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {started}");
        assert_eq!(started["direct"], false);
        let put_url = started["put_url"].as_str().expect("put url").to_owned();
        assert!(put_url.starts_with("https://blobs.test/put/"));
        let object_id = started["object_id"]
            .as_str()
            .expect("object id")
            .parse::<GoalFileObjectId>()
            .expect("object id parses");
        let upload_id: GoalUploadId = started["upload_id"]
            .as_str()
            .expect("upload id")
            .parse()
            .expect("upload id parses");
        let response = send_node(
            &fixture.env.state,
            "PUT",
            &format!("{prefix}/uploads/{upload_id}"),
            Some(&token),
            Some(data.to_vec()),
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        fixture
            .env
            .state
            .blob_store
            .put(
                &goal_file_object_key(fixture.goal, object_id),
                Bytes::copy_from_slice(data),
            )
            .await
            .expect("put object");
        let (status, committed) = node_json(
            &fixture.env.state,
            "POST",
            &format!("{prefix}/commit"),
            Some(&token),
            Some(json!({
                "upload_id": upload_id.to_string(),
                "session_id": fixture.valid_session.to_string(),
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {committed}");
        let response = send_node(
            &fixture.env.state,
            "GET",
            &format!("{prefix}/objects/{object_id}"),
            Some(&token),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("location");
        assert!(location.starts_with("https://blobs.test/get/"));
        let _ = (fixture.node, fixture.node_secret);
    }
}
