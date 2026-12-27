//! Firecracker `ComputeBackend` implementation.

use std::{
    collections::HashMap,
    fmt::Write as _,
    io::Read as _,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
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

use sha2::{Digest as _, Sha256};

use crate::{
    api::{
        BackendType, Balloon, BootSource as ApiBootSource, Drive, FirecrackerApi, InstanceState,
        MachineConfig, MemoryBackend, SnapshotCreate, SnapshotLoad, SnapshotType, Vsock,
    },
    disk::{self, DiskResize},
    guest_memory::{GuestMemory, GuestMemoryError},
    image::{self, ImageCache, ImageTools},
    record::{
        self, ApiAnswer, ComputerRecord, Decision, ProcFacts, RECORD_FORMAT, RecordLookup,
        RecordedSnapshot, RecordedState,
    },
    vm::{VmProcess, connect_guest_stream},
};

const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off i8042.dumbkbd init=/init root=/dev/vda rw quiet clocksource=kvm-clock";
const OCI_BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off i8042.dumbkbd root=/dev/vda rw quiet init=/.sf/sf-guest clocksource=kvm-clock";
const API_WAIT: Duration = Duration::from_secs(5);
const API_POLL: Duration = Duration::from_millis(5);
const GUEST_WAIT: Duration = Duration::from_secs(10);
const GUEST_POLL: Duration = Duration::from_millis(5);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
const RECOVERY_WAIT: Duration = Duration::from_secs(5);
const RECOVERY_POLL: Duration = Duration::from_millis(20);
const GUEST_CID: u32 = 3;
const CONSOLE_TAIL_LINES: usize = 20;
const SNAPSHOT_MODE: u32 = 0o600;
const HASH_BUFFER_BYTES: usize = 64 * 1024;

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
    /// Whether cold boots configure virtio-balloon free page reporting.
    pub free_page_reporting: bool,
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
    agent_digest: Mutex<Option<CachedAgentDigest>>,
    host_boot_id: String,
}

struct CachedAgentDigest {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    digest: String,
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
    agent_image_digest: Option<String>,
    firecracker_version: Option<String>,
    snapshot: Option<RecordedSnapshot>,
    mapped_mem_file: Option<String>,
    watcher: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
struct RecordFacts {
    spec: ComputerSpec,
    resolved_digest: Option<String>,
    agent_image_digest: Option<String>,
    firecracker_version: Option<String>,
    snapshot: Option<RecordedSnapshot>,
    mapped_mem_file: Option<String>,
}

impl ComputerEntry {
    fn record_facts(&self) -> RecordFacts {
        RecordFacts {
            spec: self.spec.clone(),
            resolved_digest: self.resolved_digest.clone(),
            agent_image_digest: self.agent_image_digest.clone(),
            firecracker_version: self.firecracker_version.clone(),
            snapshot: self.snapshot.clone(),
            mapped_mem_file: self.mapped_mem_file.clone(),
        }
    }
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

