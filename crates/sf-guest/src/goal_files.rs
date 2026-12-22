//! FUSE filesystem for the goal file mount.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::SeekFrom,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    InitFlags, KernelConfig, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite,
    ReplyXattr, Request, Session, SessionACL, WriteFlags,
};
use sf_core::ids::{GoalFileObjectId, GoalUploadId, SessionId};
use sf_proto::goal_files::{
    GOAL_FILE_CHUNK_BYTES, GOAL_FILE_FRAME_MAX_BYTES, GoalFileEntry, GoalFileError, GoalFileKind,
    GoalFileRequest, GoalFileResponse, MAX_GOAL_FILE_BYTES,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

const SERVICE_CAPACITY: usize = 64;
const NODE_WAIT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
const ATTR_TTL: Duration = Duration::from_secs(1);
const STAGING_ROOT: &str = "/.sf/goal-staging";
const MAX_READ_CHUNKS: usize = 2;
const MAX_PID_DEPTH: usize = 64;

static AGENT_SESSIONS: LazyLock<Mutex<HashMap<u32, SessionId>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static SESSION_TOKENS: LazyLock<Mutex<HashMap<SessionId, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records that the agent process `pid` belongs to `session_id`.
pub(crate) fn register_agent(pid: u32, session_id: SessionId) {
    lock(&AGENT_SESSIONS).insert(pid, session_id);
}

/// Removes an agent process registration.
pub(crate) fn unregister_agent(pid: u32) {
    lock(&AGENT_SESSIONS).remove(&pid);
}

/// Records or clears the goal file credential for `session_id`.
pub(crate) fn set_session_token(session_id: SessionId, token: Option<&str>) {
    let mut tokens = lock(&SESSION_TOKENS);
    match token.filter(|token| !token.is_empty()) {
        Some(token) => {
            tokens.insert(session_id, token.to_owned());
        }
        None => {
            tokens.remove(&session_id);
        }
    }
}

/// Removes the goal file credential for `session_id`.
pub(crate) fn clear_session_token(session_id: SessionId) {
    lock(&SESSION_TOKENS).remove(&session_id);
}

fn session_token_for(session_id: SessionId) -> Option<String> {
    lock(&SESSION_TOKENS).get(&session_id).cloned()
}

/// Finds the session of the agent ancestor of `pid`, when there is one.
pub(crate) fn session_for_pid(pid: u32) -> Option<SessionId> {
    let mut current = pid;
    for _ in 0..MAX_PID_DEPTH {
        if let Some(session_id) = lock(&AGENT_SESSIONS).get(&current).copied() {
            return Some(session_id);
        }
        let parent = parent_pid(current)?;
        if parent <= 1 || parent == current {
            return None;
        }
        current = parent;
    }
    None
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let mut fields = stat[close + 2..].split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse::<u32>().ok()
}

/// Maps a goal file protocol error to the errno callers see.
pub(crate) fn errno_for(error: GoalFileError) -> Errno {
    match error {
        GoalFileError::NotFound => Errno::ENOENT,
        GoalFileError::Exists => Errno::EEXIST,
        GoalFileError::NotEmpty => Errno::ENOTEMPTY,
        GoalFileError::QuotaExceeded => Errno::EDQUOT,
        GoalFileError::TooLarge => Errno::EFBIG,
        GoalFileError::InvalidPath => Errno::EINVAL,
        GoalFileError::Unavailable => Errno::EIO,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagingStatus {
    Clean,
    Dirty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StagingState {
    base_version: u64,
    status: StagingStatus,
    upload_id: Option<GoalUploadId>,
}

impl StagingState {
    fn opened_existing(version: u64) -> Self {
        Self {
            base_version: version,
            status: StagingStatus::Clean,
            upload_id: None,
        }
    }

    fn opened_truncated(version: u64) -> Self {
        Self {
            base_version: version,
            status: StagingStatus::Dirty,
            upload_id: Some(GoalUploadId::new()),
        }
    }

    fn mark_dirty(&mut self) -> GoalUploadId {
        self.status = StagingStatus::Dirty;
        if let Some(upload_id) = self.upload_id {
            upload_id
        } else {
            let upload_id = GoalUploadId::new();
            self.upload_id = Some(upload_id);
            upload_id
        }
    }

    fn commit_succeeded(&mut self, version: u64) {
        self.base_version = version;
        self.status = StagingStatus::Clean;
        self.upload_id = None;
    }

    fn is_dirty(&self) -> bool {
        self.status == StagingStatus::Dirty
    }
}

struct Staging {
    path: PathBuf,
    state: StagingState,
    mode: u32,
    session_id: Option<SessionId>,
}

impl Staging {
    fn new_path(root: &Path) -> PathBuf {
        let mut random = [0_u8; 16];
        rand::fill(&mut random);
        let nonce = u128::from_le_bytes(random);
        root.join(format!("{nonce:032x}.stage"))
    }

    async fn ensure_root(root: &Path) -> std::io::Result<()> {
        if let Ok(metadata) = tokio::fs::symlink_metadata(root).await {
            if !metadata.file_type().is_dir() {
                return Err(std::io::Error::other(format!(
                    "staging root {} is not a directory",
                    root.display()
                )));
            }
        } else {
            tokio::fs::create_dir_all(root).await?;
        }
        tokio::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).await
    }

    async fn create_file(root: &Path) -> std::io::Result<(PathBuf, tokio::fs::File)> {
        Self::ensure_root(root).await?;
        let path = Self::new_path(root);
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&path)
            .await?;
        Ok((path, file))
    }

    async fn empty(
        root: &Path,
        mode: u32,
        base_version: u64,
        dirty: bool,
        session_id: Option<SessionId>,
    ) -> std::io::Result<Self> {
        let (path, _file) = Self::create_file(root).await?;
        Ok(Self {
            path,
            state: if dirty {
                StagingState::opened_truncated(base_version)
            } else {
                StagingState::opened_existing(base_version)
            },
            mode,
            session_id,
        })
    }

    async fn copy_existing(
        root: &Path,
        entry: &GoalFileEntry,
        client: &NodeClient,
        session_id: Option<SessionId>,
    ) -> Result<Self, GoalFileError> {
        let (path, mut file) = Self::create_file(root)
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        if entry.size > 0 {
            let object_id = entry.object_id.ok_or(GoalFileError::NotFound)?;
            let mut offset = 0_u64;
            while offset < entry.size {
                let chunk_len = (entry.size - offset).min(GOAL_FILE_CHUNK_BYTES);
                let len = u32::try_from(chunk_len).map_err(|_| GoalFileError::TooLarge)?;
                let bytes = client.read(object_id, offset, len).await?;
                if bytes.is_empty() {
                    return Err(GoalFileError::Unavailable);
                }
                file.write_all(&bytes)
                    .await
                    .map_err(|_| GoalFileError::Unavailable)?;
                offset = offset.saturating_add(bytes.len() as u64);
            }
            file.flush().await.map_err(|_| GoalFileError::Unavailable)?;
        }
        Ok(Self {
            path,
            state: StagingState::opened_existing(entry.version),
            mode: entry.mode,
            session_id,
        })
    }

    fn mark_dirty(&mut self) -> GoalUploadId {
        self.state.mark_dirty()
    }

    async fn len(&self) -> std::io::Result<u64> {
        tokio::fs::metadata(&self.path).await.map(|meta| meta.len())
    }

    async fn read_at(&self, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)
            .await?;
        file.seek(SeekFrom::Start(offset)).await?;
        let mut buffer = vec![0_u8; len as usize];
        let mut filled = 0;
        while filled < buffer.len() {
            let read = file.read(&mut buffer[filled..]).await?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        buffer.truncate(filled);
        Ok(buffer)
    }

    async fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(false)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)
            .await?;
        file.seek(SeekFrom::Start(offset)).await?;
        file.write_all(data).await?;
        file.flush().await
    }

    async fn truncate(&self, size: u64) -> std::io::Result<()> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(false)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)
            .await?;
        file.set_len(size).await
    }

    async fn sha256(&self) -> std::io::Result<[u8; 32]> {
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&self.path)
            .await?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 1024 * 1024];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hasher.finalize().into())
    }

    async fn commit(
        &mut self,
        path: &str,
        client: &NodeClient,
        session_id: Option<SessionId>,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let size = self.len().await.map_err(|_| GoalFileError::Unavailable)?;
        if size > MAX_GOAL_FILE_BYTES {
            return Err(GoalFileError::TooLarge);
        }
        let sha256 = self
            .sha256()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        let upload_id = self
            .state
            .upload_id
            .unwrap_or_else(|| self.state.mark_dirty());
        let entry = client
            .write(
                path,
                Some(self.state.base_version),
                size,
                sha256,
                Some(self.mode),
                upload_id,
                session_id.or(self.session_id),
                &self.path,
            )
            .await?;
        self.state.commit_succeeded(entry.version);
        self.mode = entry.mode;
        Ok(entry)
    }

    async fn remove_file(&self) {
        let _ = tokio::fs::remove_file(&self.path).await;
    }
}

