//! Firecracker `ComputeBackend` implementation.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use sf_compute::{
    BackendError, BackendEvent, BackendResult, ComputeBackend, GuestDial, GuestStream,
};
use sf_core::{
    compute::{
        Arch, BackendCapabilities, BootSource, ComputerSpec, ComputerState, IsolationLevel,
        SnapshotInfo, StopMode,
    },
    ids::{ComputerId, SnapshotId},
};
use sf_proto::{
    EGRESS_VSOCK_PORT, GATEWAY_VSOCK_PORT, GOAL_FILES_VSOCK_PORT, GUEST_VSOCK_PORT,
    PROTOCOL_VERSION,
    codec::{Incoming, NodeSide},
    guest::{GuestRequest, GuestResponse},
};
use tokio::{
    net::UnixListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep},
};

use crate::{
    api::{
        BootSource as ApiBootSource, Drive, FirecrackerApi, InstanceState, MachineConfig, Vsock,
    },
    disk::{self, DiskResize},
    image::{self, ImageCache, ImageTools},
    record::{
        self, ApiAnswer, ComputerRecord, Decision, ProcFacts, RECORD_FORMAT, RecordLookup,
        RecordedState,
    },
    vm::{VmProcess, connect_guest_stream},
};

const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off init=/init root=/dev/vda rw quiet";
const OCI_BOOT_ARGS: &str =
    "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda rw quiet init=/.sf/sf-guest";
const API_WAIT: Duration = Duration::from_secs(5);
const API_POLL: Duration = Duration::from_millis(20);
const GUEST_WAIT: Duration = Duration::from_secs(10);
const GUEST_POLL: Duration = Duration::from_millis(50);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
const RECOVERY_WAIT: Duration = Duration::from_secs(5);
const RECOVERY_POLL: Duration = Duration::from_millis(20);
const GUEST_CID: u32 = 3;
const CONSOLE_TAIL_LINES: usize = 20;

/// Configuration for a Firecracker backend.
#[derive(Debug, Clone)]
pub struct FirecrackerConfig {
    /// Path to the `firecracker` binary.
    pub firecracker_bin: PathBuf,
    /// Path to the guest kernel image.
    pub kernel_path: PathBuf,
    /// Path to the base root filesystem image.
    pub rootfs_path: PathBuf,
    /// Path to the read-only agent image attached as a second drive.
    pub agent_image_path: Option<PathBuf>,
    /// Directory holding per-computer state.
    pub state_dir: PathBuf,
    /// Path to `resize2fs`, looked up on `PATH` when `None`.
    pub resize2fs_bin: Option<PathBuf>,
    /// Path to `e2fsck`, looked up on `PATH` when `None`.
    pub e2fsck_bin: Option<PathBuf>,
}

/// A `ComputeBackend` that runs each computer as a Firecracker microVM.
pub struct FirecrackerBackend {
    inner: Arc<Inner>,
}

struct Inner {
    capabilities: BackendCapabilities,
    config: FirecrackerConfig,
    image_tools: ImageTools,
    images: ImageCache,
    event_tx: mpsc::UnboundedSender<BackendEvent>,
    dial_tx: mpsc::UnboundedSender<GuestDial>,
    state: Mutex<State>,
    recovered: Mutex<Vec<ComputerId>>,
    host_boot_id: String,
}

struct State {
    computers: HashMap<ComputerId, ComputerEntry>,
    events_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    dials_rx: Option<mpsc::UnboundedReceiver<GuestDial>>,
}

struct ComputerEntry {
    state: ComputerState,
    spec: ComputerSpec,
    process: Option<VmProcess>,
    listeners: Vec<VsockListener>,
    resolved_digest: Option<String>,
    firecracker_version: Option<String>,
    watcher: Option<oneshot::Sender<()>>,
}

struct VsockListener {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

struct RemoveFileOnDrop(PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl VsockListener {
    fn start(
        computer: ComputerId,
        socket_path: &Path,
        port: u32,
        dial_tx: mpsc::UnboundedSender<GuestDial>,
    ) -> std::io::Result<Self> {
        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path)?;
        let path = socket_path.to_path_buf();
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = RemoveFileOnDrop(path);
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let dial = GuestDial {
                                    computer,
                                    port,
                                    stream: Box::new(stream),
                                };
                                if dial_tx.send(dial).is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    computer_id = %computer,
                                    port,
                                    error = %error,
                                    "vsock listener accept failed"
                                );
                                break;
                            }
                        }
                    }
                }
            }
        });
        Ok(Self {
            stop: Some(stop_tx),
            task,
        })
    }

    async fn shutdown(mut self) {
        drop(self.stop.take());
        let _ = (&mut self.task).await;
    }
}

enum StartFailure {
    Timeout(String),
    Other(String),
}

impl StartFailure {
    fn into_error(self, console: String) -> BackendError {
        match self {
            Self::Timeout(message) => {
                BackendError::Transient(format!("{message}; console log:\n{console}"))
            }
            Self::Other(message) => other(format!("{message}; console log:\n{console}")),
        }
    }
}

impl FirecrackerBackend {
    /// Creates a backend after checking its configured paths exist.
    pub fn new(config: FirecrackerConfig) -> Result<Self, BackendError> {
        Self::new_with_oci(config, ImageTools::default())
    }

