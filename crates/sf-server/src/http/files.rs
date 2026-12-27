//! File browsing, transfer and deletion endpoints for computers.

use std::sync::Arc;

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderMap, HeaderName, StatusCode, header},
    response::Response,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::Permission,
    compute::ComputerState,
    ids::{ComputerId, NodeId},
};
use sf_db::{AuditAction, AuditActor, ComputerRow, Computers};
use sf_proto::{
    files::{
        FileEntry, FileError, FileErrorCode, FileKind, FileRange, FileSessionRequest,
        FileSessionResponse, decode_file_frame, encode_file_frame, is_protected_delete_path,
        normalize_file_path,
    },
    node::TunnelTarget,
};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::mpsc;

use super::{AppState, auth::Auth, error::ApiError};
use crate::nodes::{HubError, Tunnel, TunnelEvent, TunnelHandle};

const FILE_TRANSFER_CHUNK: usize = 16 * 1024;
const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;
const STREAM_CHANNEL_CAPACITY: usize = 4;
const MODE_HEADER: HeaderName = HeaderName::from_static("x-sf-mode");

#[derive(Deserialize)]
pub(super) struct PathQuery {
    path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DeleteQuery {
    path: Option<String>,
    recursive: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct WriteQuery {
    path: Option<String>,
    mode: Option<String>,
}

#[derive(Serialize)]
pub(super) struct FileListResponse {
    path: String,
    entries: Vec<FileEntryResponse>,
    truncated: bool,
}

#[derive(Serialize)]
pub(super) struct FileEntryResponse {
    name: String,
    kind: FileKind,
    size: u64,
    mode: u32,
    modified: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
}

#[derive(Serialize)]
pub(super) struct UploadResponse {
    size: u64,
    sha256: String,
}

struct FileSession {
    tunnel: Tunnel,
    handle: TunnelHandle,
    buffer: Vec<u8>,
    computers: Arc<Computers>,
    computer_id: ComputerId,
}

impl FileSession {
    async fn open(
        state: &AppState,
        node: NodeId,
        computer_id: ComputerId,
    ) -> Result<Self, ApiError> {
        let tunnel = state
            .hub
            .open_tunnel(node, computer_id, TunnelTarget::Files)
            .await
            .map_err(map_hub_error)?;
        let handle = tunnel.handle();
        state.computers.touch_activity(computer_id).await?;
        Ok(Self {
            tunnel,
            handle,
            buffer: Vec::new(),
            computers: Arc::clone(&state.computers),
            computer_id,
        })
    }

    async fn send_request(&self, request: &FileSessionRequest) -> Result<(), ApiError> {
        let frame = encode_file_frame(request)
            .map_err(|error| internal(format!("failed to encode file request: {error}")))?;
        self.handle.send(frame).await.map_err(map_hub_error)
    }

    async fn send_body_chunk(&self, data: Vec<u8>) -> Result<(), ApiError> {
        self.handle.send(data).await.map_err(map_hub_error)
    }

    async fn send_eof(&self) -> Result<(), ApiError> {
        self.handle.send(Vec::new()).await.map_err(map_hub_error)
    }

    async fn read_response(&mut self) -> Result<(FileSessionResponse, Vec<u8>), ApiError> {
        loop {
            match decode_file_frame::<FileSessionResponse>(&self.buffer) {
                Ok(Some((response, consumed))) => {
                    let leftover = self.buffer[consumed..].to_vec();
                    self.buffer.clear();
                    return Ok((response, leftover));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(internal(format!("invalid file response: {error}")));
                }
            }
            match self.tunnel.recv().await {
                Some(TunnelEvent::Data(data)) => self.buffer.extend_from_slice(&data),
                Some(TunnelEvent::Closed { error }) => {
                    let message = error.unwrap_or_else(|| "file session closed".to_owned());
                    return Err(internal(message));
                }
                Some(TunnelEvent::Exited { code }) => {
                    return Err(internal(format!(
                        "file session exited unexpectedly with code {code}"
                    )));
                }
                None => return Err(internal("file session closed")),
            }
        }
    }

    async fn close(&self) {
        self.handle.close().await;
        if let Err(error) = self.computers.touch_activity(self.computer_id).await {
            tracing::warn!(
                computer_id = %self.computer_id,
                error = %error,
                "failed to record files tunnel close activity"
            );
        }
    }
}

/// Lists one directory in a computer.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Result<Json<FileListResponse>, ApiError> {
    let (computer, node) =
        load_running(&state, &auth, &raw_id, AuditAction::ComputerFilesListed).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    let audit_path = path.clone();
    let mut session = FileSession::open(&state, node, computer.id).await?;
    let result = async {
        session
            .send_request(&FileSessionRequest::List { path })
            .await?;
        session.send_eof().await?;
        let (response, _leftover) = session.read_response().await?;
        match response {
            FileSessionResponse::List {
                path,
                entries,
                truncated,
            } => Ok(Json(FileListResponse {
                path,
                entries: entries.into_iter().map(entry_response).collect(),
                truncated,
            })),
            FileSessionResponse::Error { error } => Err(map_file_error(error)),
            _ => Err(internal("unexpected file response")),
        }
    }
    .await;
    session.close().await;
    let response = result?;
    crate::audit::record_now(
        &state.audit,
        Some(computer.org_id),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ComputerFilesListed,
        &computer.id.to_string(),
        serde_json::json!({"path": audit_path}),
        &auth.audit_context(None, Some(computer.id)),
    )
    .await?;
    Ok(response)
}

/// Streams a file from a computer, optionally serving one byte range.
pub(super) async fn content(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<PathQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let (computer, node) =
        load_running(&state, &auth, &raw_id, AuditAction::ComputerFileRead).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    let range = match headers.get(header::RANGE) {
        Some(value) => {
            Some(parse_range(value.to_str().map_err(|_| {
                ApiError::BadRequest("invalid range header".to_owned())
            })?)?)
        }
        None => None,
    };
    let range_requested = range.is_some();
    let mut session = FileSession::open(&state, node, computer.id).await?;
    session
        .send_request(&FileSessionRequest::Read {
            path: path.clone(),
            range,
        })
        .await?;
    session.send_eof().await?;
    let (response, leftover) = match session.read_response().await {
        Ok(response) => response,
        Err(error) => {
            session.close().await;
            return Err(error);
        }
    };
    let (size, mode, offset, length) = match response {
        FileSessionResponse::Read {
            size,
            mode,
            offset,
            length,
        } => (size, mode, offset, length),
        FileSessionResponse::Error { error } => {
            session.close().await;
            return Err(map_file_error(error));
        }
        _ => {
            session.close().await;
            return Err(internal("unexpected file response"));
        }
    };
    crate::audit::record_now(
        &state.audit,
        Some(computer.org_id),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ComputerFileRead,
        &computer.id.to_string(),
        serde_json::json!({"path": path, "size": size}),
        &auth.audit_context(None, Some(computer.id)),
    )
    .await?;
    let disposition = content_disposition(&path);
    let mut builder = Response::builder()
        .status(if range_requested {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(MODE_HEADER, format!("{:04o}", mode & 0o7777));
    if range_requested {
        let last = if length == 0 {
            offset
        } else {
            offset.saturating_add(length - 1)
        };
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {offset}-{last}/{size}"),
        );
    }
    let computers = Arc::clone(&session.computers);
    let computer_id = session.computer_id;
    let FileSession {
        mut tunnel, handle, ..
    } = session;
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let mut remaining = length;
        let mut delivered = 0u64;
        if !leftover.is_empty() && remaining > 0 {
            let available = u64::try_from(leftover.len()).unwrap_or(u64::MAX);
            let take = usize::try_from(available.min(remaining)).unwrap_or(leftover.len());
            let chunk = Bytes::from(leftover[..take].to_vec());
            remaining -= take as u64;
            delivered = delivered.saturating_add(take as u64);
            if tx.send(Ok(chunk)).await.is_err() {
                handle.close().await;
                if let Err(error) = computers.touch_activity(computer_id).await {
                    tracing::warn!(
                        computer_id = %computer_id,
                        error = %error,
                        "failed to record files stream close activity"
                    );
                }
                return;
            }
            let _ = handle.ack(delivered).await;
        }
        while remaining > 0 {
            match tunnel.recv().await {
                Some(TunnelEvent::Data(data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    let available = u64::try_from(data.len()).unwrap_or(u64::MAX);
                    let take = usize::try_from(available.min(remaining)).unwrap_or(data.len());
                    let chunk = Bytes::from(data[..take].to_vec());
                    remaining -= take as u64;
                    delivered = delivered.saturating_add(take as u64);
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                    let _ = handle.ack(delivered).await;
                }
                Some(TunnelEvent::Closed { error }) => {
                    if remaining > 0 {
                        let message =
                            error.unwrap_or_else(|| "file stream closed early".to_owned());
                        let _ = tx.send(Err(std::io::Error::other(message))).await;
                    }
                    break;
                }
                Some(TunnelEvent::Exited { .. }) => {
                    if remaining > 0 {
                        let _ = tx
                            .send(Err(std::io::Error::other("file stream exited")))
                            .await;
                    }
                    break;
                }
                None => {
                    if remaining > 0 {
                        let _ = tx
                            .send(Err(std::io::Error::other("file stream closed")))
                            .await;
                    }
                    break;
                }
            }
        }
        handle.close().await;
        if let Err(error) = computers.touch_activity(computer_id).await {
            tracing::warn!(
                computer_id = %computer_id,
                error = %error,
                "failed to record files stream close activity"
            );
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    builder
        .body(Body::from_stream(stream))
        .map_err(|error| ApiError::Internal(Box::new(error)))
}

/// Creates or replaces a file from the request body.
pub(super) async fn upload(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<WriteQuery>, QueryRejection>,
    body: Body,
) -> Result<Json<UploadResponse>, ApiError> {
    let (computer, node) =
        load_running(&state, &auth, &raw_id, AuditAction::ComputerFileWritten).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    let audit_path = path.clone();
    let mode = parse_mode(query.mode.as_deref())?;
    if let Some(value) = headers.get(header::CONTENT_LENGTH) {
        let length = value
            .to_str()
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or_else(|| ApiError::BadRequest("invalid content-length header".to_owned()))?;
        if length > MAX_UPLOAD_BYTES {
            return Err(ApiError::PayloadTooLarge);
        }
    }
    let mut session = FileSession::open(&state, node, computer.id).await?;
    let result = async {
        session
            .send_request(&FileSessionRequest::Write { path, mode })
            .await?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|_| ApiError::BadRequest("failed to read request body".to_owned()))?;
            if chunk.is_empty() {
                continue;
            }
            let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            total = total
                .checked_add(chunk_len)
                .ok_or(ApiError::PayloadTooLarge)?;
            if total > MAX_UPLOAD_BYTES {
                return Err(ApiError::PayloadTooLarge);
            }
            hasher.update(&chunk);
            for piece in chunk.chunks(FILE_TRANSFER_CHUNK) {
                session.send_body_chunk(piece.to_vec()).await?;
            }
        }
        session.send_eof().await?;
        let (response, _leftover) = session.read_response().await?;
        match response {
            FileSessionResponse::Write { size } => {
                if size != total {
                    return Err(internal("written size did not match uploaded size"));
                }
                crate::audit::record_now(
                    &state.audit,
                    Some(computer.org_id),
                    AuditActor::from_principal(auth.0.principal),
                    AuditAction::ComputerFileWritten,
                    &computer.id.to_string(),
                    serde_json::json!({"path": audit_path, "size": total}),
                    &auth.audit_context(None, Some(computer.id)),
                )
                .await?;
                Ok(Json(UploadResponse {
                    size: total,
                    sha256: hex::encode(hasher.finalize()),
                }))
            }
            FileSessionResponse::Error { error } => Err(map_file_error(error)),
            _ => Err(internal("unexpected file response")),
        }
    }
    .await;
    session.close().await;
    result
}

/// Deletes a file, an empty directory or a directory tree.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<DeleteQuery>, QueryRejection>,
) -> Result<StatusCode, ApiError> {
    let (computer, node) =
        load_running(&state, &auth, &raw_id, AuditAction::ComputerFileDeleted).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let path = required_path(query.path)?;
    let audit_path = path.clone();
    if is_protected_delete_path(&path) {
        return Err(ApiError::BadRequest(
            "refusing to delete protected path".to_owned(),
        ));
    }
    let recursive = query.recursive.unwrap_or(false);
    let mut session = FileSession::open(&state, node, computer.id).await?;
    let result = async {
        session
            .send_request(&FileSessionRequest::Delete { path, recursive })
            .await?;
        session.send_eof().await?;
        let (response, _leftover) = session.read_response().await?;
        match response {
            FileSessionResponse::Delete => Ok(StatusCode::NO_CONTENT),
            FileSessionResponse::Error { error } => Err(map_file_error(error)),
            _ => Err(internal("unexpected file response")),
        }
    }
    .await;
    session.close().await;
    result?;
    crate::audit::record_now(
        &state.audit,
        Some(computer.org_id),
        AuditActor::from_principal(auth.0.principal),
        AuditAction::ComputerFileDeleted,
        &computer.id.to_string(),
        serde_json::json!({"path": audit_path}),
        &auth.audit_context(None, Some(computer.id)),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn load_running(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
    action: AuditAction,
) -> Result<(ComputerRow, NodeId), ApiError> {
    let id = raw_id
        .parse::<ComputerId>()
        .map_err(|_| ApiError::NotFound)?;
    let row = state.computers.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(row.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    if !auth
        .0
        .can(Permission::ComputersAttach, Some(row.project_id))
    {
        crate::audit::record_denied(
            &state.audit,
            Some(row.org_id),
            AuditActor::from_principal(auth.0.principal),
            action,
            &row.id.to_string(),
            &auth.audit_context(None, Some(row.id)),
            "computers.attach",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    if let Some(node) = row.node_id
        && !state.hub.is_connected(node)
    {
        return Err(ApiError::Conflict("node_offline".to_owned()));
    }
    if row.state != ComputerState::Running {
        state
            .orchestrator
            .ensure_running(row.id, crate::control::WakeTrigger::Files)
            .await
            .map_err(map_wake_error)?;
    }
    let row = state.computers.get(id).await?.ok_or(ApiError::NotFound)?;
    let node = row
        .node_id
        .ok_or_else(|| ApiError::Conflict("node_offline".to_owned()))?;
    if !state.hub.is_connected(node) {
        return Err(ApiError::Conflict("node_offline".to_owned()));
    }
    Ok((row, node))
}

fn map_wake_error(error: crate::control::OrchestratorError) -> ApiError {
    match error {
        crate::control::OrchestratorError::ComputerNotRunning => {
            ApiError::Conflict("computer is not running".to_owned())
        }
        crate::control::OrchestratorError::NodeOffline
        | crate::control::OrchestratorError::Hub(HubError::NotConnected)
        | crate::control::OrchestratorError::Hub(HubError::Disconnected) => {
            ApiError::Conflict("node_offline".to_owned())
        }
        crate::control::OrchestratorError::Hub(HubError::Timeout)
        | crate::control::OrchestratorError::ResumeTimeout => {
            ApiError::Conflict("timed out waiting for computer to resume".to_owned())
        }
        other => ApiError::Conflict(other.to_string()),
    }
}

fn required_path(path: Option<String>) -> Result<String, ApiError> {
    let raw = path.ok_or_else(|| ApiError::BadRequest("path is required".to_owned()))?;
    normalize_file_path(&raw).map_err(|_| {
        ApiError::BadRequest("path must be absolute and must not contain ..".to_owned())
    })
}

fn parse_mode(raw: Option<&str>) -> Result<u32, ApiError> {
    let Some(raw) = raw else {
        return Ok(0o644);
    };
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 6 || !raw.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err(ApiError::BadRequest(
            "mode must be octal permission bits".to_owned(),
        ));
    }
    let mode = u32::from_str_radix(raw, 8)
        .map_err(|_| ApiError::BadRequest("mode must be octal permission bits".to_owned()))?;
    if mode > 0o7777 {
        return Err(ApiError::BadRequest(
            "mode must be octal permission bits".to_owned(),
        ));
    }
    Ok(mode)
}

fn parse_range(value: &str) -> Result<FileRange, ApiError> {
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
        if suffix == 0 {
            return Err(ApiError::BadRequest("invalid range".to_owned()));
        }
        return Ok(FileRange {
            start: None,
            end: Some(suffix),
        });
    }
    let start = start
        .parse::<u64>()
        .map_err(|_| ApiError::BadRequest("invalid range".to_owned()))?;
    let end = if end.is_empty() {
        None
    } else {
        Some(
            end.parse::<u64>()
                .map_err(|_| ApiError::BadRequest("invalid range".to_owned()))?,
        )
    };
    if end.is_some_and(|end| end < start) {
        return Err(ApiError::BadRequest("invalid range".to_owned()));
    }
    Ok(FileRange {
        start: Some(start),
        end,
    })
}

fn entry_response(entry: FileEntry) -> FileEntryResponse {
    let modified = OffsetDateTime::from_unix_timestamp(entry.modified)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
        .format(&Rfc3339)
        .unwrap_or_else(|_| String::new());
    FileEntryResponse {
        name: entry.name,
        kind: entry.kind,
        size: entry.size,
        mode: entry.mode,
        modified,
        target: entry.target,
    }
}

fn content_disposition(path: &str) -> String {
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

fn map_hub_error(error: HubError) -> ApiError {
    match error {
        HubError::NotConnected | HubError::Disconnected => {
            ApiError::Conflict("node_offline".to_owned())
        }
        HubError::Timeout => ApiError::Conflict("node did not answer".to_owned()),
    }
}

fn map_file_error(error: FileError) -> ApiError {
    match error.code {
        FileErrorCode::InvalidPath
        | FileErrorCode::NotDirectory
        | FileErrorCode::NotFile
        | FileErrorCode::IsDirectory
        | FileErrorCode::Refused => ApiError::BadRequest(error.message),
        FileErrorCode::InvalidRange => ApiError::RangeNotSatisfiable,
        FileErrorCode::NotFound => ApiError::NotFound,
        FileErrorCode::NotEmpty => ApiError::Conflict(error.message),
        FileErrorCode::PermissionDenied => ApiError::Forbidden,
        FileErrorCode::Io => internal(error.message),
    }
}

fn internal(message: impl Into<String>) -> ApiError {
    ApiError::Internal(Box::new(std::io::Error::other(message.into())))
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use futures::{StreamExt, stream};
    use serde_json::{Value, json};
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::ComputerState,
        ids::{ComputerId, NodeId},
    };
    use sf_proto::node::{Command, CommandOutcome};
    use sha2::{Digest, Sha256};
    use tokio::{net::TcpListener, task::JoinHandle};
    use tower::ServiceExt;

    use super::*;
    use crate::{
        control::test_support::{
            IdentityFile, RunningNode, WAIT_TIMEOUT, spawn_node, test_spec, wait_until,
        },
        http::test_support::{RouteEnv, send_json, test_env},
        nodes::{NodeRegistry, router as node_router},
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "sf-server-files-{}-{name}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }

        fn display(&self) -> String {
            self.path.to_string_lossy().into_owned()
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct TestNodeEnv {
        env: RouteEnv,
        node: Option<RunningNode>,
        backend: Arc<FakeBackend>,
        _identity: IdentityFile,
        servers: Vec<JoinHandle<()>>,
        api_addr: SocketAddr,
        node_id: NodeId,
        client: reqwest::Client,
    }

    impl Drop for TestNodeEnv {
        fn drop(&mut self) {
            for server in &self.servers {
                server.abort();
            }
        }
    }

    impl TestNodeEnv {
        async fn start() -> Option<Self> {
            let env = test_env().await?;
            let pool = env
                .state
                .pools
                .create_pool(None, "default")
                .await
                .expect("creates pool");
            let join_token = env
                .state
                .pools
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let hub = env.state.hub.clone();

            let node_app = node_router(hub.clone());
            let node_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds node listener");
            let node_addr = node_listener.local_addr().expect("node address");
            let node_server = tokio::spawn(async move {
                let _ = axum::serve(node_listener, node_app).await;
            });

            let api_app = crate::http::router(env.state.clone());
            let api_listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds api listener");
            let api_addr = api_listener.local_addr().expect("api address");
            let api_server = tokio::spawn(async move {
                let _ = axum::serve(api_listener, api_app).await;
            });

            let host = Arc::new(sf_guest::SessionHost::new());
            let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
                let host = Arc::clone(&host);
                tokio::spawn(async move {
                    let _ = sf_guest::serve(stream, host).await;
                });
            });
            let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
            let identity = IdentityFile::new("files");
            let node = spawn_node(
                format!("ws://{node_addr}/v1/node/connect"),
                &identity,
                Some(join_token),
                Arc::clone(&backend),
            );

            wait_until(
                || async {
                    env.state
                        .pools
                        .list()
                        .await
                        .expect("lists nodes")
                        .iter()
                        .any(|node| node.online && hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            let node_id = env
                .state
                .pools
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| node.online && hub.is_connected(node.node_id))
                .expect("online node")
                .node_id;

            Some(Self {
                env,
                node: Some(node),
                backend,
                _identity: identity,
                servers: vec![node_server, api_server],
                api_addr,
                node_id,
                client: reqwest::Client::new(),
            })
        }

        async fn create_running_computer(&self) -> ComputerId {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&self.env.owner_key),
                Some(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            let id: ComputerId = created["id"]
                .as_str()
                .expect("id is string")
                .parse()
                .expect("id parses");
            assert!(
                self.env
                    .state
                    .computers
                    .assign_node(id, self.node_id)
                    .await
                    .expect("assigns node")
            );
            let outcome = self
                .env
                .state
                .hub
                .send_command(
                    self.node_id,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: test_spec(),
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            wait_until(
                || async {
                    self.env
                        .state
                        .computers
                        .get(id)
                        .await
                        .expect("gets computer")
                        .is_some_and(|row| row.state == ComputerState::Running)
                },
                WAIT_TIMEOUT,
            )
            .await;
            id
        }

        async fn suspend_computer(&self, id: ComputerId) {
            self.backend
                .stop(id, sf_core::compute::StopMode::Suspend)
                .await
                .expect("suspends backend computer");
            assert!(
                self.env
                    .state
                    .computers
                    .set_state(id, &ComputerState::Suspended)
                    .await
                    .expect("sets suspended")
            );
        }

        async fn create_pending_computer(&self) -> ComputerId {
            let (status, created) = send_json(
                &self.env.state,
                "POST",
                "/v1/projects/web/computers",
                Some(&self.env.owner_key),
                Some(&json!({
                    "resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}
                })),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {created}");
            created["id"]
                .as_str()
                .expect("id is string")
                .parse()
                .expect("id parses")
        }

        fn url(&self, uri: &str) -> String {
            format!("http://{}{}", self.api_addr, uri)
        }

        async fn get(&self, token: &str, uri: &str) -> reqwest::Response {
            self.client
                .get(self.url(uri))
                .bearer_auth(token)
                .send()
                .await
                .expect("request sends")
        }

        async fn get_json(&self, token: &str, uri: &str) -> (StatusCode, Value) {
            let response = self.get(token, uri).await;
            let status = response.status();
            let text = response.text().await.expect("body text");
            let value = if text.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&text).expect("body is json")
            };
            (status, value)
        }

        async fn put_bytes(&self, token: &str, uri: &str, body: Vec<u8>) -> (StatusCode, Value) {
            let response = self
                .client
                .put(self.url(uri))
                .bearer_auth(token)
                .body(body)
                .send()
                .await
                .expect("request sends");
            let status = response.status();
            let text = response.text().await.expect("body text");
            let value = if text.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&text).expect("body is json")
            };
            (status, value)
        }

        async fn delete(&self, token: &str, uri: &str) -> StatusCode {
            self.client
                .delete(self.url(uri))
                .bearer_auth(token)
                .send()
                .await
                .expect("request sends")
                .status()
        }

        async fn stop_node(&mut self) {
            if let Some(node) = self.node.take() {
                node.stop().await.expect("node stops");
            }
        }
    }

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

    fn files_uri(id: ComputerId, path: &str) -> String {
        format!("/v1/computers/{id}/files?path={}", encode(path))
    }

    fn content_uri(id: ComputerId, path: &str, mode: Option<&str>) -> String {
        let mut uri = format!("/v1/computers/{id}/files/content?path={}", encode(path));
        if let Some(mode) = mode {
            uri.push_str(&format!("&mode={mode}"));
        }
        uri
    }

    fn temp_entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("reads temp dir")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn list_orders_directories_first_and_truncates_after_2000() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("list");
        std::fs::create_dir(dir.join("bdir")).expect("creates bdir");
        std::fs::create_dir(dir.join("adir")).expect("creates adir");
        std::fs::write(dir.join("zeta.txt"), b"z").expect("writes zeta");
        std::fs::write(dir.join("alpha.txt"), b"a").expect("writes alpha");
        std::os::unix::fs::symlink("alpha.txt", dir.join("link")).expect("creates symlink");

        let (status, body) = env
            .get_json(&env.env.owner_key, &files_uri(id, &dir.display()))
            .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["path"], dir.display());
        assert_eq!(body["truncated"], false);
        let names: Vec<String> = body["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|entry| entry["name"].as_str().expect("name").to_owned())
            .collect();
        assert_eq!(names, vec!["adir", "bdir", "alpha.txt", "link", "zeta.txt"]);
        let entries = body["entries"].as_array().expect("entries array");
        assert_eq!(entries[0]["kind"], "dir");
        assert_eq!(entries[1]["kind"], "dir");
        assert_eq!(entries[2]["kind"], "file");
        assert_eq!(entries[2]["size"], 1);
        assert_eq!(entries[2]["mode"], 0o644);
        assert!(
            entries[2]["modified"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert_eq!(entries[3]["kind"], "symlink");
        assert_eq!(entries[3]["target"], "alpha.txt");

        let many = dir.join("many");
        std::fs::create_dir(&many).expect("creates many");
        for index in 0..2005 {
            std::fs::write(many.join(format!("f{index:04}")), b"").expect("writes entry");
        }
        let many_text = many.to_string_lossy().into_owned();
        let (status, body) = env
            .get_json(&env.env.owner_key, &files_uri(id, &many_text))
            .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["truncated"], true);
        let entries = body["entries"].as_array().expect("entries array");
        assert_eq!(entries.len(), 2000);
        assert_eq!(entries[0]["name"], "f0000");
        assert_eq!(entries[1999]["name"], "f1999");
    }

    #[tokio::test]
    async fn content_streams_bytes_with_headers_and_ranges() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("content");
        let path = dir.join("data.bin");
        let contents: Vec<u8> = (0..123).map(|index| (index % 251) as u8).collect();
        std::fs::write(&path, &contents).expect("writes file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("sets mode");
        let path_text = path.to_string_lossy().into_owned();

        let response = env
            .get(&env.env.owner_key, &content_uri(id, &path_text, None))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/octet-stream")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("123")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok()),
            Some("attachment; filename=\"data.bin\"")
        );
        assert_eq!(
            response
                .headers()
                .get("x-sf-mode")
                .and_then(|value| value.to_str().ok()),
            Some("0755")
        );
        assert_eq!(
            response.bytes().await.expect("body bytes").as_ref(),
            contents.as_slice()
        );

        let response = env
            .client
            .get(env.url(&content_uri(id, &path_text, None)))
            .bearer_auth(&env.env.owner_key)
            .header(header::RANGE, "bytes=10-19")
            .send()
            .await
            .expect("range request sends");
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("10")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok()),
            Some("bytes 10-19/123")
        );
        assert_eq!(
            response.bytes().await.expect("range body").as_ref(),
            &contents[10..=19]
        );

        let response = env
            .client
            .get(env.url(&content_uri(id, &path_text, None)))
            .bearer_auth(&env.env.owner_key)
            .header(header::RANGE, "bytes=100-")
            .send()
            .await
            .expect("open range request sends");
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.bytes().await.expect("open range body").as_ref(),
            &contents[100..]
        );

        let response = env
            .client
            .get(env.url(&content_uri(id, &path_text, None)))
            .bearer_auth(&env.env.owner_key)
            .header(header::RANGE, "bytes=500-600")
            .send()
            .await
            .expect("bad range request sends");
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        let (status, _) = env
            .get_json(&env.env.owner_key, &content_uri(id, &dir.display(), None))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = env
            .get_json(
                &env.env.owner_key,
                &content_uri(id, &dir.join("missing").to_string_lossy(), None),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = env
            .get_json(&env.env.owner_key, &files_uri(id, &path_text))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn upload_reports_size_and_sha256_and_download_is_identical() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("upload");
        let path = dir.join("nested").join("data.bin");
        let path_text = path.to_string_lossy().into_owned();
        let contents: Vec<u8> = (0..300 * 1024).map(|index| (index % 251) as u8).collect();
        let expected_sha = hex::encode(Sha256::digest(&contents));

        let (status, body) = env
            .put_bytes(
                &env.env.owner_key,
                &content_uri(id, &path_text, Some("0640")),
                contents.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["size"], contents.len());
        assert_eq!(body["sha256"], expected_sha);
        let written = std::fs::read(&path).expect("reads written file");
        assert_eq!(written, contents);
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(temp_entries(&dir.join("nested")), vec!["data.bin"]);

        let response = env
            .get(&env.env.owner_key, &content_uri(id, &path_text, None))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("x-sf-mode")
                .and_then(|value| value.to_str().ok()),
            Some("0640")
        );
        assert_eq!(
            response.bytes().await.expect("download body").as_ref(),
            contents.as_slice()
        );

        let replacement = b"replacement contents".to_vec();
        let replacement_sha = hex::encode(Sha256::digest(&replacement));
        let (status, body) = env
            .put_bytes(
                &env.env.owner_key,
                &content_uri(id, &path_text, None),
                replacement.clone(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["size"], replacement.len());
        assert_eq!(body["sha256"], replacement_sha);
        assert_eq!(std::fs::read(&path).expect("reads replaced"), replacement);
        assert_eq!(temp_entries(&dir.join("nested")), vec!["data.bin"]);

        let existing = dir.join("existing.txt");
        std::fs::write(&existing, b"original").expect("writes original");
        let failing_body = Body::from_stream(stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"partial")),
            Err(std::io::Error::other("body failed")),
        ]));
        let uri = content_uri(id, &existing.to_string_lossy(), None);
        let request = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", env.env.owner_key),
            )
            .body(failing_body)
            .expect("request builds");
        let response = crate::http::router(env.env.state.clone())
            .oneshot(request)
            .await
            .expect("request succeeds");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for _ in 0..100 {
            if temp_entries(&dir.path) == vec!["existing.txt", "nested"] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            std::fs::read(&existing).expect("reads existing"),
            b"original"
        );
        assert_eq!(temp_entries(&dir.path), vec!["existing.txt", "nested"]);

        let (status, _) = env
            .put_bytes(
                &env.env.owner_key,
                &content_uri(id, &dir.display(), None),
                b"no".to_vec(),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = env
            .put_bytes(
                &env.env.owner_key,
                &content_uri(id, &path_text, Some("999")),
                b"no".to_vec(),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let request = Request::builder()
            .method(Method::PUT)
            .uri(content_uri(id, &path_text, None))
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", env.env.owner_key),
            )
            .header(header::CONTENT_LENGTH, (MAX_UPLOAD_BYTES + 1).to_string())
            .body(Body::empty())
            .expect("request builds");
        let response = crate::http::router(env.env.state.clone())
            .oneshot(request)
            .await
            .expect("request succeeds");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn delete_enforces_tree_and_protected_path_rules() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("delete");
        let file = dir.join("file.txt");
        std::fs::write(&file, b"x").expect("writes file");
        let empty = dir.join("empty");
        std::fs::create_dir(&empty).expect("creates empty dir");
        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join("nested")).expect("creates tree");
        std::fs::write(tree.join("nested").join("child"), b"x").expect("writes child");

        let file_text = file.to_string_lossy().into_owned();
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, &file_text))
                .await,
            StatusCode::NO_CONTENT
        );
        assert!(!file.exists());
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, &file_text))
                .await,
            StatusCode::NOT_FOUND
        );

        let empty_text = empty.to_string_lossy().into_owned();
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, &empty_text))
                .await,
            StatusCode::NO_CONTENT
        );
        assert!(!empty.exists());

        let tree_text = tree.to_string_lossy().into_owned();
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, &tree_text))
                .await,
            StatusCode::CONFLICT
        );
        assert!(tree.exists());
        assert_eq!(
            env.delete(
                &env.env.owner_key,
                &format!("{}&recursive=true", files_uri(id, &tree_text))
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert!(!tree.exists());

        for protected in [
            "/",
            "/.sf",
            "/.sf/image.json",
            "/proc",
            "/proc/1",
            "/sys",
            "/dev",
        ] {
            assert_eq!(
                env.delete(&env.env.owner_key, &files_uri(id, protected))
                    .await,
                StatusCode::BAD_REQUEST,
                "protected path {protected}"
            );
        }
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, "/tmp/../etc/passwd"))
                .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            env.delete(&env.env.owner_key, &files_uri(id, "relative/path"))
                .await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn files_check_permission_org_state_and_paths() {
        let Some(mut env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("rules");
        let path = dir.join("file.txt");
        std::fs::write(&path, b"hello").expect("writes file");
        let path_text = path.to_string_lossy().into_owned();
        let uri = files_uri(id, &path_text);
        let content = content_uri(id, &path_text, None);

        assert_eq!(
            env.get(&env.env.viewer_key, &uri).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            env.get(&env.env.viewer_key, &content).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            env.put_bytes(&env.env.viewer_key, &content, b"x".to_vec())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            env.delete(&env.env.viewer_key, &uri).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            env.get(&env.env.member_key, &content).await.status(),
            StatusCode::OK
        );

        assert_eq!(
            env.get(&env.env.other_org_key, &uri).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            env.get(&env.env.other_org_key, &content).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            env.put_bytes(&env.env.other_org_key, &content, b"x".to_vec())
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            env.delete(&env.env.other_org_key, &uri).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            env.get(
                &env.env.owner_key,
                &files_uri(ComputerId::new(), &path_text)
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );

        let normalized_uri = files_uri(id, &format!("//{}/./nested/../file.txt/", dir.display()));
        assert_eq!(
            env.get(&env.env.owner_key, &normalized_uri).await.status(),
            StatusCode::BAD_REQUEST
        );
        let normalized_dir_uri = files_uri(id, &format!("//{}/./", dir.display()));
        let (status, body) = env.get_json(&env.env.owner_key, &normalized_dir_uri).await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["path"], dir.display());
        assert_eq!(
            env.get(&env.env.owner_key, &files_uri(id, "relative"))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            env.get(
                &env.env.owner_key,
                &files_uri(id, &format!("{}/../etc", dir.display()))
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );

        let pending = env.create_pending_computer().await;
        assert_eq!(
            env.get(&env.env.owner_key, &files_uri(pending, &path_text))
                .await
                .status(),
            StatusCode::CONFLICT
        );

        env.stop_node().await;
        let (status, body) = env.get_json(&env.env.owner_key, &uri).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
    }

    #[tokio::test]
    async fn files_on_stopped_computer_with_offline_node_return_node_offline() {
        let Some(mut env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        assert!(
            env.env
                .state
                .computers
                .set_state(id, &ComputerState::Stopped)
                .await
                .expect("sets stopped")
        );
        env.stop_node().await;
        let dir = TempDir::new("offline");
        let (status, body) = env
            .get_json(
                &env.env.owner_key,
                &files_uri(id, &dir.display().to_string()),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["message"], "node_offline");
    }

    #[tokio::test]
    async fn files_api_on_suspended_computer_wakes_it_and_succeeds() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("wake");
        let path = dir.join("file.txt");
        std::fs::write(&path, b"awake file").expect("writes file");
        let path_text = path.to_string_lossy().into_owned();
        env.suspend_computer(id).await;

        let response = env
            .get(&env.env.owner_key, &content_uri(id, &path_text, None))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.bytes().await.expect("reads body");
        assert_eq!(&body[..], b"awake file");
        let row = env
            .env
            .state
            .computers
            .get(id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        assert!(row.last_activity_at.is_some());
        let (status, listed) = env
            .get_json(
                &env.env.owner_key,
                &files_uri(id, dir.display().to_string().as_str()),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "body was {listed}");
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'computer.resumed' AND detail->>'trigger' = 'files'",
        )
        .fetch_one(env.env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);
    }

    #[tokio::test]
    async fn transfer_of_64_mib_keeps_buffered_bytes_bounded() {
        let Some(env) = TestNodeEnv::start().await else {
            return;
        };
        let id = env.create_running_computer().await;
        let dir = TempDir::new("large");
        let path = dir.join("large.bin");
        let path_text = path.to_string_lossy().into_owned();
        const CHUNK: usize = 16 * 1024;
        const CHUNKS: usize = 64 * 1024 * 1024 / CHUNK;
        let pattern: Vec<u8> = (0..CHUNK).map(|index| (index % 251) as u8).collect();
        let mut expected_hasher = Sha256::new();
        for _ in 0..CHUNKS {
            expected_hasher.update(&pattern);
        }
        let expected_sha = hex::encode(expected_hasher.finalize());
        let body_pattern = pattern.clone();
        let upload_stream = stream::iter(0..CHUNKS)
            .map(move |_| Ok::<Bytes, std::io::Error>(Bytes::from(body_pattern.clone())));
        let peak = Arc::new(AtomicUsize::new(0));
        let sampler_peak = Arc::clone(&peak);
        let hub = env.env.state.hub.clone();
        let sampling = tokio::spawn(async move {
            loop {
                let buffered = hub.buffered_tunnel_bytes();
                sampler_peak.fetch_max(buffered, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let response = env
            .client
            .put(env.url(&content_uri(id, &path_text, None)))
            .bearer_auth(&env.env.owner_key)
            .body(reqwest::Body::wrap_stream(upload_stream))
            .send()
            .await
            .expect("upload sends");
        let status = response.status();
        let body: Value = response.json().await.expect("upload json");
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["size"], 64 * 1024 * 1024);
        assert_eq!(body["sha256"], expected_sha);

        let mut download_hasher = Sha256::new();
        let mut downloaded = 0usize;
        let mut response = env
            .get(&env.env.owner_key, &content_uri(id, &path_text, None))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        while let Some(chunk) = response.chunk().await.expect("download chunk") {
            downloaded += chunk.len();
            download_hasher.update(&chunk);
        }
        sampling.abort();
        let _ = sampling.await;
        assert_eq!(downloaded, 64 * 1024 * 1024);
        assert_eq!(hex::encode(download_hasher.finalize()), expected_sha);
        let peak_bytes = peak.load(Ordering::Relaxed);
        assert!(
            peak_bytes < 16 * 1024 * 1024,
            "control plane buffered {peak_bytes} bytes during the transfer"
        );
    }
}