struct ReaderState {
    entry: GoalFileEntry,
    chunks: HashMap<u64, Vec<u8>>,
}

impl ReaderState {
    fn new(entry: GoalFileEntry) -> Self {
        Self {
            entry,
            chunks: HashMap::new(),
        }
    }

    async fn ensure_chunk(
        &mut self,
        client: &NodeClient,
        object_id: GoalFileObjectId,
        index: u64,
    ) -> Result<(), GoalFileError> {
        if self.chunks.contains_key(&index) {
            return Ok(());
        }
        let chunk_start = index.saturating_mul(GOAL_FILE_CHUNK_BYTES);
        if chunk_start >= self.entry.size {
            return Ok(());
        }
        let chunk_len = (self.entry.size - chunk_start).min(GOAL_FILE_CHUNK_BYTES);
        let len = u32::try_from(chunk_len).map_err(|_| GoalFileError::TooLarge)?;
        let bytes = client.read(object_id, chunk_start, len).await?;
        self.chunks.insert(index, bytes.to_vec());
        Ok(())
    }

    async fn read(
        &mut self,
        client: &NodeClient,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>, GoalFileError> {
        if offset >= self.entry.size || size == 0 {
            return Ok(Vec::new());
        }
        let object_id = self.entry.object_id.ok_or(GoalFileError::NotFound)?;
        let end = offset.saturating_add(u64::from(size)).min(self.entry.size);
        let mut output = Vec::with_capacity(usize::try_from(end - offset).unwrap_or(0));
        let mut cursor = offset;
        while cursor < end {
            let index = cursor / GOAL_FILE_CHUNK_BYTES;
            let chunk_start = index.saturating_mul(GOAL_FILE_CHUNK_BYTES);
            self.ensure_chunk(client, object_id, index).await?;
            let Some(chunk) = self.chunks.get(&index) else {
                break;
            };
            let within = usize::try_from(cursor - chunk_start).unwrap_or(0);
            if within >= chunk.len() {
                break;
            }
            let take = usize::try_from(end - cursor)
                .unwrap_or(0)
                .min(chunk.len() - within);
            output.extend_from_slice(&chunk[within..within + take]);
            cursor = cursor.saturating_add(take as u64);
        }
        let last_index = end.saturating_sub(1) / GOAL_FILE_CHUNK_BYTES;
        let chunk_start = last_index.saturating_mul(GOAL_FILE_CHUNK_BYTES);
        let chunk_end = chunk_start
            .saturating_add(GOAL_FILE_CHUNK_BYTES)
            .min(self.entry.size);
        let mut keep = HashSet::from([last_index]);
        if end >= chunk_end && chunk_end < self.entry.size {
            let next = last_index + 1;
            keep.insert(next);
            if !self.chunks.contains_key(&next) {
                let next_start = next.saturating_mul(GOAL_FILE_CHUNK_BYTES);
                let next_len = (self.entry.size - next_start).min(GOAL_FILE_CHUNK_BYTES);
                let len = u32::try_from(next_len).map_err(|_| GoalFileError::TooLarge)?;
                if let Ok(bytes) = client.read(object_id, next_start, len).await {
                    self.chunks.insert(next, bytes.to_vec());
                }
            }
        }
        self.chunks.retain(|index, _| keep.contains(index));
        while self.chunks.len() > MAX_READ_CHUNKS {
            let Some(index) = self.chunks.keys().copied().min() else {
                break;
            };
            self.chunks.remove(&index);
        }
        Ok(output)
    }
}

enum AttemptError {
    Response(GoalFileError),
    Transient,
}

struct NodeClient {
    port: u32,
    next_id: AtomicU64,
}

impl NodeClient {
    fn new(port: u32) -> Self {
        Self {
            port,
            next_id: AtomicU64::new(1),
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn exchange(
        &self,
        request: &GoalFileRequest,
        body: Option<(&Path, u64)>,
    ) -> Result<(GoalFileResponse, Vec<u8>), AttemptError> {
        let connect = tokio::time::timeout(
            CONNECT_TIMEOUT,
            VsockStream::connect(VsockAddr::new(VMADDR_CID_HOST, self.port)),
        )
        .await
        .map_err(|_| AttemptError::Transient)?
        .map_err(|_| AttemptError::Transient)?;
        let mut stream = connect;
        write_frame(&mut stream, request)
            .await
            .map_err(|_| AttemptError::Transient)?;
        if let Some((path, size)) = body {
            let mut file = tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(path)
                .await
                .map_err(|_| AttemptError::Response(GoalFileError::Unavailable))?;
            let mut remaining = size;
            let mut buffer = vec![0_u8; 64 * 1024];
            while remaining > 0 {
                let want =
                    usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
                let read = file
                    .read(&mut buffer[..want])
                    .await
                    .map_err(|_| AttemptError::Response(GoalFileError::Unavailable))?;
                if read == 0 {
                    return Err(AttemptError::Response(GoalFileError::Unavailable));
                }
                stream
                    .write_all(&buffer[..read])
                    .await
                    .map_err(|_| AttemptError::Transient)?;
                remaining -= read as u64;
            }
            stream.flush().await.map_err(|_| AttemptError::Transient)?;
        }
        let response: GoalFileResponse = read_frame(&mut stream)
            .await
            .map_err(|_| AttemptError::Transient)?;
        match &response {
            GoalFileResponse::Error { error, .. } => {
                return Err(AttemptError::Response(*error));
            }
            GoalFileResponse::Data { len, .. } => {
                let mut bytes = vec![0_u8; *len as usize];
                stream
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|_| AttemptError::Transient)?;
                return Ok((response, bytes));
            }
            _ => {}
        }
        Ok((response, Vec::new()))
    }

    async fn send(
        &self,
        request: GoalFileRequest,
        body: Option<(&Path, u64)>,
    ) -> Result<(GoalFileResponse, Vec<u8>), GoalFileError> {
        let deadline = tokio::time::Instant::now() + NODE_WAIT;
        let mut backoff = READ_BACKOFF;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(GoalFileError::Unavailable);
            }
            let remaining = deadline - now;
            match tokio::time::timeout(remaining, self.exchange(&request, body)).await {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(AttemptError::Response(error))) if error != GoalFileError::Unavailable => {
                    return Err(error);
                }
                Ok(Err(AttemptError::Response(_))) | Ok(Err(AttemptError::Transient)) | Err(_) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(GoalFileError::Unavailable);
                    }
                    let sleep = backoff.min(deadline - now);
                    tokio::time::sleep(sleep).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    async fn stat(&self, path: &str) -> Result<GoalFileEntry, GoalFileError> {
        let id = self.next_id();
        let (response, _) = self
            .send(
                GoalFileRequest::Stat {
                    id,
                    path: path.to_owned(),
                },
                None,
            )
            .await?;
        expect_entry(response, id)
    }