    /// Creates a backend with explicit tools for booting OCI images.
    pub fn new_with_oci(
        config: FirecrackerConfig,
        image_tools: ImageTools,
    ) -> Result<Self, BackendError> {
        for (label, path) in [
            ("firecracker binary", &config.firecracker_bin),
            ("kernel", &config.kernel_path),
            ("rootfs", &config.rootfs_path),
        ] {
            if !path.exists() {
                return Err(other(format!("{label} does not exist: {}", path.display())));
            }
        }
        if let Some(agent_image) = &config.agent_image_path
            && !agent_image.is_file()
        {
            return Err(other(format!(
                "agent image does not exist: {}",
                agent_image.display()
            )));
        }
        std::fs::create_dir_all(&config.state_dir).map_err(|error| {
            other(format!(
                "failed to create state directory {}: {error}",
                config.state_dir.display()
            ))
        })?;
        let host_boot_id = record::read_host_boot_id().map_err(|error| {
            other(format!(
                "failed to read host boot id for state directory {}: {error}",
                config.state_dir.display()
            ))
        })?;
        let images = ImageCache::new(&config.state_dir);
        let arch = if cfg!(target_arch = "x86_64") {
            Arch::X86_64
        } else {
            Arch::Aarch64
        };
        let capabilities = BackendCapabilities {
            backend: "firecracker".to_owned(),
            isolation: IsolationLevel::MicroVm,
            arch,
            disk_snapshot: false,
            memory_snapshot: false,
            pause: true,
            fork: false,
            docker_in_guest: false,
        };
        let (event_tx, events_rx) = mpsc::unbounded_channel();
        let (dial_tx, dials_rx) = mpsc::unbounded_channel();
        let backend = Self {
            inner: Arc::new(Inner {
                capabilities,
                config,
                image_tools,
                images,
                event_tx,
                dial_tx,
                state: Mutex::new(State {
                    computers: HashMap::new(),
                    events_rx: Some(events_rx),
                    dials_rx: Some(dials_rx),
                }),
                recovered: Mutex::new(Vec::new()),
                host_boot_id,
            }),
        };
        backend.adopt_or_clean()?;
        Ok(backend)
    }

    /// Returns and clears the ids of computers cleaned up at startup.
    pub fn take_recovered(&self) -> Vec<ComputerId> {
        let mut recovered = self
            .inner
            .recovered
            .lock()
            .expect("recovered mutex poisoned");
        std::mem::take(&mut *recovered)
    }

    /// Path to the guest kernel image the backend boots.
    #[must_use]
    pub fn kernel_path(&self) -> &Path {
        &self.inner.config.kernel_path
    }

    /// Path to the base root filesystem image.
    #[must_use]
    pub fn rootfs_path(&self) -> &Path {
        &self.inner.config.rootfs_path
    }

    /// Path to the read-only agent image, when one is configured.
    #[must_use]
    pub fn agent_image_path(&self) -> Option<&Path> {
        self.inner.config.agent_image_path.as_deref()
    }

    /// Resolved digest of the OCI image a computer booted from, when known.
    #[must_use]
    pub fn resolved_boot_digest(&self, id: ComputerId) -> Option<String> {
        self.lock()
            .computers
            .get(&id)
            .and_then(|entry| entry.resolved_digest.clone())
    }

    /// Kills every running VM process and waits for each one to exit.
    pub async fn shutdown(&self) {
        let entries: Vec<(ComputerId, Option<VmProcess>, Vec<VsockListener>)> = {
            let mut state = self.lock();
            state
                .computers
                .drain()
                .map(|(id, entry)| (id, entry.process, entry.listeners))
                .collect()
        };
        for (id, process, listeners) in entries {
            if let Some(process) = process {
                process.kill().await;
                tracing::info!(computer_id = %id, "stopped firecracker for shutdown");
            }
            for listener in listeners {
                listener.shutdown().await;
            }
        }
    }

