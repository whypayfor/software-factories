//! Firecracker process handling and vsock handshake helpers.

use std::{
    ffi::OsStr,
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::{Child, Command},
    sync::{mpsc, oneshot, watch},
};

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// A spawned Firecracker process and the channel used to kill it.
#[derive(Clone)]
pub(crate) struct VmProcess {
    pid: u32,
    token: u64,
    control_tx: mpsc::Sender<Control>,
    exit_rx: watch::Receiver<bool>,
    stop_requested: Arc<AtomicBool>,
}

enum Control {
    Kill(oneshot::Sender<()>),
}

impl VmProcess {
    /// Spawns a Firecracker process whose output is appended to `log_path`.
    pub(crate) fn spawn<I, S>(program: &Path, args: I, log_path: &Path) -> std::io::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        let stderr = log.try_clone()?;
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .process_group(0);
        let child = command.spawn()?;
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("firecracker process has no pid"))?;
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let stop_requested = Arc::new(AtomicBool::new(false));
        let (control_tx, control_rx) = mpsc::channel(4);
        let (exit_tx, exit_rx) = watch::channel(false);
        tokio::spawn(monitor(child, control_rx, exit_tx));
        Ok(Self {
            pid,
            token,
            control_tx,
            exit_rx,
            stop_requested,
        })
    }

    /// Wraps an adopted Firecracker process watched through `/proc`.
    pub(crate) fn adopt(pid: u32, pid_start_ticks: u64) -> Self {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let stop_requested = Arc::new(AtomicBool::new(false));
        let (control_tx, control_rx) = mpsc::channel(4);
        let (exit_tx, exit_rx) = watch::channel(false);
        tokio::spawn(monitor_adopted(pid, pid_start_ticks, control_rx, exit_tx));
        Self {
            pid,
            token,
            control_tx,
            exit_rx,
            stop_requested,
        }
    }

    /// Process id of the Firecracker process.
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// Unique token identifying this process instance.
    pub(crate) fn token(&self) -> u64 {
        self.token
    }

    /// Shared flag marking that the backend is stopping this process itself.
    pub(crate) fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop_requested)
    }

    /// Marks the process exit as requested by the backend.
    pub(crate) fn mark_intentional_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    /// Whether the process has already exited.
    pub(crate) fn has_exited(&self) -> bool {
        *self.exit_rx.borrow()
    }

    /// A receiver that becomes true once the process has exited.
    pub(crate) fn exit_receiver(&self) -> watch::Receiver<bool> {
        self.exit_rx.clone()
    }

    /// Waits for the process to exit, returning false on timeout.
    pub(crate) async fn wait_exit(&self, timeout: Duration) -> bool {
        let mut rx = self.exit_rx.clone();
        if *rx.borrow() {
            return true;
        }
        matches!(
            tokio::time::timeout(timeout, rx.wait_for(|exited| *exited)).await,
            Ok(Ok(_))
        )
    }

    /// Kills the process and waits for it to exit.
    pub(crate) async fn kill(&self) {
        self.mark_intentional_stop();
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.control_tx.send(Control::Kill(ack_tx)).await.is_ok() {
            let _ = ack_rx.await;
        } else {
            let _ = self.wait_exit(Duration::from_secs(5)).await;
        }
    }
}

async fn monitor(
    mut child: Child,
    mut control_rx: mpsc::Receiver<Control>,
    exit_tx: watch::Sender<bool>,
) {
    let mut kill_acks: Vec<oneshot::Sender<()>> = Vec::new();
    let mut control_open = true;
    let mut ticker = tokio::time::interval(Duration::from_millis(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {}
                }
            }
            command = control_rx.recv(), if control_open => {
                match command {
                    Some(Control::Kill(ack)) => {
                        let _ = child.start_kill();
                        kill_acks.push(ack);
                    }
                    None => {
                        control_open = false;
                    }
                }
            }
        }
    }
    let _ = exit_tx.send(true);
    for ack in kill_acks {
        let _ = ack.send(());
    }
}

/// How often an adopted process is checked for exit.
const ADOPTED_POLL_INTERVAL: Duration = Duration::from_millis(250);

async fn monitor_adopted(
    pid: u32,
    pid_start_ticks: u64,
    mut control_rx: mpsc::Receiver<Control>,
    exit_tx: watch::Sender<bool>,
) {
    let mut kill_acks: Vec<oneshot::Sender<()>> = Vec::new();
    let control_open = true;
    let mut report_exit = true;
    let mut ticker = tokio::time::interval(ADOPTED_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if crate::record::read_pid_start_ticks(pid) != Some(pid_start_ticks) {
                    break;
                }
            }
            command = control_rx.recv(), if control_open => {
                match command {
                    Some(Control::Kill(ack)) => {
                        if crate::record::read_pid_start_ticks(pid) == Some(pid_start_ticks)
                            && let Ok(raw_pid) = i32::try_from(pid)
                        {
                            let _ = nix::sys::signal::kill(
                                nix::unistd::Pid::from_raw(raw_pid),
                                nix::sys::signal::Signal::SIGKILL,
                            );
                        }
                        kill_acks.push(ack);
                    }
                    None => {
                        report_exit = false;
                        break;
                    }
                }
            }
        }
    }
    if report_exit {
        let _ = exit_tx.send(true);
    }
    for ack in kill_acks {
        let _ = ack.send(());
    }
}

/// Connects to the guest agent's vsock port through Firecracker's Unix socket.
pub(crate) async fn connect_guest_stream(path: &Path, port: u32) -> std::io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    stream.flush().await?;
    let mut line = Vec::new();
    loop {
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        line.push(byte);
        if line.len() > 256 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "vsock handshake reply is too long",
            ));
        }
    }
    let line = String::from_utf8_lossy(&line);
    let line = line.trim_end_matches('\r');
    if !line.starts_with("OK ") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("vsock handshake failed: {line}"),
        ));
    }
    Ok(stream)
}
