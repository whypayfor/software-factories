//! File reads, writes, listings and deletions over stream data frames.

use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use nix::unistd::{Gid, Uid, setfsgid, setfsuid};
use sf_proto::codec::MAX_DATA_CHUNK;
use sf_proto::files::{
    FileEntry, FileError, FileErrorCode, FileKind, FileRange, FileSessionRequest,
    FileSessionResponse, decode_file_frame, encode_file_frame, is_protected_delete_path,
    normalize_file_path,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::RunUser;
use crate::server::{Outbox, StreamInput};

const MAX_LIST_ENTRIES: usize = 2000;
const FILE_TRANSFER_CHUNK: usize = 16 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Starts writing a file from incoming stream data.
pub(crate) fn spawn_write_file(
    stream_id: u32,
    path: String,
    mode: u32,
    input_rx: mpsc::Receiver<StreamInput>,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(message) = run_write_file(stream_id, path, mode, input_rx, &outbox).await {
            let _ = outbox.send_error(stream_id, message).await;
        }
        let _ = done_tx.try_send(stream_id);
    })
}

/// Starts sending a file's contents as stream data.
pub(crate) fn spawn_read_file(
    stream_id: u32,
    path: String,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(message) = run_read_file(stream_id, path, &outbox).await {
            let _ = outbox.send_error(stream_id, message).await;
        }
        let _ = done_tx.try_send(stream_id);
    })
}

/// Starts a file session that answers framed requests on `stream_id`.
pub(crate) fn spawn_file_session(
    stream_id: u32,
    user: Option<RunUser>,
    input_rx: mpsc::Receiver<StreamInput>,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut input = FileInput {
            rx: input_rx,
            buffer: Vec::new(),
        };
        match serve_file_session(stream_id, user, &mut input, &outbox).await {
            SessionOutcome::Finished => {
                let _ = outbox.send_empty(stream_id).await;
            }
            SessionOutcome::Aborted => {}
            SessionOutcome::Failed(error) => {
                let response = FileSessionResponse::Error { error };
                if send_response(stream_id, &response, &outbox).await.is_ok() {
                    let _ = outbox.send_empty(stream_id).await;
                }
            }
        }
        let _ = done_tx.try_send(stream_id);
    })
}

enum SessionOutcome {
    Finished,
    Aborted,
    Failed(FileError),
}

struct FileInput {
    rx: mpsc::Receiver<StreamInput>,
    buffer: Vec<u8>,
}

impl FileInput {
    async fn recv_data(&mut self) -> Option<Bytes> {
        loop {
            match self.rx.recv().await {
                Some(StreamInput::Data(data)) => return Some(data),
                Some(StreamInput::Resize(_)) => {}
                None => return None,
            }
        }
    }

    async fn read_request(&mut self) -> Result<Option<FileSessionRequest>, FileError> {
        loop {
            match decode_file_frame::<FileSessionRequest>(&self.buffer) {
                Ok(Some((request, consumed))) => {
                    self.buffer.drain(..consumed);
                    return Ok(Some(request));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(FileError::new(
                        FileErrorCode::Io,
                        format!("invalid file request: {error}"),
                    ));
                }
            }
            match self.recv_data().await {
                Some(data) if data.is_empty() => return Ok(None),
                Some(data) => self.buffer.extend_from_slice(&data),
                None => return Ok(None),
            }
        }
    }
}