    /// Stops listeners and watchers and leaves Firecracker processes running.
    pub async fn detach(&self) {
        let entries: Vec<(ComputerId, Option<VmProcess>, Vec<VsockListener>)> = {
            let mut state = self.lock();
            state
                .computers
                .drain()
                .map(|(id, entry)| {
                    let ComputerEntry {
                        process,
                        listeners,
                        watcher,
                        ..
                    } = entry;
                    drop(watcher);
                    (id, process, listeners)
                })
                .collect()
        };
        for (id, process, listeners) in entries {
            drop(process);
            for listener in listeners {
                listener.shutdown().await;
            }
            tracing::info!(computer_id = %id, "detached from firecracker");
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().expect("state mutex poisoned")
    }

    fn dir(&self, id: ComputerId) -> PathBuf {
        self.inner.config.state_dir.join(id.to_string())
    }

    async fn start_stopped(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()> {
        let dir = self.dir(id);
        let api_sock = dir.join("api.sock");
        let vsock_sock = dir.join("v.sock");
        let console_path = dir.join("console.log");
        let disk = dir.join("disk.ext4");
        let _ = std::fs::remove_file(&api_sock);
        let _ = std::fs::remove_file(&vsock_sock);

        let id_hex = id.as_uuid().simple().to_string();
        let args = [
            "--api-sock".to_owned(),
            api_sock.to_string_lossy().into_owned(),
            "--id".to_owned(),
            id_hex,
        ];
        let process =
            match VmProcess::spawn(&self.inner.config.firecracker_bin, args, &console_path) {
                Ok(process) => process,
                Err(error) => {
                    return Err(other(format!(
                        "failed to spawn firecracker for {id}: {error}"
                    )));
                }
            };
        let mut listeners = Vec::with_capacity(3);
        for port in [GATEWAY_VSOCK_PORT, EGRESS_VSOCK_PORT, GOAL_FILES_VSOCK_PORT] {
            let socket_path = dir.join(format!("v.sock_{port}"));
            match VsockListener::start(id, &socket_path, port, self.inner.dial_tx.clone()) {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    process.mark_intentional_stop();
                    process.kill().await;
                    for listener in listeners {
                        listener.shutdown().await;
                    }
                    return Err(other(format!(
                        "failed to listen for guest vsock connections on port {port} for {id}: {error}"
                    )));
                }
            }
        }
        {
            let mut state = self.lock();
            let entry = state.computers.get_mut(&id).ok_or(BackendError::NotFound)?;
            entry.state = ComputerState::Creating;
            entry.process = Some(process.clone());
            entry.listeners = listeners;
        }
        self.spawn_watcher(id, &process);
        tracing::info!(computer_id = %id, pid = process.pid(), "starting firecracker");

        let boot_args = boot_args_for(&spec);
        let boot = self
            .boot_vm(&process, &spec, &api_sock, &vsock_sock, &disk, &boot_args)
            .await;
        match boot {
            Ok(version) => {
                let entry_data = {
                    let state = self.lock();
                    state.computers.get(&id).and_then(|entry| {
                        entry
                            .process
                            .as_ref()
                            .is_some_and(|p| p.token() == process.token())
                            .then(|| (entry.spec.clone(), entry.resolved_digest.clone()))
                    })
                };
                let Some((entry_spec, resolved_digest)) = entry_data else {
                    process.kill().await;
                    return Err(other(format!("computer {id} disappeared while starting")));
                };
                let record = match self.record_for_process(
                    id,
                    &entry_spec,
                    resolved_digest.as_deref(),
                    Some(&version),
                    &process,
                    RecordedState::Running,
                ) {
                    Ok(record) => record,
                    Err(message) => {
                        self.abandon_start(id, &process).await;
                        let tail = console_tail(&console_path);
                        return Err(other(format!("{message}; console log:\n{tail}")));
                    }
                };
                if let Err(error) = record::write_record(&dir, &record) {
                    self.abandon_start(id, &process).await;
                    return Err(other(format!(
                        "failed to write computer record for {id}: {error}"
                    )));
                }
                let started = {
                    let mut state = self.lock();
                    if let Some(entry) = state.computers.get_mut(&id)
                        && entry
                            .process
                            .as_ref()
                            .is_some_and(|p| p.token() == process.token())
                    {
                        entry.state = ComputerState::Running;
                        entry.firecracker_version = Some(version);
                        true
                    } else {
                        false
                    }
                };
                if started {
                    return Ok(());
                }
                process.kill().await;
                Err(other(format!("computer {id} disappeared while starting")))
            }
            Err(failure) => {
                self.abandon_start(id, &process).await;
                let tail = console_tail(&console_path);
                Err(failure.into_error(tail))
            }
        }
    }

    async fn abandon_start(&self, id: ComputerId, process: &VmProcess) {
        process.mark_intentional_stop();
        process.kill().await;
        let listeners = {
            let mut state = self.lock();
            let mut listeners = Vec::new();
            if let Some(entry) = state.computers.get_mut(&id) {
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|p| p.token() == process.token())
                {
                    entry.process = None;
                    entry.watcher = None;
                    listeners = std::mem::take(&mut entry.listeners);
                }
                entry.state = ComputerState::Stopped;
            }
            listeners
        };
        self.record_stopped(id);
        for listener in listeners {
            listener.shutdown().await;
        }
    }

