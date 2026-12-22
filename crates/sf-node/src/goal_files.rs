//! Goal file relay and chunk cache for the guest FUSE mount.

use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use bytes::Bytes;
use futures::Stream;
use sf_compute::GuestStream;
use sf_core::ids::{ComputerId, GoalFileObjectId, GoalUploadId, SessionId};
use sf_proto::goal_files::{
    BeginUploadRequest, BeginUploadResponse, CommitRequest, GOAL_FILE_CHUNK_BYTES,
    GOAL_FILE_FRAME_MAX_BYTES, GoalFileEntry, GoalFileError, GoalFileKind, GoalFileRequest,
    GoalFileResponse, OpsRequest, PutUploadResponse,
};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf};
use tokio::sync::mpsc;
use url::Url;

use crate::identity::Identity;

/// Default size of the node's on-disk goal file chunk cache.
pub const DEFAULT_GOAL_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_CHUNK_BYTES: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 4;
const MAX_PENDING_UPLOADS: usize = 1024;

static SESSION_TOKENS: LazyLock<Mutex<HashMap<(ComputerId, SessionId), String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn remember_session_token(computer: ComputerId, session_id: SessionId, token: String) {
    if token.is_empty() {
        forget_session_token(computer, session_id);
        return;
    }
    lock(&SESSION_TOKENS).insert((computer, session_id), token);
}

pub(crate) fn forget_session_token(computer: ComputerId, session_id: SessionId) {
    lock(&SESSION_TOKENS).remove(&(computer, session_id));
}

pub(crate) fn forget_computer_tokens(computer: ComputerId) {
    lock(&SESSION_TOKENS).retain(|(token_computer, _), _| *token_computer != computer);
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

fn authorized_session(
    computer: ComputerId,
    session_id: Option<SessionId>,
    goal_file_token: Option<&str>,
) -> Option<SessionId> {
    let session_id = session_id?;
    let token = goal_file_token.filter(|token| !token.is_empty())?;
    let expected = lock(&SESSION_TOKENS)
        .get(&(computer, session_id))
        .cloned()?;
    constant_time_eq(expected.as_bytes(), token.as_bytes()).then_some(session_id)
}

/// Configuration for the node's goal file relay.
#[derive(Debug, Clone)]
pub struct GoalFileRelayConfig {
    /// Base HTTP or HTTPS URL of the control plane, without a trailing slash.
    pub base_url: String,
    /// Path to the node's identity file with its control plane secret.
    pub identity_path: PathBuf,
    /// Directory holding cached object chunks.
    pub cache_dir: PathBuf,
    /// Maximum bytes kept in the chunk cache.
    pub cache_bytes: u64,
}

impl GoalFileRelayConfig {
    /// Builds a config whose control plane URL is derived from the node link URL.
    pub fn from_control_url(
        control_url: &str,
        identity_path: PathBuf,
        cache_dir: PathBuf,
        cache_bytes: u64,
    ) -> Result<Self, String> {
        let parsed = Url::parse(control_url).map_err(|error| error.to_string())?;
        let scheme = match parsed.scheme() {
            "ws" => "http",
            "wss" => "https",
            other => return Err(format!("unsupported control plane url scheme {other:?}")),
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| "control plane url has no host".to_owned())?;
        let mut base = String::new();
        base.push_str(scheme);
        base.push_str("://");
        base.push_str(host);
        if let Some(port) = parsed.port() {
            base.push(':');
            base.push_str(&port.to_string());
        }
        Ok(Self {
            base_url: base,
            identity_path,
            cache_dir,
            cache_bytes,
        })
    }
}

/// One chunk cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ChunkKey {
    computer: ComputerId,
    object_id: GoalFileObjectId,
    index: u64,
}

struct CacheEntry {
    size: u64,
    last_used: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<ChunkKey, CacheEntry>,
    total_bytes: u64,
    tick: u64,
}

fn parse_chunk_file_name(name: &str) -> Option<ChunkKey> {
    let stem = name.strip_suffix(".chunk")?;
    let (rest, index_text) = stem.rsplit_once('-')?;
    let (computer_hex, object_hex) = rest.split_once('-')?;
    if computer_hex.len() != 32
        || !computer_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        || object_hex.len() != 32
        || !object_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let index = index_text.parse::<u64>().ok()?;
    let computer = format!("cmp_{computer_hex}").parse::<ComputerId>().ok()?;
    let object_id = format!("gfo_{object_hex}")
        .parse::<GoalFileObjectId>()
        .ok()?;
    Some(ChunkKey {
        computer,
        object_id,
        index,
    })
}

fn chunk_file_name(key: ChunkKey) -> String {
    format!(
        "{}-{}-{}.chunk",
        key.computer.as_uuid().simple(),
        key.object_id.as_uuid().simple(),
        key.index
    )
}

fn rescan_cache(dir: &Path, capacity_bytes: u64) -> CacheState {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(key) = parse_chunk_file_name(name) else {
                continue;
            };
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            let modified = metadata
                .modified()
                .unwrap_or(UNIX_EPOCH)
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| {
                    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
                });
            found.push((modified, key, metadata.len()));
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let mut state = CacheState::default();
    for (_, key, size) in found {
        let tick = state.tick.wrapping_add(1);
        state.tick = tick;
        state.entries.insert(
            key,
            CacheEntry {
                size,
                last_used: tick,
            },
        );
        state.total_bytes = state.total_bytes.saturating_add(size);
    }
    let mut evicted = Vec::new();
    while state.total_bytes > capacity_bytes {
        let victim = state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| *key);
        let Some(victim) = victim else {
            break;
        };
        if let Some(entry) = state.entries.remove(&victim) {
            state.total_bytes = state.total_bytes.saturating_sub(entry.size);
            evicted.push(victim);
        }
    }
    for key in evicted {
        let _ = std::fs::remove_file(dir.join(chunk_file_name(key)));
    }
    state
}

struct ChunkCacheInner {
    capacity_bytes: u64,
    dir: PathBuf,
    state: Mutex<CacheState>,
    key_locks: Mutex<HashMap<ChunkKey, Arc<tokio::sync::Mutex<()>>>>,
    fetches: AtomicU64,
}