async fn serve_file_session(
    stream_id: u32,
    user: Option<RunUser>,
    input: &mut FileInput,
    outbox: &Outbox,
) -> SessionOutcome {
    let request = match input.read_request().await {
        Ok(Some(request)) => request,
        Ok(None) => return SessionOutcome::Aborted,
        Err(error) => return SessionOutcome::Failed(error),
    };
    match request {
        FileSessionRequest::List { path } => match list_directory(&path, user).await {
            Ok(response) => finish_response(stream_id, &response, outbox).await,
            Err(error) => SessionOutcome::Failed(error),
        },
        FileSessionRequest::Read { path, range } => match open_read(&path, range, user).await {
            Ok((header, file, length)) => {
                if send_response(stream_id, &header, outbox).await.is_err() {
                    return SessionOutcome::Aborted;
                }
                if let Err(error) = stream_file(stream_id, file, length, outbox).await {
                    tracing::warn!(stream_id, error = %error.message, "file read stream failed");
                }
                SessionOutcome::Finished
            }
            Err(error) => SessionOutcome::Failed(error),
        },
        FileSessionRequest::Write { path, mode } => {
            match write_file_stream(&path, mode, user, input).await {
                Ok(Some(size)) => {
                    let response = FileSessionResponse::Write { size };
                    finish_response(stream_id, &response, outbox).await
                }
                Ok(None) => SessionOutcome::Aborted,
                Err(error) => SessionOutcome::Failed(error),
            }
        }
        FileSessionRequest::Delete { path, recursive } => {
            match delete_path(&path, recursive, user).await {
                Ok(()) => {
                    let response = FileSessionResponse::Delete;
                    finish_response(stream_id, &response, outbox).await
                }
                Err(error) => SessionOutcome::Failed(error),
            }
        }
    }
}

async fn finish_response(
    stream_id: u32,
    response: &FileSessionResponse,
    outbox: &Outbox,
) -> SessionOutcome {
    match send_response(stream_id, response, outbox).await {
        Ok(()) => SessionOutcome::Finished,
        Err(error) => {
            tracing::debug!(stream_id, error = %error.message, "file response not delivered");
            SessionOutcome::Aborted
        }
    }
}

async fn send_response(
    stream_id: u32,
    response: &FileSessionResponse,
    outbox: &Outbox,
) -> Result<(), FileError> {
    let frame = encode_file_frame(response).map_err(|error| {
        FileError::new(
            FileErrorCode::Io,
            format!("failed to encode file response: {error}"),
        )
    })?;
    outbox
        .send_data(stream_id, Bytes::from(frame))
        .await
        .map_err(|()| FileError::new(FileErrorCode::Io, "connection closed"))
}

fn checked_path(path: &str) -> Result<String, FileError> {
    normalize_file_path(path).map_err(|code| {
        FileError::new(
            code,
            format!("path must be absolute and must not contain ..: {path}"),
        )
    })
}

fn io_error(context: &str, error: std::io::Error) -> FileError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => FileErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => FileErrorCode::PermissionDenied,
        _ => FileErrorCode::Io,
    };
    FileError::new(code, format!("{context}: {error}"))
}

struct ScopedCredentials {
    previous: Option<(Uid, Gid)>,
}

impl ScopedCredentials {
    fn enter(user: Option<RunUser>) -> Result<Self, FileError> {
        let Some(user) = user else {
            return Ok(Self { previous: None });
        };
        let target_uid = Uid::from_raw(user.uid);
        let target_gid = Gid::from_raw(user.gid);
        let previous_gid = setfsgid(target_gid);
        let previous_uid = setfsuid(target_uid);
        if setfsgid(target_gid) != target_gid || setfsuid(target_uid) != target_uid {
            let _ = setfsuid(previous_uid);
            let _ = setfsgid(previous_gid);
            return Err(FileError::new(
                FileErrorCode::PermissionDenied,
                "failed to assume the image user".to_owned(),
            ));
        }
        Ok(Self {
            previous: Some((previous_uid, previous_gid)),
        })
    }
}

impl Drop for ScopedCredentials {
    fn drop(&mut self) {
        if let Some((uid, gid)) = self.previous {
            let _ = setfsuid(uid);
            let _ = setfsgid(gid);
        }
    }
}

async fn run_fs_task<T, F>(user: Option<RunUser>, task: F) -> Result<T, FileError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, FileError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _credentials = ScopedCredentials::enter(user)?;
        task()
    })
    .await
    .map_err(|error| FileError::new(FileErrorCode::Io, format!("file task failed: {error}")))?
}

