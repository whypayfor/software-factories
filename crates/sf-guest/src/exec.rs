//! Process execution, terminals and signals.

use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use bytes::Bytes;
use sf_proto::codec::MAX_DATA_CHUNK;
use sf_proto::guest::{GuestResponse, TerminalSize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::children::TrackedChild;
use crate::config::RunUser;
use crate::server::{Outbox, StreamInput};

/// A spawned process and the task that drives its streams.
pub(crate) struct ExecHandle {
    /// Process id while it is running.
    pub(crate) pid: Option<u32>,
    /// Task that waits for the process and relays its output.
    pub(crate) task: JoinHandle<()>,
}

/// Everything needed to spawn a process for an exec request.
pub(crate) struct ExecSpec {
    pub(crate) stream_id: u32,
    pub(crate) argv: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) cwd: Option<String>,
    pub(crate) user: Option<RunUser>,
    pub(crate) pty: Option<TerminalSize>,
    pub(crate) input_rx: mpsc::Receiver<StreamInput>,
    pub(crate) outbox: Outbox,
    pub(crate) done_tx: mpsc::Sender<u32>,
}

/// Ensures `cwd` exists as a directory using the caller's filesystem credentials.
pub(crate) fn ensure_working_dir_as_caller(cwd: &str) -> Result<(), std::io::Error> {
    create_working_dir(cwd).map(drop)
}

/// Ensures `cwd` exists as a directory, creating missing components owned by
/// `user` when provided.
pub(crate) fn ensure_working_dir(cwd: &str, user: Option<RunUser>) -> Result<(), String> {
    let created = create_working_dir(cwd).map_err(|error| error.to_string())?;
    if let Some(user) = user {
        for dir in created {
            chown_created_dir(&dir, user).map_err(|error| {
                format!(
                    "failed to create working directory {}: {error}",
                    dir.display()
                )
            })?;
        }
    }
    Ok(())
}

fn chown_created_dir(dir: &Path, user: RunUser) -> Result<(), std::io::Error> {
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(dir)?;
    nix::unistd::fchown(
        &handle,
        Some(nix::unistd::Uid::from_raw(user.uid)),
        Some(nix::unistd::Gid::from_raw(user.gid)),
    )
    .map_err(|error| std::io::Error::from_raw_os_error(error as i32))
}

fn create_working_dir(cwd: &str) -> Result<Vec<PathBuf>, std::io::Error> {
    let requested = Path::new(cwd);
    let path: PathBuf = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("failed to create working directory {cwd}: {error}"),
                )
            })?
            .join(requested)
    };
    let mut missing = Vec::new();
    let mut cursor = path.as_path();
    loop {
        if cursor.is_dir() {
            break;
        }
        if cursor.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                format!(
                    "failed to create working directory {}: not a directory",
                    path.display()
                ),
            ));
        }
        missing.push(cursor.to_path_buf());
        let Some(parent) = cursor.parent() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "failed to create working directory {}: no parent directory",
                    path.display()
                ),
            ));
        };
        cursor = parent;
    }
    let mut created = Vec::new();
    for dir in missing.into_iter().rev() {
        match std::fs::create_dir(&dir) {
            Ok(()) => created.push(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(error) => {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!(
                        "failed to create working directory {}: {error}",
                        path.display()
                    ),
                ));
            }
        }
    }
    Ok(created)
}

/// Spawns a process for an exec request.
pub(crate) fn spawn_exec(spec: ExecSpec) -> Result<ExecHandle, String> {
    let ExecSpec {
        stream_id,
        argv,
        mut env,
        cwd,
        user,
        pty,
        input_rx,
        outbox,
        done_tx,
    } = spec;
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    let Some(program) = argv.first().cloned() else {
        return Err("argv must not be empty".to_string());
    };
    let args = argv[1..].to_vec();
    if let Some(cwd) = &cwd {
        ensure_working_dir(cwd, user)?;
    }

    if let Some(size) = pty {
        let (pty, pts) =
            pty_process::open().map_err(|error| format!("failed to open pty: {error}"))?;
        pty.resize(pty_process::Size::new(size.rows, size.cols))
            .map_err(|error| format!("failed to size pty: {error}"))?;
        let mut command = pty_process::Command::new(&program)
            .args(&args)
            .envs(&env)
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            command = command.current_dir(cwd);
        }
        if let Some(user) = user {
            command = command.uid(user.uid).gid(user.gid);
        }
        let child = command
            .spawn(pts)
            .map_err(|error| format!("failed to spawn {program}: {error}"))?;
        let pid = child.id();
        let tracked = pid.map(TrackedChild::new);
        let (read_pty, write_pty) = pty.into_split();
        let task = tokio::spawn(async move {
            let _tracked = tracked;
            run_pty(
                stream_id, child, read_pty, write_pty, input_rx, outbox, done_tx,
            )
            .await;
        });
        return Ok(ExecHandle { pid, task });
    }

    let mut command = tokio::process::Command::new(&program);
    command
        .args(&args)
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    if let Some(user) = user {
        command.uid(user.uid).gid(user.gid);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn {program}: {error}"))?;
    let pid = child.id();
    let tracked = pid.map(TrackedChild::new);
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let task = tokio::spawn(async move {
        let _tracked = tracked;
        run_child(ChildTask {
            stream_id,
            child,
            stdin,
            stdout,
            stderr,
            input_rx,
            outbox,
            done_tx,
        })
        .await;
    });
    Ok(ExecHandle { pid, task })
}