/// A bounded on-disk cache of immutable goal file chunks keyed by object and index.
#[derive(Clone)]
pub struct ChunkCache {
    inner: Arc<ChunkCacheInner>,
}

impl ChunkCache {
    /// Creates a cache under `dir` that evicts least recently used chunks over `capacity_bytes`.
    pub fn new(dir: impl Into<PathBuf>, capacity_bytes: u64) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        let metadata = std::fs::symlink_metadata(&dir)?;
        if !metadata.file_type().is_dir() {
            return Err(std::io::Error::other(format!(
                "goal chunk cache {} is not a directory",
                dir.display()
            )));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let state = rescan_cache(&dir, capacity_bytes);
        Ok(Self {
            inner: Arc::new(ChunkCacheInner {
                capacity_bytes,
                dir,
                state: Mutex::new(state),
                key_locks: Mutex::new(HashMap::new()),
                fetches: AtomicU64::new(0),
            }),
        })
    }

    /// Returns how many chunk fetches the cache has performed.
    #[must_use]
    pub fn fetch_count(&self) -> u64 {
        self.inner.fetches.load(Ordering::Relaxed)
    }

    /// Returns the cached byte count.
    #[cfg(test)]
    fn cached_bytes(&self) -> u64 {
        lock(&self.inner.state).total_bytes
    }

    /// Returns whether `key` is currently cached.
    #[cfg(test)]
    fn contains(&self, computer: ComputerId, object_id: GoalFileObjectId, index: u64) -> bool {
        lock(&self.inner.state).entries.contains_key(&ChunkKey {
            computer,
            object_id,
            index,
        })
    }

    fn chunk_path(&self, key: ChunkKey) -> PathBuf {
        self.inner.dir.join(chunk_file_name(key))
    }

    async fn read_cached(&self, key: ChunkKey) -> Option<Bytes> {
        let path = self.chunk_path(key);
        let bytes = async {
            let mut file = tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&path)
                .await
                .ok()?;
            let metadata = file.metadata().await.ok()?;
            if !metadata.is_file() || metadata.len() > GOAL_FILE_CHUNK_BYTES {
                return None;
            }
            let capacity = usize::try_from(metadata.len()).ok()?;
            let mut bytes = Vec::with_capacity(capacity);
            file.read_to_end(&mut bytes).await.ok()?;
            Some(Bytes::from(bytes))
        }
        .await;
        if bytes.is_none() {
            let mut state = lock(&self.inner.state);
            if let Some(entry) = state.entries.remove(&key) {
                state.total_bytes = state.total_bytes.saturating_sub(entry.size);
            }
        }
        bytes
    }

    fn touch(&self, key: ChunkKey) -> bool {
        let mut state = lock(&self.inner.state);
        let tick = state.tick.wrapping_add(1);
        state.tick = tick;
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.last_used = tick;
            true
        } else {
            false
        }
    }

    fn key_lock(&self, key: ChunkKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock(&self.inner.key_locks);
        Arc::clone(
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn release_key_lock(&self, key: ChunkKey, key_lock: &Arc<tokio::sync::Mutex<()>>) {
        let mut locks = lock(&self.inner.key_locks);
        if Arc::strong_count(key_lock) == 2 {
            locks.remove(&key);
        }
    }

    async fn store(&self, key: ChunkKey, bytes: &Bytes) {
        if bytes.len() as u64 > self.inner.capacity_bytes {
            return;
        }
        let path = self.chunk_path(key);
        let mut random = [0_u8; 16];
        rand::fill(&mut random);
        let temp_path = self.inner.dir.join(format!(
            ".tmp-{}-{:032x}",
            std::process::id(),
            u128::from_le_bytes(random)
        ));
        let written = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&temp_path)
                .await?;
            file.write_all(bytes).await?;
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&temp_path, &path).await
        }
        .await;
        if let Err(error) = written {
            let _ = tokio::fs::remove_file(&temp_path).await;
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to write goal chunk to cache"
            );
            return;
        }
        let evicted = {
            let mut state = lock(&self.inner.state);
            if let Some(old) = state.entries.remove(&key) {
                state.total_bytes = state.total_bytes.saturating_sub(old.size);
            }
            let tick = state.tick.wrapping_add(1);
            state.tick = tick;
            state.entries.insert(
                key,
                CacheEntry {
                    size: bytes.len() as u64,
                    last_used: tick,
                },
            );
            state.total_bytes = state.total_bytes.saturating_add(bytes.len() as u64);
            let mut evicted = Vec::new();
            while state.total_bytes > self.inner.capacity_bytes {
                let victim = state
                    .entries
                    .iter()
                    .filter(|(candidate, _)| **candidate != key)
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(candidate, _)| *candidate);
                let Some(victim) = victim else {
                    break;
                };
                if let Some(entry) = state.entries.remove(&victim) {
                    state.total_bytes = state.total_bytes.saturating_sub(entry.size);
                    evicted.push(victim);
                }
            }
            evicted
        };
        for victim in evicted {
            let path = self.chunk_path(victim);
            let _ = tokio::fs::remove_file(path).await;
        }
    }

    async fn get_or_fetch<F, Fut>(
        &self,
        computer: ComputerId,
        object_id: GoalFileObjectId,
        index: u64,
        fetch: F,
    ) -> Result<Bytes, GoalFileError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<Bytes, GoalFileError>>,
    {
        let key = ChunkKey {
            computer,
            object_id,
            index,
        };
        loop {
            if self.touch(key) {
                if let Some(bytes) = self.read_cached(key).await {
                    return Ok(bytes);
                }
                continue;
            }
            let key_lock = self.key_lock(key);
            let guard = key_lock.lock().await;
            if self.touch(key) {
                drop(guard);
                self.release_key_lock(key, &key_lock);
                if let Some(bytes) = self.read_cached(key).await {
                    return Ok(bytes);
                }
                continue;
            }
            self.inner.fetches.fetch_add(1, Ordering::Relaxed);
            let result = fetch().await;
            match result {
                Ok(bytes) => {
                    self.store(key, &bytes).await;
                    drop(guard);
                    self.release_key_lock(key, &key_lock);
                    return Ok(bytes);
                }
                Err(error) => {
                    drop(guard);
                    self.release_key_lock(key, &key_lock);
                    return Err(error);
                }
            }
        }
    }
}