async fn list_directory(
    path: &str,
    user: Option<RunUser>,
) -> Result<FileSessionResponse, FileError> {
    let normalized = checked_path(path)?;
    run_fs_task(user, move || {
        let metadata = std::fs::metadata(&normalized)
            .map_err(|error| io_error("failed to inspect directory", error))?;
        if !metadata.is_dir() {
            return Err(FileError::new(
                FileErrorCode::NotDirectory,
                format!("{normalized} is not a directory"),
            ));
        }
        let read_dir = std::fs::read_dir(&normalized)
            .map_err(|error| io_error("failed to read directory", error))?;
        let mut entries = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|error| io_error("failed to read directory entry", error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let entry_path = entry.path();
            let metadata = match std::fs::symlink_metadata(&entry_path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error("failed to inspect directory entry", error)),
            };
            let file_type = metadata.file_type();
            let kind = if file_type.is_dir() {
                FileKind::Dir
            } else if file_type.is_file() {
                FileKind::File
            } else if file_type.is_symlink() {
                FileKind::Symlink
            } else {
                FileKind::Other
            };
            let target = if kind == FileKind::Symlink {
                std::fs::read_link(&entry_path)
                    .ok()
                    .map(|target| target.to_string_lossy().into_owned())
            } else {
                None
            };
            entries.push(FileEntry {
                name,
                kind,
                size: metadata.len(),
                mode: metadata.mode() & 0o7777,
                modified: metadata.mtime(),
                target,
            });
        }
        entries.sort_by(|left, right| {
            let left_dir = left.kind == FileKind::Dir;
            let right_dir = right.kind == FileKind::Dir;
            right_dir
                .cmp(&left_dir)
                .then_with(|| left.name.cmp(&right.name))
        });
        let truncated = entries.len() > MAX_LIST_ENTRIES;
        entries.truncate(MAX_LIST_ENTRIES);
        Ok(FileSessionResponse::List {
            path: normalized,
            entries,
            truncated,
        })
    })
    .await
}

async fn open_read(
    path: &str,
    range: Option<FileRange>,
    user: Option<RunUser>,
) -> Result<(FileSessionResponse, tokio::fs::File, u64), FileError> {
    let normalized = checked_path(path)?;
    let (header, file, length) = run_fs_task(user, move || {
        let metadata = std::fs::metadata(&normalized)
            .map_err(|error| io_error("failed to inspect file", error))?;
        if metadata.is_dir() {
            return Err(FileError::new(
                FileErrorCode::IsDirectory,
                format!("{normalized} is a directory"),
            ));
        }
        if !metadata.is_file() {
            return Err(FileError::new(
                FileErrorCode::NotFile,
                format!("{normalized} is not a regular file"),
            ));
        }
        let size = metadata.len();
        let mode = metadata.mode() & 0o7777;
        let (offset, length) = resolve_range(size, range)?;
        let mut file = std::fs::File::open(&normalized)
            .map_err(|error| io_error("failed to open file", error))?;
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))
                .map_err(|error| io_error("failed to seek file", error))?;
        }
        let header = FileSessionResponse::Read {
            size,
            mode,
            offset,
            length,
        };
        Ok((header, file, length))
    })
    .await?;
    Ok((header, tokio::fs::File::from_std(file), length))
}

fn resolve_range(size: u64, range: Option<FileRange>) -> Result<(u64, u64), FileError> {
    let Some(range) = range else {
        return Ok((0, size));
    };
    match (range.start, range.end) {
        (Some(start), Some(end)) => {
            if end < start || start >= size {
                return Err(FileError::new(
                    FileErrorCode::InvalidRange,
                    "range is outside the file",
                ));
            }
            let end = end.min(size.saturating_sub(1));
            Ok((start, end - start + 1))
        }
        (Some(start), None) => {
            if start >= size {
                return Err(FileError::new(
                    FileErrorCode::InvalidRange,
                    "range starts at or past the end of the file",
                ));
            }
            Ok((start, size - start))
        }
        (None, Some(suffix)) => {
            if suffix == 0 {
                return Err(FileError::new(
                    FileErrorCode::InvalidRange,
                    "suffix range must be positive",
                ));
            }
            let length = suffix.min(size);
            Ok((size - length, length))
        }
        (None, None) => Ok((0, size)),
    }
}

