//! File reads, writes, listings and deletions over stream data frames.

use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use sf_proto::codec::MAX_DATA_CHUNK;
use sf_proto::files::{
    FileEntry, FileError, FileErrorCode, FileKind, FileRange, FileSessionRequest,
    FileSessionResponse, decode_file_frame, encode_file_frame, is_protected_delete_path,
    normalize_file_path,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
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
        FileSessionRequest::List { path } => match list_directory(&path).await {
            Ok(response) => finish_response(stream_id, &response, outbox).await,
            Err(error) => SessionOutcome::Failed(error),
        },
        FileSessionRequest::Read { path, range } => match open_read(&path, range).await {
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
        FileSessionRequest::Delete { path, recursive } => match delete_path(&path, recursive).await
        {
            Ok(()) => {
                let response = FileSessionResponse::Delete;
                finish_response(stream_id, &response, outbox).await
            }
            Err(error) => SessionOutcome::Failed(error),
        },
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

async fn list_directory(path: &str) -> Result<FileSessionResponse, FileError> {
    let normalized = checked_path(path)?;
    let metadata = tokio::fs::metadata(&normalized)
        .await
        .map_err(|error| io_error("failed to inspect directory", error))?;
    if !metadata.is_dir() {
        return Err(FileError::new(
            FileErrorCode::NotDirectory,
            format!("{normalized} is not a directory"),
        ));
    }
    let mut read_dir = tokio::fs::read_dir(&normalized)
        .await
        .map_err(|error| io_error("failed to read directory", error))?;
    let mut entries = Vec::new();
    loop {
        let entry = match read_dir.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => return Err(io_error("failed to read directory entry", error)),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let metadata = match tokio::fs::symlink_metadata(&entry_path).await {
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
            tokio::fs::read_link(&entry_path)
                .await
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
}

async fn open_read(
    path: &str,
    range: Option<FileRange>,
) -> Result<(FileSessionResponse, tokio::fs::File, u64), FileError> {
    let normalized = checked_path(path)?;
    let metadata = tokio::fs::metadata(&normalized)
        .await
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
    let mut file = tokio::fs::File::open(&normalized)
        .await
        .map_err(|error| io_error("failed to open file", error))?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|error| io_error("failed to seek file", error))?;
    }
    let header = FileSessionResponse::Read {
        size,
        mode,
        offset,
        length,
    };
    Ok((header, file, length))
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
    let target = PathBuf::from(&normalized);
    if let Ok(metadata) = tokio::fs::symlink_metadata(&target).await
        && metadata.is_dir()
    {
        return Err(FileError::new(
            FileErrorCode::IsDirectory,
            format!("{normalized} is a directory"),
        ));
    }
    let parent = parent_dir(&target);
    let parent_text = parent
        .to_str()
        .ok_or_else(|| FileError::new(FileErrorCode::InvalidPath, "parent path is not utf-8"))?;
    crate::exec::ensure_working_dir(parent_text, user).map_err(|message| {
        FileError::new(
            FileErrorCode::Io,
            format!("failed to create parent directory: {message}"),
        )
    })?;
    let temp_path = temp_path(&target);
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await
        .map_err(|error| io_error("failed to create temporary file", error))?;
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
    if let Some(user) = user {
        chown(&temp_path, Some(user.uid), Some(user.gid))
            .map_err(|error| io_error("failed to set file owner", error))?;
    }
    let permissions = std::fs::Permissions::from_mode(mode & 0o7777);
    tokio::fs::set_permissions(&temp_path, permissions)
        .await
        .map_err(|error| io_error("failed to set file mode", error))?;
    tokio::fs::rename(&temp_path, &target)
        .await
        .map_err(|error| io_error("failed to rename file into place", error))?;
    guard.disarm();
    Ok(Some(total))
}

async fn delete_path(path: &str, recursive: bool) -> Result<(), FileError> {
    let normalized = checked_path(path)?;
    if is_protected_delete_path(&normalized) {
        return Err(FileError::new(
            FileErrorCode::Refused,
            format!("refusing to delete protected path {normalized}"),
        ));
    }
    let target = PathBuf::from(&normalized);
    let metadata = tokio::fs::symlink_metadata(&target)
        .await
        .map_err(|error| io_error("failed to inspect path", error))?;
    if metadata.file_type().is_dir() {
        if recursive {
            tokio::fs::remove_dir_all(&target)
                .await
                .map_err(|error| io_error("failed to remove directory", error))?;
        } else {
            match tokio::fs::remove_dir(&target).await {
                Ok(()) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                        || error.raw_os_error() == Some(nix::errno::Errno::ENOTEMPTY as i32) =>
                {
                    return Err(FileError::new(
                        FileErrorCode::NotEmpty,
                        format!("{normalized} is not empty"),
                    ));
                }
                Err(error) => return Err(io_error("failed to remove directory", error)),
            }
        }
    } else {
        tokio::fs::remove_file(&target)
            .await
            .map_err(|error| io_error("failed to remove file", error))?;
    }
    Ok(())
}

async fn run_write_file(
    stream_id: u32,
    path: String,
    mode: u32,
    mut input_rx: mpsc::Receiver<StreamInput>,
    outbox: &Outbox,
) -> Result<(), String> {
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