    fn record_for_process(
        &self,
        id: ComputerId,
        spec: &ComputerSpec,
        resolved_digest: Option<&str>,
        firecracker_version: Option<&str>,
        process: &VmProcess,
        state: RecordedState,
    ) -> Result<ComputerRecord, String> {
        let pid = process.pid();
        let pid_start_ticks = record::read_pid_start_ticks(pid)
            .ok_or_else(|| format!("firecracker process {pid} is not running"))?;
        Ok(ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: spec.clone(),
            resolved_digest: resolved_digest.map(str::to_owned),
            firecracker_bin: self
                .inner
                .config
                .firecracker_bin
                .to_string_lossy()
                .into_owned(),
            firecracker_version: firecracker_version.map(str::to_owned),
            pid: Some(pid),
            pid_start_ticks: Some(pid_start_ticks),
            host_boot_id: Some(self.inner.host_boot_id.clone()),
            state,
        })
    }

    async fn boot_vm(
        &self,
        process: &VmProcess,
        spec: &ComputerSpec,
        api_sock: &Path,
        vsock_sock: &Path,
        disk: &Path,
        boot_args: &str,
    ) -> Result<String, StartFailure> {
        let api = FirecrackerApi::new(api_sock);
        let deadline = Instant::now() + API_WAIT;
        let version = loop {
            match api.instance_info().await {
                Ok(info) => break info.vmm_version,
                Err(error) => {
                    if process.has_exited() {
                        return Err(StartFailure::Other(format!(
                            "firecracker exited before api socket was ready: {error}"
                        )));
                    }
                    if Instant::now() >= deadline {
                        return Err(StartFailure::Timeout(format!(
                            "firecracker api did not become ready within {}s: {error}",
                            API_WAIT.as_secs()
                        )));
                    }
                    sleep(API_POLL).await;
                }
            }
        };

        api.put_machine_config(&MachineConfig {
            vcpu_count: u32::from(spec.resources.vcpus),
            mem_size_mib: spec.resources.memory_mib,
            smt: None,
            track_dirty_pages: None,
        })
        .await
        .map_err(|error| StartFailure::Other(format!("put machine config failed: {error}")))?;
        api.put_boot_source(&ApiBootSource {
            kernel_image_path: self.inner.config.kernel_path.to_string_lossy().into_owned(),
            boot_args: Some(boot_args.to_owned()),
            initrd_path: None,
        })
        .await
        .map_err(|error| StartFailure::Other(format!("put boot source failed: {error}")))?;
        api.put_drive(&Drive {
            drive_id: "rootfs".to_owned(),
            path_on_host: Some(disk.to_string_lossy().into_owned()),
            is_root_device: true,
            is_read_only: Some(false),
        })
        .await
        .map_err(|error| StartFailure::Other(format!("put drive failed: {error}")))?;
        if let Some(agent_image) = &self.inner.config.agent_image_path {
            api.put_drive(&Drive {
                drive_id: "agent".to_owned(),
                path_on_host: Some(agent_image.to_string_lossy().into_owned()),
                is_root_device: false,
                is_read_only: Some(true),
            })
            .await
            .map_err(|error| StartFailure::Other(format!("put agent drive failed: {error}")))?;
        }
        api.put_vsock(&Vsock {
            guest_cid: GUEST_CID,
            uds_path: vsock_sock.to_string_lossy().into_owned(),
        })
        .await
        .map_err(|error| StartFailure::Other(format!("put vsock failed: {error}")))?;
        api.start_instance()
            .await
            .map_err(|error| StartFailure::Other(format!("start instance failed: {error}")))?;

        let deadline = Instant::now() + GUEST_WAIT;
        let mut last_error = String::new();
        loop {
            if process.has_exited() {
                return Err(StartFailure::Other(
                    "firecracker exited before the guest agent became reachable".to_owned(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StartFailure::Timeout(format!(
                    "guest agent did not answer hello within {}s: {last_error}",
                    GUEST_WAIT.as_secs()
                )));
            }
            let attempt = async {
                let stream = connect_guest_stream(vsock_sock, GUEST_VSOCK_PORT)
                    .await
                    .map_err(|error| error.to_string())?;
                let mut link = NodeSide::new(stream);
                link.send(&GuestRequest::Hello {
                    protocol_version: PROTOCOL_VERSION,
                })
                .await
                .map_err(|error| error.to_string())?;
                match link.recv().await.map_err(|error| error.to_string())? {
                    Some(Incoming::Message(GuestResponse::Hello { .. })) => Ok(()),
                    Some(other) => Err(format!("unexpected guest reply: {other:?}")),
                    None => Err("guest closed the connection before replying".to_owned()),
                }
            };
            match tokio::time::timeout(remaining, attempt).await {
                Ok(Ok(())) => return Ok(version),
                Ok(Err(error)) => last_error = error,
                Err(_) => last_error = "hello timed out".to_owned(),
            }
            if Instant::now() >= deadline {
                return Err(StartFailure::Timeout(format!(
                    "guest agent did not answer hello within {}s: {last_error}",
                    GUEST_WAIT.as_secs()
                )));
            }
            sleep(GUEST_POLL).await;
        }
    }

    fn spawn_watcher(&self, id: ComputerId, process: &VmProcess) {
        let (stop_tx, mut stop_rx) = oneshot::channel();
        {
            let mut state = self.lock();
            let Some(entry) = state.computers.get_mut(&id) else {
                return;
            };
            if !entry
                .process
                .as_ref()
                .is_some_and(|p| p.token() == process.token())
            {
                return;
            }
            entry.watcher = Some(stop_tx);
        }
        let inner = Arc::clone(&self.inner);
        let token = process.token();
        let stop_flag = process.stop_flag();
        let mut exit_rx = process.exit_receiver();
        tokio::spawn(async move {
            if !*exit_rx.borrow() {
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => return,
                        changed = exit_rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            if *exit_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            }
            if !*exit_rx.borrow() || stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let crashed = ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            };
            let (event, listeners, record) = {
                let mut state = inner.state.lock().expect("state mutex poisoned");
                let Some(entry) = state.computers.get_mut(&id) else {
                    return;
                };
                if !entry.process.as_ref().is_some_and(|p| p.token() == token) {
                    return;
                }
                let record = ComputerRecord {
                    format: RECORD_FORMAT,
                    computer_id: id,
                    spec: entry.spec.clone(),
                    resolved_digest: entry.resolved_digest.clone(),
                    firecracker_bin: inner.config.firecracker_bin.to_string_lossy().into_owned(),
                    firecracker_version: entry.firecracker_version.clone(),
                    pid: None,
                    pid_start_ticks: None,
                    host_boot_id: Some(inner.host_boot_id.clone()),
                    state: RecordedState::Crashed,
                };
                entry.process = None;
                entry.watcher = None;
                entry.state = crashed.clone();
                (
                    Some(BackendEvent::StateChanged { id, state: crashed }),
                    std::mem::take(&mut entry.listeners),
                    Some(record),
                )
            };
            tracing::warn!(computer_id = %id, "firecracker exited unexpectedly");
            if let Some(record) = record {
                let dir = inner.config.state_dir.join(id.to_string());
                if let Err(error) = record::write_record(&dir, &record) {
                    tracing::warn!(
                        computer_id = %id,
                        error = %error,
                        "failed to update computer record after crash"
                    );
                }
            }
            for listener in listeners {
                listener.shutdown().await;
            }
            if let Some(event) = event {
                let _ = inner.event_tx.send(event);
            }
        });
    }

    async fn finish_stop(&self, id: ComputerId, process: &VmProcess) {
        let listeners = {
            let mut state = self.lock();
            let mut listeners = Vec::new();
            if let Some(entry) = state.computers.get_mut(&id) {
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|p| p.token() == process.token())
                {
                    entry.process = None;
                    entry.watcher = None;
                    listeners = std::mem::take(&mut entry.listeners);
                }
                entry.state = ComputerState::Stopped;
            }
            listeners
        };
        self.record_stopped(id);
        for listener in listeners {
            listener.shutdown().await;
        }
    }
}