async fn stream_file(
    stream_id: u32,
    mut file: tokio::fs::File,
    length: u64,
    outbox: &Outbox,
) -> Result<(), FileError> {
    let mut remaining = length;
    let mut buffer = vec![0u8; FILE_TRANSFER_CHUNK];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let read = file
            .read(&mut buffer[..want])
            .await
            .map_err(|error| io_error("failed to read file", error))?;
        if read == 0 {
            break;
        }
        outbox
            .send_data(stream_id, Bytes::copy_from_slice(&buffer[..read]))
            .await
            .map_err(|()| FileError::new(FileErrorCode::Io, "connection closed"))?;
        remaining -= read as u64;
    }
    Ok(())
}

async fn write_file_stream(
    path: &str,
    mode: u32,
    user: Option<RunUser>,
    input: &mut FileInput,
) -> Result<Option<u64>, FileError> {
    let normalized = checked_path(path)?;
    let permissions = mode & 0o7777;
    let (file, temp_path, target) = run_fs_task(user, move || {
        let target = PathBuf::from(&normalized);
        if let Ok(metadata) = std::fs::symlink_metadata(&target)
            && metadata.is_dir()
        {
            return Err(FileError::new(
                FileErrorCode::IsDirectory,
                format!("{normalized} is a directory"),
            ));
        }
        let parent = parent_dir(&target);
        let parent_text = parent.to_str().ok_or_else(|| {
            FileError::new(FileErrorCode::InvalidPath, "parent path is not utf-8")
        })?;
        crate::exec::ensure_working_dir_as_caller(parent_text)
            .map_err(|error| io_error("failed to create parent directory", error))?;
        let temp_path = temp_path(&target);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
            .map_err(|error| io_error("failed to create temporary file", error))?;
        Ok((file, temp_path, target))
    })
    .await?;
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = tokio::fs::File::from_std(file);
    let mut total = 0u64;
    let leftover = std::mem::take(&mut input.buffer);
    if !leftover.is_empty() {
        file.write_all(&leftover)
            .await
            .map_err(|error| io_error("failed to write file", error))?;
        total = total.saturating_add(leftover.len() as u64);
    }
    loop {
        match input.recv_data().await {
            None => return Ok(None),
            Some(data) if data.is_empty() => break,
            Some(data) => {
                file.write_all(&data)
                    .await
                    .map_err(|error| io_error("failed to write file", error))?;
                total = total.saturating_add(data.len() as u64);
            }
        }
    }
    file.flush()
        .await
        .map_err(|error| io_error("failed to flush file", error))?;
    drop(file);
    run_fs_task(user, move || {
        let permissions = std::fs::Permissions::from_mode(permissions);
        std::fs::set_permissions(&temp_path, permissions)
            .map_err(|error| io_error("failed to set file mode", error))?;
        std::fs::rename(&temp_path, &target)
            .map_err(|error| io_error("failed to rename file into place", error))?;
        Ok(())
    })
    .await?;
    guard.disarm();
    Ok(Some(total))
}

fn delete_target_is_protected(normalized: &str) -> Result<bool, FileError> {
    if is_protected_delete_path(normalized) {
        return Ok(true);
    }
    let target = Path::new(normalized);
    let parent = parent_dir(target);
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|error| io_error("failed to resolve parent directory", error))?;
    let Some(name) = target.file_name() else {
        return Ok(true);
    };
    let candidate = canonical_parent.join(name);
    Ok(is_protected_delete_path(&candidate.to_string_lossy()))
}

