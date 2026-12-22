//! Postgres-backed goal file names, immutable objects, uploads and quotas.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use sf_core::{
    ids::{ComputerId, GoalFileObjectId, GoalId, GoalUploadId, OrgId, SessionId, UserId},
    store::{BlobStore, StoreError, StoreResult},
};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
};

/// Largest single goal file accepted, the S3 single-PUT limit.
pub const MAX_GOAL_FILE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
/// Default number of bytes a goal may store.
pub const DEFAULT_QUOTA_BYTES: i64 = 10 * 1024 * 1024 * 1024;
/// Default number of entries a goal may store.
pub const DEFAULT_QUOTA_ENTRIES: i64 = 50_000;
/// Lifetime of a presigned upload URL.
pub const PRESIGN_TTL: Duration = Duration::from_secs(300);
/// Default mode for a new file.
pub const DEFAULT_FILE_MODE: u32 = 0o644;
/// Default mode for a new directory.
pub const DEFAULT_DIR_MODE: u32 = 0o755;
/// Largest page returned by a list operation.
pub const MAX_LIST_LIMIT: u32 = 1000;
/// Size of each ranged read used while hashing a stored object.
const HASH_CHUNK_BYTES: u64 = 1024 * 1024;
/// Number of rows each garbage collection pass handles per category.
const GC_BATCH: i64 = 500;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Errors from goal file operations.
#[derive(Debug, thiserror::Error)]
pub enum GoalFileError {
    /// The goal, file, directory, upload or object does not exist.
    #[error("not found")]
    NotFound,
    /// A path already exists.
    #[error("exists")]
    Exists,
    /// A directory is not empty.
    #[error("directory is not empty")]
    NotEmpty,
    /// The file exceeds the maximum size.
    #[error("file too large")]
    TooLarge,
    /// The upload or operation would exceed a goal storage quota.
    #[error("quota exceeded")]
    QuotaExceeded,
    /// The request is invalid.
    #[error("{0}")]
    BadRequest(String),
    /// The action conflicts with current state.
    #[error("{0}")]
    Conflict(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for GoalFileError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Store(other),
        }
    }
}

/// Whether a goal file entry is a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalFileKind {
    /// A file with content.
    File,
    /// A directory containing entries.
    Dir,
}

impl GoalFileKind {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalFileError> {
        match value {
            "file" => Ok(Self::File),
            "dir" => Ok(Self::Dir),
            other => Err(GoalFileError::Store(StoreError::Backend(Box::new(
                UnknownGoalFileValue {
                    kind: "kind",
                    value: other.to_owned(),
                },
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown goal file {kind}: {value}")]
struct UnknownGoalFileValue {
    kind: &'static str,
    value: String,
}

/// One entry in a goal's file store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalFileEntry {
    /// Absolute path within the goal.
    pub path: String,
    /// Parent directory path.
    pub parent: String,
    /// File or directory.
    pub kind: GoalFileKind,
    /// Object holding the file's contents, when it has an object.
    pub object_id: Option<GoalFileObjectId>,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 of the contents, when known.
    pub sha256: Option<Vec<u8>>,
    /// Permission bits.
    pub mode: u32,
    /// Per-goal version counter value for the last change.
    pub version: u64,
    /// Version the writer based its change on, when supplied.
    pub base_version: Option<u64>,
    /// When the entry last changed.
    pub modified_at: OffsetDateTime,
    /// Session that made the last change.
    pub modified_by_session: Option<SessionId>,
    /// User who made the last change.
    pub modified_by_user: Option<UserId>,
    /// Computer that made the last change.
    pub modified_by_computer: Option<ComputerId>,
    /// Task number of the session that made the last change.
    pub modified_by_task_number: Option<i32>,
}

/// One page of directory entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalFilePage {
    /// Entries ordered by name, bytewise.
    pub entries: Vec<GoalFileEntry>,
    /// Full path of the last entry when more entries follow.
    pub next_cursor: Option<String>,
}

/// A goal's storage use against its quotas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalFileUsage {
    /// Bytes currently used by files.
    pub used_bytes: u64,
    /// Entries currently used by files and directories.
    pub used_entries: u64,
    /// Maximum bytes allowed.
    pub quota_bytes: u64,
    /// Maximum entries allowed.
    pub quota_entries: u64,
}

/// Who made a change to a goal file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GoalFileAuthor {
    /// Person making the change.
    pub user: Option<UserId>,
    /// Agent session making the change.
    pub session: Option<SessionId>,
    /// Computer making the change.
    pub computer: Option<ComputerId>,
}

impl GoalFileAuthor {
    /// Creates an author for a person.
    #[must_use]
    pub fn user(user: UserId) -> Self {
        Self {
            user: Some(user),
            session: None,
            computer: None,
        }
    }

    /// Creates an author for a live agent session on a computer.
    #[must_use]
    pub fn session(session: SessionId, computer: ComputerId) -> Self {
        Self {
            user: None,
            session: Some(session),
            computer: Some(computer),
        }
    }

    /// Creates an author for a computer acting without a live session.
    #[must_use]
    pub fn computer(computer: ComputerId) -> Self {
        Self {
            user: None,
            session: None,
            computer: Some(computer),
        }
    }
}

/// Fields needed to begin an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGoalUpload {
    /// Destination path.
    pub path: String,
    /// Declared size in bytes.
    pub size: u64,
    /// Declared SHA-256 of the contents, when supplied.
    pub sha256: Option<[u8; 32]>,
    /// Mode to set on commit, when supplied.
    pub mode: Option<u32>,
    /// Version the writer based the upload on, when supplied.
    pub base_version: Option<u64>,
    /// Session that started the upload, when supplied.
    pub session_id: Option<SessionId>,
}

/// A started upload and how to send its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedUpload {
    /// Upload identity for commit and direct sends.
    pub upload_id: GoalUploadId,
    /// Object identity the bytes are stored under.
    pub object_id: GoalFileObjectId,
    /// Declared size.
    pub size: u64,
    /// Presigned PUT URL when the store can make one.
    pub put_url: Option<String>,
}

/// One upload after bytes passed through the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalFileUploadRecord {
    /// Upload identity.
    pub upload_id: GoalUploadId,
    /// Object identity holding the bytes.
    pub object_id: GoalFileObjectId,
    /// Destination path.
    pub path: String,
    /// Actual size received.
    pub size: u64,
    /// SHA-256 of the received bytes.
    pub sha256: Vec<u8>,
}

/// Counts returned by one garbage collection pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GoalFileGcStats {
    /// Released objects removed.
    pub objects: usize,
    /// Never-committed uploads removed.
    pub uploads: usize,
}

/// A Postgres-backed goal file store with its blob store.
#[derive(Clone)]
pub struct GoalFileStore {
    db: Db,
    blobs: Arc<dyn BlobStore>,
}

struct GoalLock {
    org_id: OrgId,
    quota_bytes: u64,
    quota_entries: u64,
}

struct UploadRow {
    object_id: GoalFileObjectId,
    path: String,
    declared_size: u64,
    declared_sha256: Option<Vec<u8>>,
    size: Option<u64>,
    server_sha256: Option<Vec<u8>>,
    mode: Option<u32>,
    base_version: Option<u64>,
    direct: bool,
    session_id: Option<SessionId>,
    created_at: OffsetDateTime,
    committed_at: Option<OffsetDateTime>,
    committed_version: Option<u64>,
}

struct StreamStats {
    hasher: Option<Sha256>,
    size: u64,
    too_large: bool,
}

/// Returns the blob store key for a committed goal file object.
#[must_use]
pub fn goal_file_object_key(goal_id: GoalId, object_id: GoalFileObjectId) -> String {
    format!("goals/{goal_id}/objects/{object_id}")
}

/// Returns the blob store key for an upload's client-writable staging object.
#[must_use]
pub fn goal_file_staging_key(goal_id: GoalId, object_id: GoalFileObjectId) -> String {
    format!("goals/{goal_id}/staging/{object_id}")
}

/// Validates and accepts a path within a goal.
pub fn validate_goal_file_path(path: &str) -> Result<(), GoalFileError> {
    if path.is_empty() || path.len() > 4096 {
        return Err(GoalFileError::BadRequest(
            "path must be between 1 and 4096 bytes".to_owned(),
        ));
    }
    if !path.starts_with('/') {
        return Err(GoalFileError::BadRequest(
            "path must be absolute".to_owned(),
        ));
    }
    if path.contains('\0') {
        return Err(GoalFileError::BadRequest(
            "path must not contain nul".to_owned(),
        ));
    }
    if path == "/" {
        return Ok(());
    }
    if path.ends_with('/') {
        return Err(GoalFileError::BadRequest(
            "path must not end with a slash".to_owned(),
        ));
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() {
            return Err(GoalFileError::BadRequest(
                "path must not contain empty segments".to_owned(),
            ));
        }
        if segment == "." || segment == ".." {
            return Err(GoalFileError::BadRequest(
                "path must not contain . or .. segments".to_owned(),
            ));
        }
        if segment.len() > 255 {
            return Err(GoalFileError::BadRequest(
                "path segment must be at most 255 bytes".to_owned(),
            ));
        }
    }
    Ok(())
}

fn parent_of(path: &str) -> String {
    if path == "/" {
        return "/".to_owned();
    }
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_owned(),
        Some((parent, _)) => parent.to_owned(),
        None => "/".to_owned(),
    }
}

fn ancestor_dirs(path: &str) -> Vec<String> {
    let segments: Vec<&str> = path[1..].split('/').collect();
    let mut dirs = Vec::new();
    let mut current = String::new();
    for segment in segments.iter().take(segments.len().saturating_sub(1)) {
        current.push('/');
        current.push_str(segment);
        dirs.push(current.clone());
    }
    dirs
}

fn non_negative(value: i64) -> Result<u64, GoalFileError> {
    u64::try_from(value).map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))
}

fn mode_u32(value: i32) -> Result<u32, GoalFileError> {
    u32::try_from(value).map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))
}

fn version_i64(version: u64) -> Result<i64, GoalFileError> {
    i64::try_from(version)
        .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))
}

fn object_id_from_row(row: &PgRow) -> Result<Option<GoalFileObjectId>, GoalFileError> {
    Ok(row
        .try_get::<Option<Uuid>, _>("object_id")
        .store()?
        .map(GoalFileObjectId::from_uuid))
}

fn entry_from_row(row: &PgRow) -> Result<GoalFileEntry, GoalFileError> {
    let kind_name: String = row.try_get("kind").store()?;
    Ok(GoalFileEntry {
        path: row.try_get("path").store()?,
        parent: row.try_get("parent").store()?,
        kind: GoalFileKind::from_db(&kind_name)?,
        object_id: object_id_from_row(row)?,
        size: non_negative(row.try_get::<i64, _>("size").store()?)?,
        sha256: row.try_get("sha256").store()?,
        mode: mode_u32(row.try_get::<i32, _>("mode").store()?)?,
        version: non_negative(row.try_get::<i64, _>("version").store()?)?,
        base_version: row
            .try_get::<Option<i64>, _>("base_version")
            .store()?
            .map(non_negative)
            .transpose()?,
        modified_at: row.try_get("modified_at").store()?,
        modified_by_session: row
            .try_get::<Option<Uuid>, _>("modified_by_session")
            .store()?
            .map(SessionId::from_uuid),
        modified_by_user: row
            .try_get::<Option<Uuid>, _>("modified_by_user")
            .store()?
            .map(UserId::from_uuid),
        modified_by_computer: row
            .try_get::<Option<Uuid>, _>("modified_by_computer")
            .store()?
            .map(ComputerId::from_uuid),
        modified_by_task_number: row.try_get("modified_by_task_number").store()?,
    })
}