#[async_trait]
impl ComputeBackend for FirecrackerBackend {
    fn capabilities(&self) -> &BackendCapabilities {
        &self.inner.capabilities
    }

    /// Creates a computer directory and copies the configured base rootfs or OCI image.
    async fn create(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()> {
        if let BootSource::Snapshot { .. } = &spec.boot {
            return Err(BackendError::Unsupported("boot from snapshot"));
        }
        let dir = self.dir(id);
        {
            let mut state = self.lock();
            if let Some(current) = state.computers.get(&id) {
                return Err(BackendError::InvalidState(format!(
                    "computer {id} already exists in state {:?}",
                    current.state
                )));
            }
            state.computers.insert(
                id,
                ComputerEntry {
                    state: ComputerState::Creating,
                    spec: spec.clone(),
                    process: None,
                    listeners: Vec::new(),
                    resolved_digest: None,
                    firecracker_version: None,
                    watcher: None,
                },
            );
        }
        let result: BackendResult<Option<String>> = async {
            tokio::fs::create_dir_all(&dir).await.map_err(|error| {
                other(format!(
                    "failed to create computer directory {}: {error}",
                    dir.display()
                ))
            })?;
            let (base_path, base_bytes, image_digest) = match &spec.boot {
                BootSource::Oci { reference, digest }
                    if !image::is_dev_reference(reference) =>
                {
                    let prepared = self
                        .inner
                        .images
                        .prepare(reference, digest, &self.inner.image_tools)
                        .await
                        .map_err(|error| {
                            other(format!("failed to boot oci image {reference}: {error}"))
                        })?;
                    let bytes = tokio::fs::metadata(&prepared.path)
                        .await
                        .map_err(|error| {
                            other(format!(
                                "failed to read cached image metadata {}: {error}",
                                prepared.path.display()
                            ))
                        })?
                        .len();
                    (prepared.path, bytes, Some(prepared.digest))
                }
                _ => {
                    let bytes = tokio::fs::metadata(&self.inner.config.rootfs_path)
                        .await
                        .map_err(|error| {
                            other(format!(
                                "failed to read base rootfs metadata {}: {error}",
                                self.inner.config.rootfs_path.display()
                            ))
                        })?
                        .len();
                    (self.inner.config.rootfs_path.clone(), bytes, None)
                }
            };
            let plan = disk::plan_resize(base_bytes, spec.resources.disk_gib).map_err(|error| {
                match &image_digest {
                    Some(digest) => other(format!(
                        "oci image {digest} does not fit on a {} GiB disk: {error}",
                        spec.resources.disk_gib
                    )),
                    None => other(error),
                }
            })?;
            let disk = dir.join("disk.ext4");
            let status = tokio::process::Command::new("cp")
                .arg("--reflink=auto")
                .arg(&base_path)
                .arg(&disk)
                .status()
                .await
                .map_err(|error| other(format!("failed to run cp: {error}")))?;
            if !status.success() {
                return Err(other(format!("cp failed with status {status}")));
            }
            if let DiskResize::GrowTo(target_bytes) = plan {
                disk::grow_disk(
                    &disk,
                    target_bytes,
                    self.inner.config.resize2fs_bin.as_deref(),
                    self.inner.config.e2fsck_bin.as_deref(),
                )
                .await
                .map_err(other)?;
            }
            if let Some(digest) = &image_digest {
                tracing::info!(computer_id = %id, digest = %digest, "created computer from oci image");
            }
            let record = ComputerRecord {
                format: RECORD_FORMAT,
                computer_id: id,
                spec: spec.clone(),
                resolved_digest: image_digest.clone(),
                firecracker_bin: self
                    .inner
                    .config
                    .firecracker_bin
                    .to_string_lossy()
                    .into_owned(),
                firecracker_version: None,
                pid: None,
                pid_start_ticks: None,
                host_boot_id: None,
                state: RecordedState::Stopped,
            };
            record::write_record(&dir, &record).map_err(|error| {
                other(format!("failed to write computer record for {id}: {error}"))
            })?;
            Ok(image_digest)
        }
        .await;
        match result {
            Ok(resolved_digest) => {
                let mut state = self.lock();
                if let Some(entry) = state.computers.get_mut(&id) {
                    entry.state = ComputerState::Stopped;
                    entry.resolved_digest = resolved_digest;
                }
                Ok(())
            }
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                let reason = error.to_string();
                let mut state = self.lock();
                if let Some(entry) = state.computers.get_mut(&id) {
                    entry.state = ComputerState::Failed { reason };
                    entry.process = None;
                    entry.listeners.clear();
                    entry.watcher = None;
                }
                Err(error)
            }
        }
    }