async fn delete_path(path: &str, recursive: bool, user: Option<RunUser>) -> Result<(), FileError> {
    let normalized = checked_path(path)?;
    if is_protected_delete_path(&normalized) {
        return Err(FileError::new(
            FileErrorCode::Refused,
            format!("refusing to delete protected path {normalized}"),
        ));
    }
    run_fs_task(user, move || {
        if delete_target_is_protected(&normalized)? {
            return Err(FileError::new(
                FileErrorCode::Refused,
                format!("refusing to delete protected path {normalized}"),
            ));
        }
        let target = PathBuf::from(&normalized);
        let metadata = std::fs::symlink_metadata(&target)
            .map_err(|error| io_error("failed to inspect path", error))?;
        if metadata.file_type().is_dir() {
            if recursive {
                std::fs::remove_dir_all(&target)
                    .map_err(|error| io_error("failed to remove directory", error))?;
            } else {
                match std::fs::remove_dir(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                        return Err(FileError::new(
                            FileErrorCode::NotEmpty,
                            format!("{normalized} is not empty"),
                        ));
                    }
                    Err(error) => return Err(io_error("failed to remove directory", error)),
                }
            }
        } else {
            std::fs::remove_file(&target)
                .map_err(|error| io_error("failed to remove file", error))?;
        }
        Ok(())
    })
    .await
}

async fn run_write_file(
    stream_id: u32,
    path: String,
    mode: u32,
    mut input_rx: mpsc::Receiver<StreamInput>,
    outbox: &Outbox,
) -> Result<(), String> {
    let path = checked_path(&path).map_err(|error| error.message)?;
    let path = PathBuf::from(path);
    let parent = parent_dir(&path).to_path_buf();
    tokio::fs::create_dir_all(&parent)
        .await
        .map_err(|error| format!("failed to create parent directory: {error}"))?;

    let temp_path = temp_path(&path);
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await
        .map_err(|error| format!("failed to create temporary file: {error}"))?;

    loop {
        match input_rx.recv().await {
            None => return Ok(()),
            Some(StreamInput::Data(data)) if data.is_empty() => break,
            Some(StreamInput::Data(data)) => {
                file.write_all(&data)
                    .await
                    .map_err(|error| format!("failed to write file: {error}"))?;
            }
            Some(StreamInput::Resize(_)) => {}
        }
    }

    file.flush()
        .await
        .map_err(|error| format!("failed to flush file: {error}"))?;
    drop(file);

    let permissions = std::fs::Permissions::from_mode(mode);
    tokio::fs::set_permissions(&temp_path, permissions)
        .await
        .map_err(|error| format!("failed to set file mode: {error}"))?;
    tokio::fs::rename(&temp_path, &path)
        .await
        .map_err(|error| format!("failed to rename file into place: {error}"))?;
    guard.disarm();

    outbox
        .send_empty(stream_id)
        .await
        .map_err(|()| "connection closed".to_string())
}

async fn run_read_file(stream_id: u32, path: String, outbox: &Outbox) -> Result<(), String> {
    let path = checked_path(&path).map_err(|error| error.message)?;
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| format!("failed to open file: {error}"))?;
    let mut buf = vec![0u8; MAX_DATA_CHUNK];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|error| format!("failed to read file: {error}"))?;
        if n == 0 {
            break;
        }
        outbox
            .send_data(stream_id, Bytes::copy_from_slice(&buf[..n]))
            .await
            .map_err(|()| "connection closed".to_string())?;
    }
    outbox
        .send_empty(stream_id)
        .await
        .map_err(|()| "connection closed".to_string())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"))
}