#[derive(Clone)]
enum UploadStage {
    Begun {
        server_upload_id: GoalUploadId,
        direct: bool,
        put_url: Option<String>,
    },
    Uploaded {
        server_upload_id: GoalUploadId,
    },
    Committed {
        entry: GoalFileEntry,
    },
}

struct PendingUpload {
    computer: ComputerId,
    path: String,
    size: u64,
    sha256: [u8; 32],
    base_version: Option<u64>,
    mode: Option<u32>,
    session_id: Option<SessionId>,
    stage: UploadStage,
}

impl PendingUpload {
    fn matches(&self, computer: ComputerId, request: &WriteRequest) -> bool {
        self.computer == computer
            && self.path == request.path
            && self.size == request.size
            && self.sha256 == request.sha256
            && self.base_version == request.base_version
            && self.mode == request.mode
            && self.session_id == request.session_id
    }
}

struct RelayInner {
    config: GoalFileRelayConfig,
    client: reqwest::Client,
    cache: ChunkCache,
    uploads: Mutex<HashMap<GoalUploadId, PendingUpload>>,
    upload_order: Mutex<Vec<GoalUploadId>>,
}

/// Relays guest goal file requests to the control plane and caches read chunks.
#[derive(Clone)]
pub struct GoalFileRelay {
    inner: Arc<RelayInner>,
}