    async fn start(&self, id: ComputerId) -> BackendResult<()> {
        enum Action {
            Boot(ComputerSpec),
            Resume(VmProcess),
        }
        let action = {
            let state = self.lock();
            let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
            match &entry.state {
                ComputerState::Stopped | ComputerState::Crashed { .. } => {
                    Action::Boot(entry.spec.clone())
                }
                ComputerState::Paused => {
                    let process = entry.process.clone().ok_or_else(|| {
                        BackendError::InvalidState(format!(
                            "computer {id} is paused without a running process"
                        ))
                    })?;
                    Action::Resume(process)
                }
                other => {
                    return Err(BackendError::InvalidState(format!(
                        "cannot start computer {id} from state {other:?}"
                    )));
                }
            }
        };
        match action {
            Action::Boot(spec) => self.start_stopped(id, spec).await,
            Action::Resume(process) => {
                let api = FirecrackerApi::new(self.dir(id).join("api.sock"));
                if let Err(error) = api.resume().await {
                    let tail = console_tail(&self.dir(id).join("console.log"));
                    return Err(other(format!(
                        "failed to resume firecracker for {id}: {error}; console log:\n{tail}"
                    )));
                }
                let entry_data = {
                    let state = self.lock();
                    let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
                    if !entry
                        .process
                        .as_ref()
                        .is_some_and(|p| p.token() == process.token())
                    {
                        return Ok(());
                    }
                    (
                        entry.spec.clone(),
                        entry.resolved_digest.clone(),
                        entry.firecracker_version.clone(),
                    )
                };
                let record = self
                    .record_for_process(
                        id,
                        &entry_data.0,
                        entry_data.1.as_deref(),
                        entry_data.2.as_deref(),
                        &process,
                        RecordedState::Running,
                    )
                    .map_err(other)?;
                record::write_record(&self.dir(id), &record).map_err(|error| {
                    other(format!("failed to write computer record for {id}: {error}"))
                })?;
                let mut state = self.lock();
                let entry = state.computers.get_mut(&id).ok_or(BackendError::NotFound)?;
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|p| p.token() == process.token())
                {
                    entry.state = ComputerState::Running;
                }
                Ok(())
            }
        }
    }

    async fn stop(&self, id: ComputerId, mode: StopMode) -> BackendResult<()> {
        if mode == StopMode::Suspend {
            let exists = self.lock().computers.contains_key(&id);
            return if exists {
                Err(BackendError::Unsupported("suspend"))
            } else {
                Err(BackendError::NotFound)
            };
        }
        let (current, process) = {
            let state = self.lock();
            let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
            (entry.state.clone(), entry.process.clone())
        };
        match (mode, &current) {
            (StopMode::Pause, ComputerState::Running) => {
                let process = process.ok_or_else(|| {
                    BackendError::InvalidState(format!(
                        "computer {id} is running without a firecracker process"
                    ))
                })?;
                let api = FirecrackerApi::new(self.dir(id).join("api.sock"));
                if let Err(error) = api.pause().await {
                    let tail = console_tail(&self.dir(id).join("console.log"));
                    return Err(other(format!(
                        "failed to pause firecracker for {id}: {error}; console log:\n{tail}"
                    )));
                }
                let entry_data = {
                    let state = self.lock();
                    let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
                    if !entry
                        .process
                        .as_ref()
                        .is_some_and(|p| p.token() == process.token())
                    {
                        return Ok(());
                    }
                    (
                        entry.spec.clone(),
                        entry.resolved_digest.clone(),
                        entry.firecracker_version.clone(),
                    )
                };
                let record = self
                    .record_for_process(
                        id,
                        &entry_data.0,
                        entry_data.1.as_deref(),
                        entry_data.2.as_deref(),
                        &process,
                        RecordedState::Paused,
                    )
                    .map_err(other)?;
                record::write_record(&self.dir(id), &record).map_err(|error| {
                    other(format!("failed to write computer record for {id}: {error}"))
                })?;
                let mut state = self.lock();
                let entry = state.computers.get_mut(&id).ok_or(BackendError::NotFound)?;
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|p| p.token() == process.token())
                {
                    entry.state = ComputerState::Paused;
                }
                Ok(())
            }
            (StopMode::Shutdown, ComputerState::Running) => {
                let process = process.ok_or_else(|| {
                    BackendError::InvalidState(format!(
                        "computer {id} is running without a firecracker process"
                    ))
                })?;
                process.mark_intentional_stop();
                let api = FirecrackerApi::new(self.dir(id).join("api.sock"));
                let send_result = api.send_ctrl_alt_del().await;
                let exited = if send_result.is_ok() {
                    process.wait_exit(SHUTDOWN_WAIT).await
                } else {
                    false
                };
                if !exited {
                    process.kill().await;
                }
                self.finish_stop(id, &process).await;
                match send_result {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let tail = console_tail(&self.dir(id).join("console.log"));
                        Err(other(format!(
                            "failed to send ctrl-alt-del to {id}: {error}; console log:\n{tail}"
                        )))
                    }
                }
            }
            (StopMode::Shutdown, ComputerState::Paused) => {
                let process = process.ok_or_else(|| {
                    BackendError::InvalidState(format!(
                        "computer {id} is paused without a firecracker process"
                    ))
                })?;
                process.kill().await;
                self.finish_stop(id, &process).await;
                Ok(())
            }
            (StopMode::Kill, ComputerState::Running | ComputerState::Paused) => {
                let process = process.ok_or_else(|| {
                    BackendError::InvalidState(format!(
                        "computer {id} is running without a firecracker process"
                    ))
                })?;
                process.kill().await;
                self.finish_stop(id, &process).await;
                Ok(())
            }
            _ => Err(BackendError::InvalidState(format!(
                "cannot stop computer {id} with {mode:?} from state {current:?}"
            ))),
        }
    }

    async fn destroy(&self, id: ComputerId) -> BackendResult<()> {
        let (process, listeners) = {
            let mut state = self.lock();
            match state.computers.remove(&id) {
                Some(entry) => (entry.process, entry.listeners),
                None => (None, Vec::new()),
            }
        };
        if let Some(process) = process {
            process.mark_intentional_stop();
            process.kill().await;
        }
        for listener in listeners {
            listener.shutdown().await;
        }
        let dir = self.dir(id);
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    computer_id = %id,
                    error = %error,
                    "failed to remove computer directory"
                );
            }
        }
        Ok(())
    }

    async fn state(&self, id: ComputerId) -> BackendResult<ComputerState> {
        let state = self.lock();
        state
            .computers
            .get(&id)
            .map(|entry| entry.state.clone())
            .ok_or(BackendError::NotFound)
    }

    async fn snapshot(
        &self,
        _id: ComputerId,
        _snapshot: SnapshotId,
        _include_memory: bool,
    ) -> BackendResult<SnapshotInfo> {
        Err(BackendError::Unsupported("snapshot"))
    }

    async fn delete_snapshot(&self, _snapshot: SnapshotId) -> BackendResult<()> {
        Ok(())
    }

    async fn connect_guest(&self, id: ComputerId) -> BackendResult<Box<dyn GuestStream>> {
        let vsock_sock = {
            let state = self.lock();
            let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
            if entry.state != ComputerState::Running {
                return Err(BackendError::InvalidState(format!(
                    "cannot connect to guest of computer {id} in state {:?}",
                    entry.state
                )));
            }
            self.dir(id).join("v.sock")
        };
        let stream = connect_guest_stream(&vsock_sock, GUEST_VSOCK_PORT)
            .await
            .map_err(|error| other(format!("failed to connect to guest of {id}: {error}")))?;
        Ok(Box::new(stream))
    }

    fn events(&self) -> BoxStream<'static, BackendEvent> {
        let receiver = self.lock().events_rx.take();
        match receiver {
            Some(receiver) => stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|event| (event, receiver))
            })
            .boxed(),
            None => stream::empty().boxed(),
        }
    }

    fn guest_dials(&self) -> BoxStream<'static, GuestDial> {
        let receiver = self.lock().dials_rx.take();
        match receiver {
            Some(receiver) => stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|dial| (dial, receiver))
            })
            .boxed(),
            None => stream::empty().boxed(),
        }
    }
}

