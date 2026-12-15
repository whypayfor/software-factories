//! File reads and writes over stream data frames.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use sf_proto::codec::MAX_DATA_CHUNK;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::server::{Outbox, StreamInput};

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

    use std::os::unix::fs::PermissionsExt;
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
        .unwrap_or_else(|| Path::new("."))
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