fn temp_path(path: &Path) -> PathBuf {
    let parent = parent_dir(path);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{name}.sf-guest-{}-{counter}.tmp",
        std::process::id()
    ))
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    const TEST_UID: u32 = 65_534;
    const TEST_GID: u32 = 65_534;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-guest-files-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("chmod temp dir");
        dir
    }

    fn test_user() -> RunUser {
        RunUser {
            uid: TEST_UID,
            gid: TEST_GID,
        }
    }

    fn is_root() -> bool {
        nix::unistd::geteuid().as_raw() == 0
    }

    #[tokio::test]
    async fn file_session_operations_use_the_image_user_credentials() {
        if !is_root() {
            return;
        }
        let base = temp_dir("isolation");
        let private = base.join("private");
        std::fs::create_dir(&private).expect("create private dir");
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
            .expect("chmod private dir");
        let secret = private.join("secret.txt");
        std::fs::write(&secret, b"secret").expect("write secret");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))
            .expect("chmod secret");
        let secret_text = secret.to_string_lossy().into_owned();
        let private_text = private.to_string_lossy().into_owned();
        let user = Some(test_user());

        match open_read(&secret_text, None, user).await {
            Err(error) => assert_eq!(error.code, FileErrorCode::PermissionDenied),
            Ok(_) => panic!("read must be denied"),
        }
        match list_directory(&private_text, user).await {
            Err(error) => assert_eq!(error.code, FileErrorCode::PermissionDenied),
            Ok(_) => panic!("listing must be denied"),
        }
        match delete_path(&secret_text, false, user).await {
            Err(error) => assert_eq!(error.code, FileErrorCode::PermissionDenied),
            Ok(()) => panic!("delete must be denied"),
        }
        assert!(secret.exists());

        let created = private.join("created.txt");
        let (tx, rx) = mpsc::channel(4);
        tx.send(StreamInput::Data(Bytes::new()))
            .await
            .expect("send eof");
        drop(tx);
        let mut input = FileInput {
            rx,
            buffer: Vec::new(),
        };
        let created_text = created.to_string_lossy().into_owned();
        match write_file_stream(&created_text, 0o600, user, &mut input).await {
            Err(error) => assert_eq!(error.code, FileErrorCode::PermissionDenied),
            Ok(_) => panic!("write must be denied"),
        }
        assert!(!created.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn file_session_write_creates_files_owned_by_the_image_user() {
        if !is_root() {
            return;
        }
        let base = temp_dir("write-owner");
        let work = base.join("work");
        std::fs::create_dir(&work).expect("create work dir");
        std::os::unix::fs::chown(&work, Some(TEST_UID), Some(TEST_GID)).expect("chown work");
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755))
            .expect("chmod work");
        let target = work.join("nested").join("out.txt");
        let target_text = target.to_string_lossy().into_owned();
        let user = Some(test_user());

        let (tx, rx) = mpsc::channel(4);
        tx.send(StreamInput::Data(Bytes::from_static(b"hello")))
            .await
            .expect("send data");
        tx.send(StreamInput::Data(Bytes::new()))
            .await
            .expect("send eof");
        drop(tx);
        let mut input = FileInput {
            rx,
            buffer: Vec::new(),
        };
        let written = write_file_stream(&target_text, 0o640, user, &mut input)
            .await
            .expect("write file");
        assert_eq!(written, Some(5));

        let metadata = std::fs::metadata(&target).expect("metadata");
        assert_eq!(metadata.uid(), TEST_UID);
        assert_eq!(metadata.gid(), TEST_GID);
        assert_eq!(metadata.mode() & 0o777, 0o640);
        assert_eq!(std::fs::read(&target).expect("read"), b"hello");
        let nested = work.join("nested");
        let nested_metadata = std::fs::metadata(&nested).expect("nested metadata");
        assert_eq!(nested_metadata.uid(), TEST_UID);
        let work_text = work.to_string_lossy().into_owned();
        let listing = list_directory(&work_text, user)
            .await
            .expect("list work dir");
        let FileSessionResponse::List { entries, .. } = listing else {
            panic!("expected listing");
        };
        assert!(entries.iter().any(|entry| entry.name == "nested"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn delete_refuses_symlink_aliases_of_protected_paths() {
        let base = temp_dir("protected-alias");
        let alias = base.join("proc-alias");
        std::os::unix::fs::symlink("/proc", &alias).expect("symlink proc");
        let target = alias.join("1");
        let target_text = target.to_string_lossy().into_owned();
        match delete_path(&target_text, false, None).await {
            Err(error) => assert_eq!(error.code, FileErrorCode::Refused),
            Ok(()) => panic!("protected alias delete must be refused"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