impl GoalFileRelay {
    /// Creates a relay backed by `config`.
    pub fn new(config: GoalFileRelayConfig) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        let cache = ChunkCache::new(&config.cache_dir, config.cache_bytes)
            .map_err(|error| format!("failed to create goal chunk cache: {error}"))?;
        Ok(Self {
            inner: Arc::new(RelayInner {
                config,
                client,
                cache,
                uploads: Mutex::new(HashMap::new()),
                upload_order: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Returns the chunk cache used by this relay.
    #[must_use]
    pub fn cache(&self) -> ChunkCache {
        self.inner.cache.clone()
    }

    /// Serves one guest connection until its single request is answered.
    pub async fn handle(
        &self,
        computer: ComputerId,
        stream: Box<dyn GuestStream>,
    ) -> Result<(), String> {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let request: GoalFileRequest = read_frame(&mut reader).await?;
        let id = request_id(&request);
        let (response, body) = match request {
            GoalFileRequest::Stat { path, .. } => match self.stat(computer, &path).await {
                Ok(entry) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
            },
            GoalFileRequest::List { path, .. } => match self.list(computer, &path).await {
                Ok(entries) => (GoalFileResponse::List { id, entries }, Body::Empty),
                Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
            },
            GoalFileRequest::Open { path, .. } => match self.open(computer, &path).await {
                Ok(entry) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
            },
            GoalFileRequest::Read {
                object_id,
                offset,
                len,
                ..
            } => match self.read(computer, object_id, offset, len).await {
                Ok(bytes) => {
                    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    (GoalFileResponse::Data { id, len }, Body::Bytes(bytes))
                }
                Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
            },
            GoalFileRequest::Create {
                path,
                mode,
                exclusive,
                session_id,
                goal_file_token,
                ..
            } => {
                let session_id =
                    authorized_session(computer, session_id, goal_file_token.as_deref());
                let request = OpsRequest::Create {
                    path,
                    mode: Some(mode),
                    exclusive,
                    session_id,
                };
                match self.ops(computer, request).await {
                    Ok(Some(entry)) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                    Ok(None) => (GoalFileResponse::Ok { id }, Body::Empty),
                    Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
                }
            }
            GoalFileRequest::Mkdir {
                path,
                mode,
                session_id,
                goal_file_token,
                ..
            } => {
                let session_id =
                    authorized_session(computer, session_id, goal_file_token.as_deref());
                let request = OpsRequest::Mkdir {
                    path,
                    mode,
                    session_id,
                };
                match self.ops(computer, request).await {
                    Ok(Some(entry)) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                    Ok(None) => (GoalFileResponse::Ok { id }, Body::Empty),
                    Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
                }
            }
            GoalFileRequest::Remove {
                path,
                session_id,
                goal_file_token,
                ..
            } => {
                let session_id =
                    authorized_session(computer, session_id, goal_file_token.as_deref());
                let request = OpsRequest::Remove { path, session_id };
                match self.ops(computer, request).await {
                    Ok(Some(entry)) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                    Ok(None) => (GoalFileResponse::Ok { id }, Body::Empty),
                    Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
                }
            }
            GoalFileRequest::Rename {
                from,
                to,
                replace,
                session_id,
                goal_file_token,
                ..
            } => {
                let session_id =
                    authorized_session(computer, session_id, goal_file_token.as_deref());
                let request = OpsRequest::Rename {
                    from,
                    to,
                    replace,
                    session_id,
                };
                match self.ops(computer, request).await {
                    Ok(Some(entry)) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                    Ok(None) => (GoalFileResponse::Ok { id }, Body::Empty),
                    Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
                }
            }
            GoalFileRequest::Write {
                path,
                base_version,
                size,
                sha256,
                mode,
                upload_id,
                session_id,
                goal_file_token,
                ..
            } => {
                let session_id =
                    authorized_session(computer, session_id, goal_file_token.as_deref());
                let result = self
                    .write(
                        computer,
                        WriteRequest {
                            path,
                            base_version,
                            size,
                            sha256,
                            mode,
                            upload_id,
                            session_id,
                        },
                        reader,
                    )
                    .await;
                match result {
                    Ok(entry) => (GoalFileResponse::Entry { id, entry }, Body::Empty),
                    Err(error) => (GoalFileResponse::Error { id, error }, Body::Empty),
                }
            }
        };
        write_frame(&mut writer, &response).await?;
        if let Body::Bytes(bytes) = body
            && !bytes.is_empty()
        {
            writer
                .write_all(&bytes)
                .await
                .map_err(|error| error.to_string())?;
        }
        writer.flush().await.map_err(|error| error.to_string())?;
        Ok(())
    }

    async fn node_token(&self) -> Result<String, GoalFileError> {
        let raw = tokio::fs::read_to_string(&self.inner.config.identity_path)
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        let identity: Identity =
            serde_json::from_str(&raw).map_err(|_| GoalFileError::Unavailable)?;
        Ok(format!("{}:{}", identity.node_id, identity.secret))
    }

    fn route(&self, computer: ComputerId, suffix: &str) -> String {
        format!(
            "{}/v1/node/computers/{computer}/goal-files{suffix}",
            self.inner.config.base_url
        )
    }

    fn route_with_query(
        &self,
        computer: ComputerId,
        suffix: &str,
        query: &[(&str, &str)],
    ) -> Result<String, GoalFileError> {
        let mut url =
            Url::parse(&self.route(computer, suffix)).map_err(|_| GoalFileError::Unavailable)?;
        {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        Ok(url.to_string())
    }

    async fn send_get(
        &self,
        url: &str,
        token: &str,
        range: Option<(u64, u64)>,
    ) -> Result<reqwest::Response, GoalFileError> {
        let mut current = url.to_owned();
        let mut auth = Some(token.to_owned());
        for _ in 0..=MAX_REDIRECTS {
            let mut request = self.inner.client.get(&current);
            if let Some(token) = &auth {
                request = request.bearer_auth(token);
            }
            if let Some((start, end)) = range {
                request = request.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
            }
            let response = request
                .send()
                .await
                .map_err(|_| GoalFileError::Unavailable)?;
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or(GoalFileError::Unavailable)?;
                let next = Url::parse(location)
                    .or_else(|_| Url::parse(&current).and_then(|base| base.join(location)))
                    .map_err(|_| GoalFileError::Unavailable)?;
                let base = Url::parse(&self.inner.config.base_url)
                    .map_err(|_| GoalFileError::Unavailable)?;
                if next.origin() != base.origin() {
                    auth = None;
                }
                current = next.to_string();
                continue;
            }
            return Ok(response);
        }
        Err(GoalFileError::Unavailable)
    }

    async fn send_json<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, GoalFileError> {
        if !response.status().is_success() {
            return Err(map_error_response(response).await);
        }
        response
            .json::<T>()
            .await
            .map_err(|_| GoalFileError::Unavailable)
    }

    async fn stat(&self, computer: ComputerId, path: &str) -> Result<GoalFileEntry, GoalFileError> {
        let token = self.node_token().await?;
        let url = self.route_with_query(computer, "/stat", &[("path", path)])?;
        let response = self
            .inner
            .client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        let entry: NodeEntryDto = self.send_json(response).await?;
        entry.into_entry()
    }

    async fn open(&self, computer: ComputerId, path: &str) -> Result<GoalFileEntry, GoalFileError> {
        let token = self.node_token().await?;
        let url = self.route_with_query(computer, "/open", &[("path", path)])?;
        let response = self
            .inner
            .client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        let entry: NodeEntryDto = self.send_json(response).await?;
        entry.into_entry()
    }

    async fn list(
        &self,
        computer: ComputerId,
        path: &str,
    ) -> Result<Vec<GoalFileEntry>, GoalFileError> {
        let token = self.node_token().await?;
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let url = match &cursor {
                Some(cursor) => {
                    self.route_with_query(computer, "/list", &[("path", path), ("cursor", cursor)])?
                }
                None => self.route_with_query(computer, "/list", &[("path", path)])?,
            };
            let response = self
                .inner
                .client
                .get(url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|_| GoalFileError::Unavailable)?;
            let page: NodeListDto = self.send_json(response).await?;
            for entry in page.entries {
                entries.push(entry.into_entry()?);
            }
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(entries)
    }

    async fn ops(
        &self,
        computer: ComputerId,
        request: OpsRequest,
    ) -> Result<Option<GoalFileEntry>, GoalFileError> {
        let expects_entry = !matches!(request, OpsRequest::Remove { .. });
        let token = self.node_token().await?;
        let response = self
            .inner
            .client
            .post(self.route(computer, "/ops"))
            .bearer_auth(token)
            .json(&request)
            .send()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        if !response.status().is_success() {
            return Err(map_error_response(response).await);
        }
        if expects_entry {
            let entry: NodeEntryDto = response
                .json()
                .await
                .map_err(|_| GoalFileError::Unavailable)?;
            Ok(Some(entry.into_entry()?))
        } else {
            Ok(None)
        }
    }

    async fn read(
        &self,
        computer: ComputerId,
        object_id: GoalFileObjectId,
        offset: u64,
        len: u32,
    ) -> Result<Bytes, GoalFileError> {
        let index = offset / GOAL_FILE_CHUNK_BYTES;
        let chunk_start = index.saturating_mul(GOAL_FILE_CHUNK_BYTES);
        let relay = self.clone();
        let bytes = self
            .inner
            .cache
            .get_or_fetch(computer, object_id, index, move || {
                let relay = relay.clone();
                async move { relay.fetch_chunk(computer, object_id, index).await }
            })
            .await?;
        let within = usize::try_from(offset.saturating_sub(chunk_start)).unwrap_or(0);
        if within >= bytes.len() {
            return Ok(Bytes::new());
        }
        let available = bytes.len() - within;
        let take = usize::try_from(len).unwrap_or(usize::MAX).min(available);
        Ok(bytes.slice(within..within + take))
    }

    async fn fetch_chunk(
        &self,
        computer: ComputerId,
        object_id: GoalFileObjectId,
        index: u64,
    ) -> Result<Bytes, GoalFileError> {
        let token = self.node_token().await?;
        let start = index.saturating_mul(GOAL_FILE_CHUNK_BYTES);
        let end = start
            .saturating_add(GOAL_FILE_CHUNK_BYTES)
            .saturating_sub(1);
        let url = self.route(computer, &format!("/objects/{object_id}"));
        let response = self.send_get(&url, &token, Some((start, end))).await?;
        if !response.status().is_success() {
            return Err(map_error_response(response).await);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        Ok(bytes)
    }

    async fn write(
        &self,
        computer: ComputerId,
        request: WriteRequest,
        mut reader: ReadHalf<Box<dyn GuestStream>>,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let existing = {
            let uploads = lock(&self.inner.uploads);
            uploads
                .get(&request.upload_id)
                .map(|upload| (upload.matches(computer, &request), upload.stage.clone()))
        };
        if let Some((false, _)) = existing {
            let _ = drain_exact(&mut reader, request.size).await;
            return Err(GoalFileError::InvalidPath);
        }
        let stage = existing.map(|(_, stage)| stage);
        match stage {
            Some(UploadStage::Committed { entry }) => {
                drain_exact(&mut reader, request.size).await?;
                return Ok(entry);
            }
            Some(UploadStage::Uploaded { server_upload_id }) => {
                drain_exact(&mut reader, request.size).await?;
                return self
                    .commit(computer, request.upload_id, server_upload_id, &request)
                    .await;
            }
            Some(UploadStage::Begun {
                server_upload_id,
                direct,
                put_url,
            }) => {
                self.put_upload(
                    computer,
                    &request,
                    reader,
                    server_upload_id,
                    direct,
                    put_url.as_deref(),
                )
                .await?;
                self.set_stage(
                    request.upload_id,
                    UploadStage::Uploaded { server_upload_id },
                );
                return self
                    .commit(computer, request.upload_id, server_upload_id, &request)
                    .await;
            }
            None => {}
        }
        let token = self.node_token().await?;
        let begin = BeginUploadRequest {
            path: request.path.clone(),
            size: request.size,
            sha256: Some(hex::encode(request.sha256)),
            mode: request.mode,
            base_version: request.base_version,
            session_id: request.session_id,
        };
        let response = match self
            .inner
            .client
            .post(self.route(computer, "/uploads"))
            .bearer_auth(&token)
            .json(&begin)
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => {
                let _ = drain_exact(&mut reader, request.size).await;
                return Err(GoalFileError::Unavailable);
            }
        };
        let started: BeginUploadResponse = match self.send_json(response).await {
            Ok(started) => started,
            Err(error) => {
                let _ = drain_exact(&mut reader, request.size).await;
                return Err(error);
            }
        };
        self.insert_pending(
            request.upload_id,
            PendingUpload {
                computer,
                path: request.path.clone(),
                size: request.size,
                sha256: request.sha256,
                base_version: request.base_version,
                mode: request.mode,
                session_id: request.session_id,
                stage: UploadStage::Begun {
                    server_upload_id: started.upload_id,
                    direct: started.direct,
                    put_url: started.put_url.clone(),
                },
            },
        );
        self.put_upload(
            computer,
            &request,
            reader,
            started.upload_id,
            started.direct,
            started.put_url.as_deref(),
        )
        .await?;
        self.set_stage(
            request.upload_id,
            UploadStage::Uploaded {
                server_upload_id: started.upload_id,
            },
        );
        self.commit(computer, request.upload_id, started.upload_id, &request)
            .await
    }

    async fn put_upload(
        &self,
        computer: ComputerId,
        request: &WriteRequest,
        reader: ReadHalf<Box<dyn GuestStream>>,
        server_upload_id: GoalUploadId,
        direct: bool,
        put_url: Option<&str>,
    ) -> Result<(), GoalFileError> {
        let body = body_from_reader(reader, request.size);
        let url = if direct {
            self.route(computer, &format!("/uploads/{server_upload_id}"))
        } else {
            put_url.ok_or(GoalFileError::Unavailable)?.to_owned()
        };
        let mut builder = self
            .inner
            .client
            .put(url)
            .header(reqwest::header::CONTENT_LENGTH, request.size.to_string())
            .body(reqwest::Body::wrap_stream(body));
        if direct {
            builder = builder.bearer_auth(self.node_token().await?);
        }
        let response = builder
            .send()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        if !response.status().is_success() {
            return Err(map_error_response(response).await);
        }
        if direct {
            let _record: PutUploadResponse = response
                .json()
                .await
                .map_err(|_| GoalFileError::Unavailable)?;
        }
        Ok(())
    }

    async fn commit(
        &self,
        computer: ComputerId,
        client_upload_id: GoalUploadId,
        server_upload_id: GoalUploadId,
        request: &WriteRequest,
    ) -> Result<GoalFileEntry, GoalFileError> {
        let token = self.node_token().await?;
        let commit = CommitRequest {
            upload_id: server_upload_id,
            base_version: request.base_version,
            session_id: request.session_id,
        };
        let response = self
            .inner
            .client
            .post(self.route(computer, "/commit"))
            .bearer_auth(token)
            .json(&commit)
            .send()
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        let entry: NodeEntryDto = self.send_json(response).await?;
        let entry = entry.into_entry()?;
        self.set_stage(
            client_upload_id,
            UploadStage::Committed {
                entry: entry.clone(),
            },
        );
        Ok(entry)
    }

    fn insert_pending(&self, upload_id: GoalUploadId, pending: PendingUpload) {
        let mut uploads = lock(&self.inner.uploads);
        uploads.insert(upload_id, pending);
        let mut order = lock(&self.inner.upload_order);
        order.push(upload_id);
        while order.len() > MAX_PENDING_UPLOADS {
            if let Some(oldest) = order.first().copied() {
                order.remove(0);
                uploads.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn set_stage(&self, upload_id: GoalUploadId, stage: UploadStage) {
        if let Some(upload) = lock(&self.inner.uploads).get_mut(&upload_id) {
            upload.stage = stage;
        }
    }
}

struct WriteRequest {
    path: String,
    base_version: Option<u64>,
    size: u64,
    sha256: [u8; 32],
    mode: Option<u32>,
    upload_id: GoalUploadId,
    session_id: Option<SessionId>,
}

enum Body {
    Empty,
    Bytes(Bytes),
}

#[derive(serde::Deserialize)]
struct NodeEntryDto {
    path: String,
    kind: String,
    #[serde(default)]
    object_id: Option<GoalFileObjectId>,
    size: u64,
    mode: u32,
    version: u64,
    #[serde(with = "time::serde::rfc3339")]
    modified_at: OffsetDateTime,
}

impl NodeEntryDto {
    fn into_entry(self) -> Result<GoalFileEntry, GoalFileError> {
        let kind = GoalFileKind::parse(&self.kind).ok_or(GoalFileError::Unavailable)?;
        Ok(GoalFileEntry {
            path: self.path,
            kind,
            object_id: self.object_id,
            size: self.size,
            version: self.version,
            mode: self.mode,
            modified: self.modified_at.unix_timestamp(),
        })
    }
}

#[derive(serde::Deserialize)]
struct NodeListDto {
    entries: Vec<NodeEntryDto>,
    #[serde(default)]
    next_cursor: Option<String>,
}

async fn map_error_response(response: reqwest::Response) -> GoalFileError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(|message| message.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    match status.as_u16() {
        404 => GoalFileError::NotFound,
        409 => {
            if message.contains("quota") {
                GoalFileError::QuotaExceeded
            } else if message.contains("not empty") {
                GoalFileError::NotEmpty
            } else if message == "exists" || message.contains("already exists") {
                GoalFileError::Exists
            } else {
                GoalFileError::InvalidPath
            }
        }
        413 => GoalFileError::TooLarge,
        400 => GoalFileError::InvalidPath,
        _ => GoalFileError::Unavailable,
    }
}

fn request_id(request: &GoalFileRequest) -> u64 {
    match request {
        GoalFileRequest::Stat { id, .. }
        | GoalFileRequest::List { id, .. }
        | GoalFileRequest::Open { id, .. }
        | GoalFileRequest::Read { id, .. }
        | GoalFileRequest::Create { id, .. }
        | GoalFileRequest::Write { id, .. }
        | GoalFileRequest::Mkdir { id, .. }
        | GoalFileRequest::Remove { id, .. }
        | GoalFileRequest::Rename { id, .. } => *id,
    }
}

async fn read_frame<T: serde::de::DeserializeOwned>(
    reader: &mut ReadHalf<Box<dyn GuestStream>>,
) -> Result<T, String> {
    let mut length = [0_u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|error| format!("failed to read goal file frame length: {error}"))?;
    let length = usize::try_from(u32::from_be_bytes(length))
        .map_err(|_| "goal file frame length is too large".to_owned())?;
    if length > GOAL_FILE_FRAME_MAX_BYTES {
        return Err("goal file frame length exceeds the limit".to_owned());
    }
    let mut body = vec![0_u8; length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|error| format!("failed to read goal file frame: {error}"))?;
    serde_json::from_slice(&body).map_err(|error| format!("invalid goal file frame: {error}"))
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &GoalFileResponse,
) -> Result<(), String> {
    let body = serde_json::to_vec(message).map_err(|error| error.to_string())?;
    if body.len() > GOAL_FILE_FRAME_MAX_BYTES {
        return Err("goal file response frame exceeds the limit".to_owned());
    }
    let length =
        u32::try_from(body.len()).map_err(|_| "goal file response is too large".to_owned())?;
    writer
        .write_all(&length.to_be_bytes())
        .await
        .map_err(|error| error.to_string())?;
    writer
        .write_all(&body)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn drain_exact(
    reader: &mut ReadHalf<Box<dyn GuestStream>>,
    mut remaining: u64,
) -> Result<(), GoalFileError> {
    let mut buffer = vec![0_u8; BODY_CHUNK_BYTES];
    while remaining > 0 {
        let want =
            usize::try_from(remaining.min(BODY_CHUNK_BYTES as u64)).unwrap_or(BODY_CHUNK_BYTES);
        reader
            .read_exact(&mut buffer[..want])
            .await
            .map_err(|_| GoalFileError::Unavailable)?;
        remaining -= want as u64;
    }
    Ok(())
}

fn body_from_reader(
    mut reader: ReadHalf<Box<dyn GuestStream>>,
    size: u64,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::spawn(async move {
        let mut remaining = size;
        let mut buffer = vec![0_u8; BODY_CHUNK_BYTES];
        while remaining > 0 {
            let want =
                usize::try_from(remaining.min(BODY_CHUNK_BYTES as u64)).unwrap_or(BODY_CHUNK_BYTES);
            match reader.read_exact(&mut buffer[..want]).await {
                Ok(_) => {
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buffer[..want])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    remaining -= want as u64;
                }
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    break;
                }
            }
        }
    });
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}
#[cfg(test)]
mod tests {
    use sf_core::ids::GoalFileObjectId;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-node-goal-cache-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn cache_evicts_least_recently_used_chunks() {
        let dir = temp_dir("evict");
        let cache = ChunkCache::new(&dir, 16).expect("cache");
        let computer = ComputerId::new();
        let object = GoalFileObjectId::new();
        let fetch = |byte: u8| move || async move { Ok(Bytes::from(vec![byte; 8])) };
        let first = cache
            .get_or_fetch(computer, object, 0, fetch(1))
            .await
            .expect("first chunk");
        assert_eq!(first.len(), 8);
        cache
            .get_or_fetch(computer, object, 1, fetch(2))
            .await
            .expect("second chunk");
        assert_eq!(cache.cached_bytes(), 16);
        cache
            .get_or_fetch(computer, object, 0, fetch(9))
            .await
            .expect("cached first chunk");
        cache
            .get_or_fetch(computer, object, 2, fetch(3))
            .await
            .expect("third chunk");
        assert_eq!(cache.cached_bytes(), 16);
        assert!(cache.contains(computer, object, 0));
        assert!(!cache.contains(computer, object, 1));
        assert!(cache.contains(computer, object, 2));
        assert_eq!(cache.fetch_count(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_readers_of_one_chunk_fetch_it_once() {
        let dir = temp_dir("concurrent");
        let cache = ChunkCache::new(&dir, 1024).expect("cache");
        let computer = ComputerId::new();
        let object = GoalFileObjectId::new();
        let calls = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let calls = Arc::clone(&calls);
            handles.push(tokio::spawn(async move {
                cache
                    .get_or_fetch(computer, object, 0, || {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            Ok(Bytes::from_static(b"same bytes"))
                        }
                    })
                    .await
                    .expect("chunk")
            }));
        }
        for handle in handles {
            assert_eq!(
                handle.await.expect("join"),
                Bytes::from_static(b"same bytes")
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.fetch_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_fetch_is_not_cached_and_a_later_reader_retries() {
        let dir = temp_dir("retry");
        let cache = ChunkCache::new(&dir, 1024).expect("cache");
        let computer = ComputerId::new();
        let object = GoalFileObjectId::new();
        let failed = cache
            .get_or_fetch(computer, object, 0, || async {
                Err(GoalFileError::Unavailable)
            })
            .await;
        assert_eq!(failed, Err(GoalFileError::Unavailable));
        assert!(!cache.contains(computer, object, 0));
        let bytes = cache
            .get_or_fetch(computer, object, 0, || async {
                Ok(Bytes::from_static(b"ok"))
            })
            .await
            .expect("retry");
        assert_eq!(bytes, Bytes::from_static(b"ok"));
        assert_eq!(cache.fetch_count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_url_is_rewritten_to_http_base() {
        let config = GoalFileRelayConfig::from_control_url(
            "wss://control.example.com:8443/gateway",
            PathBuf::from("/tmp/identity.json"),
            PathBuf::from("/tmp/cache"),
            1024,
        )
        .expect("config");
        assert_eq!(config.base_url, "https://control.example.com:8443");
    }

    #[tokio::test]
    async fn rescan_enforces_cache_limit_on_prefilled_directory() {
        let dir = temp_dir("rescan");
        let computer = ComputerId::new();
        let object = GoalFileObjectId::new();
        {
            let cache = ChunkCache::new(&dir, 1024).expect("cache");
            for index in 0..4_u64 {
                let byte = u8::try_from(index).expect("index");
                cache
                    .get_or_fetch(computer, object, index, move || async move {
                        Ok(Bytes::from(vec![byte; 8]))
                    })
                    .await
                    .expect("store chunk");
            }
            assert_eq!(cache.cached_bytes(), 32);
        }
        let cache = ChunkCache::new(&dir, 16).expect("rescan cache");
        assert_eq!(cache.cached_bytes(), 16);
        assert_eq!(cache.fetch_count(), 0);
        let chunk_files = std::fs::read_dir(&dir)
            .expect("read cache dir")
            .flatten()
            .count();
        assert_eq!(chunk_files, 2);
        let kept = (0..4_u64)
            .find(|index| cache.contains(computer, object, *index))
            .expect("kept chunk");
        let bytes = cache
            .get_or_fetch(computer, object, kept, || async {
                Err(GoalFileError::Unavailable)
            })
            .await
            .expect("cached chunk remains readable");
        assert_eq!(bytes.len(), 8);
        assert_eq!(cache.fetch_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cache_keys_include_the_computer() {
        let dir = temp_dir("computer-key");
        let cache = ChunkCache::new(&dir, 1024).expect("cache");
        let first = ComputerId::new();
        let second = ComputerId::new();
        let object = GoalFileObjectId::new();
        assert_eq!(
            cache
                .get_or_fetch(first, object, 0, || async {
                    Ok(Bytes::from_static(b"first"))
                })
                .await
                .expect("first chunk"),
            Bytes::from_static(b"first")
        );
        assert_eq!(
            cache
                .get_or_fetch(second, object, 0, || async {
                    Ok(Bytes::from_static(b"second"))
                })
                .await
                .expect("second chunk"),
            Bytes::from_static(b"second")
        );
        assert!(cache.contains(first, object, 0));
        assert!(cache.contains(second, object, 0));
        assert_eq!(cache.fetch_count(), 2);
        assert_eq!(
            cache
                .get_or_fetch(first, object, 0, || async {
                    Err(GoalFileError::Unavailable)
                })
                .await
                .expect("cached first chunk"),
            Bytes::from_static(b"first")
        );
        assert_eq!(
            cache
                .get_or_fetch(second, object, 0, || async {
                    Err(GoalFileError::Unavailable)
                })
                .await
                .expect("cached second chunk"),
            Bytes::from_static(b"second")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_claims_require_the_matching_computer_and_token() {
        let computer = ComputerId::new();
        let other_computer = ComputerId::new();
        let session = SessionId::new();
        let other_session = SessionId::new();
        remember_session_token(computer, session, "secret-token".to_owned());
        assert_eq!(
            authorized_session(computer, Some(session), Some("secret-token")),
            Some(session)
        );
        assert_eq!(
            authorized_session(computer, Some(session), Some("wrong-token")),
            None
        );
        assert_eq!(authorized_session(computer, Some(session), None), None);
        assert_eq!(
            authorized_session(computer, Some(other_session), Some("secret-token")),
            None
        );
        assert_eq!(
            authorized_session(other_computer, Some(session), Some("secret-token")),
            None
        );
        assert_eq!(
            authorized_session(computer, None, Some("secret-token")),
            None
        );
        forget_session_token(computer, session);
        assert_eq!(
            authorized_session(computer, Some(session), Some("secret-token")),
            None
        );
    }

    async fn fake_ops(
        axum::extract::State(seen): axum::extract::State<Arc<Mutex<Vec<serde_json::Value>>>>,
        axum::Json(body): axum::Json<serde_json::Value>,
    ) -> axum::Json<serde_json::Value> {
        lock(&seen).push(body.clone());
        axum::Json(serde_json::json!({
            "path": body["path"],
            "kind": "file",
            "object_id": null,
            "size": 0,
            "mode": 420,
            "version": 1,
            "modified_at": "2026-01-01T00:00:00Z",
        }))
    }

    async fn send_create_request(
        relay: &GoalFileRelay,
        computer: ComputerId,
        session_id: SessionId,
        token: Option<&str>,
    ) {
        let (mut client, server) = tokio::io::duplex(4096);
        let request = GoalFileRequest::Create {
            id: 1,
            path: "/spoof.txt".to_owned(),
            mode: 0o644,
            exclusive: false,
            session_id: Some(session_id),
            goal_file_token: token.map(ToOwned::to_owned),
        };
        let body = serde_json::to_vec(&request).expect("serialize request");
        client
            .write_all(
                &u32::try_from(body.len())
                    .expect("frame length")
                    .to_be_bytes(),
            )
            .await
            .expect("write frame length");
        client.write_all(&body).await.expect("write frame body");
        relay
            .handle(computer, Box::new(server))
            .await
            .expect("relay handles create");
    }

    #[tokio::test]
    async fn relay_forwards_only_token_authorized_session_claims() {
        let dir = temp_dir("claims");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake control plane");
        let address = listener.local_addr().expect("fake control address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route(
                "/v1/node/computers/{computer_id}/goal-files/ops",
                axum::routing::post(fake_ops),
            )
            .with_state(Arc::clone(&seen));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let identity_path = dir.join("identity.json");
        Identity {
            node_id: sf_core::ids::NodeId::new(),
            secret: "node-secret".to_owned(),
        }
        .save(&identity_path)
        .expect("save identity");
        let relay = GoalFileRelay::new(GoalFileRelayConfig {
            base_url: format!("http://{address}"),
            identity_path,
            cache_dir: dir.join("cache"),
            cache_bytes: 1024,
        })
        .expect("relay");
        let computer = ComputerId::new();
        let other_computer = ComputerId::new();
        let session = SessionId::new();
        let other_session = SessionId::new();

        send_create_request(&relay, computer, session, None).await;
        assert_eq!(lock(&seen)[0]["session_id"], serde_json::Value::Null);

        remember_session_token(computer, session, "valid-token".to_owned());
        send_create_request(&relay, computer, session, Some("wrong-token")).await;
        assert_eq!(lock(&seen)[1]["session_id"], serde_json::Value::Null);

        send_create_request(&relay, computer, session, Some("valid-token")).await;
        assert_eq!(lock(&seen)[2]["session_id"], session.to_string());

        send_create_request(&relay, other_computer, session, Some("valid-token")).await;
        assert_eq!(lock(&seen)[3]["session_id"], serde_json::Value::Null);

        remember_session_token(computer, other_session, "other-token".to_owned());
        send_create_request(&relay, computer, other_session, Some("valid-token")).await;
        assert_eq!(lock(&seen)[4]["session_id"], serde_json::Value::Null);

        forget_session_token(computer, session);
        forget_session_token(computer, other_session);
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forgetting_a_computer_drops_all_its_session_tokens() {
        let computer = ComputerId::new();
        let other_computer = ComputerId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        remember_session_token(computer, first, "first-token".to_owned());
        remember_session_token(other_computer, second, "second-token".to_owned());
        forget_computer_tokens(computer);
        assert_eq!(
            authorized_session(computer, Some(first), Some("first-token")),
            None
        );
        assert_eq!(
            authorized_session(other_computer, Some(second), Some("second-token")),
            Some(second)
        );
        forget_computer_tokens(other_computer);
    }

    #[tokio::test]
    async fn cache_rejects_and_replaces_symlinked_chunks() {
        let dir = temp_dir("symlink");
        let cache = ChunkCache::new(&dir, 1024).expect("cache");
        assert_eq!(
            std::fs::metadata(&dir)
                .expect("cache metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let computer = ComputerId::new();
        let object = GoalFileObjectId::new();
        let key = ChunkKey {
            computer,
            object_id: object,
            index: 0,
        };
        let chunk_path = cache.chunk_path(key);
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, b"node secret").expect("write secret");
        std::os::unix::fs::symlink(&secret, &chunk_path).expect("symlink chunk");
        let before = cache.cached_bytes();
        let bytes = cache
            .get_or_fetch(computer, object, 0, || async {
                Ok(Bytes::from_static(b"fresh"))
            })
            .await
            .expect("fetch chunk");
        assert_eq!(bytes, Bytes::from_static(b"fresh"));
        assert_eq!(std::fs::read(&secret).expect("read secret"), b"node secret");
        assert!(
            std::fs::symlink_metadata(&chunk_path)
                .expect("chunk metadata")
                .file_type()
                .is_file()
        );
        assert_eq!(std::fs::read(&chunk_path).expect("chunk bytes"), b"fresh");
        assert_eq!(cache.cached_bytes(), before + 5);

        let _ = std::fs::remove_file(&chunk_path);
        std::os::unix::fs::symlink(&secret, &chunk_path).expect("symlink cached chunk");
        let bytes = cache
            .get_or_fetch(computer, object, 0, || async {
                Ok(Bytes::from_static(b"refetched"))
            })
            .await
            .expect("refetch chunk");
        assert_eq!(bytes, Bytes::from_static(b"refetched"));
        assert_eq!(std::fs::read(&secret).expect("read secret"), b"node secret");
        assert_eq!(cache.fetch_count(), 2);

        drop(cache);
        let _ = std::fs::remove_file(&chunk_path);
        std::os::unix::fs::symlink(&secret, &chunk_path).expect("symlink rescanned chunk");
        let rescanned = ChunkCache::new(&dir, 1024).expect("rescan cache");
        assert_eq!(rescanned.cached_bytes(), 0);
        assert!(!rescanned.contains(computer, object, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_upload_reuse_requires_the_full_request_to_match() {
        let computer = ComputerId::new();
        let upload_id = GoalUploadId::new();
        let request = WriteRequest {
            path: "/goal/file.txt".to_owned(),
            base_version: Some(3),
            size: 5,
            sha256: [7; 32],
            mode: Some(0o640),
            upload_id,
            session_id: Some(SessionId::new()),
        };
        let pending = PendingUpload {
            computer,
            path: request.path.clone(),
            size: request.size,
            sha256: request.sha256,
            base_version: request.base_version,
            mode: request.mode,
            session_id: request.session_id,
            stage: UploadStage::Uploaded {
                server_upload_id: GoalUploadId::new(),
            },
        };
        assert!(pending.matches(computer, &request));
        assert!(!pending.matches(ComputerId::new(), &request));
        let mut changed = WriteRequest {
            path: request.path.clone(),
            base_version: request.base_version,
            size: request.size,
            sha256: request.sha256,
            mode: request.mode,
            upload_id,
            session_id: request.session_id,
        };
        changed.path.push('x');
        assert!(!pending.matches(computer, &changed));
        changed.path = request.path.clone();
        changed.size += 1;
        assert!(!pending.matches(computer, &changed));
        changed.size = request.size;
        changed.sha256[0] ^= 1;
        assert!(!pending.matches(computer, &changed));
        changed.sha256 = request.sha256;
        changed.base_version = Some(4);
        assert!(!pending.matches(computer, &changed));
        changed.base_version = request.base_version;
        changed.mode = Some(0o600);
        assert!(!pending.matches(computer, &changed));
        changed.mode = request.mode;
        changed.session_id = None;
        assert!(!pending.matches(computer, &changed));
    }
}