async fn load_entry_tx(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    path: &str,
) -> Result<Option<GoalFileEntry>, GoalFileError> {
    let row = sqlx::query(
        "SELECT f.path, f.parent, f.kind, f.object_id, f.size, f.sha256,
                f.mode, f.version, f.base_version, f.modified_at,
                f.modified_by_session, f.modified_by_user, f.modified_by_computer,
                t.number AS modified_by_task_number
         FROM goal_files f
         LEFT JOIN sessions s ON s.id = f.modified_by_session
         LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
         WHERE f.goal_id = $1 AND f.path = $2",
    )
    .bind(goal_id.as_uuid())
    .bind(path)
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    row.as_ref().map(entry_from_row).transpose()
}

async fn lock_goal(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
) -> Result<GoalLock, GoalFileError> {
    let row = sqlx::query(
        "SELECT org_id, quota_bytes, quota_entries
         FROM goals
         WHERE id = $1
         FOR UPDATE",
    )
    .bind(goal_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?
    .ok_or(GoalFileError::NotFound)?;
    let quota_bytes = non_negative(row.try_get::<i64, _>("quota_bytes").store()?)?;
    let quota_entries = non_negative(row.try_get::<i64, _>("quota_entries").store()?)?;
    Ok(GoalLock {
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        quota_bytes,
        quota_entries,
    })
}

async fn next_version(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
) -> Result<u64, GoalFileError> {
    let version: i64 = sqlx::query_scalar(
        "UPDATE goals
         SET file_version = file_version + 1
         WHERE id = $1
         RETURNING file_version",
    )
    .bind(goal_id.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    non_negative(version)
}

async fn usage_tx(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
) -> Result<(u64, u64), GoalFileError> {
    let row = sqlx::query(
        "SELECT COALESCE(sum(size) FILTER (WHERE kind = 'file'), 0)::bigint AS used_bytes,
                count(*) FILTER (WHERE path <> '/')::bigint AS used_entries
         FROM goal_files
         WHERE goal_id = $1",
    )
    .bind(goal_id.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    Ok((
        non_negative(row.try_get::<i64, _>("used_bytes").store()?)?,
        non_negative(row.try_get::<i64, _>("used_entries").store()?)?,
    ))
}

async fn ensure_parent_dir(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    parent: &str,
) -> Result<(), GoalFileError> {
    if parent == "/" {
        return Ok(());
    }
    let row = sqlx::query(
        "SELECT kind
         FROM goal_files
         WHERE goal_id = $1 AND path = $2",
    )
    .bind(goal_id.as_uuid())
    .bind(parent)
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    match row {
        None => Err(GoalFileError::BadRequest(
            "parent directory does not exist".to_owned(),
        )),
        Some(row) => {
            let kind_name: String = row.try_get("kind").store()?;
            if GoalFileKind::from_db(&kind_name)? != GoalFileKind::Dir {
                Err(GoalFileError::BadRequest(
                    "parent is not a directory".to_owned(),
                ))
            } else {
                Ok(())
            }
        }
    }
}

async fn check_file_quota(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    quota: &GoalLock,
    existing: Option<&GoalFileEntry>,
    new_size: u64,
) -> Result<(), GoalFileError> {
    let (used_bytes, used_entries) = usage_tx(tx, goal_id).await?;
    let old_size = existing.map_or(0, |entry| entry.size);
    let bytes_after = used_bytes.saturating_sub(old_size).saturating_add(new_size);
    if bytes_after > quota.quota_bytes {
        return Err(GoalFileError::QuotaExceeded);
    }
    if existing.is_none() && used_entries.saturating_add(1) > quota.quota_entries {
        return Err(GoalFileError::QuotaExceeded);
    }
    Ok(())
}

async fn check_entry_quota(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    quota: &GoalLock,
) -> Result<(), GoalFileError> {
    let (_, used_entries) = usage_tx(tx, goal_id).await?;
    if used_entries.saturating_add(1) > quota.quota_entries {
        return Err(GoalFileError::QuotaExceeded);
    }
    Ok(())
}

async fn release_object(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    object_id: Option<GoalFileObjectId>,
) -> Result<(), GoalFileError> {
    if let Some(object_id) = object_id {
        sqlx::query(
            "UPDATE goal_file_objects
             SET released_at = now()
             WHERE id = $1 AND goal_id = $2 AND released_at IS NULL",
        )
        .bind(object_id.as_uuid())
        .bind(goal_id.as_uuid())
        .execute(&mut **tx)
        .await
        .store()?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn record_change(
    db: &Db,
    tx: &mut Transaction<'_, Postgres>,
    org_id: OrgId,
    actor: AuditActor,
    action: AuditAction,
    goal_id: GoalId,
    detail: serde_json::Value,
    context: &AuditContext,
) -> Result<(), GoalFileError> {
    AuditLog::new(db.clone())
        .record(
            tx,
            Some(org_id),
            actor,
            action,
            &goal_id.to_string(),
            detail,
            context,
        )
        .await?;
    Ok(())
}

fn upload_from_row(row: &PgRow) -> Result<UploadRow, GoalFileError> {
    Ok(UploadRow {
        object_id: GoalFileObjectId::from_uuid(row.try_get::<Uuid, _>("object_id").store()?),
        path: row.try_get("path").store()?,
        declared_size: non_negative(row.try_get::<i64, _>("declared_size").store()?)?,
        declared_sha256: row.try_get("declared_sha256").store()?,
        size: row
            .try_get::<Option<i64>, _>("size")
            .store()?
            .map(non_negative)
            .transpose()?,
        server_sha256: row.try_get("server_sha256").store()?,
        mode: row
            .try_get::<Option<i32>, _>("mode")
            .store()?
            .map(mode_u32)
            .transpose()?,
        base_version: row
            .try_get::<Option<i64>, _>("base_version")
            .store()?
            .map(non_negative)
            .transpose()?,
        direct: row.try_get("direct").store()?,
        session_id: row
            .try_get::<Option<Uuid>, _>("session_id")
            .store()?
            .map(SessionId::from_uuid),
        created_at: row.try_get("created_at").store()?,
        committed_at: row.try_get("committed_at").store()?,
        committed_version: row
            .try_get::<Option<i64>, _>("committed_version")
            .store()?
            .map(non_negative)
            .transpose()?,
    })
}

fn wrap_upload_stream(
    body: BoxStream<'static, StoreResult<Bytes>>,
    stats: Arc<Mutex<StreamStats>>,
) -> BoxStream<'static, StoreResult<Bytes>> {
    body.map(move |item| match item {
        Ok(chunk) => {
            let mut guard = lock(&stats);
            guard.size = guard.size.saturating_add(chunk.len() as u64);
            if guard.size > MAX_GOAL_FILE_BYTES {
                guard.too_large = true;
                return Err(StoreError::Conflict("goal file too large".to_owned()));
            }
            if let Some(hasher) = &mut guard.hasher {
                hasher.update(&chunk);
            }
            Ok(chunk)
        }
        Err(error) => Err(error),
    })
    .boxed()
}

impl GoalFileStore {
    /// Creates a goal file store backed by `db` and `blobs`.
    #[must_use]
    pub fn new(db: Db, blobs: Arc<dyn BlobStore>) -> Self {
        Self { db, blobs }
    }

    /// Returns the blob store used for goal file content.
    #[must_use]
    pub fn blobs(&self) -> &Arc<dyn BlobStore> {
        &self.blobs
    }

    /// Returns one entry, or the virtual root directory for `/`.
    pub async fn stat(&self, goal_id: GoalId, path: &str) -> Result<GoalFileEntry, GoalFileError> {
        validate_goal_file_path(path)?;
        if path == "/" {
            let created_at: Option<OffsetDateTime> =
                sqlx::query_scalar("SELECT created_at FROM goals WHERE id = $1")
                    .bind(goal_id.as_uuid())
                    .fetch_optional(self.db.pool())
                    .await
                    .store()?;
            let created_at = created_at.ok_or(GoalFileError::NotFound)?;
            return Ok(GoalFileEntry {
                path: "/".to_owned(),
                parent: "/".to_owned(),
                kind: GoalFileKind::Dir,
                object_id: None,
                size: 0,
                sha256: None,
                mode: DEFAULT_DIR_MODE,
                version: 0,
                base_version: None,
                modified_at: created_at,
                modified_by_session: None,
                modified_by_user: None,
                modified_by_computer: None,
                modified_by_task_number: None,
            });
        }
        let row = sqlx::query(
            "SELECT f.path, f.parent, f.kind, f.object_id, f.size, f.sha256,
                    f.mode, f.version, f.base_version, f.modified_at,
                    f.modified_by_session, f.modified_by_user, f.modified_by_computer,
                    t.number AS modified_by_task_number
             FROM goal_files f
             LEFT JOIN sessions s ON s.id = f.modified_by_session
             LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
             WHERE f.goal_id = $1 AND f.path = $2",
        )
        .bind(goal_id.as_uuid())
        .bind(path)
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        entry_from_row(&row)
    }

    /// Lists one directory ordered by name, bytewise, with a cursor.
    pub async fn list(
        &self,
        goal_id: GoalId,
        dir: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<GoalFilePage, GoalFileError> {
        validate_goal_file_path(dir)?;
        if dir != "/" {
            let entry = self.stat(goal_id, dir).await?;
            if entry.kind != GoalFileKind::Dir {
                return Err(GoalFileError::BadRequest(
                    "path is not a directory".to_owned(),
                ));
            }
        } else if self.stat(goal_id, "/").await.is_err() {
            return Err(GoalFileError::NotFound);
        }
        let limit = limit.clamp(1, MAX_LIST_LIMIT);
        let fetch_limit = i64::from(limit) + 1;
        let rows = sqlx::query(
            "SELECT f.path, f.parent, f.kind, f.object_id, f.size, f.sha256,
                    f.mode, f.version, f.base_version, f.modified_at,
                    f.modified_by_session, f.modified_by_user, f.modified_by_computer,
                    t.number AS modified_by_task_number
             FROM goal_files f
             LEFT JOIN sessions s ON s.id = f.modified_by_session
             LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
             WHERE f.goal_id = $1
               AND f.parent = $2
               AND f.path <> $2
               AND ($3::text IS NULL OR f.path > $3)
             ORDER BY f.path ASC
             LIMIT $4",
        )
        .bind(goal_id.as_uuid())
        .bind(dir)
        .bind(cursor)
        .bind(fetch_limit)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in &rows {
            entries.push(entry_from_row(row)?);
        }
        let next_cursor = if entries.len() as u32 > limit {
            entries.truncate(limit as usize);
            entries.last().map(|entry| entry.path.clone())
        } else {
            None
        };
        Ok(GoalFilePage {
            entries,
            next_cursor,
        })
    }

    /// Returns a goal's usage against both quotas.
    pub async fn usage(&self, goal_id: GoalId) -> Result<GoalFileUsage, GoalFileError> {
        let row = sqlx::query(
            "SELECT g.quota_bytes, g.quota_entries,
                    COALESCE((SELECT sum(f.size) FILTER (WHERE f.kind = 'file')
                              FROM goal_files f WHERE f.goal_id = g.id), 0)::bigint
                        AS used_bytes,
                    (SELECT count(*) FROM goal_files f
                     WHERE f.goal_id = g.id AND f.path <> '/')::bigint AS used_entries
             FROM goals g
             WHERE g.id = $1",
        )
        .bind(goal_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        Ok(GoalFileUsage {
            used_bytes: non_negative(row.try_get::<i64, _>("used_bytes").store()?)?,
            used_entries: non_negative(row.try_get::<i64, _>("used_entries").store()?)?,
            quota_bytes: non_negative(row.try_get::<i64, _>("quota_bytes").store()?)?,
            quota_entries: non_negative(row.try_get::<i64, _>("quota_entries").store()?)?,
        })
    }

    /// Creates an empty file, or replaces an existing file.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        goal_id: GoalId,
        path: &str,
        mode: u32,
        exclusive: bool,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalFileEntry, GoalFileError> {
        validate_goal_file_path(path)?;
        if path == "/" {
            return Err(GoalFileError::BadRequest(
                "cannot create the root directory".to_owned(),
            ));
        }
        let parent = parent_of(path);
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        ensure_parent_dir(&mut tx, goal_id, &parent).await?;
        let existing = load_entry_tx(&mut tx, goal_id, path).await?;
        if let Some(entry) = &existing
            && (exclusive || entry.kind != GoalFileKind::File)
        {
            return Err(GoalFileError::Exists);
        }
        check_file_quota(&mut tx, goal_id, &goal, existing.as_ref(), 0).await?;
        let version = next_version(&mut tx, goal_id).await?;
        let object_id = GoalFileObjectId::new();
        let key = goal_file_object_key(goal_id, object_id);
        self.blobs
            .put(&key, Bytes::new())
            .await
            .map_err(GoalFileError::from)?;
        let write_result: Result<OffsetDateTime, GoalFileError> = async {
            if let Some(entry) = &existing {
                release_object(&mut tx, goal_id, entry.object_id).await?;
            }
            sqlx::query(
                "INSERT INTO goal_file_objects (id, goal_id, size, created_at, committed_at)
                 VALUES ($1, $2, 0, now(), now())",
            )
            .bind(object_id.as_uuid())
            .bind(goal_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            let empty_sha = Sha256::digest([]).to_vec();
            let modified_at: OffsetDateTime = sqlx::query_scalar(
                "INSERT INTO goal_files
                 (goal_id, path, parent, kind, object_id, size, sha256, mode, version,
                  base_version, modified_at, modified_by_session, modified_by_user,
                  modified_by_computer)
                 VALUES ($1, $2, $3, 'file', $4, 0, $5, $6, $7, NULL, now(), $8, $9, $10)
                 ON CONFLICT (goal_id, path) DO UPDATE SET
                     parent = EXCLUDED.parent,
                     kind = 'file',
                     object_id = EXCLUDED.object_id,
                     size = 0,
                     sha256 = EXCLUDED.sha256,
                     mode = EXCLUDED.mode,
                     version = EXCLUDED.version,
                     base_version = NULL,
                     modified_at = now(),
                     modified_by_session = EXCLUDED.modified_by_session,
                     modified_by_user = EXCLUDED.modified_by_user,
                     modified_by_computer = EXCLUDED.modified_by_computer
                 RETURNING modified_at",
            )
            .bind(goal_id.as_uuid())
            .bind(path)
            .bind(&parent)
            .bind(object_id.as_uuid())
            .bind(&empty_sha)
            .bind(
                i32::try_from(mode)
                    .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))?,
            )
            .bind(version_i64(version)?)
            .bind(author.session.map(|id| id.as_uuid()))
            .bind(author.user.map(|id| id.as_uuid()))
            .bind(author.computer.map(|id| id.as_uuid()))
            .fetch_one(&mut *tx)
            .await
            .store()?;
            record_change(
                &self.db,
                &mut tx,
                goal.org_id,
                actor,
                AuditAction::GoalFileWritten,
                goal_id,
                serde_json::json!({
                    "path": path,
                    "size": 0,
                    "version": version,
                }),
                context,
            )
            .await?;
            Ok(modified_at)
        }
        .await;
        let modified_at = match write_result {
            Ok(modified_at) => modified_at,
            Err(error) => {
                let _ = self.blobs.delete(&key).await;
                return Err(error);
            }
        };
        if let Err(error) = tx.commit().await {
            let _ = self.blobs.delete(&key).await;
            return Err(GoalFileError::from(store_error(error)));
        }
        Ok(GoalFileEntry {
            path: path.to_owned(),
            parent,
            kind: GoalFileKind::File,
            object_id: Some(object_id),
            size: 0,
            sha256: Some(Sha256::digest([]).to_vec()),
            mode,
            version,
            base_version: None,
            modified_at,
            modified_by_session: author.session,
            modified_by_user: author.user,
            modified_by_computer: author.computer,
            modified_by_task_number: None,
        })
    }

    /// Creates an empty directory.
    pub async fn mkdir_audited(
        &self,
        goal_id: GoalId,
        path: &str,
        mode: u32,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalFileEntry, GoalFileError> {
        validate_goal_file_path(path)?;
        if path == "/" {
            return Err(GoalFileError::Exists);
        }
        let parent = parent_of(path);
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        ensure_parent_dir(&mut tx, goal_id, &parent).await?;
        if load_entry_tx(&mut tx, goal_id, path).await?.is_some() {
            return Err(GoalFileError::Exists);
        }
        check_entry_quota(&mut tx, goal_id, &goal).await?;
        let version = next_version(&mut tx, goal_id).await?;
        let mode_i32 = i32::try_from(mode)
            .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))?;
        let modified_at: OffsetDateTime = sqlx::query_scalar(
            "INSERT INTO goal_files
             (goal_id, path, parent, kind, object_id, size, sha256, mode, version,
              base_version, modified_at, modified_by_session, modified_by_user,
              modified_by_computer)
             VALUES ($1, $2, $3, 'dir', NULL, 0, NULL, $4, $5, NULL, now(), $6, $7, $8)
             RETURNING modified_at",
        )
        .bind(goal_id.as_uuid())
        .bind(path)
        .bind(&parent)
        .bind(mode_i32)
        .bind(version_i64(version)?)
        .bind(author.session.map(|id| id.as_uuid()))
        .bind(author.user.map(|id| id.as_uuid()))
        .bind(author.computer.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .store()?;
        record_change(
            &self.db,
            &mut tx,
            goal.org_id,
            actor,
            AuditAction::GoalFileWritten,
            goal_id,
            serde_json::json!({
                "path": path,
                "size": 0,
                "version": version,
            }),
            context,
        )
        .await?;
        tx.commit().await.store()?;
        Ok(GoalFileEntry {
            path: path.to_owned(),
            parent,
            kind: GoalFileKind::Dir,
            object_id: None,
            size: 0,
            sha256: None,
            mode,
            version,
            base_version: None,
            modified_at,
            modified_by_session: author.session,
            modified_by_user: author.user,
            modified_by_computer: author.computer,
            modified_by_task_number: None,
        })
    }

    /// Deletes a file or an empty directory.
    pub async fn remove_audited(
        &self,
        goal_id: GoalId,
        path: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(), GoalFileError> {
        validate_goal_file_path(path)?;
        if path == "/" {
            return Err(GoalFileError::BadRequest(
                "cannot remove the root directory".to_owned(),
            ));
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        let existing = load_entry_tx(&mut tx, goal_id, path)
            .await?
            .ok_or(GoalFileError::NotFound)?;
        if existing.kind == GoalFileKind::Dir {
            let has_children: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM goal_files
                     WHERE goal_id = $1 AND parent = $2 AND path <> $2
                 )",
            )
            .bind(goal_id.as_uuid())
            .bind(path)
            .fetch_one(&mut *tx)
            .await
            .store()?;
            if has_children {
                return Err(GoalFileError::NotEmpty);
            }
        }
        if existing.kind == GoalFileKind::File {
            release_object(&mut tx, goal_id, existing.object_id).await?;
        }
        sqlx::query(
            "DELETE FROM goal_files
             WHERE goal_id = $1 AND path = $2",
        )
        .bind(goal_id.as_uuid())
        .bind(path)
        .execute(&mut *tx)
        .await
        .store()?;
        let _ = next_version(&mut tx, goal_id).await?;
        record_change(
            &self.db,
            &mut tx,
            goal.org_id,
            actor,
            AuditAction::GoalFileDeleted,
            goal_id,
            serde_json::json!({"path": path}),
            context,
        )
        .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Renames a file or whole directory tree atomically.
    #[allow(clippy::too_many_arguments)]
    pub async fn rename_audited(
        &self,
        goal_id: GoalId,
        from: &str,
        to: &str,
        replace: bool,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalFileEntry, GoalFileError> {
        validate_goal_file_path(from)?;
        validate_goal_file_path(to)?;
        if from == "/" || to == "/" {
            return Err(GoalFileError::BadRequest(
                "cannot rename the root directory".to_owned(),
            ));
        }
        if from == to {
            return Err(GoalFileError::BadRequest(
                "source and destination are the same".to_owned(),
            ));
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        let source = load_entry_tx(&mut tx, goal_id, from)
            .await?
            .ok_or(GoalFileError::NotFound)?;
        if source.kind == GoalFileKind::Dir && to.starts_with(&format!("{from}/")) {
            return Err(GoalFileError::BadRequest(
                "cannot move a directory into itself".to_owned(),
            ));
        }
        let to_parent = parent_of(to);
        ensure_parent_dir(&mut tx, goal_id, &to_parent).await?;
        if let Some(dest) = load_entry_tx(&mut tx, goal_id, to).await? {
            if !replace {
                return Err(GoalFileError::Exists);
            }
            match (source.kind, dest.kind) {
                (GoalFileKind::File, GoalFileKind::File) => {
                    release_object(&mut tx, goal_id, dest.object_id).await?;
                    sqlx::query(
                        "DELETE FROM goal_files
                         WHERE goal_id = $1 AND path = $2",
                    )
                    .bind(goal_id.as_uuid())
                    .bind(to)
                    .execute(&mut *tx)
                    .await
                    .store()?;
                }
                (GoalFileKind::Dir, GoalFileKind::Dir) => {
                    let has_children: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                             SELECT 1 FROM goal_files
                             WHERE goal_id = $1 AND parent = $2 AND path <> $2
                         )",
                    )
                    .bind(goal_id.as_uuid())
                    .bind(to)
                    .fetch_one(&mut *tx)
                    .await
                    .store()?;
                    if has_children {
                        return Err(GoalFileError::NotEmpty);
                    }
                    sqlx::query(
                        "DELETE FROM goal_files
                         WHERE goal_id = $1 AND path = $2",
                    )
                    .bind(goal_id.as_uuid())
                    .bind(to)
                    .execute(&mut *tx)
                    .await
                    .store()?;
                }
                _ => {
                    return Err(GoalFileError::Conflict(
                        "cannot replace an entry of a different kind".to_owned(),
                    ));
                }
            }
        }
        let version = next_version(&mut tx, goal_id).await?;
        sqlx::query(
            "UPDATE goal_files
             SET path = $3 || substr(path, char_length($2) + 1),
                 parent = CASE
                     WHEN path = $2 THEN $4
                     ELSE $3 || substr(parent, char_length($2) + 1)
                 END,
                 version = $5,
                 modified_at = now(),
                 modified_by_session = $6,
                 modified_by_user = $7,
                 modified_by_computer = $8
             WHERE goal_id = $1
               AND (path = $2 OR starts_with(path, $2 || '/'))",
        )
        .bind(goal_id.as_uuid())
        .bind(from)
        .bind(to)
        .bind(&to_parent)
        .bind(version_i64(version)?)
        .bind(author.session.map(|id| id.as_uuid()))
        .bind(author.user.map(|id| id.as_uuid()))
        .bind(author.computer.map(|id| id.as_uuid()))
        .execute(&mut *tx)
        .await
        .store()?;
        record_change(
            &self.db,
            &mut tx,
            goal.org_id,
            actor,
            AuditAction::GoalFileRenamed,
            goal_id,
            serde_json::json!({"from": from, "to": to}),
            context,
        )
        .await?;
        tx.commit().await.store()?;
        self.stat(goal_id, to).await
    }

    /// Begins an upload after checking size and quotas.
    pub async fn begin_upload(
        &self,
        goal_id: GoalId,
        new: NewGoalUpload,
    ) -> Result<StartedUpload, GoalFileError> {
        validate_goal_file_path(&new.path)?;
        if new.path == "/" {
            return Err(GoalFileError::BadRequest(
                "cannot upload over the root directory".to_owned(),
            ));
        }
        if new.size > MAX_GOAL_FILE_BYTES {
            return Err(GoalFileError::TooLarge);
        }
        let parent = parent_of(&new.path);
        let object_id = GoalFileObjectId::new();
        let upload_id = GoalUploadId::new();
        let key = goal_file_staging_key(goal_id, object_id);
        let put_url = self
            .blobs
            .presign_put(&key, PRESIGN_TTL)
            .await
            .map_err(GoalFileError::from)?;
        let direct = put_url.is_none();
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        ensure_parent_dir(&mut tx, goal_id, &parent).await?;
        let existing = load_entry_tx(&mut tx, goal_id, &new.path).await?;
        if let Some(entry) = &existing
            && entry.kind != GoalFileKind::File
        {
            return Err(GoalFileError::Conflict("path is a directory".to_owned()));
        }
        check_file_quota(&mut tx, goal_id, &goal, existing.as_ref(), new.size).await?;
        let size_i64 = version_i64(new.size)?;
        sqlx::query(
            "INSERT INTO goal_file_objects (id, goal_id, size, created_at)
             VALUES ($1, $2, $3, now())",
        )
        .bind(object_id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(size_i64)
        .execute(&mut *tx)
        .await
        .store()?;
        let declared_sha = new.sha256.map(|digest| digest.to_vec());
        let mode_i32 = new
            .mode
            .map(|mode| {
                i32::try_from(mode)
                    .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))
            })
            .transpose()?;
        let base_i64 = new.base_version.map(version_i64).transpose()?;
        sqlx::query(
            "INSERT INTO goal_file_uploads
             (id, goal_id, object_id, path, declared_size, declared_sha256, mode,
              base_version, direct, session_id, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now())",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(object_id.as_uuid())
        .bind(&new.path)
        .bind(size_i64)
        .bind(&declared_sha)
        .bind(mode_i32)
        .bind(base_i64)
        .bind(direct)
        .bind(new.session_id.map(|id| id.as_uuid()))
        .execute(&mut *tx)
        .await
        .store()?;
        tx.commit().await.store()?;
        Ok(StartedUpload {
            upload_id,
            object_id,
            size: new.size,
            put_url,
        })
    }

    /// Returns the session id recorded when an upload began.
    pub async fn upload_session_id(
        &self,
        goal_id: GoalId,
        upload_id: GoalUploadId,
    ) -> Result<Option<SessionId>, GoalFileError> {
        let row = sqlx::query(
            "SELECT session_id
             FROM goal_file_uploads
             WHERE id = $1 AND goal_id = $2",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        Ok(row
            .try_get::<Option<Uuid>, _>("session_id")
            .store()?
            .map(SessionId::from_uuid))
    }

    /// Streams an upload's bytes into the blob store for a direct upload.
    pub async fn put_upload_stream(
        &self,
        goal_id: GoalId,
        upload_id: GoalUploadId,
        body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> Result<GoalFileUploadRecord, GoalFileError> {
        let row = sqlx::query(
            "SELECT id, goal_id, object_id, path, declared_size, declared_sha256, size,
                    server_sha256, mode, base_version, direct, session_id, created_at,
                    committed_at, committed_version
             FROM goal_file_uploads
             WHERE id = $1 AND goal_id = $2",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        let upload = upload_from_row(&row)?;
        if upload.committed_at.is_some() {
            return Err(GoalFileError::Conflict(
                "upload already committed".to_owned(),
            ));
        }
        if !upload.direct {
            return Err(GoalFileError::Conflict(
                "upload expects a presigned put".to_owned(),
            ));
        }
        let key = goal_file_staging_key(goal_id, upload.object_id);
        let stats = Arc::new(Mutex::new(StreamStats {
            hasher: Some(Sha256::new()),
            size: 0,
            too_large: false,
        }));
        let wrapped = wrap_upload_stream(body, Arc::clone(&stats));
        let put_result = self.blobs.put_stream(&key, wrapped).await;
        let (size, sha256, too_large) = {
            let mut guard = lock(&stats);
            let sha = guard
                .hasher
                .take()
                .map(|hasher| hasher.finalize().to_vec())
                .unwrap_or_default();
            (guard.size, sha, guard.too_large)
        };
        if too_large {
            let _ = self.blobs.delete(&key).await;
            return Err(GoalFileError::TooLarge);
        }
        if let Err(error) = put_result {
            return Err(GoalFileError::from(error));
        }
        let size_i64 = version_i64(size)?;
        let updated = sqlx::query(
            "UPDATE goal_file_uploads
             SET size = $3, server_sha256 = $4
             WHERE id = $1 AND goal_id = $2 AND committed_at IS NULL",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(size_i64)
        .bind(&sha256)
        .execute(self.db.pool())
        .await
        .store()?;
        if updated.rows_affected() == 0 {
            let _ = self.blobs.delete(&key).await;
            return Err(GoalFileError::Conflict(
                "upload already committed".to_owned(),
            ));
        }
        Ok(GoalFileUploadRecord {
            upload_id,
            object_id: upload.object_id,
            path: upload.path,
            size,
            sha256,
        })
    }

    async fn verify_upload_object(
        &self,
        goal_id: GoalId,
        upload: &UploadRow,
    ) -> Result<(u64, Option<Vec<u8>>), GoalFileError> {
        let key = goal_file_object_key(goal_id, upload.object_id);
        let mut offset = 0_u64;
        let mut total = 0_u64;
        let mut hasher = Sha256::new();
        loop {
            let end = offset.saturating_add(HASH_CHUNK_BYTES);
            let chunk = match self.blobs.get_range(&key, offset..end).await {
                Ok(chunk) => chunk,
                Err(StoreError::NotFound) => {
                    return Err(GoalFileError::Conflict(
                        "uploaded object is missing".to_owned(),
                    ));
                }
                Err(error) => return Err(GoalFileError::from(error)),
            };
            if chunk.is_empty() {
                break;
            }
            hasher.update(&chunk);
            let len = chunk.len() as u64;
            total = total.saturating_add(len);
            offset = offset.saturating_add(len);
            if total > MAX_GOAL_FILE_BYTES {
                return Err(GoalFileError::TooLarge);
            }
        }
        if total != upload.declared_size {
            return Err(GoalFileError::Conflict(
                "uploaded size does not match declared size".to_owned(),
            ));
        }
        let sha = hasher.finalize().to_vec();
        if let Some(declared) = &upload.declared_sha256
            && declared.as_slice() != sha.as_slice()
        {
            return Err(GoalFileError::Conflict(
                "uploaded sha256 does not match".to_owned(),
            ));
        }
        Ok((total, Some(sha)))
    }

    async fn committed_entry(
        &self,
        goal_id: GoalId,
        upload: &UploadRow,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let version = upload
            .committed_version
            .ok_or_else(|| GoalFileError::Conflict("upload has no committed version".to_owned()))?;
        let row = sqlx::query(
            "SELECT f.path, f.parent, f.kind, f.object_id, f.size, f.sha256,
                    f.mode, f.version, f.base_version, f.modified_at,
                    f.modified_by_session, f.modified_by_user, f.modified_by_computer,
                    t.number AS modified_by_task_number
             FROM goal_files f
             LEFT JOIN sessions s ON s.id = f.modified_by_session
             LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
             WHERE f.goal_id = $1 AND f.path = $2 AND f.version = $3",
        )
        .bind(goal_id.as_uuid())
        .bind(&upload.path)
        .bind(version_i64(version)?)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        if let Some(row) = row {
            return entry_from_row(&row);
        }
        let size = upload.size.unwrap_or(upload.declared_size);
        Ok(GoalFileEntry {
            path: upload.path.clone(),
            parent: parent_of(&upload.path),
            kind: GoalFileKind::File,
            object_id: Some(upload.object_id),
            size,
            sha256: upload
                .server_sha256
                .clone()
                .or_else(|| upload.declared_sha256.clone()),
            mode: upload.mode.unwrap_or(DEFAULT_FILE_MODE),
            version,
            base_version: upload.base_version,
            modified_at: upload.committed_at.unwrap_or(upload.created_at),
            modified_by_session: upload.session_id,
            modified_by_user: None,
            modified_by_computer: None,
            modified_by_task_number: None,
        })
    }

    /// Commits an uploaded object to its path, enforcing quotas again.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_upload_audited(
        &self,
        goal_id: GoalId,
        upload_id: GoalUploadId,
        base_version: Option<u64>,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let row = sqlx::query(
            "SELECT id, goal_id, object_id, path, declared_size, declared_sha256, size,
                    server_sha256, mode, base_version, direct, session_id, created_at,
                    committed_at, committed_version
             FROM goal_file_uploads
             WHERE id = $1 AND goal_id = $2",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        let upload = upload_from_row(&row)?;
        let staging_key = goal_file_staging_key(goal_id, upload.object_id);
        if upload.committed_at.is_some() {
            let _ = self.blobs.delete(&staging_key).await;
            return self.committed_entry(goal_id, &upload).await;
        }
        let parent = parent_of(&upload.path);
        let final_key = goal_file_object_key(goal_id, upload.object_id);
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        let locked_row = sqlx::query(
            "SELECT id, goal_id, object_id, path, declared_size, declared_sha256, size,
                    server_sha256, mode, base_version, direct, session_id, created_at,
                    committed_at, committed_version
             FROM goal_file_uploads
             WHERE id = $1 AND goal_id = $2
             FOR UPDATE",
        )
        .bind(upload_id.as_uuid())
        .bind(goal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        let locked = upload_from_row(&locked_row)?;
        if locked.committed_at.is_some() {
            tx.commit().await.store()?;
            let _ = self.blobs.delete(&staging_key).await;
            return self.committed_entry(goal_id, &locked).await;
        }
        let commit_result: Result<GoalFileEntry, GoalFileError> = async {
            ensure_parent_dir(&mut tx, goal_id, &parent).await?;
            let existing = load_entry_tx(&mut tx, goal_id, &locked.path).await?;
            if let Some(entry) = &existing
                && entry.kind != GoalFileKind::File
            {
                return Err(GoalFileError::Conflict("path is a directory".to_owned()));
            }
            check_file_quota(
                &mut tx,
                goal_id,
                &goal,
                existing.as_ref(),
                locked.declared_size,
            )
            .await?;
            match self
                .blobs
                .copy_if_not_exists(&staging_key, &final_key)
                .await
            {
                Ok(()) => {}
                Err(StoreError::Conflict(_)) => {}
                Err(StoreError::NotFound) => {
                    return Err(GoalFileError::Conflict(
                        "uploaded object is missing".to_owned(),
                    ));
                }
                Err(error) => return Err(GoalFileError::from(error)),
            }
            let (size, sha256) = self.verify_upload_object(goal_id, &locked).await?;
            let version = next_version(&mut tx, goal_id).await?;
            if let Some(entry) = &existing {
                release_object(&mut tx, goal_id, entry.object_id).await?;
            }
            let size_i64 = version_i64(size)?;
            let updated = sqlx::query(
                "UPDATE goal_file_objects
                 SET size = $2, committed_at = now()
                 WHERE id = $1 AND goal_id = $3 AND committed_at IS NULL",
            )
            .bind(locked.object_id.as_uuid())
            .bind(size_i64)
            .bind(goal_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            if updated.rows_affected() == 0 {
                return Err(GoalFileError::Conflict(
                    "uploaded object was already committed".to_owned(),
                ));
            }
            let mode = locked.mode.unwrap_or_else(|| {
                existing
                    .as_ref()
                    .map_or(DEFAULT_FILE_MODE, |entry| entry.mode)
            });
            let mode_i32 = i32::try_from(mode)
                .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))?;
            let recorded_base = base_version.or(locked.base_version);
            let base_i64 = recorded_base.map(version_i64).transpose()?;
            let modified_at: OffsetDateTime = sqlx::query_scalar(
                "INSERT INTO goal_files
                 (goal_id, path, parent, kind, object_id, size, sha256, mode, version,
                  base_version, modified_at, modified_by_session, modified_by_user,
                  modified_by_computer)
                 VALUES ($1, $2, $3, 'file', $4, $5, $6, $7, $8, $9, now(), $10, $11, $12)
                 ON CONFLICT (goal_id, path) DO UPDATE SET
                     parent = EXCLUDED.parent,
                     kind = 'file',
                     object_id = EXCLUDED.object_id,
                     size = EXCLUDED.size,
                     sha256 = EXCLUDED.sha256,
                     mode = EXCLUDED.mode,
                     version = EXCLUDED.version,
                     base_version = EXCLUDED.base_version,
                     modified_at = now(),
                     modified_by_session = EXCLUDED.modified_by_session,
                     modified_by_user = EXCLUDED.modified_by_user,
                     modified_by_computer = EXCLUDED.modified_by_computer
                 RETURNING modified_at",
            )
            .bind(goal_id.as_uuid())
            .bind(&locked.path)
            .bind(&parent)
            .bind(locked.object_id.as_uuid())
            .bind(size_i64)
            .bind(&sha256)
            .bind(mode_i32)
            .bind(version_i64(version)?)
            .bind(base_i64)
            .bind(author.session.map(|id| id.as_uuid()))
            .bind(author.user.map(|id| id.as_uuid()))
            .bind(author.computer.map(|id| id.as_uuid()))
            .fetch_one(&mut *tx)
            .await
            .store()?;
            sqlx::query(
                "UPDATE goal_file_uploads
                 SET size = $3, server_sha256 = COALESCE($4, server_sha256),
                     committed_at = now(), committed_version = $5
                 WHERE id = $1 AND goal_id = $2 AND committed_at IS NULL",
            )
            .bind(upload_id.as_uuid())
            .bind(goal_id.as_uuid())
            .bind(size_i64)
            .bind(&sha256)
            .bind(version_i64(version)?)
            .execute(&mut *tx)
            .await
            .store()?;
            record_change(
                &self.db,
                &mut tx,
                goal.org_id,
                actor,
                AuditAction::GoalFileWritten,
                goal_id,
                serde_json::json!({
                    "path": locked.path,
                    "size": size,
                    "version": version,
                }),
                context,
            )
            .await?;
            Ok(GoalFileEntry {
                path: locked.path,
                parent,
                kind: GoalFileKind::File,
                object_id: Some(locked.object_id),
                size,
                sha256,
                mode,
                version,
                base_version: recorded_base,
                modified_at,
                modified_by_session: author.session,
                modified_by_user: author.user,
                modified_by_computer: author.computer,
                modified_by_task_number: None,
            })
        }
        .await;
        let entry = match commit_result {
            Ok(entry) => entry,
            Err(error) => {
                let _ = self.blobs.delete(&final_key).await;
                return Err(error);
            }
        };
        if let Err(error) = tx.commit().await {
            let _ = self.blobs.delete(&final_key).await;
            return Err(GoalFileError::from(store_error(error)));
        }
        let _ = self.blobs.delete(&staging_key).await;
        Ok(entry)
    }

    /// Streams content into a new object and commits it, creating missing parents.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_content_stream_audited(
        &self,
        goal_id: GoalId,
        path: &str,
        mode: Option<u32>,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
        body: BoxStream<'static, StoreResult<Bytes>>,
    ) -> Result<GoalFileEntry, GoalFileError> {
        validate_goal_file_path(path)?;
        if path == "/" {
            return Err(GoalFileError::BadRequest(
                "cannot replace the root directory".to_owned(),
            ));
        }
        let parent = parent_of(path);
        let object_id = GoalFileObjectId::new();
        let key = goal_file_object_key(goal_id, object_id);
        let stats = Arc::new(Mutex::new(StreamStats {
            hasher: Some(Sha256::new()),
            size: 0,
            too_large: false,
        }));
        let wrapped = wrap_upload_stream(body, Arc::clone(&stats));
        let put_result = self.blobs.put_stream(&key, wrapped).await;
        let (size, sha256, too_large) = {
            let mut guard = lock(&stats);
            let sha = guard
                .hasher
                .take()
                .map(|hasher| hasher.finalize().to_vec())
                .unwrap_or_default();
            (guard.size, sha, guard.too_large)
        };
        if too_large {
            let _ = self.blobs.delete(&key).await;
            return Err(GoalFileError::TooLarge);
        }
        if let Err(error) = put_result {
            return Err(GoalFileError::from(error));
        }
        let commit_result = self
            .commit_streamed_object(
                goal_id, path, &parent, object_id, size, sha256, mode, author, actor, context,
            )
            .await;
        if commit_result.is_err() {
            let _ = self.blobs.delete(&key).await;
        }
        commit_result
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_streamed_object(
        &self,
        goal_id: GoalId,
        path: &str,
        parent: &str,
        object_id: GoalFileObjectId,
        size: u64,
        sha256: Vec<u8>,
        mode: Option<u32>,
        author: GoalFileAuthor,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let goal = lock_goal(&mut tx, goal_id).await?;
        for dir in ancestor_dirs(path) {
            let existing = load_entry_tx(&mut tx, goal_id, &dir).await?;
            match existing {
                Some(entry) if entry.kind == GoalFileKind::Dir => {}
                Some(_) => {
                    return Err(GoalFileError::BadRequest(
                        "parent is not a directory".to_owned(),
                    ));
                }
                None => {
                    check_entry_quota(&mut tx, goal_id, &goal).await?;
                    let version = next_version(&mut tx, goal_id).await?;
                    let dir_parent = parent_of(&dir);
                    sqlx::query(
                        "INSERT INTO goal_files
                         (goal_id, path, parent, kind, object_id, size, sha256, mode,
                          version, base_version, modified_at, modified_by_session,
                          modified_by_user, modified_by_computer)
                         VALUES ($1, $2, $3, 'dir', NULL, 0, NULL, $4, $5, NULL,
                                 now(), $6, $7, $8)",
                    )
                    .bind(goal_id.as_uuid())
                    .bind(&dir)
                    .bind(&dir_parent)
                    .bind(i32::try_from(DEFAULT_DIR_MODE).map_err(|error| {
                        GoalFileError::Store(StoreError::Backend(Box::new(error)))
                    })?)
                    .bind(version_i64(version)?)
                    .bind(author.session.map(|id| id.as_uuid()))
                    .bind(author.user.map(|id| id.as_uuid()))
                    .bind(author.computer.map(|id| id.as_uuid()))
                    .execute(&mut *tx)
                    .await
                    .store()?;
                    record_change(
                        &self.db,
                        &mut tx,
                        goal.org_id,
                        actor,
                        AuditAction::GoalFileWritten,
                        goal_id,
                        serde_json::json!({
                            "path": dir,
                            "size": 0,
                            "version": version,
                        }),
                        context,
                    )
                    .await?;
                }
            }
        }
        let existing = load_entry_tx(&mut tx, goal_id, path).await?;
        if let Some(entry) = &existing
            && entry.kind != GoalFileKind::File
        {
            return Err(GoalFileError::Conflict("path is a directory".to_owned()));
        }
        check_file_quota(&mut tx, goal_id, &goal, existing.as_ref(), size).await?;
        let version = next_version(&mut tx, goal_id).await?;
        if let Some(entry) = &existing {
            release_object(&mut tx, goal_id, entry.object_id).await?;
        }
        let size_i64 = version_i64(size)?;
        sqlx::query(
            "INSERT INTO goal_file_objects (id, goal_id, size, created_at, committed_at)
             VALUES ($1, $2, $3, now(), now())",
        )
        .bind(object_id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(size_i64)
        .execute(&mut *tx)
        .await
        .store()?;
        let final_mode = mode.unwrap_or_else(|| {
            existing
                .as_ref()
                .map_or(DEFAULT_FILE_MODE, |entry| entry.mode)
        });
        let mode_i32 = i32::try_from(final_mode)
            .map_err(|error| GoalFileError::Store(StoreError::Backend(Box::new(error))))?;
        let modified_at: OffsetDateTime = sqlx::query_scalar(
            "INSERT INTO goal_files
             (goal_id, path, parent, kind, object_id, size, sha256, mode, version,
              base_version, modified_at, modified_by_session, modified_by_user,
              modified_by_computer)
             VALUES ($1, $2, $3, 'file', $4, $5, $6, $7, $8, NULL, now(), $9, $10, $11)
             ON CONFLICT (goal_id, path) DO UPDATE SET
                 parent = EXCLUDED.parent,
                 kind = 'file',
                 object_id = EXCLUDED.object_id,
                 size = EXCLUDED.size,
                 sha256 = EXCLUDED.sha256,
                 mode = EXCLUDED.mode,
                 version = EXCLUDED.version,
                 base_version = NULL,
                 modified_at = now(),
                 modified_by_session = EXCLUDED.modified_by_session,
                 modified_by_user = EXCLUDED.modified_by_user,
                 modified_by_computer = EXCLUDED.modified_by_computer
             RETURNING modified_at",
        )
        .bind(goal_id.as_uuid())
        .bind(path)
        .bind(parent)
        .bind(object_id.as_uuid())
        .bind(size_i64)
        .bind(&sha256)
        .bind(mode_i32)
        .bind(version_i64(version)?)
        .bind(author.session.map(|id| id.as_uuid()))
        .bind(author.user.map(|id| id.as_uuid()))
        .bind(author.computer.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .store()?;
        record_change(
            &self.db,
            &mut tx,
            goal.org_id,
            actor,
            AuditAction::GoalFileWritten,
            goal_id,
            serde_json::json!({
                "path": path,
                "size": size,
                "version": version,
            }),
            context,
        )
        .await?;
        tx.commit().await.store()?;
        Ok(GoalFileEntry {
            path: path.to_owned(),
            parent: parent.to_owned(),
            kind: GoalFileKind::File,
            object_id: Some(object_id),
            size,
            sha256: Some(sha256),
            mode: final_mode,
            version,
            base_version: None,
            modified_at,
            modified_by_session: author.session,
            modified_by_user: author.user,
            modified_by_computer: author.computer,
            modified_by_task_number: None,
        })
    }

    /// Returns whether an object belongs to a goal.
    pub async fn object_belongs_to_goal(
        &self,
        goal_id: GoalId,
        object_id: GoalFileObjectId,
    ) -> Result<bool, GoalFileError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM goal_file_objects
                 WHERE id = $1 AND goal_id = $2
             )",
        )
        .bind(object_id.as_uuid())
        .bind(goal_id.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(exists)
    }

    /// Changes a goal's storage quotas and records the change.
    pub async fn update_quotas_audited(
        &self,
        org: OrgId,
        goal_id: GoalId,
        quota_bytes: Option<i64>,
        quota_entries: Option<i64>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(i64, i64), GoalFileError> {
        if quota_bytes.is_some_and(|value| value < 0) {
            return Err(GoalFileError::BadRequest(
                "quota_bytes must not be negative".to_owned(),
            ));
        }
        if quota_entries.is_some_and(|value| value < 0) {
            return Err(GoalFileError::BadRequest(
                "quota_entries must not be negative".to_owned(),
            ));
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT quota_bytes, quota_entries
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalFileError::NotFound)?;
        let existing_bytes: i64 = row.try_get("quota_bytes").store()?;
        let existing_entries: i64 = row.try_get("quota_entries").store()?;
        let new_bytes = quota_bytes.unwrap_or(existing_bytes);
        let new_entries = quota_entries.unwrap_or(existing_entries);
        let mut changed = Vec::new();
        let mut before = serde_json::Map::new();
        let mut after = serde_json::Map::new();
        if new_bytes != existing_bytes {
            changed.push("quota_bytes");
            before.insert("quota_bytes".to_owned(), serde_json::json!(existing_bytes));
            after.insert("quota_bytes".to_owned(), serde_json::json!(new_bytes));
        }
        if new_entries != existing_entries {
            changed.push("quota_entries");
            before.insert(
                "quota_entries".to_owned(),
                serde_json::json!(existing_entries),
            );
            after.insert("quota_entries".to_owned(), serde_json::json!(new_entries));
        }
        if changed.is_empty() {
            tx.commit().await.store()?;
            return Ok((new_bytes, new_entries));
        }
        sqlx::query(
            "UPDATE goals
             SET quota_bytes = $2, quota_entries = $3, updated_at = now()
             WHERE id = $1",
        )
        .bind(goal_id.as_uuid())
        .bind(new_bytes)
        .bind(new_entries)
        .execute(&mut *tx)
        .await
        .store()?;
        record_change(
            &self.db,
            &mut tx,
            org,
            actor,
            AuditAction::GoalUpdated,
            goal_id,
            serde_json::json!({
                "changed": changed,
                "before": serde_json::Value::Object(before),
                "after": serde_json::Value::Object(after),
            }),
            context,
        )
        .await?;
        tx.commit().await.store()?;
        Ok((new_bytes, new_entries))
    }

    /// Deletes old released objects and stale uploads from blobs, then rows.
    pub async fn gc_once(&self) -> Result<GoalFileGcStats, GoalFileError> {
        let mut stats = GoalFileGcStats::default();
        let released = sqlx::query(
            "SELECT id, goal_id
             FROM goal_file_objects
             WHERE released_at IS NOT NULL
               AND released_at < now() - interval '1 hour'
             ORDER BY id ASC
             LIMIT $1",
        )
        .bind(GC_BATCH)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        for row in &released {
            let object_id = GoalFileObjectId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let goal_id = GoalId::from_uuid(row.try_get::<Uuid, _>("goal_id").store()?);
            let staging_key = goal_file_staging_key(goal_id, object_id);
            let key = goal_file_object_key(goal_id, object_id);
            self.blobs
                .delete(&staging_key)
                .await
                .map_err(GoalFileError::from)?;
            self.blobs.delete(&key).await.map_err(GoalFileError::from)?;
            sqlx::query(
                "DELETE FROM goal_file_objects
                 WHERE id = $1 AND goal_id = $2",
            )
            .bind(object_id.as_uuid())
            .bind(goal_id.as_uuid())
            .execute(self.db.pool())
            .await
            .store()?;
            stats.objects += 1;
        }
        let uploads = sqlx::query(
            "SELECT id, goal_id, object_id
             FROM goal_file_uploads
             WHERE committed_at IS NULL
               AND created_at < now() - interval '24 hours'
             ORDER BY id ASC
             LIMIT $1",
        )
        .bind(GC_BATCH)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        for row in &uploads {
            let upload_id = GoalUploadId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
            let object_id =
                GoalFileObjectId::from_uuid(row.try_get::<Uuid, _>("object_id").store()?);
            let goal_id = GoalId::from_uuid(row.try_get::<Uuid, _>("goal_id").store()?);
            let staging_key = goal_file_staging_key(goal_id, object_id);
            let key = goal_file_object_key(goal_id, object_id);
            self.blobs
                .delete(&staging_key)
                .await
                .map_err(GoalFileError::from)?;
            self.blobs.delete(&key).await.map_err(GoalFileError::from)?;
            let mut tx = self.db.pool().begin().await.store()?;
            sqlx::query(
                "DELETE FROM goal_file_uploads
                 WHERE id = $1 AND goal_id = $2",
            )
            .bind(upload_id.as_uuid())
            .bind(goal_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            sqlx::query(
                "DELETE FROM goal_file_objects
                 WHERE id = $1 AND goal_id = $2
                   AND NOT EXISTS (
                       SELECT 1 FROM goal_file_uploads u
                       WHERE u.object_id = goal_file_objects.id
                   )",
            )
            .bind(object_id.as_uuid())
            .bind(goal_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
            tx.commit().await.store()?;
            stats.uploads += 1;
        }
        let committed_uploads = sqlx::query(
            "SELECT goal_id, object_id
             FROM goal_file_uploads
             WHERE committed_at IS NOT NULL
               AND created_at > now() - interval '24 hours'
             ORDER BY id ASC
             LIMIT $1",
        )
        .bind(GC_BATCH)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        for row in &committed_uploads {
            let goal_id = GoalId::from_uuid(row.try_get::<Uuid, _>("goal_id").store()?);
            let object_id =
                GoalFileObjectId::from_uuid(row.try_get::<Uuid, _>("object_id").store()?);
            let staging_key = goal_file_staging_key(goal_id, object_id);
            self.blobs
                .delete(&staging_key)
                .await
                .map_err(GoalFileError::from)?;
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::{StreamExt, stream};
    use sf_core::{
        memory::MemoryBlobStore,
        store::{BlobStore, StoreResult},
    };
    use sha2::{Digest, Sha256};
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        audit::AuditContext,
        goals::{GoalStore, GoalVisibility, NewGoal, Placement},
        tenancy::Tenancy,
        testing::test_db,
    };

    struct Fixture {
        db: Db,
        store: GoalFileStore,
        blobs: Arc<MemoryBlobStore>,
        org: OrgId,
        project: sf_core::ids::ProjectId,
        user: UserId,
        goal: GoalId,
    }

    async fn fixture() -> Option<Fixture> {
        let db = test_db().await?;
        let tenancy = Tenancy::new(db.clone());
        let org = tenancy.create_org("acme", "Acme").await.expect("org");
        let user = tenancy
            .create_user("alice@example.com", "Alice", false)
            .await
            .expect("user");
        let project = tenancy
            .create_project(org.id, "web", "Web")
            .await
            .expect("project");
        let goal = GoalStore::new(db.clone())
            .create_audited(
                org.id,
                AuditActor::User(user.id),
                user.id,
                NewGoal {
                    project_id: project.id,
                    name: "Files".to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    default_placement: Placement::Fresh,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                    orchestrator_model: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("goal");
        let blobs = Arc::new(MemoryBlobStore::default());
        let store = GoalFileStore::new(db.clone(), blobs.clone());
        Some(Fixture {
            db,
            store,
            blobs,
            org: org.id,
            project: project.id,
            user: user.id,
            goal: goal.id,
        })
    }

    impl Fixture {
        async fn second_goal(&self) -> GoalId {
            GoalStore::new(self.db.clone())
                .create_audited(
                    self.org,
                    AuditActor::User(self.user),
                    self.user,
                    NewGoal {
                        project_id: self.project,
                        name: "Second".to_owned(),
                        visibility: GoalVisibility::Private,
                        minion_id: None,
                        image: None,
                        default_placement: Placement::Fresh,
                        max_agents: 5,
                        max_cost_micros: None,
                        max_run_cost_micros: None,
                        orchestrator_model: None,
                    },
                    &AuditContext::default(),
                )
                .await
                .expect("second goal")
                .id
        }

        async fn upload(&self, path: &str, data: &[u8]) -> Result<GoalFileEntry, GoalFileError> {
            let sha: [u8; 32] = Sha256::digest(data).into();
            let started = self
                .store
                .begin_upload(
                    self.goal,
                    NewGoalUpload {
                        path: path.to_owned(),
                        size: data.len() as u64,
                        sha256: Some(sha),
                        mode: None,
                        base_version: None,
                        session_id: None,
                    },
                )
                .await?;
            if started.put_url.is_some() {
                self.blobs
                    .put(
                        &goal_file_staging_key(self.goal, started.object_id),
                        Bytes::copy_from_slice(data),
                    )
                    .await
                    .expect("put blob");
            } else {
                self.store
                    .put_upload_stream(
                        self.goal,
                        started.upload_id,
                        stream::iter(vec![Ok(Bytes::copy_from_slice(data))]).boxed(),
                    )
                    .await?;
            }
            self.store
                .commit_upload_audited(
                    self.goal,
                    started.upload_id,
                    None,
                    GoalFileAuthor::user(self.user),
                    AuditActor::User(self.user),
                    &AuditContext::default(),
                )
                .await
        }

        async fn mkdir(&self, path: &str) -> Result<GoalFileEntry, GoalFileError> {
            self.store
                .mkdir_audited(
                    self.goal,
                    path,
                    0o755,
                    GoalFileAuthor::user(self.user),
                    AuditActor::User(self.user),
                    &AuditContext::default(),
                )
                .await
        }
    }

    #[test]
    fn path_validation_table() {
        let accepted = vec![
            "/".to_owned(),
            "/a".to_owned(),
            "/a.txt".to_owned(),
            "/dir/file".to_owned(),
            "/space name".to_owned(),
            "/a\\b".to_owned(),
            format!("/{}", "x".repeat(255)),
            format!("/{}", vec!["segment"; 50].join("/")),
        ];
        for path in accepted {
            assert!(
                validate_goal_file_path(&path).is_ok(),
                "expected {path:?} to be accepted"
            );
        }
        let long_segment = format!("/{}", "x".repeat(256));
        let long_path = format!("/{}", vec!["x".repeat(200); 21].join("/"));
        let refused = [
            String::new(),
            "relative".to_owned(),
            "/trailing/".to_owned(),
            "//double".to_owned(),
            "/a//b".to_owned(),
            "/./a".to_owned(),
            "/../a".to_owned(),
            "/a/.".to_owned(),
            "/a/..".to_owned(),
            "/nul\0byte".to_owned(),
            long_segment,
            long_path,
        ];
        for path in refused {
            assert!(
                matches!(
                    validate_goal_file_path(&path),
                    Err(GoalFileError::BadRequest(_))
                ),
                "expected {path:?} to be refused"
            );
        }
        assert!(validate_goal_file_path("/Case").is_ok());
        assert_ne!("/Case", "/case");
    }

    #[tokio::test]
    async fn exclusive_create_is_atomic_under_concurrency() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let mut handles = Vec::new();
        for _ in 0..20 {
            let store = fixture.store.clone();
            let goal = fixture.goal;
            let user = fixture.user;
            handles.push(tokio::spawn(async move {
                store
                    .create_audited(
                        goal,
                        "/claim",
                        0o644,
                        true,
                        GoalFileAuthor::user(user),
                        AuditActor::User(user),
                        &AuditContext::default(),
                    )
                    .await
            }));
        }
        let mut ok = 0;
        let mut exists = 0;
        for handle in handles {
            match handle.await.expect("task joins") {
                Ok(_) => ok += 1,
                Err(GoalFileError::Exists) => exists += 1,
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
        assert_eq!(ok, 1);
        assert_eq!(exists, 19);
    }

    #[tokio::test]
    async fn commit_replaces_contents_releases_old_object_and_is_idempotent() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let first = fixture
            .upload("/report.txt", b"first")
            .await
            .expect("first");
        assert_eq!(first.version, 1);
        let first_object = first.object_id.expect("object");
        let second = fixture
            .upload("/report.txt", b"second version")
            .await
            .expect("second");
        assert!(second.version > first.version);
        let second_object = second.object_id.expect("object");
        assert_ne!(first_object, second_object);

        let released: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT released_at FROM goal_file_objects WHERE id = $1")
                .bind(first_object.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("old object");
        assert!(released.is_some());
        let current_released: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT released_at FROM goal_file_objects WHERE id = $1")
                .bind(second_object.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("new object");
        assert!(current_released.is_none());

        let stored = fixture
            .blobs
            .get(&goal_file_object_key(fixture.goal, second_object))
            .await
            .expect("stored bytes");
        assert_eq!(stored.as_ref(), b"second version");

        let started = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/report.txt".to_owned(),
                    size: 5,
                    sha256: Some(Sha256::digest(b"retry").into()),
                    mode: None,
                    base_version: Some(second.version),
                    session_id: None,
                },
            )
            .await
            .expect("begin");
        fixture
            .store
            .put_upload_stream(
                fixture.goal,
                started.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"retry"))]).boxed(),
            )
            .await
            .expect("put");
        let committed = fixture
            .store
            .commit_upload_audited(
                fixture.goal,
                started.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("commit");
        let written_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'goal_file.written'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .expect("count");
        let retried = fixture
            .store
            .commit_upload_audited(
                fixture.goal,
                started.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("retry commit");
        assert_eq!(retried.version, committed.version);
        assert_eq!(retried.object_id, committed.object_id);
        let written_after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'goal_file.written'",
        )
        .fetch_one(fixture.db.pool())
        .await
        .expect("count");
        assert_eq!(written_after, written_before);
    }

    #[tokio::test]
    async fn concurrent_commits_leave_one_consistent_winner() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let mut uploads = Vec::new();
        for data in [&b"alpha"[..], &b"bravo"[..]] {
            let started = fixture
                .store
                .begin_upload(
                    fixture.goal,
                    NewGoalUpload {
                        path: "/same.txt".to_owned(),
                        size: data.len() as u64,
                        sha256: Some(Sha256::digest(data).into()),
                        mode: None,
                        base_version: None,
                        session_id: None,
                    },
                )
                .await
                .expect("begin");
            fixture
                .store
                .put_upload_stream(
                    fixture.goal,
                    started.upload_id,
                    stream::iter(vec![Ok(Bytes::copy_from_slice(data))]).boxed(),
                )
                .await
                .expect("put");
            uploads.push((started, data.to_vec()));
        }
        let mut handles = Vec::new();
        for (started, _) in &uploads {
            let store = fixture.store.clone();
            let goal = fixture.goal;
            let user = fixture.user;
            let upload_id = started.upload_id;
            handles.push(tokio::spawn(async move {
                store
                    .commit_upload_audited(
                        goal,
                        upload_id,
                        None,
                        GoalFileAuthor::user(user),
                        AuditActor::User(user),
                        &AuditContext::default(),
                    )
                    .await
            }));
        }
        for handle in handles {
            handle.await.expect("join").expect("commit succeeds");
        }
        let entry = fixture
            .store
            .stat(fixture.goal, "/same.txt")
            .await
            .expect("stat");
        let object = entry.object_id.expect("object");
        let winning = uploads
            .iter()
            .find(|(started, _)| started.object_id == object)
            .expect("winner is one of the uploads");
        let stored = fixture
            .blobs
            .get(&goal_file_object_key(fixture.goal, object))
            .await
            .expect("stored");
        assert_eq!(stored.as_ref(), winning.1.as_slice());
        assert_eq!(entry.size as usize, winning.1.len());
        let loser = uploads
            .iter()
            .find(|(started, _)| started.object_id != object)
            .expect("loser");
        let released: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT released_at FROM goal_file_objects WHERE id = $1")
                .bind(loser.0.object_id.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("loser row");
        assert!(released.is_some());
    }

    #[tokio::test]
    async fn directory_rename_moves_subtree_and_checks_self_and_nonempty() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let dir = fixture.mkdir("/dir").await.expect("mkdir dir");
        let sub = fixture.mkdir("/dir/sub").await.expect("mkdir sub");
        let file = fixture.upload("/dir/a.txt", b"a").await.expect("upload a");
        let nested = fixture
            .upload("/dir/sub/b.txt", b"nested")
            .await
            .expect("upload b");
        let moved = fixture
            .store
            .rename_audited(
                fixture.goal,
                "/dir",
                "/moved",
                false,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("rename");
        assert_eq!(moved.path, "/moved");
        assert!(moved.version > dir.version);
        assert!(fixture.store.stat(fixture.goal, "/dir").await.is_err());
        let moved_sub = fixture
            .store
            .stat(fixture.goal, "/moved/sub")
            .await
            .expect("sub");
        assert_eq!(moved_sub.version, moved.version);
        assert_eq!(moved_sub.parent, "/moved");
        let moved_file = fixture
            .store
            .stat(fixture.goal, "/moved/a.txt")
            .await
            .expect("file");
        assert_eq!(moved_file.object_id, file.object_id);
        assert_eq!(moved_file.parent, "/moved");
        let moved_nested = fixture
            .store
            .stat(fixture.goal, "/moved/sub/b.txt")
            .await
            .expect("nested");
        assert_eq!(moved_nested.object_id, nested.object_id);
        assert_eq!(moved_nested.parent, "/moved/sub");
        assert!(moved_nested.version >= sub.version);

        let error = fixture
            .store
            .rename_audited(
                fixture.goal,
                "/moved",
                "/moved/inside",
                false,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect_err("cannot move into itself");
        assert!(matches!(error, GoalFileError::BadRequest(_)));

        let error = fixture
            .store
            .remove_audited(
                fixture.goal,
                "/moved",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect_err("non-empty");
        assert!(matches!(error, GoalFileError::NotEmpty));
        fixture
            .store
            .remove_audited(
                fixture.goal,
                "/moved/a.txt",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove a");
        fixture
            .store
            .remove_audited(
                fixture.goal,
                "/moved/sub/b.txt",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove b");
        fixture
            .store
            .remove_audited(
                fixture.goal,
                "/moved/sub",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove sub");
        fixture
            .store
            .remove_audited(
                fixture.goal,
                "/moved",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove moved");
    }

    #[tokio::test]
    async fn quotas_refuse_at_begin_and_commit_and_usage_updates_after_deletes() {
        let Some(fixture) = fixture().await else {
            return;
        };
        fixture
            .store
            .update_quotas_audited(
                fixture.org,
                fixture.goal,
                Some(10),
                Some(10),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("set quotas");
        let error = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/too-big".to_owned(),
                    size: 11,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect_err("too many bytes");
        assert!(matches!(error, GoalFileError::QuotaExceeded));
        let started = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/a".to_owned(),
                    size: 6,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin a");
        fixture
            .store
            .put_upload_stream(
                fixture.goal,
                started.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"abcdef"))]).boxed(),
            )
            .await
            .expect("put a");
        fixture
            .store
            .update_quotas_audited(
                fixture.org,
                fixture.goal,
                Some(4),
                Some(10),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("lower bytes quota");
        let error = fixture
            .store
            .commit_upload_audited(
                fixture.goal,
                started.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect_err("commit over bytes quota");
        assert!(matches!(error, GoalFileError::QuotaExceeded));

        let entries_begin_goal = fixture.second_goal().await;
        fixture
            .store
            .update_quotas_audited(
                fixture.org,
                entries_begin_goal,
                Some(1_000),
                Some(1),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("set entry begin quotas");
        fixture
            .store
            .create_audited(
                entries_begin_goal,
                "/used",
                0o644,
                false,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("fill entry quota");
        let error = fixture
            .store
            .begin_upload(
                entries_begin_goal,
                NewGoalUpload {
                    path: "/b".to_owned(),
                    size: 0,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect_err("too many entries at begin");
        assert!(matches!(error, GoalFileError::QuotaExceeded));

        let entries_commit_goal = fixture.second_goal().await;
        fixture
            .store
            .update_quotas_audited(
                fixture.org,
                entries_commit_goal,
                Some(1_000),
                Some(1),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("set entry commit quotas");
        let pending = fixture
            .store
            .begin_upload(
                entries_commit_goal,
                NewGoalUpload {
                    path: "/a".to_owned(),
                    size: 1,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin second");
        fixture
            .store
            .put_upload_stream(
                entries_commit_goal,
                pending.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"a"))]).boxed(),
            )
            .await
            .expect("put second");
        fixture
            .store
            .create_audited(
                entries_commit_goal,
                "/b",
                0o644,
                false,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("fill entry quota");
        let error = fixture
            .store
            .commit_upload_audited(
                entries_commit_goal,
                pending.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect_err("commit over entry quota");
        assert!(matches!(error, GoalFileError::QuotaExceeded));

        let usage_goal = fixture.second_goal().await;
        fixture
            .store
            .update_quotas_audited(
                fixture.org,
                usage_goal,
                Some(100),
                Some(100),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("set usage quotas");
        let store = GoalFileStore::new(fixture.db.clone(), fixture.blobs.clone());
        let sha_a: [u8; 32] = Sha256::digest(b"abc").into();
        let start_a = store
            .begin_upload(
                usage_goal,
                NewGoalUpload {
                    path: "/a".to_owned(),
                    size: 3,
                    sha256: Some(sha_a),
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin usage a");
        store
            .put_upload_stream(
                usage_goal,
                start_a.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"abc"))]).boxed(),
            )
            .await
            .expect("put usage a");
        store
            .commit_upload_audited(
                usage_goal,
                start_a.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("commit usage a");
        let sha_b: [u8; 32] = Sha256::digest(b"defg").into();
        let start_b = store
            .begin_upload(
                usage_goal,
                NewGoalUpload {
                    path: "/b".to_owned(),
                    size: 4,
                    sha256: Some(sha_b),
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin usage b");
        store
            .put_upload_stream(
                usage_goal,
                start_b.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"defg"))]).boxed(),
            )
            .await
            .expect("put usage b");
        store
            .commit_upload_audited(
                usage_goal,
                start_b.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("commit usage b");
        let usage = store.usage(usage_goal).await.expect("usage");
        assert_eq!(usage.used_bytes, 7);
        assert_eq!(usage.used_entries, 2);
        store
            .remove_audited(
                usage_goal,
                "/a",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove a");
        let usage = store.usage(usage_goal).await.expect("usage");
        assert_eq!(usage.used_bytes, 4);
        assert_eq!(usage.used_entries, 1);
        store
            .remove_audited(
                usage_goal,
                "/b",
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("remove b");
        let usage = store.usage(usage_goal).await.expect("usage");
        assert_eq!(usage.used_bytes, 0);
        assert_eq!(usage.used_entries, 0);
        let too_large = store
            .begin_upload(
                usage_goal,
                NewGoalUpload {
                    path: "/huge".to_owned(),
                    size: MAX_GOAL_FILE_BYTES + 1,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect_err("too large");
        assert!(matches!(too_large, GoalFileError::TooLarge));
    }

    #[tokio::test]
    async fn garbage_collection_deletes_only_old_enough_objects_and_uploads() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let first = fixture.upload("/file", b"one").await.expect("first");
        let second = fixture.upload("/file", b"two").await.expect("second");
        let third = fixture.upload("/file", b"three").await.expect("third");
        let old_released = first.object_id.expect("first object");
        let recent_released = second.object_id.expect("second object");
        let current = third.object_id.expect("third object");
        sqlx::query(
            "UPDATE goal_file_objects SET released_at = now() - interval '2 hours' WHERE id = $1",
        )
        .bind(old_released.as_uuid())
        .execute(fixture.db.pool())
        .await
        .expect("age old released");
        sqlx::query("UPDATE goal_file_objects SET released_at = now() - interval '30 minutes' WHERE id = $1")
            .bind(recent_released.as_uuid())
            .execute(fixture.db.pool())
            .await
            .expect("age recent released");
        let stale = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/stale".to_owned(),
                    size: 1,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin stale");
        let fresh = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/fresh".to_owned(),
                    size: 1,
                    sha256: None,
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin fresh");
        fixture
            .blobs
            .put(
                &goal_file_staging_key(fixture.goal, stale.object_id),
                Bytes::from_static(b"s"),
            )
            .await
            .expect("put stale");
        fixture
            .blobs
            .put(
                &goal_file_object_key(fixture.goal, stale.object_id),
                Bytes::from_static(b"failed final"),
            )
            .await
            .expect("put stale final");
        fixture
            .blobs
            .put(
                &goal_file_staging_key(fixture.goal, fresh.object_id),
                Bytes::from_static(b"f"),
            )
            .await
            .expect("put fresh");
        sqlx::query(
            "UPDATE goal_file_uploads SET created_at = now() - interval '25 hours' WHERE id = $1",
        )
        .bind(stale.upload_id.as_uuid())
        .execute(fixture.db.pool())
        .await
        .expect("age stale upload");
        sqlx::query(
            "UPDATE goal_file_uploads SET created_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(fresh.upload_id.as_uuid())
        .execute(fixture.db.pool())
        .await
        .expect("age fresh upload");

        let stats = fixture.store.gc_once().await.expect("gc");
        assert_eq!(stats.objects, 1);
        assert_eq!(stats.uploads, 1);

        let old_key = goal_file_object_key(fixture.goal, old_released);
        assert!(matches!(
            fixture.blobs.get(&old_key).await,
            Err(StoreError::NotFound)
        ));
        let recent_key = goal_file_object_key(fixture.goal, recent_released);
        assert!(fixture.blobs.get(&recent_key).await.is_ok());
        let current_key = goal_file_object_key(fixture.goal, current);
        assert!(fixture.blobs.get(&current_key).await.is_ok());
        let stale_key = goal_file_object_key(fixture.goal, stale.object_id);
        assert!(matches!(
            fixture.blobs.get(&stale_key).await,
            Err(StoreError::NotFound)
        ));
        let stale_staging_key = goal_file_staging_key(fixture.goal, stale.object_id);
        assert!(matches!(
            fixture.blobs.get(&stale_staging_key).await,
            Err(StoreError::NotFound)
        ));
        let fresh_key = goal_file_staging_key(fixture.goal, fresh.object_id);
        assert!(fixture.blobs.get(&fresh_key).await.is_ok());
        let old_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM goal_file_objects WHERE id = $1")
                .bind(old_released.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("count old");
        assert_eq!(old_rows, 0);
        let recent_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM goal_file_objects WHERE id = $1")
                .bind(recent_released.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("count recent");
        assert_eq!(recent_rows, 1);
        let stale_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM goal_file_uploads WHERE id = $1")
                .bind(stale.upload_id.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("count stale");
        assert_eq!(stale_rows, 0);
        let fresh_rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM goal_file_uploads WHERE id = $1")
                .bind(fresh.upload_id.as_uuid())
                .fetch_one(fixture.db.pool())
                .await
                .expect("count fresh");
        assert_eq!(fresh_rows, 1);
    }

    struct HookedStore {
        inner: MemoryBlobStore,
        final_key: String,
        content_len: u64,
        paused: AtomicBool,
        observe_put: AtomicBool,
        read_paused: Notify,
        allow_commit: Notify,
        put_done: Notify,
    }

    impl HookedStore {
        fn new(final_key: String, content_len: u64) -> Self {
            Self {
                inner: MemoryBlobStore::default(),
                final_key,
                content_len,
                paused: AtomicBool::new(false),
                observe_put: AtomicBool::new(false),
                read_paused: Notify::new(),
                allow_commit: Notify::new(),
                put_done: Notify::new(),
            }
        }
    }

    #[async_trait]
    impl BlobStore for HookedStore {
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
            if key == self.final_key
                && range.start >= self.content_len
                && !self.paused.swap(true, Ordering::SeqCst)
            {
                self.read_paused.notify_one();
                self.allow_commit.notified().await;
            }
            self.inner.get_range(key, range).await
        }

        async fn put_stream(
            &self,
            key: &str,
            body: BoxStream<'static, StoreResult<Bytes>>,
        ) -> StoreResult<()> {
            let result = self.inner.put_stream(key, body).await;
            if result.is_ok() && self.observe_put.swap(false, Ordering::SeqCst) {
                self.put_done.notify_one();
            }
            result
        }

        async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()> {
            self.inner.copy_if_not_exists(source, destination).await
        }

        async fn size(&self, key: &str) -> StoreResult<u64> {
            self.inner.size(key).await
        }

        async fn presign_get(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/get/{key}")))
        }

        async fn presign_put(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/put/{key}")))
        }
    }

    #[tokio::test]
    async fn concurrent_direct_upload_cannot_change_committed_content() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let data = b"committed contents";
        let racing = b"racing upload";
        let sha: [u8; 32] = Sha256::digest(data).into();
        let started = fixture
            .store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/race.txt".to_owned(),
                    size: data.len() as u64,
                    sha256: Some(sha),
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin");
        assert!(started.put_url.is_none());
        let final_key = goal_file_object_key(fixture.goal, started.object_id);
        let hooked = Arc::new(HookedStore::new(final_key.clone(), data.len() as u64));
        let store = GoalFileStore::new(fixture.db.clone(), hooked.clone());
        store
            .put_upload_stream(
                fixture.goal,
                started.upload_id,
                stream::iter(vec![Ok(Bytes::copy_from_slice(data))]).boxed(),
            )
            .await
            .expect("initial upload");
        let goal = fixture.goal;
        let upload_id = started.upload_id;
        let user = fixture.user;
        let commit_store = store.clone();
        let commit_task = tokio::spawn(async move {
            commit_store
                .commit_upload_audited(
                    goal,
                    upload_id,
                    None,
                    GoalFileAuthor::user(user),
                    AuditActor::User(user),
                    &AuditContext::default(),
                )
                .await
        });
        hooked.read_paused.notified().await;
        hooked.observe_put.store(true, Ordering::SeqCst);
        let upload_store = store.clone();
        let uploader = tokio::spawn(async move {
            upload_store
                .put_upload_stream(
                    goal,
                    upload_id,
                    stream::iter(vec![Ok(Bytes::copy_from_slice(racing))]).boxed(),
                )
                .await
        });
        hooked.put_done.notified().await;
        hooked.allow_commit.notify_one();
        let entry = commit_task.await.expect("commit task").expect("commit");
        let upload_result = uploader.await.expect("upload task");
        assert!(matches!(upload_result, Err(GoalFileError::Conflict(_))));
        assert_eq!(entry.size, data.len() as u64);
        assert_eq!(entry.sha256.as_deref(), Some(sha.as_slice()));
        let final_bytes = hooked.inner.get(&final_key).await.expect("final exists");
        assert_eq!(final_bytes.as_ref(), data);
        let stat = store.stat(goal, "/race.txt").await.expect("stat");
        assert_eq!(stat.sha256.as_deref(), Some(sha.as_slice()));
        assert_eq!(stat.object_id, Some(started.object_id));
        assert_eq!(stat.version, entry.version);
    }

    struct PresignStore {
        inner: MemoryBlobStore,
    }

    #[async_trait]
    impl BlobStore for PresignStore {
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

        async fn copy_if_not_exists(&self, source: &str, destination: &str) -> StoreResult<()> {
            self.inner.copy_if_not_exists(source, destination).await
        }

        async fn size(&self, key: &str) -> StoreResult<u64> {
            self.inner.size(key).await
        }

        async fn presign_get(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/get/{key}")))
        }

        async fn presign_put(&self, key: &str, _ttl: Duration) -> StoreResult<Option<String>> {
            Ok(Some(format!("https://blobs.test/put/{key}")))
        }
    }

    #[tokio::test]
    async fn presigned_upload_returns_url_and_commits_by_object_size() {
        let Some(fixture) = fixture().await else {
            return;
        };
        let blobs = Arc::new(PresignStore {
            inner: MemoryBlobStore::default(),
        });
        let store = GoalFileStore::new(fixture.db.clone(), blobs.clone());
        let data = b"presigned contents";
        let sha: [u8; 32] = Sha256::digest(data).into();
        let started = store
            .begin_upload(
                fixture.goal,
                NewGoalUpload {
                    path: "/presigned.txt".to_owned(),
                    size: data.len() as u64,
                    sha256: Some(sha),
                    mode: None,
                    base_version: None,
                    session_id: None,
                },
            )
            .await
            .expect("begin");
        let url = started.put_url.clone().expect("presigned url");
        let staging_key = goal_file_staging_key(fixture.goal, started.object_id);
        let final_key = goal_file_object_key(fixture.goal, started.object_id);
        assert!(url.starts_with("https://blobs.test/put/"));
        assert!(url.ends_with(&staging_key));
        let error = store
            .put_upload_stream(
                fixture.goal,
                started.upload_id,
                stream::iter(vec![Ok(Bytes::from_static(b"x"))]).boxed(),
            )
            .await
            .expect_err("direct put refused");
        assert!(matches!(error, GoalFileError::Conflict(_)));
        blobs
            .put(&staging_key, Bytes::copy_from_slice(data))
            .await
            .expect("put object");
        let entry = store
            .commit_upload_audited(
                fixture.goal,
                started.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("commit");
        assert_eq!(entry.size, data.len() as u64);
        let fetched = blobs.get(&final_key).await.expect("get");
        assert_eq!(fetched.as_ref(), data);
        assert!(matches!(
            blobs.get(&staging_key).await,
            Err(StoreError::NotFound)
        ));
        let before_replay = store
            .stat(fixture.goal, "/presigned.txt")
            .await
            .expect("stat");
        blobs
            .put(&staging_key, Bytes::from_static(b"replayed bytes"))
            .await
            .expect("replay presigned key");
        let after_replay = store
            .stat(fixture.goal, "/presigned.txt")
            .await
            .expect("stat");
        assert_eq!(before_replay, after_replay);
        let fetched = blobs.get(&final_key).await.expect("get after replay");
        assert_eq!(fetched.as_ref(), data);
        let recommitted = store
            .commit_upload_audited(
                fixture.goal,
                started.upload_id,
                None,
                GoalFileAuthor::user(fixture.user),
                AuditActor::User(fixture.user),
                &AuditContext::default(),
            )
            .await
            .expect("idempotent commit");
        assert_eq!(recommitted.sha256, entry.sha256);
        let fetched = blobs.get(&final_key).await.expect("get after recommit");
        assert_eq!(fetched.as_ref(), data);
        let stats = store.gc_once().await.expect("gc");
        assert_eq!(stats.objects, 0);
        assert_eq!(stats.uploads, 0);
        assert!(matches!(
            blobs.get(&staging_key).await,
            Err(StoreError::NotFound)
        ));
        assert_eq!(
            blobs.get(&final_key).await.expect("get after gc").as_ref(),
            data
        );
    }
}