impl FirecrackerBackend {
    fn adopt_or_clean(&self) -> Result<(), BackendError> {
        let entries = std::fs::read_dir(&self.inner.config.state_dir).map_err(|error| {
            other(format!(
                "failed to read state directory {}: {error}",
                self.inner.config.state_dir.display()
            ))
        })?;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(error = %error, "failed to read state directory entry");
                    continue;
                }
            };
            let is_dir = matches!(entry.file_type(), Ok(file_type) if file_type.is_dir());
            if !is_dir {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!(path = %path.display(), "skipping leftover state with a non-utf8 name");
                continue;
            };
            if name == "images" {
                continue;
            }
            let Ok(id) = name.parse::<ComputerId>() else {
                tracing::warn!(path = %path.display(), "skipping leftover state with an unknown name");
                continue;
            };
            let api_sock = path.join("api.sock");
            let lookup = record::read_record(&path);
            let mut proc_facts: Option<ProcFacts> = None;
            let mut api_answer: Option<ApiAnswer> = None;
            if let RecordLookup::Valid(record) = &lookup
                && record.computer_id == id
                && record.host_boot_id.as_deref() == Some(self.inner.host_boot_id.as_str())
                && let (Some(pid), Some(pid_start_ticks)) = (record.pid, record.pid_start_ticks)
                && let Some(facts) = record::read_proc_facts(pid, &api_sock)
            {
                if facts.start_ticks == pid_start_ticks && facts.cmdline_contains_api_sock {
                    api_answer = query_api_answer(&api_sock);
                }
                proc_facts = Some(facts);
            }
            let decision = record::decide(
                id,
                &lookup,
                &self.inner.host_boot_id,
                proc_facts.as_ref(),
                api_answer.as_ref(),
            );
            match decision {
                Decision::Adopt => {
                    let adopted = match (&lookup, &api_answer) {
                        (RecordLookup::Valid(record), Some(answer)) => {
                            let state = match answer.state {
                                InstanceState::Running => Some(ComputerState::Running),
                                InstanceState::Paused => Some(ComputerState::Paused),
                                InstanceState::NotStarted => None,
                            };
                            state.is_some_and(|state| {
                                self.install_adopted(id, &path, record, state).is_ok()
                            })
                        }
                        _ => false,
                    };
                    if adopted {
                        tracing::info!(computer_id = %id, "adopted running firecracker");
                        continue;
                    }
                    tracing::warn!(
                        computer_id = %id,
                        "failed to adopt firecracker, keeping its disk as crashed"
                    );
                    kill_processes_using(&api_sock);
                    if let RecordLookup::Valid(record) = lookup {
                        self.install_crashed(
                            id,
                            &record,
                            "failed to adopt running firecracker".to_owned(),
                        );
                    } else {
                        self.clean_up_leftover(id, &path, &api_sock);
                    }
                }
                Decision::Crashed { reason } => {
                    tracing::warn!(
                        computer_id = %id,
                        reason,
                        "keeping crashed computer from previous run"
                    );
                    kill_processes_using(&api_sock);
                    if let RecordLookup::Valid(record) = lookup {
                        self.install_crashed(id, &record, reason.to_owned());
                    }
                }
                Decision::Stopped => {
                    kill_processes_using(&api_sock);
                    if let RecordLookup::Valid(record) = lookup {
                        self.install_without_process(id, &record, ComputerState::Stopped);
                    }
                }
                Decision::Remove => {
                    tracing::info!(
                        computer_id = %id,
                        decision = ?decision,
                        "cleaning up computer from previous run"
                    );
                    self.clean_up_leftover(id, &path, &api_sock);
                }
            }
        }
        Ok(())
    }

    fn install_adopted(
        &self,
        id: ComputerId,
        path: &Path,
        record: &ComputerRecord,
        state: ComputerState,
    ) -> std::io::Result<()> {
        let pid = record
            .pid
            .ok_or_else(|| std::io::Error::other("record has no pid"))?;
        let pid_start_ticks = record
            .pid_start_ticks
            .ok_or_else(|| std::io::Error::other("record has no pid start time"))?;
        let mut listeners = Vec::with_capacity(3);
        for port in [GATEWAY_VSOCK_PORT, EGRESS_VSOCK_PORT, GOAL_FILES_VSOCK_PORT] {
            let socket_path = path.join(format!("v.sock_{port}"));
            match VsockListener::start(id, &socket_path, port, self.inner.dial_tx.clone()) {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    drop(listeners);
                    return Err(error);
                }
            }
        }
        let process = VmProcess::adopt(pid, pid_start_ticks);
        {
            let mut locked = self.lock();
            locked.computers.insert(
                id,
                ComputerEntry {
                    state,
                    spec: record.spec.clone(),
                    process: Some(process.clone()),
                    listeners,
                    resolved_digest: record.resolved_digest.clone(),
                    firecracker_version: record.firecracker_version.clone(),
                    watcher: None,
                },
            );
        }
        self.spawn_watcher(id, &process);
        Ok(())
    }

    fn install_crashed(&self, id: ComputerId, record: &ComputerRecord, reason: String) {
        self.install_without_process(id, record, ComputerState::Crashed { reason });
    }

    /// Marks the computer's record as stopped on purpose, so a later start-up keeps it stopped.
    fn record_stopped(&self, id: ComputerId) {
        let dir = self.dir(id);
        let RecordLookup::Valid(mut record) = record::read_record(&dir) else {
            return;
        };
        record.state = RecordedState::Stopped;
        record.pid = None;
        record.pid_start_ticks = None;
        if let Err(error) = record::write_record(&dir, &record) {
            tracing::warn!(
                computer_id = %id,
                error = %error,
                "failed to update computer record after stop"
            );
        }
    }

    fn install_without_process(
        &self,
        id: ComputerId,
        record: &ComputerRecord,
        state: ComputerState,
    ) {
        let mut locked = self.lock();
        locked.computers.insert(
            id,
            ComputerEntry {
                state,
                spec: record.spec.clone(),
                process: None,
                listeners: Vec::new(),
                resolved_digest: record.resolved_digest.clone(),
                firecracker_version: record.firecracker_version.clone(),
                watcher: None,
            },
        );
    }

    fn clean_up_leftover(&self, id: ComputerId, path: &Path, api_sock: &Path) {
        kill_processes_using(api_sock);
        match std::fs::remove_dir_all(path) {
            Ok(()) => {
                self.inner
                    .recovered
                    .lock()
                    .expect("recovered mutex poisoned")
                    .push(id);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.inner
                    .recovered
                    .lock()
                    .expect("recovered mutex poisoned")
                    .push(id);
            }
            Err(error) => {
                tracing::warn!(
                    computer_id = %id,
                    error = %error,
                    "failed to remove leftover computer directory"
                );
            }
        }
    }
}