    async fn list(&self, path: &str) -> Result<Vec<GoalFileEntry>, GoalFileError> {
        let id = self.next_id();
        let (response, _) = self
            .send(
                GoalFileRequest::List {
                    id,
                    path: path.to_owned(),
                },
                None,
            )
            .await?;
        match response {
            GoalFileResponse::List { entries, .. } => Ok(entries),
            GoalFileResponse::Error { error, .. } => Err(error),
            _ => Err(GoalFileError::Unavailable),
        }
    }

    async fn open(&self, path: &str) -> Result<GoalFileEntry, GoalFileError> {
        let id = self.next_id();
        let (response, _) = self
            .send(
                GoalFileRequest::Open {
                    id,
                    path: path.to_owned(),
                },
                None,
            )
            .await?;
        expect_entry(response, id)
    }

    async fn read(
        &self,
        object_id: GoalFileObjectId,
        offset: u64,
        len: u32,
    ) -> Result<Bytes, GoalFileError> {
        let id = self.next_id();
        let (_, bytes) = self
            .send(
                GoalFileRequest::Read {
                    id,
                    object_id,
                    offset,
                    len,
                },
                None,
            )
            .await?;
        Ok(Bytes::from(bytes))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        path: &str,
        mode: u32,
        exclusive: bool,
        session_id: Option<SessionId>,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let id = self.next_id();
        let goal_file_token = session_id.and_then(session_token_for);
        let (response, _) = self
            .send(
                GoalFileRequest::Create {
                    id,
                    path: path.to_owned(),
                    mode,
                    exclusive,
                    session_id,
                    goal_file_token,
                },
                None,
            )
            .await?;
        expect_entry(response, id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn write(
        &self,
        path: &str,
        base_version: Option<u64>,
        size: u64,
        sha256: [u8; 32],
        mode: Option<u32>,
        upload_id: GoalUploadId,
        session_id: Option<SessionId>,
        body_path: &Path,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let id = self.next_id();
        let goal_file_token = session_id.and_then(session_token_for);
        let (response, _) = self
            .send(
                GoalFileRequest::Write {
                    id,
                    path: path.to_owned(),
                    base_version,
                    size,
                    sha256,
                    mode,
                    upload_id,
                    session_id,
                    goal_file_token,
                },
                Some((body_path, size)),
            )
            .await?;
        expect_entry(response, id)
    }

    async fn mkdir(
        &self,
        path: &str,
        mode: Option<u32>,
        session_id: Option<SessionId>,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let id = self.next_id();
        let goal_file_token = session_id.and_then(session_token_for);
        let (response, _) = self
            .send(
                GoalFileRequest::Mkdir {
                    id,
                    path: path.to_owned(),
                    mode,
                    session_id,
                    goal_file_token,
                },
                None,
            )
            .await?;
        expect_entry(response, id)
    }

    async fn remove(&self, path: &str, session_id: Option<SessionId>) -> Result<(), GoalFileError> {
        let id = self.next_id();
        let goal_file_token = session_id.and_then(session_token_for);
        let (response, _) = self
            .send(
                GoalFileRequest::Remove {
                    id,
                    path: path.to_owned(),
                    session_id,
                    goal_file_token,
                },
                None,
            )
            .await?;
        match response {
            GoalFileResponse::Ok { .. } => Ok(()),
            GoalFileResponse::Error { error, .. } => Err(error),
            _ => Err(GoalFileError::Unavailable),
        }
    }

    async fn rename(
        &self,
        from: &str,
        to: &str,
        replace: bool,
        session_id: Option<SessionId>,
    ) -> Result<(), GoalFileError> {
        let id = self.next_id();
        let goal_file_token = session_id.and_then(session_token_for);
        let (response, _) = self
            .send(
                GoalFileRequest::Rename {
                    id,
                    from: from.to_owned(),
                    to: to.to_owned(),
                    replace,
                    session_id,
                    goal_file_token,
                },
                None,
            )
            .await?;
        match response {
            GoalFileResponse::Entry { .. } | GoalFileResponse::Ok { .. } => Ok(()),
            GoalFileResponse::Error { error, .. } => Err(error),
            _ => Err(GoalFileError::Unavailable),
        }
    }
}

fn expect_entry(response: GoalFileResponse, id: u64) -> Result<GoalFileEntry, GoalFileError> {
    match response {
        GoalFileResponse::Entry { id: got, entry } if got == id => Ok(entry),
        GoalFileResponse::Error { error, .. } => Err(error),
        _ => Err(GoalFileError::Unavailable),
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &GoalFileRequest,
) -> Result<(), String> {
    let body = serde_json::to_vec(message).map_err(|error| error.to_string())?;
    if body.len() > GOAL_FILE_FRAME_MAX_BYTES {
        return Err("goal file request frame exceeds the limit".to_owned());
    }
    let length =
        u32::try_from(body.len()).map_err(|_| "goal file request is too large".to_owned())?;
    writer
        .write_all(&length.to_be_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer
        .write_all(&body)
        .await
        .map_err(|error| error.to_string())
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<GoalFileResponse, String> {
    let mut length = [0_u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|error| format!("failed to read goal file response length: {error}"))?;
    let length = usize::try_from(u32::from_be_bytes(length))
        .map_err(|_| "goal file response length is too large".to_owned())?;
    if length > GOAL_FILE_FRAME_MAX_BYTES {
        return Err("goal file response exceeds the limit".to_owned());
    }
    let mut body = vec![0_u8; length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|error| format!("failed to read goal file response: {error}"))?;
    serde_json::from_slice(&body).map_err(|error| format!("invalid goal file response: {error}"))
}

struct InodeTable {
    next: u64,
    by_ino: HashMap<u64, String>,
    by_path: HashMap<String, u64>,
}

impl InodeTable {
    fn new() -> Self {
        let mut table = Self {
            next: 2,
            by_ino: HashMap::new(),
            by_path: HashMap::new(),
        };
        table.by_ino.insert(1, "/".to_owned());
        table.by_path.insert("/".to_owned(), 1);
        table
    }

    fn ensure(&mut self, path: &str) -> u64 {
        if let Some(ino) = self.by_path.get(path) {
            return *ino;
        }
        let ino = self.next;
        self.next = self.next.saturating_add(1);
        let path = path.to_owned();
        self.by_path.insert(path.clone(), ino);
        self.by_ino.insert(ino, path);
        ino
    }

    fn path(&self, ino: u64) -> Option<String> {
        self.by_ino.get(&ino).cloned()
    }

    #[cfg(test)]
    fn ino(&self, path: &str) -> Option<u64> {
        self.by_path.get(path).copied()
    }

    fn rename_prefix(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let moved: Vec<(u64, String, String)> = self
            .by_ino
            .iter()
            .filter_map(|(ino, path)| {
                if path == from || path.starts_with(&prefix) {
                    let suffix = &path[from.len()..];
                    Some((*ino, path.clone(), format!("{to}{suffix}")))
                } else {
                    None
                }
            })
            .collect();
        for (_, old, _) in &moved {
            self.by_path.remove(old);
        }
        for (ino, _, new_path) in moved {
            self.by_path.insert(new_path.clone(), ino);
            self.by_ino.insert(ino, new_path);
        }
    }

    fn remove_path(&mut self, path: &str) {
        if let Some(ino) = self.by_path.remove(path) {
            self.by_ino.remove(&ino);
        }
    }
}

struct Handle {
    path: String,
    mode: u32,
    writable: bool,
    staging: Option<Staging>,
    reader: Option<ReaderState>,
}

type EntryReply = Result<(u64, GoalFileEntry), Errno>;
type CreateReply = Result<(u64, GoalFileEntry, u64), Errno>;
type ReadDirReply = Result<Vec<(u64, FileType, String)>, Errno>;

enum FsRequest {
    Lookup {
        parent: u64,
        name: String,
        reply: oneshot::Sender<EntryReply>,
    },
    GetAttr {
        ino: u64,
        fh: Option<u64>,
        reply: oneshot::Sender<EntryReply>,
    },
    SetAttr {
        ino: u64,
        mode: Option<u32>,
        size: Option<u64>,
        fh: Option<u64>,
        reply: oneshot::Sender<EntryReply>,
    },
    Open {
        ino: u64,
        flags: i32,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<EntryReply>,
    },
    Create {
        parent: u64,
        name: String,
        mode: u32,
        umask: u32,
        flags: i32,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<CreateReply>,
    },
    Mkdir {
        parent: u64,
        name: String,
        mode: u32,
        umask: u32,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<EntryReply>,
    },
    Unlink {
        parent: u64,
        name: String,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
    Rmdir {
        parent: u64,
        name: String,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
    Rename {
        parent: u64,
        name: String,
        newparent: u64,
        newname: String,
        replace: bool,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
    ReadDir {
        ino: u64,
        reply: oneshot::Sender<ReadDirReply>,
    },
    Read {
        fh: u64,
        offset: u64,
        size: u32,
        reply: oneshot::Sender<Result<Vec<u8>, Errno>>,
    },
    Write {
        fh: u64,
        offset: u64,
        data: Vec<u8>,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<u32, Errno>>,
    },
    Flush {
        fh: u64,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
    Fsync {
        fh: u64,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
    Release {
        fh: u64,
        session_id: Option<SessionId>,
        reply: oneshot::Sender<Result<(), Errno>>,
    },
}

struct GoalService {
    client: Arc<NodeClient>,
    inodes: InodeTable,
    handles: HashMap<u64, Handle>,
    next_fh: u64,
    staging_root: PathBuf,
    mode_overrides: HashMap<String, u32>,
    pending_staging: HashMap<String, Staging>,
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

fn parent_of(path: &str) -> String {
    if path == "/" {
        return "/".to_owned();
    }
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_owned(),
        Some((parent, _)) if !parent.is_empty() => parent.to_owned(),
        _ => "/".to_owned(),
    }
}

fn is_writable(flags: i32) -> bool {
    matches!(
        flags & nix::libc::O_ACCMODE,
        nix::libc::O_WRONLY | nix::libc::O_RDWR
    )
}

impl GoalService {
    async fn handle(&mut self, request: FsRequest) {
        match request {
            FsRequest::Lookup {
                parent,
                name,
                reply,
            } => {
                let _ = reply.send(self.lookup(parent, &name).await);
            }
            FsRequest::GetAttr { ino, fh, reply } => {
                let _ = reply.send(self.getattr(ino, fh).await);
            }
            FsRequest::SetAttr {
                ino,
                mode,
                size,
                fh,
                reply,
            } => {
                let _ = reply.send(self.setattr(ino, mode, size, fh).await);
            }
            FsRequest::Open {
                ino,
                flags,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.open(ino, flags, session_id).await);
            }
            FsRequest::Create {
                parent,
                name,
                mode,
                umask,
                flags,
                session_id,
                reply,
            } => {
                let _ = reply.send(
                    self.create(parent, &name, mode, umask, flags, session_id)
                        .await,
                );
            }
            FsRequest::Mkdir {
                parent,
                name,
                mode,
                umask,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.mkdir(parent, &name, mode, umask, session_id).await);
            }
            FsRequest::Unlink {
                parent,
                name,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.remove(parent, &name, session_id).await);
            }
            FsRequest::Rmdir {
                parent,
                name,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.remove(parent, &name, session_id).await);
            }
            FsRequest::Rename {
                parent,
                name,
                newparent,
                newname,
                replace,
                session_id,
                reply,
            } => {
                let _ = reply.send(
                    self.rename(parent, &name, newparent, &newname, replace, session_id)
                        .await,
                );
            }
            FsRequest::ReadDir { ino, reply } => {
                let _ = reply.send(self.readdir(ino).await);
            }
            FsRequest::Read {
                fh,
                offset,
                size,
                reply,
            } => {
                let _ = reply.send(self.read(fh, offset, size).await);
            }
            FsRequest::Write {
                fh,
                offset,
                data,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.write(fh, offset, &data, session_id).await);
            }
            FsRequest::Flush {
                fh,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.flush(fh, session_id).await);
            }
            FsRequest::Fsync {
                fh,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.flush(fh, session_id).await);
            }
            FsRequest::Release {
                fh,
                session_id,
                reply,
            } => {
                let _ = reply.send(self.release(fh, session_id).await);
            }
        }
    }

    async fn lookup(&mut self, parent: u64, name: &str) -> EntryReply {
        let parent_path = self.inodes.path(parent).ok_or(Errno::ENOENT)?;
        if name == "." {
            let entry = self.stat_entry(&parent_path).await?;
            return Ok((parent, entry));
        }
        if name == ".." {
            let path = parent_of(&parent_path);
            let entry = self.stat_entry(&path).await?;
            let ino = self.inodes.ensure(&path);
            return Ok((ino, entry));
        }
        let path = join_path(&parent_path, name);
        let entry = self.client.stat(&path).await.map_err(errno_for)?;
        let ino = self.inodes.ensure(&path);
        Ok((ino, entry))
    }

    async fn stat_entry(&mut self, path: &str) -> Result<GoalFileEntry, Errno> {
        let mut entry = self.client.stat(path).await.map_err(errno_for)?;
        if let Some(mode) = self.mode_overrides.get(path) {
            entry.mode = *mode;
        }
        Ok(entry)
    }

    async fn getattr(&mut self, ino: u64, fh: Option<u64>) -> EntryReply {
        let path = self.inodes.path(ino).ok_or(Errno::ENOENT)?;
        let mut entry = if path == "/" {
            self.client.stat("/").await.map_err(errno_for)?
        } else {
            self.stat_entry(&path).await?
        };
        if let Some(fh) = fh
            && let Some(handle) = self.handles.get(&fh)
            && let Some(staging) = &handle.staging
        {
            entry.size = staging.len().await.map_err(Errno::from)?;
            entry.mode = handle.mode;
        }
        Ok((ino, entry))
    }

    async fn setattr(
        &mut self,
        ino: u64,
        mode: Option<u32>,
        size: Option<u64>,
        fh: Option<u64>,
    ) -> EntryReply {
        let path = self.inodes.path(ino).ok_or(Errno::ENOENT)?;
        if let Some(mode) = mode {
            let current = self.stat_entry(&path).await?.mode;
            let updated = (current & !0o100) | (mode & 0o100);
            self.mode_overrides.insert(path.clone(), updated);
            for handle in self.handles.values_mut() {
                if handle.path == path {
                    handle.mode = updated;
                    if let Some(staging) = &mut handle.staging {
                        staging.mode = updated;
                    }
                }
            }
        }
        if let Some(size) = size {
            if size > MAX_GOAL_FILE_BYTES {
                return Err(Errno::EFBIG);
            }
            if let Some(fh) = fh {
                let Some(handle) = self.handles.get_mut(&fh) else {
                    return Err(Errno::EBADF);
                };
                let Some(staging) = &mut handle.staging else {
                    return Err(Errno::EACCES);
                };
                staging.truncate(size).await.map_err(Errno::from)?;
                staging.mark_dirty();
            } else {
                let entry = self.stat_entry(&path).await?;
                let session_id: Option<SessionId> = None;
                let staging = if size == 0 {
                    Staging::empty(
                        &self.staging_root,
                        entry.mode,
                        entry.version,
                        true,
                        session_id,
                    )
                    .await
                    .map_err(Errno::from)?
                } else {
                    let mut staging = Staging::copy_existing(
                        &self.staging_root,
                        &entry,
                        &self.client,
                        session_id,
                    )
                    .await
                    .map_err(errno_for)?;
                    staging.truncate(size).await.map_err(Errno::from)?;
                    staging.mark_dirty();
                    staging
                };
                self.pending_staging.insert(path.clone(), staging);
            }
        }
        let mut entry = self.stat_entry(&path).await?;
        if let Some(fh) = fh
            && let Some(handle) = self.handles.get(&fh)
            && let Some(staging) = &handle.staging
        {
            entry.size = staging.len().await.map_err(Errno::from)?;
            entry.mode = handle.mode;
        } else if let Some(staging) = self.pending_staging.get(&path) {
            entry.size = staging.len().await.map_err(Errno::from)?;
            entry.mode = staging.mode;
        }
        Ok((ino, entry))
    }

    async fn open(&mut self, ino: u64, flags: i32, session_id: Option<SessionId>) -> EntryReply {
        let path = self.inodes.path(ino).ok_or(Errno::ENOENT)?;
        let entry = self.client.open(&path).await.map_err(errno_for)?;
        if entry.kind == GoalFileKind::Dir {
            return Err(Errno::EISDIR);
        }
        let writable = is_writable(flags);
        let mut handle = Handle {
            path: path.clone(),
            mode: self
                .mode_overrides
                .get(&path)
                .copied()
                .unwrap_or(entry.mode),
            writable,
            staging: None,
            reader: None,
        };
        if writable {
            let truncate = flags & nix::libc::O_TRUNC != 0;
            let mut staging = if let Some(mut pending) = self.pending_staging.remove(&path) {
                pending.mode = handle.mode;
                if pending.session_id.is_none() {
                    pending.session_id = session_id;
                }
                pending
            } else if truncate {
                Staging::empty(
                    &self.staging_root,
                    handle.mode,
                    entry.version,
                    true,
                    session_id,
                )
                .await
                .map_err(Errno::from)?
            } else {
                Staging::copy_existing(&self.staging_root, &entry, &self.client, session_id)
                    .await
                    .map_err(errno_for)?
            };
            staging.mode = handle.mode;
            handle.staging = Some(staging);
        } else {
            handle.reader = Some(ReaderState::new(entry.clone()));
        }
        let fh = self.next_fh;
        self.next_fh = self.next_fh.saturating_add(1);
        self.handles.insert(fh, handle);
        Ok((fh, entry))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create(
        &mut self,
        parent: u64,
        name: &str,
        mode: u32,
        umask: u32,
        flags: i32,
        session_id: Option<SessionId>,
    ) -> CreateReply {
        let parent_path = self.inodes.path(parent).ok_or(Errno::ENOENT)?;
        let path = join_path(&parent_path, name);
        let mode = (mode & !umask) & 0o777;
        let exclusive = flags & nix::libc::O_EXCL != 0;
        let truncate = flags & nix::libc::O_TRUNC != 0;
        let writable = is_writable(flags);
        let (mut entry, created) = match self.client.create(&path, mode, true, session_id).await {
            Ok(entry) => (entry, true),
            Err(GoalFileError::Exists) if !exclusive => {
                let entry = self.client.open(&path).await.map_err(errno_for)?;
                if entry.kind == GoalFileKind::Dir {
                    return Err(Errno::EISDIR);
                }
                (entry, false)
            }
            Err(error) => return Err(errno_for(error)),
        };
        let ino = self.inodes.ensure(&path);
        let mut handle = Handle {
            path: path.clone(),
            mode: self
                .mode_overrides
                .get(&path)
                .copied()
                .unwrap_or(entry.mode),
            writable,
            staging: None,
            reader: None,
        };
        if writable {
            let mut staging = if created {
                Staging::empty(
                    &self.staging_root,
                    handle.mode,
                    entry.version,
                    false,
                    session_id,
                )
                .await
                .map_err(Errno::from)?
            } else if truncate {
                Staging::empty(
                    &self.staging_root,
                    handle.mode,
                    entry.version,
                    true,
                    session_id,
                )
                .await
                .map_err(Errno::from)?
            } else {
                Staging::copy_existing(&self.staging_root, &entry, &self.client, session_id)
                    .await
                    .map_err(errno_for)?
            };
            staging.mode = handle.mode;
            if !created && truncate {
                entry.size = 0;
            }
            handle.staging = Some(staging);
        } else {
            handle.reader = Some(ReaderState::new(entry.clone()));
        }
        let fh = self.next_fh;
        self.next_fh = self.next_fh.saturating_add(1);
        self.handles.insert(fh, handle);
        Ok((ino, entry, fh))
    }

    async fn mkdir(
        &mut self,
        parent: u64,
        name: &str,
        mode: u32,
        umask: u32,
        session_id: Option<SessionId>,
    ) -> EntryReply {
        let parent_path = self.inodes.path(parent).ok_or(Errno::ENOENT)?;
        let path = join_path(&parent_path, name);
        let mode = (mode & !umask) & 0o777;
        let entry = self
            .client
            .mkdir(&path, Some(mode), session_id)
            .await
            .map_err(errno_for)?;
        let ino = self.inodes.ensure(&path);
        Ok((ino, entry))
    }

    async fn remove(
        &mut self,
        parent: u64,
        name: &str,
        session_id: Option<SessionId>,
    ) -> Result<(), Errno> {
        let parent_path = self.inodes.path(parent).ok_or(Errno::ENOENT)?;
        let path = join_path(&parent_path, name);
        self.client
            .remove(&path, session_id)
            .await
            .map_err(errno_for)?;
        self.inodes.remove_path(&path);
        self.mode_overrides.remove(&path);
        self.clear_pending_prefix(&path).await;
        Ok(())
    }

    async fn clear_pending_prefix(&mut self, path: &str) {
        let prefix = format!("{path}/");
        let keys: Vec<String> = self
            .pending_staging
            .keys()
            .filter(|key| *key == path || key.starts_with(&prefix))
            .cloned()
            .collect();
        for key in keys {
            if let Some(staging) = self.pending_staging.remove(&key) {
                staging.remove_file().await;
            }
        }
    }

    async fn move_pending_prefix(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        self.clear_pending_prefix(to).await;
        let prefix = format!("{from}/");
        let keys: Vec<String> = self
            .pending_staging
            .keys()
            .filter(|key| *key == from || key.starts_with(&prefix))
            .cloned()
            .collect();
        let mut moved = Vec::new();
        for key in keys {
            if let Some(staging) = self.pending_staging.remove(&key) {
                let new_key = format!("{to}{}", &key[from.len()..]);
                moved.push((new_key, staging));
            }
        }
        for (key, staging) in moved {
            self.pending_staging.insert(key, staging);
        }
    }

    async fn rename(
        &mut self,
        parent: u64,
        name: &str,
        newparent: u64,
        newname: &str,
        replace: bool,
        session_id: Option<SessionId>,
    ) -> Result<(), Errno> {
        let parent_path = self.inodes.path(parent).ok_or(Errno::ENOENT)?;
        let newparent_path = self.inodes.path(newparent).ok_or(Errno::ENOENT)?;
        let from = join_path(&parent_path, name);
        let to = join_path(&newparent_path, newname);
        self.client
            .rename(&from, &to, replace, session_id)
            .await
            .map_err(errno_for)?;
        if from == to {
            return Ok(());
        }
        self.inodes.rename_prefix(&from, &to);
        for handle in self.handles.values_mut() {
            if handle.path == from || handle.path.starts_with(&format!("{from}/")) {
                handle.path = format!("{to}{}", &handle.path[from.len()..]);
            }
        }
        let target_prefix = format!("{to}/");
        self.mode_overrides
            .retain(|path, _| path != &to && !path.starts_with(&target_prefix));
        let source_prefix = format!("{from}/");
        let overrides: Vec<(String, u32)> = self
            .mode_overrides
            .iter()
            .filter_map(|(path, mode)| {
                if path == &from || path.starts_with(&source_prefix) {
                    Some((format!("{to}{}", &path[from.len()..]), *mode))
                } else {
                    None
                }
            })
            .collect();
        for path in self
            .mode_overrides
            .keys()
            .filter(|path| *path == &from || path.starts_with(&source_prefix))
            .cloned()
            .collect::<Vec<_>>()
        {
            self.mode_overrides.remove(&path);
        }
        for (path, mode) in overrides {
            self.mode_overrides.insert(path, mode);
        }
        self.move_pending_prefix(&from, &to).await;
        Ok(())
    }

    async fn readdir(&mut self, ino: u64) -> ReadDirReply {
        let path = self.inodes.path(ino).ok_or(Errno::ENOENT)?;
        let entries = self.client.list(&path).await.map_err(errno_for)?;
        let parent = parent_of(&path);
        let parent_ino = self.inodes.ensure(&parent);
        let mut result = vec![
            (ino, FileType::Directory, ".".to_owned()),
            (parent_ino, FileType::Directory, "..".to_owned()),
        ];
        for entry in entries {
            let child_ino = self.inodes.ensure(&entry.path);
            let kind = match entry.kind {
                GoalFileKind::File => FileType::RegularFile,
                GoalFileKind::Dir => FileType::Directory,
            };
            let name = entry
                .path
                .rsplit('/')
                .next()
                .unwrap_or(&entry.path)
                .to_owned();
            result.push((child_ino, kind, name));
        }
        Ok(result)
    }

    async fn read(&mut self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let handle = self.handles.get_mut(&fh).ok_or(Errno::EBADF)?;
        if let Some(staging) = &handle.staging {
            return staging.read_at(offset, size).await.map_err(Errno::from);
        }
        let reader = handle.reader.as_mut().ok_or(Errno::EBADF)?;
        reader
            .read(&self.client, offset, size)
            .await
            .map_err(errno_for)
    }

    async fn write(
        &mut self,
        fh: u64,
        offset: u64,
        data: &[u8],
        session_id: Option<SessionId>,
    ) -> Result<u32, Errno> {
        if offset.saturating_add(data.len() as u64) > MAX_GOAL_FILE_BYTES {
            return Err(Errno::EFBIG);
        }
        let handle = self.handles.get_mut(&fh).ok_or(Errno::EBADF)?;
        if !handle.writable {
            return Err(Errno::EACCES);
        }
        let Some(staging) = &mut handle.staging else {
            return Err(Errno::EBADF);
        };
        staging.write_at(offset, data).await.map_err(Errno::from)?;
        staging.mark_dirty();
        if session_id.is_some() {
            staging.session_id = session_id;
        }
        let written = u32::try_from(data.len()).map_err(|_| Errno::EFBIG)?;
        Ok(written)
    }

    async fn flush(&mut self, fh: u64, session_id: Option<SessionId>) -> Result<(), Errno> {
        let client = Arc::clone(&self.client);
        let Some(handle) = self.handles.get_mut(&fh) else {
            return Err(Errno::EBADF);
        };
        let path = handle.path.clone();
        let Some(staging) = &mut handle.staging else {
            return Ok(());
        };
        if !staging.state.is_dirty() {
            return Ok(());
        }
        let entry = staging
            .commit(&path, &client, session_id)
            .await
            .map_err(errno_for)?;
        handle.mode = entry.mode;
        Ok(())
    }

    async fn release(&mut self, fh: u64, session_id: Option<SessionId>) -> Result<(), Errno> {
        let client = Arc::clone(&self.client);
        let Some(mut handle) = self.handles.remove(&fh) else {
            return Err(Errno::EBADF);
        };
        let Some(staging) = &mut handle.staging else {
            return Ok(());
        };
        if staging.state.is_dirty() {
            staging
                .commit(&handle.path, &client, session_id)
                .await
                .map_err(errno_for)?;
        }
        staging.remove_file().await;
        Ok(())
    }
}

struct GoalFilesystem {
    tx: mpsc::Sender<FsRequest>,
}

impl GoalFilesystem {
    fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, Errno>>) -> FsRequest,
    ) -> Result<T, Errno> {
        let (reply, response) = oneshot::channel();
        self.tx
            .blocking_send(build(reply))
            .map_err(|_| Errno::EIO)?;
        response.blocking_recv().unwrap_or(Err(Errno::EIO))
    }

    fn attr(ino: u64, entry: &GoalFileEntry) -> FileAttr {
        let modified = if entry.modified >= 0 {
            UNIX_EPOCH + Duration::from_secs(entry.modified as u64)
        } else {
            UNIX_EPOCH
        };
        let kind = match entry.kind {
            GoalFileKind::File => FileType::RegularFile,
            GoalFileKind::Dir => FileType::Directory,
        };
        FileAttr {
            ino: INodeNo(ino),
            size: entry.size,
            blocks: entry.size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind,
            perm: u16::try_from(entry.mode & 0o7777).unwrap_or(0o644),
            nlink: if entry.kind == GoalFileKind::Dir {
                2
            } else {
                1
            },
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn reply_entry(&self, reply: ReplyEntry, result: EntryReply) {
        match result {
            Ok((ino, entry)) => reply.entry(&ATTR_TTL, &Self::attr(ino, &entry), Generation(0)),
            Err(error) => reply.error(error),
        }
    }

    fn reply_attr(&self, reply: ReplyAttr, result: EntryReply) {
        match result {
            Ok((ino, entry)) => reply.attr(&ATTR_TTL, &Self::attr(ino, &entry)),
            Err(error) => reply.error(error),
        }
    }
}

impl Filesystem for GoalFilesystem {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(InitFlags::FUSE_FLOCK_LOCKS);
        let _ = config.add_capabilities(InitFlags::FUSE_POSIX_LOCKS);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let result = self.call(|reply| FsRequest::Lookup {
            parent: u64::from(parent),
            name: name.to_owned(),
            reply,
        });
        self.reply_entry(reply, result);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let result = self.call(|reply| FsRequest::GetAttr {
            ino: u64::from(ino),
            fh: fh.map(u64::from),
            reply,
        });
        self.reply_attr(reply, result);
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<fuser::TimeOrNow>,
        _mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let result = self.call(|reply| FsRequest::SetAttr {
            ino: u64::from(ino),
            mode,
            size,
            fh: fh.map(u64::from),
            reply,
        });
        self.reply_attr(reply, result);
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let session_id = session_for_pid(req.pid());
        let result = self.call(|reply| FsRequest::Open {
            ino: u64::from(ino),
            flags: flags.0,
            session_id,
            reply,
        });
        match result {
            Ok((fh, _entry)) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO),
            Err(error) => reply.error(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let session_id = session_for_pid(req.pid());
        let result = self.call(|reply| FsRequest::Create {
            parent: u64::from(parent),
            name: name.to_owned(),
            mode,
            umask,
            flags,
            session_id,
            reply,
        });
        match result {
            Ok((ino, entry, fh)) => reply.created(
                &ATTR_TTL,
                &Self::attr(ino, &entry),
                Generation(0),
                FileHandle(fh),
                FopenFlags::FOPEN_DIRECT_IO,
            ),
            Err(error) => reply.error(error),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let session_id = session_for_pid(req.pid());
        let result = self.call(|reply| FsRequest::Mkdir {
            parent: u64::from(parent),
            name: name.to_owned(),
            mode,
            umask,
            session_id,
            reply,
        });
        self.reply_entry(reply, result);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Unlink {
            parent: u64::from(parent),
            name: name.to_owned(),
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Rmdir {
            parent: u64::from(parent),
            name: name.to_owned(),
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let (Some(name), Some(newname)) = (name.to_str(), newname.to_str()) else {
            reply.error(Errno::EINVAL);
            return;
        };
        #[cfg(target_os = "linux")]
        let unsupported = flags.bits() & !RenameFlags::RENAME_NOREPLACE.bits();
        #[cfg(not(target_os = "linux"))]
        let unsupported = 0_u32;
        if unsupported != 0 {
            reply.error(Errno::EINVAL);
            return;
        }
        #[cfg(target_os = "linux")]
        let replace = !flags.contains(RenameFlags::RENAME_NOREPLACE);
        #[cfg(not(target_os = "linux"))]
        let replace = true;
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Rename {
            parent: u64::from(parent),
            name: name.to_owned(),
            newparent: u64::from(newparent),
            newname: newname.to_owned(),
            replace,
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.call(|reply| FsRequest::ReadDir {
            ino: u64::from(ino),
            reply,
        }) {
            Ok(entries) => {
                for (index, (entry_ino, kind, name)) in
                    entries.into_iter().enumerate().skip(offset as usize)
                {
                    if reply.add(INodeNo(entry_ino), (index + 1) as u64, kind, name) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(error) => reply.error(error),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        match self.call(|reply| FsRequest::Read {
            fh: u64::from(fh),
            offset,
            size,
            reply,
        }) {
            Ok(bytes) => reply.data(&bytes),
            Err(error) => reply.error(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyWrite,
    ) {
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Write {
            fh: u64::from(fh),
            offset,
            data: data.to_vec(),
            session_id,
            reply,
        }) {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(error),
        }
    }

    fn flush(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        reply: ReplyEmpty,
    ) {
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Flush {
            fh: u64::from(fh),
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn fsync(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Fsync {
            fh: u64::from(fh),
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn release(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let session_id = session_for_pid(req.pid());
        match self.call(|reply| FsRequest::Release {
            fh: u64::from(fh),
            session_id,
            reply,
        }) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(error),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096);
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: fuser::AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOTSUP);
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::ENOTSUP);
    }

    fn getlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        reply: fuser::ReplyLock,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn setlk(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        _start: u64,
        _end: u64,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn flock(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        _typ: i32,
        _pid: u32,
        _sleep: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOTSUP);
    }
}

/// A mounted goal file filesystem and the task serving it.
pub(crate) struct GoalMount {
    inner: Mutex<Option<MountedGoal>>,
}

struct MountedGoal {
    path: String,
    thread: std::thread::JoinHandle<()>,
}

impl GoalMount {
    /// Creates an unmounted goal mount manager.
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Mounts the goal file store at `path` if it is not already mounted.
    pub(crate) async fn mount(&self, path: &str) -> Result<(), String> {
        let existing = { lock(&self.inner).take() };
        if let Some(mounted) = existing {
            if !mounted.thread.is_finished() {
                *lock(&self.inner) = Some(mounted);
                return Ok(());
            }
            let _ = nix::mount::umount2(mounted.path.as_str(), nix::mount::MntFlags::MNT_DETACH);
        }
        std::fs::create_dir_all(path)
            .map_err(|error| format!("failed to create mount point {path}: {error}"))?;
        let _ = nix::mount::umount2(path, nix::mount::MntFlags::MNT_DETACH);
        let staging_root = PathBuf::from(STAGING_ROOT);
        Staging::ensure_root(&staging_root)
            .await
            .map_err(|error| format!("failed to create staging directory: {error}"))?;
        let client = Arc::new(NodeClient::new(sf_proto::GOAL_FILES_VSOCK_PORT));
        let (tx, mut rx) = mpsc::channel::<FsRequest>(SERVICE_CAPACITY);
        tokio::spawn(async move {
            let mut service = GoalService {
                client,
                inodes: InodeTable::new(),
                handles: HashMap::new(),
                next_fh: 1,
                staging_root,
                mode_overrides: HashMap::new(),
                pending_staging: HashMap::new(),
            };
            while let Some(request) = rx.recv().await {
                service.handle(request).await;
            }
        });
        let filesystem = GoalFilesystem { tx };
        let mount_point = PathBuf::from(path);
        let mount_label = path.to_owned();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("goal-fuse".to_owned())
            .spawn(move || {
                let mut config = Config::default();
                config.mount_options = vec![
                    MountOption::FSName("goal".to_owned()),
                    MountOption::Subtype("sf-goal".to_owned()),
                    MountOption::NoDev,
                    MountOption::NoSuid,
                ];
                config.acl = SessionACL::All;
                match Session::new(filesystem, &mount_point, &config) {
                    Ok(session) => {
                        let _ = ready_tx.send(Ok(()));
                        if let Err(error) = session.run() {
                            tracing::warn!(
                                path = %mount_label,
                                error = %error,
                                "goal fuse session ended with error"
                            );
                        }
                    }
                    Err(error) => {
                        let _ =
                            ready_tx.send(Err(format!("failed to mount {mount_label}: {error}")));
                    }
                }
            })
            .map_err(|error| format!("failed to start goal fuse thread: {error}"))?;
        match ready_rx.await {
            Ok(Ok(())) => {
                *lock(&self.inner) = Some(MountedGoal {
                    path: path.to_owned(),
                    thread,
                });
                Ok(())
            }
            Ok(Err(message)) => Err(message),
            Err(_) => Err("goal fuse thread stopped before mounting".to_owned()),
        }
    }
}

impl Drop for GoalMount {
    fn drop(&mut self) {
        if let Some(mounted) = lock(&self.inner).take() {
            let _ = nix::mount::umount2(mounted.path.as_str(), nix::mount::MntFlags::MNT_DETACH);
            drop(mounted.thread);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inode_table_reuses_paths_and_moves_whole_subtrees() {
        let mut table = InodeTable::new();
        assert_eq!(table.path(1).as_deref(), Some("/"));
        let dir = table.ensure("/dir");
        let file = table.ensure("/dir/file.txt");
        assert_eq!(table.ensure("/dir"), dir);
        assert_eq!(table.ensure("/dir/file.txt"), file);
        assert_eq!(table.ino("/dir/file.txt"), Some(file));
        table.rename_prefix("/dir", "/moved");
        assert_eq!(table.path(dir).as_deref(), Some("/moved"));
        assert_eq!(table.path(file).as_deref(), Some("/moved/file.txt"));
        assert_eq!(table.ino("/moved/file.txt"), Some(file));
        assert_eq!(table.ino("/dir/file.txt"), None);
        table.remove_path("/moved/file.txt");
        assert_eq!(table.ino("/moved/file.txt"), None);
        assert_eq!(table.path(file), None);
    }

    #[test]
    fn staging_state_keeps_upload_id_until_commit_succeeds() {
        let mut state = StagingState::opened_existing(3);
        assert!(!state.is_dirty());
        assert_eq!(state.upload_id, None);
        let id = state.mark_dirty();
        assert!(state.is_dirty());
        assert_eq!(state.upload_id, Some(id));
        assert_eq!(state.mark_dirty(), id);
        state.commit_succeeded(4);
        assert!(!state.is_dirty());
        assert_eq!(state.base_version, 4);
        assert_eq!(state.upload_id, None);
        let second = state.mark_dirty();
        assert_ne!(second, id);

        let truncated = StagingState::opened_truncated(7);
        assert!(truncated.is_dirty());
        assert!(truncated.upload_id.is_some());
        assert_eq!(truncated.base_version, 7);
    }

    #[test]
    fn errno_mapping_matches_the_documented_errors() {
        assert_eq!(errno_for(GoalFileError::NotFound), Errno::ENOENT);
        assert_eq!(errno_for(GoalFileError::Exists), Errno::EEXIST);
        assert_eq!(errno_for(GoalFileError::NotEmpty), Errno::ENOTEMPTY);
        assert_eq!(errno_for(GoalFileError::QuotaExceeded), Errno::EDQUOT);
        assert_eq!(errno_for(GoalFileError::TooLarge), Errno::EFBIG);
        assert_eq!(errno_for(GoalFileError::InvalidPath), Errno::EINVAL);
        assert_eq!(errno_for(GoalFileError::Unavailable), Errno::EIO);
    }

    #[tokio::test]
    async fn staging_root_and_files_are_private_and_unpredictable() {
        let base = std::env::temp_dir().join(format!(
            "sf-goal-staging-{}-{}",
            std::process::id(),
            GoalUploadId::new()
        ));
        let root = base.join("staging");
        Staging::ensure_root(&root).await.expect("create root");
        let metadata = std::fs::metadata(&root).expect("root metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        let first = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("first staging");
        let second = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("second staging");
        assert_ne!(first.path, second.path);
        assert_ne!(
            first.path.file_name().and_then(OsStr::to_str),
            second.path.file_name().and_then(OsStr::to_str)
        );
        let file_mode = std::fs::metadata(&first.path).expect("file metadata");
        assert_eq!(file_mode.permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_file(&first.path);
        let _ = std::fs::remove_file(&second.path);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rename_moves_pending_staging_subtrees_and_discards_replaced_targets() {
        let base = std::env::temp_dir().join(format!(
            "sf-goal-pending-{}-{}",
            std::process::id(),
            GoalUploadId::new()
        ));
        let root = base.join("staging");
        let mut service = GoalService {
            client: Arc::new(NodeClient::new(0)),
            inodes: InodeTable::new(),
            handles: HashMap::new(),
            next_fh: 1,
            staging_root: root.clone(),
            mode_overrides: HashMap::new(),
            pending_staging: HashMap::new(),
        };
        let source = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("source staging");
        let source_child = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("source child staging");
        let replaced = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("replaced staging");
        let replaced_child = Staging::empty(&root, 0o644, 1, false, None)
            .await
            .expect("replaced child staging");
        let replaced_paths = vec![replaced.path.clone(), replaced_child.path.clone()];
        service.pending_staging.insert("/dir".to_owned(), source);
        service
            .pending_staging
            .insert("/dir/child".to_owned(), source_child);
        service.pending_staging.insert("/dest".to_owned(), replaced);
        service
            .pending_staging
            .insert("/dest/old".to_owned(), replaced_child);
        service.move_pending_prefix("/dir", "/dest").await;
        assert!(!service.pending_staging.contains_key("/dir"));
        assert!(!service.pending_staging.contains_key("/dir/child"));
        assert!(service.pending_staging.contains_key("/dest"));
        assert!(service.pending_staging.contains_key("/dest/child"));
        assert!(!service.pending_staging.contains_key("/dest/old"));
        for path in replaced_paths {
            assert!(!path.exists());
        }
        for staging in service.pending_staging.values() {
            let _ = std::fs::remove_file(&staging.path);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn session_attribution_walks_parent_processes() {
        let agent_pid = std::process::id();
        let session_id = SessionId::new();
        register_agent(agent_pid, session_id);
        assert_eq!(session_for_pid(agent_pid), Some(session_id));
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 1"])
            .spawn()
            .expect("spawn child");
        assert_eq!(session_for_pid(child.id()), Some(session_id));
        let _ = child.kill();
        let _ = child.wait();
        unregister_agent(agent_pid);
        assert_eq!(session_for_pid(agent_pid), None);
    }

    #[test]
    fn session_tokens_are_available_only_for_registered_sessions() {
        let session_id = SessionId::new();
        let other = SessionId::new();
        set_session_token(session_id, Some("secret-token"));
        assert_eq!(
            session_token_for(session_id).as_deref(),
            Some("secret-token")
        );
        assert_eq!(session_token_for(other), None);
        set_session_token(session_id, Some(""));
        assert_eq!(session_token_for(session_id), None);
        set_session_token(session_id, Some("next-token"));
        clear_session_token(session_id);
        assert_eq!(session_token_for(session_id), None);
    }
}