    fn into_reason(self) -> String {
        match self {
            Self::Timeout(message) | Self::Other(message) => message,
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
            memory_snapshot: true,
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
                agent_digest: Mutex::new(None),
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

    async fn available_agent_digest(&self) -> BackendResult<Option<String>> {
        let Some(path) = &self.inner.config.agent_image_path else {
            return Ok(None);
        };
        let metadata = tokio::fs::metadata(path).await.map_err(|error| {
            other(format!(
                "failed to read agent image metadata {}: {error}",
                path.display()
            ))
        })?;
        let size = metadata.len();
        let modified = metadata.modified().ok();
        {
            let cache = self
                .inner
                .agent_digest
                .lock()
                .expect("agent digest mutex poisoned");
            if let Some(cached) = cache.as_ref()
                && cached.path == *path
                && cached.size == size
                && cached.modified == modified
            {
                return Ok(Some(cached.digest.clone()));
            }
        }
        let hash_path = path.clone();
        let digest = tokio::task::spawn_blocking(move || sha256_file(&hash_path))
            .await
            .map_err(|error| other(format!("failed to hash agent image: {error}")))?
            .map_err(other)?;
        {
            let mut cache = self
                .inner
                .agent_digest
                .lock()
                .expect("agent digest mutex poisoned");
            *cache = Some(CachedAgentDigest {
                path: path.clone(),
                size,
                modified,
                digest: digest.clone(),
            });
        }
        Ok(Some(digest))
    }

    fn agent_drive_path(&self, dir: &Path) -> Option<PathBuf> {
        let configured = self.inner.config.agent_image_path.as_ref()?;
        let stable = dir.join("agent.ext4");
        if stable.symlink_metadata().is_ok() {
            Some(stable)
        } else {
            Some(configured.clone())
        }
    }

    async fn start_stopped(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()> {
        let dir = self.dir(id);
        let api_sock = dir.join("api.sock");
        let vsock_sock = dir.join("v.sock");
        let console_path = dir.join("console.log");
        let disk = dir.join("disk.ext4");
        let agent_drive = self.agent_drive_path(&dir);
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
            entry.snapshot = None;
            entry.mapped_mem_file = None;
        }
        self.spawn_watcher(id, &process);
        tracing::info!(computer_id = %id, pid = process.pid(), "starting firecracker");

        let boot = self
            .boot_vm(
                &process,
                &spec,
                &api_sock,
                &vsock_sock,
                &disk,
                agent_drive.as_deref(),
            )
            .await;
        match boot {
            Ok(version) => {
                let entry_facts = {
                    let state = self.lock();
                    state.computers.get(&id).and_then(|entry| {
                        entry
                            .process
                            .as_ref()
                            .is_some_and(|p| p.token() == process.token())
                            .then(|| entry.record_facts())
                    })
                };
                let Some(mut facts) = entry_facts else {
                    process.kill().await;
                    return Err(other(format!("computer {id} disappeared while starting")));
                };
                facts.firecracker_version = Some(version.clone());
                let record =
                    match self.record_for_process(id, &facts, &process, RecordedState::Running) {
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
        facts: &RecordFacts,
        process: &VmProcess,
        state: RecordedState,
    ) -> Result<ComputerRecord, String> {
        let pid = process.pid();
        let pid_start_ticks = record::read_pid_start_ticks(pid)
            .ok_or_else(|| format!("firecracker process {pid} is not running"))?;
        Ok(ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: facts.spec.clone(),
            resolved_digest: facts.resolved_digest.clone(),
            agent_image_digest: facts.agent_image_digest.clone(),
            firecracker_bin: self
                .inner
                .config
                .firecracker_bin
                .to_string_lossy()
                .into_owned(),
            firecracker_version: facts.firecracker_version.clone(),
            pid: Some(pid),
            pid_start_ticks: Some(pid_start_ticks),
            host_boot_id: Some(self.inner.host_boot_id.clone()),
            snapshot: facts.snapshot.clone(),
            mapped_mem_file: facts.mapped_mem_file.clone(),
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
        agent_drive: Option<&Path>,
    ) -> Result<String, StartFailure> {
        let boot_args = boot_args_for(spec);
        let api = FirecrackerApi::new(api_sock);
        let version = wait_api_ready(process, &api).await?;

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
            boot_args: Some(boot_args),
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
        if let Some(agent_image) = agent_drive {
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
        if self.inner.config.free_page_reporting {
            api.put_balloon(&Balloon {
                amount_mib: 0,
                deflate_on_oom: false,
                free_page_reporting: true,
            })
            .await
            .map_err(|error| StartFailure::Other(format!("put balloon failed: {error}")))?;
        }
        api.start_instance()
            .await
            .map_err(|error| StartFailure::Other(format!("start instance failed: {error}")))?;

        wait_guest_hello(process, vsock_sock).await?;
        Ok(version)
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
            if stop_flag.load(std::sync::atomic::Ordering::SeqCst) || !*exit_rx.borrow() {
                return;
            }
            let crashed = ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            };
            let (event, listeners, record, mapped_mem_file) = {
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
                    agent_image_digest: entry.agent_image_digest.clone(),
                    firecracker_bin: inner.config.firecracker_bin.to_string_lossy().into_owned(),
                    firecracker_version: entry.firecracker_version.clone(),
                    pid: None,
                    pid_start_ticks: None,
                    host_boot_id: Some(inner.host_boot_id.clone()),
                    snapshot: None,
                    mapped_mem_file: None,
                    state: RecordedState::Crashed,
                };
                entry.process = None;
                entry.watcher = None;
                entry.state = crashed.clone();
                entry.snapshot = None;
                let mapped_mem_file = entry.mapped_mem_file.take();
                (
                    Some(BackendEvent::StateChanged { id, state: crashed }),
                    std::mem::take(&mut entry.listeners),
                    Some(record),
                    mapped_mem_file,
                )
            };
            tracing::warn!(computer_id = %id, "firecracker exited unexpectedly");
            let dir = inner.config.state_dir.join(id.to_string());
            if let Some(record) = record
                && let Err(error) = record::write_record(&dir, &record)
            {
                tracing::warn!(
                    computer_id = %id,
                    error = %error,
                    "failed to update computer record after crash"
                );
            }
            if let Some(mapped) = mapped_mem_file {
                remove_snapshot_file(&dir.join(mapped), id).await;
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
        let (listeners, mapped_mem_file) = {
            let mut state = self.lock();
            let mut listeners = Vec::new();
            let mut mapped_mem_file = None;
            if let Some(entry) = state.computers.get_mut(&id) {
                if entry
                    .process
                    .as_ref()
                    .is_some_and(|p| p.token() == process.token())
                {
                    entry.process = None;
                    entry.watcher = None;
                    listeners = std::mem::take(&mut entry.listeners);
                    mapped_mem_file = entry.mapped_mem_file.take();
                }
                entry.state = ComputerState::Stopped;
                entry.snapshot = None;
            }
            (listeners, mapped_mem_file)
        };
        self.record_stopped(id);
        for listener in listeners {
            listener.shutdown().await;
        }
        if let Some(mapped) = mapped_mem_file {
            remove_snapshot_file(&self.dir(id).join(mapped), id).await;
        }
    }

    async fn suspend(&self, id: ComputerId) -> BackendResult<SnapshotMethod> {
        let dir = self.dir(id);
        let console_path = dir.join("console.log");
        let (process, mut facts, mapped_mem_file) = {
            let state = self.lock();
            let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
            if entry.state != ComputerState::Running {
                return Err(BackendError::InvalidState(format!(
                    "cannot suspend computer {id} from state {:?}",
                    entry.state
                )));
            }
            if entry.agent_image_digest.is_none() {
                return Err(BackendError::InvalidState(format!(
                    "computer {id} has no recorded agent image digest"
                )));
            }
            let process = entry.process.clone().ok_or_else(|| {
                BackendError::InvalidState(format!(
                    "computer {id} is running without a firecracker process"
                ))
            })?;
            (process, entry.record_facts(), entry.mapped_mem_file.clone())
        };
        let api = FirecrackerApi::new(dir.join("api.sock"));
        let version = match facts.firecracker_version.clone() {
            Some(version) => version,
            None => {
                api.instance_info()
                    .await
                    .map_err(|error| other(format!("failed to query version for {id}: {error}")))?
                    .vmm_version
            }
        };
        let names = directory_file_names(&dir)?;
        let number = record::next_snapshot_number(names, mapped_mem_file.as_deref());
        api.pause().await.map_err(|error| {
            let tail = console_tail(&console_path);
            other(format!(
                "failed to pause firecracker for {id}: {error}; console log:\n{tail}"
            ))
        })?;
        let (vmstate_file, mem_file) = record::snapshot_file_names(number);
        let vmstate_path = dir.join(&vmstate_file);
        let mem_path = dir.join(&mem_file);
        let memory = GuestMemory::new(
            process.pid(),
            u64::from(facts.spec.resources.memory_mib) * 1024 * 1024,
            mapped_mem_file.as_ref().map(|file| dir.join(file)),
        );
        let snapshot_result = write_snapshot(id, &api, memory, &vmstate_path, &mem_path).await;
        let method = match snapshot_result {
            Ok(method) => method,
            Err(message) => {
                let _ = tokio::fs::remove_file(&vmstate_path).await;
                let _ = tokio::fs::remove_file(&mem_path).await;
                if let Err(error) = api.resume().await {
                    tracing::warn!(
                        computer_id = %id,
                        error = %error,
                        "failed to resume vm after snapshot failure"
                    );
                }
                let tail = console_tail(&console_path);
                return Err(other(format!(
                    "failed to snapshot computer {id}: {message}; console log:\n{tail}"
                )));
            }
        };
        let snapshot = RecordedSnapshot {
            vmstate_file: vmstate_file.clone(),
            mem_file: mem_file.clone(),
        };
        facts.firecracker_version = Some(version.clone());
        let record = ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: facts.spec.clone(),
            resolved_digest: facts.resolved_digest.clone(),
            agent_image_digest: facts.agent_image_digest.clone(),
            firecracker_bin: self
                .inner
                .config
                .firecracker_bin
                .to_string_lossy()
                .into_owned(),
            firecracker_version: Some(version.clone()),
            pid: None,
            pid_start_ticks: None,
            host_boot_id: Some(self.inner.host_boot_id.clone()),
            snapshot: Some(snapshot.clone()),
            mapped_mem_file: None,
            state: RecordedState::Suspended,
        };
        if let Err(error) = record::write_record(&dir, &record) {
            let _ = tokio::fs::remove_file(&vmstate_path).await;
            let _ = tokio::fs::remove_file(&mem_path).await;
            if let Err(resume_error) = api.resume().await {
                tracing::warn!(
                    computer_id = %id,
                    error = %resume_error,
                    "failed to resume vm after record failure"
                );
            }
            return Err(other(format!(
                "failed to write computer record for {id}: {error}"
            )));
        }
        process.mark_intentional_stop();
        process.kill().await;
        let listeners = {
            let mut state = self.lock();
            let Some(entry) = state.computers.get_mut(&id) else {
                return Err(BackendError::NotFound);
            };
            if entry
                .process
                .as_ref()
                .is_some_and(|p| p.token() == process.token())
            {
                entry.process = None;
                entry.watcher = None;
            }
            entry.state = ComputerState::Suspended;
            entry.firecracker_version = Some(version);
            entry.snapshot = Some(snapshot);
            entry.mapped_mem_file = None;
            std::mem::take(&mut entry.listeners)
        };
        for listener in listeners {
            listener.shutdown().await;
        }
        if let Some(previous) = mapped_mem_file
            && previous != mem_file
        {
            remove_snapshot_file(&dir.join(previous), id).await;
        }
        let punch_path = mem_path.clone();
        match tokio::task::spawn_blocking(move || crate::sparse::punch_zero_pages(&punch_path))
            .await
        {
            Ok(Ok(report)) => {
                tracing::info!(
                    computer_id = %id,
                    mem = %mem_file,
                    allocated_before = report.allocated_before,
                    allocated_after = report.allocated_after,
                    "punched holes in suspended memory file"
                );
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    computer_id = %id,
                    mem = %mem_file,
                    error = %error,
                    "failed to punch holes in suspended memory file"
                );
            }
            Err(error) => {
                tracing::warn!(
                    computer_id = %id,
                    mem = %mem_file,
                    error = %error,
                    "memory file hole punching task failed"
                );
            }
        }
        tracing::info!(
            computer_id = %id,
            vmstate = %vmstate_file,
            mem = %mem_file,
            method = ?method,
            "suspended computer"
        );
        Ok(method)
    }

    async fn resume_suspended(&self, id: ComputerId) -> BackendResult<()> {
        let dir = self.dir(id);
        let api_sock = dir.join("api.sock");
        let vsock_sock = dir.join("v.sock");
        let console_path = dir.join("console.log");
        let RecordLookup::Valid(record) = record::read_record(&dir) else {
            return Err(other(format!(
                "computer {id} has no readable record to resume"
            )));
        };
        if record.state != RecordedState::Suspended {
            return Err(BackendError::InvalidState(format!(
                "computer {id} record is not suspended"
            )));
        }
        let files = directory_file_names(&dir)?;
        let Some(snapshot) = record::loadable_snapshot(&record, &files).cloned() else {
            let reason = "suspended snapshot is no longer loadable".to_owned();
            self.mark_crashed(id, &record, &reason);
            return Err(other(format!("computer {id} cannot be resumed: {reason}")));
        };
        let available_digest = self.available_agent_digest().await?;
        let available_version = firecracker_bin_version(&self.inner.config.firecracker_bin)
            .await
            .map_err(|message| other(format!("failed to read firecracker version: {message}")))?;
        record::check_resume_compatible(&record, &available_version, available_digest.as_deref())?;
        let mut listeners = Vec::with_capacity(3);
        for port in [GATEWAY_VSOCK_PORT, EGRESS_VSOCK_PORT, GOAL_FILES_VSOCK_PORT] {
            let socket_path = dir.join(format!("v.sock_{port}"));
            match VsockListener::start(id, &socket_path, port, self.inner.dial_tx.clone()) {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    for listener in listeners {
                        listener.shutdown().await;
                    }
                    return Err(other(format!(
                        "failed to listen for guest vsock connections on port {port} for {id}: {error}"
                    )));
                }
            }
        }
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
                    for listener in listeners {
                        listener.shutdown().await;
                    }
                    return Err(other(format!(
                        "failed to spawn firecracker for {id}: {error}"
                    )));
                }
            };
        let api = FirecrackerApi::new(&api_sock);
        let version = match wait_api_ready(&process, &api).await {
            Ok(version) => version,
            Err(failure) => {
                process.mark_intentional_stop();
                process.kill().await;
                for listener in listeners {
                    listener.shutdown().await;
                }
                let tail = console_tail(&console_path);
                return Err(failure.into_error(tail));
            }
        };
        let vmstate_path = dir.join(&snapshot.vmstate_file);
        let mem_path = dir.join(&snapshot.mem_file);
        let loaded = api
            .load_snapshot(&SnapshotLoad {
                snapshot_path: vmstate_path.to_string_lossy().into_owned(),
                mem_backend: Some(MemoryBackend {
                    backend_type: BackendType::File,
                    backend_path: mem_path.to_string_lossy().into_owned(),
                }),
                enable_diff_snapshots: None,
                resume_vm: Some(false),
                clock_realtime: Some(true),
                vsock_override: None,
            })
            .await;
        if let Err(error) = loaded {
            process.mark_intentional_stop();
            process.kill().await;
            for listener in listeners {
                listener.shutdown().await;
            }
            let tail = console_tail(&console_path);
            return Err(other(format!(
                "failed to load snapshot for {id}: {error}; console log:\n{tail}"
            )));
        }
        let consumed_path = dir.join(record::consumed_vmstate_name(&snapshot.vmstate_file));
        let consume_result = tokio::fs::rename(&vmstate_path, &consumed_path)
            .await
            .map_err(|error| format!("failed to mark snapshot consumed: {error}"))
            .and_then(|()| {
                fsync_directory(&dir)
                    .map_err(|error| format!("failed to fsync computer directory: {error}"))
            });
        if let Err(reason) = consume_result {
            process.mark_intentional_stop();
            process.kill().await;
            for listener in std::mem::take(&mut listeners) {
                listener.shutdown().await;
            }
            self.mark_crashed(id, &record, &reason);
            delete_snapshot_files(&dir, id, Some(&snapshot), None).await;
            return Err(other(reason));
        }
        let resumed = async {
            api.resume()
                .await
                .map_err(|error| format!("failed to resume firecracker for {id}: {error}"))?;
            wait_guest_hello(&process, &vsock_sock)
                .await
                .map_err(StartFailure::into_reason)
        }
        .await;
        if let Err(reason) = resumed {
            return Err(self
                .fail_consumed_resume(id, &record, reason, &process, &mut listeners)
                .await);
        }
        let facts = RecordFacts {
            spec: record.spec.clone(),
            resolved_digest: record.resolved_digest.clone(),
            agent_image_digest: record.agent_image_digest.clone(),
            firecracker_version: Some(version.clone()),
            snapshot: None,
            mapped_mem_file: Some(snapshot.mem_file.clone()),
        };
        let running_record =
            match self.record_for_process(id, &facts, &process, RecordedState::Running) {
                Ok(record) => record,
                Err(reason) => {
                    return Err(self
                        .fail_consumed_resume(id, &record, reason, &process, &mut listeners)
                        .await);
                }
            };
        if let Err(error) = record::write_record(&dir, &running_record) {
            let reason = format!("failed to write computer record for {id}: {error}");
            return Err(self
                .fail_consumed_resume(id, &record, reason, &process, &mut listeners)
                .await);
        }
        let installed = {
            let mut state = self.lock();
            match state.computers.get_mut(&id) {
                Some(entry) if entry.state == ComputerState::Suspended => {
                    entry.state = ComputerState::Running;
                    entry.process = Some(process.clone());
                    entry.listeners = std::mem::take(&mut listeners);
                    entry.firecracker_version = Some(version);
                    entry.snapshot = None;
                    entry.mapped_mem_file = Some(snapshot.mem_file.clone());
                    entry.agent_image_digest = record.agent_image_digest.clone();
                    entry.resolved_digest = record.resolved_digest.clone();
                    true
                }
                _ => false,
            }
        };
        if !installed {
            process.mark_intentional_stop();
            process.kill().await;
            for listener in listeners {
                listener.shutdown().await;
            }
            return Err(other(format!("computer {id} disappeared while resuming")));
        }
        self.spawn_watcher(id, &process);
        tracing::info!(
            computer_id = %id,
            pid = process.pid(),
            "resumed firecracker from snapshot"
        );
        Ok(())
    }

    async fn fail_consumed_resume(
        &self,
        id: ComputerId,
        record: &ComputerRecord,
        reason: String,
        process: &VmProcess,
        listeners: &mut Vec<VsockListener>,
    ) -> BackendError {
        process.mark_intentional_stop();
        process.kill().await;
        for listener in std::mem::take(listeners) {
            listener.shutdown().await;
        }
        self.mark_crashed(id, record, &reason);
        let dir = self.dir(id);
        delete_snapshot_files(
            &dir,
            id,
            record.snapshot.as_ref(),
            record.mapped_mem_file.as_deref(),
        )
        .await;
        other(reason)
    }

    fn mark_crashed(&self, id: ComputerId, record: &ComputerRecord, reason: &str) {
        let crashed = ComputerState::Crashed {
            reason: reason.to_owned(),
        };
        let crashed_record = ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: record.spec.clone(),
            resolved_digest: record.resolved_digest.clone(),
            agent_image_digest: record.agent_image_digest.clone(),
            firecracker_bin: self
                .inner
                .config
                .firecracker_bin
                .to_string_lossy()
                .into_owned(),
            firecracker_version: record.firecracker_version.clone(),
            pid: None,
            pid_start_ticks: None,
            host_boot_id: Some(self.inner.host_boot_id.clone()),
            snapshot: None,
            mapped_mem_file: None,
            state: RecordedState::Crashed,
        };
        {
            let mut state = self.lock();
            if let Some(entry) = state.computers.get_mut(&id) {
                entry.state = crashed;
                entry.process = None;
                entry.watcher = None;
                entry.snapshot = None;
                entry.mapped_mem_file = None;
            }
        }
        let dir = self.dir(id);
        if let Err(error) = record::write_record(&dir, &crashed_record) {
            tracing::warn!(
                computer_id = %id,
                error = %error,
                "failed to write crashed record after resume failure"
            );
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
                    agent_image_digest: None,
                    firecracker_version: None,
                    snapshot: None,
                    mapped_mem_file: None,
                    watcher: None,
                },
            );
        }
        let result: BackendResult<(Option<String>, Option<String>)> = async {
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
            let agent_image_digest = match &self.inner.config.agent_image_path {
                Some(agent_image) => {
                    let digest = self
                        .available_agent_digest()
                        .await?
                        .ok_or_else(|| other("agent image digest is unavailable"))?;
                    link_agent_image(agent_image, &dir.join("agent.ext4"))?;
                    Some(digest)
                }
                None => None,
            };
            let record = ComputerRecord {
                format: RECORD_FORMAT,
                computer_id: id,
                spec: spec.clone(),
                resolved_digest: image_digest.clone(),
                agent_image_digest: agent_image_digest.clone(),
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
                snapshot: None,
                mapped_mem_file: None,
                state: RecordedState::Stopped,
            };
            record::write_record(&dir, &record).map_err(|error| {
                other(format!("failed to write computer record for {id}: {error}"))
            })?;
            Ok((image_digest, agent_image_digest))
        }
        .await;
        match result {
            Ok((resolved_digest, agent_image_digest)) => {
                let mut state = self.lock();
                if let Some(entry) = state.computers.get_mut(&id) {
                    entry.state = ComputerState::Stopped;
                    entry.resolved_digest = resolved_digest;
                    entry.agent_image_digest = agent_image_digest;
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
            ResumeSuspended,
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
                ComputerState::Suspended => Action::ResumeSuspended,
                other => {
                    return Err(BackendError::InvalidState(format!(
                        "cannot start computer {id} from state {other:?}"
                    )));
                }
            }
        };
        match action {
            Action::Boot(spec) => self.start_stopped(id, spec).await,
            Action::ResumeSuspended => self.resume_suspended(id).await,
            Action::Resume(process) => {
                let api = FirecrackerApi::new(self.dir(id).join("api.sock"));
                if let Err(error) = api.resume().await {
                    let tail = console_tail(&self.dir(id).join("console.log"));
                    return Err(other(format!(
                        "failed to resume firecracker for {id}: {error}; console log:\n{tail}"
                    )));
                }
                let entry_facts = {
                    let state = self.lock();
                    let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
                    if !entry
                        .process
                        .as_ref()
                        .is_some_and(|p| p.token() == process.token())
                    {
                        return Ok(());
                    }
                    entry.record_facts()
                };
                let record = self
                    .record_for_process(id, &entry_facts, &process, RecordedState::Running)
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
            return self.suspend(id).await.map(|_| ());
        }
        let (current, process, snapshot, mapped_mem_file) = {
            let state = self.lock();
            let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
            (
                entry.state.clone(),
                entry.process.clone(),
                entry.snapshot.clone(),
                entry.mapped_mem_file.clone(),
            )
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
                let entry_facts = {
                    let state = self.lock();
                    let entry = state.computers.get(&id).ok_or(BackendError::NotFound)?;
                    if !entry
                        .process
                        .as_ref()
                        .is_some_and(|p| p.token() == process.token())
                    {
                        return Ok(());
                    }
                    entry.record_facts()
                };
                let record = self
                    .record_for_process(id, &entry_facts, &process, RecordedState::Paused)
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
            (StopMode::Shutdown, ComputerState::Suspended) => {
                let dir = self.dir(id);
                delete_snapshot_files(&dir, id, snapshot.as_ref(), mapped_mem_file.as_deref())
                    .await;
                let listeners = {
                    let mut state = self.lock();
                    let Some(entry) = state.computers.get_mut(&id) else {
                        return Err(BackendError::NotFound);
                    };
                    entry.state = ComputerState::Stopped;
                    entry.snapshot = None;
                    entry.mapped_mem_file = None;
                    std::mem::take(&mut entry.listeners)
                };
                self.record_stopped(id);
                for listener in listeners {
                    listener.shutdown().await;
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

    async fn suspended_bytes(&self, id: ComputerId) -> BackendResult<Option<u64>> {
        let mem_file = {
            let state = self.lock();
            let Some(entry) = state.computers.get(&id) else {
                return Ok(None);
            };
            entry
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.mem_file.clone())
                .or_else(|| entry.mapped_mem_file.clone())
        };
        let Some(mem_file) = mem_file else {
            return Ok(None);
        };
        let path = self.dir(id).join(mem_file);
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(Some(metadata.blocks().saturating_mul(512))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(other(format!(
                "failed to read memory file size for {id}: {error}"
            ))),
        }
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
                Decision::Suspended => {
                    kill_processes_using(&api_sock);
                    if let RecordLookup::Valid(record) = lookup {
                        let files = directory_file_names(&path).unwrap_or_default();
                        if record::loadable_snapshot(&record, &files).is_some() {
                            tracing::info!(computer_id = %id, "found suspended computer");
                            self.install_without_process(id, &record, ComputerState::Suspended);
                        } else {
                            tracing::warn!(
                                computer_id = %id,
                                "suspended computer has no loadable snapshot"
                            );
                            self.install_crashed(
                                id,
                                &record,
                                "suspended computer has no loadable snapshot".to_owned(),
                            );
                        }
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
                    agent_image_digest: record.agent_image_digest.clone(),
                    firecracker_version: record.firecracker_version.clone(),
                    snapshot: record.snapshot.clone(),
                    mapped_mem_file: record.mapped_mem_file.clone(),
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
        record.snapshot = None;
        record.mapped_mem_file = None;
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
        let suspended = state == ComputerState::Suspended;
        let running_or_paused = matches!(state, ComputerState::Running | ComputerState::Paused);
        let snapshot = if suspended {
            record.snapshot.clone()
        } else {
            None
        };
        let mapped_mem_file = if running_or_paused {
            record.mapped_mem_file.clone()
        } else {
            None
        };
        let mut locked = self.lock();
        locked.computers.insert(
            id,
            ComputerEntry {
                state,
                spec: record.spec.clone(),
                process: None,
                listeners: Vec::new(),
                resolved_digest: record.resolved_digest.clone(),
                agent_image_digest: record.agent_image_digest.clone(),
                firecracker_version: record.firecracker_version.clone(),
                snapshot,
                mapped_mem_file,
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

fn directory_file_names(dir: &Path) -> BackendResult<Vec<String>> {
    let entries = std::fs::read_dir(dir).map_err(|error| {
        other(format!(
            "failed to read computer directory {}: {error}",
            dir.display()
        ))
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            other(format!(
                "failed to read computer directory {}: {error}",
                dir.display()
            ))
        })?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn link_agent_image(agent_image: &Path, link: &Path) -> BackendResult<()> {
    match std::fs::hard_link(agent_image, link) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            let target = match std::fs::canonicalize(agent_image) {
                Ok(path) => path,
                Err(_) => agent_image.to_path_buf(),
            };
            std::os::unix::fs::symlink(&target, link).map_err(|symlink_error| {
                other(format!(
                    "failed to link agent image {} at {}: hard link failed: {error}; symlink failed: {symlink_error}",
                    agent_image.display(),
                    link.display()
                ))
            })
        }
        Err(error) => Err(other(format!(
            "failed to link agent image {} at {}: {error}",
            agent_image.display(),
            link.display()
        ))),
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; HASH_BUFFER_BYTES];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

async fn firecracker_bin_version(bin: &Path) -> Result<String, String> {
    let output = tokio::process::Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("failed to run {}: {error}", bin.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited with {}",
            bin.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("Firecracker v") {
            return Ok(rest.trim().to_owned());
        }
    }
    Err(format!(
        "{} --version did not report a version",
        bin.display()
    ))
}

fn set_file_mode(path: &Path, mode: u32) -> Result<(), String> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| format!("failed to set mode {mode:o} on {}: {error}", path.display()))
}

fn fsync_directory(dir: &Path) -> std::io::Result<()> {
    let directory = std::fs::File::open(dir)?;
    directory.sync_all()
}

/// Which kind of snapshot a suspend ended up with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotMethod {
    /// Only the used pages, checked against the guest's page tables.
    CheckedDiff,
    /// All of guest memory.
    Full,
}

/// Writes a snapshot of a paused guest: a checked diff, or else all of its memory.
async fn write_snapshot(
    id: ComputerId,
    api: &FirecrackerApi,
    memory: GuestMemory,
    vmstate_path: &Path,
    mem_path: &Path,
) -> Result<SnapshotMethod, String> {
    let method = match write_checked_diff(id, api, memory, vmstate_path, mem_path).await {
        Ok(()) => SnapshotMethod::CheckedDiff,
        Err(reason) => {
            tracing::warn!(
                computer_id = %id,
                reason,
                "diff snapshot not usable, writing all guest memory"
            );
            for path in [vmstate_path, mem_path] {
                match tokio::fs::remove_file(path).await {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("failed to delete unchecked snapshot: {error}"));
                    }
                    _ => {}
                }
            }
            create_snapshot(api, SnapshotType::Full, vmstate_path, mem_path).await?;
            SnapshotMethod::Full
        }
    };
    set_file_mode(vmstate_path, SNAPSHOT_MODE)?;
    set_file_mode(mem_path, SNAPSHOT_MODE)?;
    Ok(method)
}

async fn create_snapshot(
    api: &FirecrackerApi,
    snapshot_type: SnapshotType,
    vmstate_path: &Path,
    mem_path: &Path,
) -> Result<(), String> {
    api.create_snapshot(&SnapshotCreate {
        snapshot_type: Some(snapshot_type),
        snapshot_path: vmstate_path.to_string_lossy().into_owned(),
        mem_file_path: mem_path.to_string_lossy().into_owned(),
    })
    .await
    .map_err(|error| error.to_string())
}

/// Writes a diff snapshot and succeeds only when it holds every page the guest needs.
async fn write_checked_diff(
    id: ComputerId,
    api: &FirecrackerApi,
    memory: GuestMemory,
    vmstate_path: &Path,
    mem_path: &Path,
) -> Result<(), String> {
    let before = memory.clone();
    let read_back = blocking(move || before.read_back()).await?;
    create_snapshot(api, SnapshotType::Diff, vmstate_path, mem_path).await?;
    let mem_path = mem_path.to_path_buf();
    let (first, last) = blocking(move || {
        let first = memory.check(&mem_path)?;
        if first.missing_previous.is_empty() || !first.lacks_only_previous() {
            return Ok((first.clone(), first));
        }
        memory.copy_from_previous(&mem_path, &first.missing_previous)?;
        let last = memory.check(&mem_path)?;
        Ok((first, last))
    })
    .await?;
    tracing::info!(
        computer_id = %id,
        swapped = read_back.swapped,
        swap_readable = read_back.readable,
        missing_swapped = first.missing_swapped,
        missing_present = first.missing_present,
        missing_previous = first.missing_previous.len(),
        unexpected = first.unexpected,
        complete = last.is_complete(),
        "checked diff snapshot"
    );
    if last.is_complete() {
        Ok(())
    } else {
        Err("the diff snapshot lacks guest memory".to_owned())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, GuestMemoryError> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

async fn remove_snapshot_file(path: &Path, id: ComputerId) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            computer_id = %id,
            path = %path.display(),
            error = %error,
            "failed to remove snapshot file"
        ),
    }
}

async fn delete_snapshot_files(
    dir: &Path,
    id: ComputerId,
    snapshot: Option<&RecordedSnapshot>,
    mapped_mem_file: Option<&str>,
) {
    let mut names = Vec::new();
    if let Some(snapshot) = snapshot {
        names.push(snapshot.vmstate_file.clone());
        names.push(record::consumed_vmstate_name(&snapshot.vmstate_file));
        names.push(snapshot.mem_file.clone());
    }
    if let Some(mapped) = mapped_mem_file
        && !names.iter().any(|name| name == mapped)
    {
        names.push(mapped.to_owned());
    }
    for name in names {
        remove_snapshot_file(&dir.join(name), id).await;
    }
}

async fn wait_api_ready(process: &VmProcess, api: &FirecrackerApi) -> Result<String, StartFailure> {
    let deadline = Instant::now() + API_WAIT;
    loop {
        match api.instance_info().await {
            Ok(info) => return Ok(info.vmm_version),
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
    }
}

async fn wait_guest_hello(process: &VmProcess, vsock_sock: &Path) -> Result<(), StartFailure> {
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
            Ok(Ok(())) => return Ok(()),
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use sf_core::compute::{
        Arch, BackendCapabilities, BootSource as CoreBootSource, EgressPolicy, IsolationLevel,
        Resources, Retention,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let counter = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sf-firecracker-{label}-{}-{counter}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_spec() -> ComputerSpec {
        ComputerSpec {
            boot: CoreBootSource::Oci {
                reference: "local".to_owned(),
                digest: "sha256:0".to_owned(),
            },
            resources: Resources {
                vcpus: 1,
                memory_mib: 256,
                disk_gib: 2,
            },
            retention: Retention::Ephemeral { ttl_secs: 60 },
            egress: EgressPolicy::default(),
            env: std::collections::BTreeMap::new(),
            min_isolation: IsolationLevel::MicroVm,
            arch: Some(Arch::X86_64),
            node_selector: std::collections::BTreeMap::new(),
        }
    }

    fn write_version_script(path: &Path, version: &str) {
        std::fs::write(
            path,
            format!("#!/bin/sh\necho \"Firecracker v{version}\"\n"),
        )
        .expect("write version script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("make script executable");
    }

    fn write_suspended_setup(
        root: &Path,
        version: &str,
        recorded_digest: String,
    ) -> (FirecrackerConfig, ComputerId, PathBuf) {
        let firecracker_bin = root.join("firecracker");
        write_version_script(&firecracker_bin, version);
        let kernel = root.join("vmlinux");
        let rootfs = root.join("rootfs.ext4");
        let agent = root.join("agent.ext4");
        std::fs::write(&kernel, b"kernel").expect("write kernel");
        std::fs::write(&rootfs, b"rootfs").expect("write rootfs");
        std::fs::write(&agent, b"abc").expect("write agent image");
        let state_dir = root.join("state");
        let id = ComputerId::new();
        let computer_dir = state_dir.join(id.to_string());
        std::fs::create_dir_all(&computer_dir).expect("create computer dir");
        std::fs::write(computer_dir.join("snap-1.vmstate"), b"state").expect("write vmstate");
        std::fs::write(computer_dir.join("snap-1.mem"), b"memory").expect("write memory");
        let record = ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: test_spec(),
            resolved_digest: None,
            agent_image_digest: Some(recorded_digest),
            firecracker_bin: firecracker_bin.to_string_lossy().into_owned(),
            firecracker_version: Some(version.to_owned()),
            pid: None,
            pid_start_ticks: None,
            host_boot_id: Some(record::read_host_boot_id().expect("read host boot id")),
            snapshot: Some(RecordedSnapshot {
                vmstate_file: "snap-1.vmstate".to_owned(),
                mem_file: "snap-1.mem".to_owned(),
            }),
            mapped_mem_file: None,
            state: RecordedState::Suspended,
        };
        record::write_record(&computer_dir, &record).expect("write record");
        let config = FirecrackerConfig {
            firecracker_bin,
            kernel_path: kernel,
            rootfs_path: rootfs,
            agent_image_path: Some(agent),
            state_dir,
            resize2fs_bin: None,
            e2fsck_bin: None,
            free_page_reporting: true,
        };
        (config, id, computer_dir)
    }

    fn abc_digest() -> String {
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned()
    }

    #[tokio::test]
    async fn digest_mismatch_gives_incompatible_snapshot_and_stays_suspended() {
        let root = TempDir::new("digest-mismatch");
        let (config, id, dir) = write_suspended_setup(&root.path, "1.18.0", "0".repeat(64));
        let backend = FirecrackerBackend::new(config).expect("create backend");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let error = backend.start(id).await.expect_err("digest mismatch");
        assert!(
            matches!(error, BackendError::IncompatibleSnapshot(_)),
            "expected incompatible snapshot, got {error:?}"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let RecordLookup::Valid(record) = record::read_record(&dir) else {
            panic!("record should remain readable");
        };
        assert_eq!(record.state, RecordedState::Suspended);
        assert_eq!(record.mapped_mem_file, None);
    }

    #[tokio::test]
    async fn version_mismatch_gives_incompatible_snapshot_and_stays_suspended() {
        let root = TempDir::new("version-mismatch");
        let (config, id, dir) = write_suspended_setup(&root.path, "1.18.0", abc_digest());
        let RecordLookup::Valid(mut record) = record::read_record(&dir) else {
            panic!("record should be valid");
        };
        record.firecracker_version = Some("1.17.0".to_owned());
        record::write_record(&dir, &record).expect("write old version");
        write_version_script(&config.firecracker_bin, "1.18.0");
        let backend = FirecrackerBackend::new(config).expect("create backend");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let error = backend.start(id).await.expect_err("version mismatch");
        assert!(
            matches!(error, BackendError::IncompatibleSnapshot(_)),
            "expected incompatible snapshot, got {error:?}"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        let RecordLookup::Valid(record) = record::read_record(&dir) else {
            panic!("record should remain readable");
        };
        assert_eq!(record.state, RecordedState::Suspended);
        assert_eq!(record.firecracker_version.as_deref(), Some("1.17.0"));
    }

    #[tokio::test]
    async fn old_record_without_agent_digest_refuses_suspend() {
        let root = TempDir::new("old-record");
        let firecracker_bin = root.path.join("firecracker");
        write_version_script(&firecracker_bin, "1.18.0");
        let kernel = root.path.join("vmlinux");
        let rootfs = root.path.join("rootfs.ext4");
        std::fs::write(&kernel, b"kernel").expect("write kernel");
        std::fs::write(&rootfs, b"rootfs").expect("write rootfs");
        let config = FirecrackerConfig {
            firecracker_bin,
            kernel_path: kernel,
            rootfs_path: rootfs,
            agent_image_path: None,
            state_dir: root.path.join("state"),
            resize2fs_bin: None,
            e2fsck_bin: None,
            free_page_reporting: true,
        };
        let backend = FirecrackerBackend::new(config).expect("create backend");
        assert!(backend.capabilities().memory_snapshot);
        let id = ComputerId::new();
        {
            let mut state = backend.lock();
            state.computers.insert(
                id,
                ComputerEntry {
                    state: ComputerState::Running,
                    spec: test_spec(),
                    process: None,
                    listeners: Vec::new(),
                    resolved_digest: None,
                    agent_image_digest: None,
                    firecracker_version: Some("1.18.0".to_owned()),
                    snapshot: None,
                    mapped_mem_file: None,
                    watcher: None,
                },
            );
        }
        let error = backend
            .stop(id, StopMode::Suspend)
            .await
            .expect_err("old record cannot suspend");
        assert!(
            matches!(error, BackendError::InvalidState(_)),
            "expected invalid state, got {error:?}"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        let capabilities: &BackendCapabilities = backend.capabilities();
        assert!(capabilities.memory_snapshot);
    }

    #[tokio::test]
    async fn suspended_bytes_reports_allocated_current_memory_file() {
        let root = TempDir::new("suspended-bytes");
        let (config, id, dir) = write_suspended_setup(&root.path, "1.18.0", abc_digest());
        let backend = FirecrackerBackend::new(config).expect("create backend");
        let expected = std::fs::metadata(dir.join("snap-1.mem"))
            .expect("memory file metadata")
            .blocks()
            * 512;
        assert_eq!(
            backend.suspended_bytes(id).await.expect("suspended bytes"),
            Some(expected)
        );
        {
            let mut state = backend.lock();
            let entry = state.computers.get_mut(&id).expect("computer entry");
            entry.state = ComputerState::Running;
            entry.snapshot = None;
            entry.mapped_mem_file = Some("snap-1.mem".to_owned());
        }
        assert_eq!(
            backend.suspended_bytes(id).await.expect("mapped bytes"),
            Some(expected)
        );
        std::fs::remove_file(dir.join("snap-1.mem")).expect("remove memory file");
        assert_eq!(
            backend.suspended_bytes(id).await.expect("missing file"),
            None
        );
    }

    #[test]
    fn boot_arguments_skip_the_keyboard_wait_but_keep_ctrl_alt_del() {
        for args in [BOOT_ARGS, OCI_BOOT_ARGS] {
            let args: Vec<&str> = args.split(' ').collect();
            assert!(args.contains(&"i8042.dumbkbd"), "{args:?}");
            assert!(!args.contains(&"i8042.nopnp"), "{args:?}");
        }
    }
}
