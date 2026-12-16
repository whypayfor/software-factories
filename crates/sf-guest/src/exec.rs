//! Process execution, terminals and signals.

use std::collections::BTreeMap;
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

/// Spawns a process for an exec request.
pub(crate) fn spawn_exec(spec: ExecSpec) -> Result<ExecHandle, String> {
    let ExecSpec {
        stream_id,
        argv,
        env,
        cwd,
        user,
        pty,
        input_rx,
        outbox,
        done_tx,
    } = spec;
    let Some(program) = argv.first().cloned() else {
        return Err("argv must not be empty".to_string());
    };
    let args = argv[1..].to_vec();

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