/// Sends a signal to a process id.
pub(crate) fn send_signal(pid: Option<u32>, signal: i32) -> Result<(), String> {
    let Some(pid) = pid else {
        return Err("stream has no running process".to_string());
    };
    let pid = i32::try_from(pid).map_err(|_| "process id out of range".to_string())?;
    let signal = nix::sys::signal::Signal::try_from(signal)
        .map_err(|_| format!("invalid signal {signal}"))?;
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal)
        .map_err(|error| format!("failed to signal process: {error}"))
}

async fn read_opt<R>(reader: &mut Option<R>, buf: &mut [u8]) -> Option<std::io::Result<usize>>
where
    R: AsyncRead + Unpin,
{
    match reader {
        Some(reader) => Some(reader.read(buf).await),
        None => None,
    }
}

struct ChildTask {
    stream_id: u32,
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    input_rx: mpsc::Receiver<StreamInput>,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
}

async fn run_child(task: ChildTask) {
    let ChildTask {
        stream_id,
        mut child,
        mut stdin,
        mut stdout,
        mut stderr,
        mut input_rx,
        outbox,
        done_tx,
    } = task;
    let mut out_buf = vec![0u8; MAX_DATA_CHUNK];
    let mut err_buf = vec![0u8; MAX_DATA_CHUNK];
    let mut status: Option<ExitStatus> = None;

    loop {
        if status.is_some() && stdout.is_none() && stderr.is_none() {
            break;
        }
        tokio::select! {
            maybe_input = input_rx.recv() => {
                match maybe_input {
                    None => {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        return;
                    }
                    Some(StreamInput::Data(data)) => {
                        if data.is_empty() {
                            stdin = None;
                        } else {
                            let write_failed = if let Some(writer) = stdin.as_mut() {
                                writer.write_all(&data).await.is_err()
                                    || writer.flush().await.is_err()
                            } else {
                                false
                            };
                            if write_failed {
                                stdin = None;
                            }
                        }
                    }
                    Some(StreamInput::Resize(_)) => {}
                }
            }
            result = read_opt(&mut stdout, &mut out_buf), if stdout.is_some() => {
                match result {
                    Some(Ok(0)) | None => stdout = None,
                    Some(Ok(n)) => {
                        if outbox
                            .send_data(stream_id, Bytes::copy_from_slice(&out_buf[..n]))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    Some(Err(error)) => {
                        stdout = None;
                        if outbox
                            .send_error(stream_id, format!("failed to read stdout: {error}"))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                }
            }
            result = read_opt(&mut stderr, &mut err_buf), if stderr.is_some() => {
                match result {
                    Some(Ok(0)) | None => stderr = None,
                    Some(Ok(n)) => {
                        if outbox
                            .send_data(stream_id + 1, Bytes::copy_from_slice(&err_buf[..n]))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    Some(Err(error)) => {
                        stderr = None;
                        if outbox
                            .send_error(stream_id, format!("failed to read stderr: {error}"))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                }
            }
            result = child.wait(), if status.is_none() => {
                match result {
                    Ok(exit_status) => {
                        status = Some(exit_status);
                        stdin = None;
                    }
                    Err(error) => {
                        let _ = outbox
                            .send_error(stream_id, format!("failed to wait for process: {error}"))
                            .await;
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        let _ = done_tx.try_send(stream_id);
                        return;
                    }
                }
            }
        }
    }

    let code = status.map_or(1, exit_code);
    if outbox.send_empty(stream_id).await.is_err()
        || outbox.send_empty(stream_id + 1).await.is_err()
        || outbox
            .send_message(GuestResponse::Exited { stream_id, code })
            .await
            .is_err()
    {
        return;
    }
    let _ = done_tx.try_send(stream_id);
}

async fn run_pty(
    stream_id: u32,
    mut child: tokio::process::Child,
    mut read_pty: pty_process::OwnedReadPty,
    mut write_pty: pty_process::OwnedWritePty,
    mut input_rx: mpsc::Receiver<StreamInput>,
    outbox: Outbox,
    done_tx: mpsc::Sender<u32>,
) {
    let mut buf = vec![0u8; MAX_DATA_CHUNK];
    let mut status: Option<ExitStatus> = None;
    let mut read_closed = false;

    loop {
        if status.is_some() && read_closed {
            break;
        }
        tokio::select! {
            maybe_input = input_rx.recv() => {
                match maybe_input {
                    None => {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        return;
                    }
                    Some(StreamInput::Data(data)) => {
                        if data.is_empty() {
                            let _ = write_pty.shutdown().await;
                        } else if let Err(error) = write_pty.write_all(&data).await
                            && outbox
                                .send_error(stream_id, format!("failed to write terminal: {error}"))
                                .await
                                .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    Some(StreamInput::Resize(size)) => {
                        if let Err(error) =
                            write_pty.resize(pty_process::Size::new(size.rows, size.cols))
                            && outbox
                                .send_error(stream_id, format!("failed to resize terminal: {error}"))
                                .await
                                .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                }
            }
            result = read_pty.read(&mut buf), if !read_closed => {
                match result {
                    Ok(0) => read_closed = true,
                    Ok(n) => {
                        if outbox
                            .send_data(stream_id, Bytes::copy_from_slice(&buf[..n]))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    Err(error)
                        if error.raw_os_error() == Some(nix::errno::Errno::EIO as i32) =>
                    {
                        read_closed = true
                    }
                    Err(error) => {
                        read_closed = true;
                        if outbox
                            .send_error(stream_id, format!("failed to read terminal: {error}"))
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            return;
                        }
                    }
                }
            }
            result = child.wait(), if status.is_none() => {
                match result {
                    Ok(exit_status) => {
                        status = Some(exit_status);
                    }
                    Err(error) => {
                        let _ = outbox
                            .send_error(stream_id, format!("failed to wait for process: {error}"))
                            .await;
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        let _ = done_tx.try_send(stream_id);
                        return;
                    }
                }
            }
        }
    }

    let code = status.map_or(1, exit_code);
    if outbox.send_empty(stream_id).await.is_err()
        || outbox
            .send_message(GuestResponse::Exited { stream_id, code })
            .await
            .is_err()
    {
        return;
    }
    let _ = done_tx.try_send(stream_id);
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sf-guest-exec-{}-{name}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn missing_working_directory_is_created_owned_by_the_run_user() {
        let base = temp_dir("owner");
        let base_owner = std::fs::metadata(&base).expect("base metadata");
        let (uid, gid) = if base_owner.uid() == 0 {
            (65_534, 65_534)
        } else {
            (base_owner.uid(), base_owner.gid())
        };
        let target = base.join("nested").join("work");
        ensure_working_dir(
            target.to_str().expect("target path is utf-8"),
            Some(RunUser { uid, gid }),
        )
        .expect("creates working directory");

        assert!(target.is_dir());
        for dir in [base.join("nested"), target] {
            let metadata = std::fs::metadata(&dir).expect("directory metadata");
            assert_eq!(metadata.uid(), uid, "owner of {}", dir.display());
            assert_eq!(metadata.gid(), gid, "group of {}", dir.display());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn uncreatable_working_directory_error_names_the_directory() {
        let base = temp_dir("uncreatable");
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("write blocker file");
        let target = blocker.join("work");
        let target_text = target.to_str().expect("target path is utf-8");
        let error = ensure_working_dir(target_text, None).expect_err("cannot create under a file");
        assert!(error.contains(target_text), "error was {error:?}");
        assert!(!error.contains("spawn"), "error was {error:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn chown_created_dir_refuses_symlinks() {
        if nix::unistd::geteuid().as_raw() != 0 {
            return;
        }
        let base = temp_dir("symlink-owner");
        let target = base.join("target");
        std::fs::create_dir(&target).expect("create target dir");
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        let before = std::fs::metadata(&target).expect("target metadata");
        let error = chown_created_dir(
            &link,
            RunUser {
                uid: 65_534,
                gid: 65_534,
            },
        )
        .expect_err("symlink must be refused");
        assert!(matches!(
            error.raw_os_error(),
            Some(code) if code == nix::libc::ELOOP || code == nix::libc::ENOTDIR
        ));
        let after = std::fs::metadata(&target).expect("target metadata");
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        let _ = std::fs::remove_dir_all(&base);
    }
}