fn query_api_answer(api_sock: &Path) -> Option<ApiAnswer> {
    let api_sock = api_sock.to_path_buf();
    std::thread::spawn(move || -> Option<ApiAnswer> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async move {
            match tokio::time::timeout(API_WAIT, FirecrackerApi::new(api_sock).instance_info())
                .await
            {
                Ok(Ok(info)) => Some(ApiAnswer::from_info(info)),
                _ => None,
            }
        })
    })
    .join()
    .ok()
    .flatten()
}

fn kill_processes_using(api_sock: &Path) {
    let needle = api_sock.to_string_lossy();
    let pids = find_processes_using(needle.as_bytes());
    for pid in &pids {
        match kill(Pid::from_raw(*pid), Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(error) => {
                tracing::warn!(pid = *pid, error = %error, "failed to kill leftover firecracker process");
            }
        }
    }
    let deadline = std::time::Instant::now() + RECOVERY_WAIT;
    while !find_processes_using(needle.as_bytes()).is_empty()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(RECOVERY_POLL);
    }
    if !find_processes_using(needle.as_bytes()).is_empty() {
        tracing::warn!(
            api_sock = %api_sock.display(),
            "leftover firecracker process did not exit within {}s",
            RECOVERY_WAIT.as_secs()
        );
    }
}

fn find_processes_using(needle: &[u8]) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let self_pid = i32::try_from(std::process::id()).ok();
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 || Some(pid) == self_pid {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if !needle.is_empty() && cmdline.windows(needle.len()).any(|window| window == needle) {
            pids.push(pid);
        }
    }
    pids
}

fn boot_args_for(spec: &ComputerSpec) -> String {
    match &spec.boot {
        BootSource::Oci { reference, .. } if !image::is_dev_reference(reference) => {
            OCI_BOOT_ARGS.to_owned()
        }
        _ => BOOT_ARGS.to_owned(),
    }
}

fn other(message: impl Into<String>) -> BackendError {
    let message = message.into();
    BackendError::Other(message.into())
}

fn console_tail(path: &Path) -> String {
    let contents = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = contents.lines().collect();
    let start = lines.len().saturating_sub(CONSOLE_TAIL_LINES);
    let tail = lines[start..].join("\n");
    if tail.is_empty() {
        "(empty console.log)".to_owned()
    } else {
        tail
    }
}
