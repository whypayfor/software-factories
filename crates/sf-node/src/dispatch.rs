//! Dispatch of node commands to a compute backend.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sf_compute::{BackendError, ComputeBackend};
use sf_core::{
    compute::{BootSource, ComputerState, EgressPolicy, Resources, StopMode},
    ids::{ComputerId, SessionId},
};
use sf_proto::{
    guest::GuestRequest,
    node::{Capacity, Command, CommandOutcome, ComputerReport, ErrorCode, SecretUse},
};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{
    egress::{EgressPolicies, default_egress_policies},
    goal_files::{forget_computer_tokens, forget_session_token, remember_session_token},
    guest::{GuestConnections, GuestError},
    secrets::default_secret_store,
};

const MAX_CACHED_COMMANDS: usize = 1024;
const MIB_PER_GIB: u64 = 1024;
const MIB_BYTES: u64 = 1024 * 1024;
const DEFAULT_CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);

/// Reads the host CPU time consumed by a computer's process.
pub trait CpuTimeReader: Send + Sync {
    /// Returns total CPU time in milliseconds, or `None` when no host process can be read.
    fn cpu_millis(&self, computer_id: ComputerId) -> Option<u64>;

    /// Returns whether computers on this backend have a host process to sample.
    fn has_host_process(&self) -> bool {
        true
    }
}

/// A CPU time reader for backends that cannot report a host process id.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCpuTimeReader;

impl CpuTimeReader for NoCpuTimeReader {
    fn cpu_millis(&self, _computer_id: ComputerId) -> Option<u64> {
        None
    }

    fn has_host_process(&self) -> bool {
        false
    }
}

/// Configuration for the check that a computer's process is quiet before suspending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuspendConfig {
    /// How much background CPU sampling history is compared before suspending.
    pub busy_window: Duration,
    /// Maximum CPU time in milliseconds the process may use over the window.
    pub busy_cpu_millis: u64,
}

impl Default for SuspendConfig {
    fn default() -> Self {
        Self {
            busy_window: Duration::from_secs(60),
            busy_cpu_millis: 3000,
        }
    }
}

/// Executes commands against a compute backend, caching outcomes by command id.
pub struct Dispatcher {
    backend: Arc<dyn ComputeBackend>,
    guests: Arc<GuestConnections>,
    cache: Mutex<CommandCache>,
    computer_locks: Mutex<HashMap<ComputerId, Arc<tokio::sync::Mutex<()>>>>,
    sessions: Mutex<HashMap<SessionId, ComputerId>>,
    capacity: CapacityTracker,
    inventory_path: Option<PathBuf>,
    egress_policies: Arc<EgressPolicies>,
    final_secret_uses: Mutex<Vec<(ComputerId, Vec<SecretUse>)>>,
    boot_digests: Mutex<HashMap<ComputerId, String>>,
    suspend: SuspendConfig,
    cpu_time: Arc<dyn CpuTimeReader>,
    cpu_samples: Mutex<HashMap<ComputerId, CpuHistory>>,
}

struct CpuSample {
    at: Instant,
    cpu_millis: Option<u64>,
}

#[derive(Default)]
struct CpuHistory {
    samples: VecDeque<CpuSample>,
}

struct CommandCache {
    order: VecDeque<u64>,
    outcomes: HashMap<u64, CommandOutcome>,
}

struct CapacityTracker {
    vcpus_total: u32,
    memory_mib_total: u64,
    disk_gib_total: u64,
    held: Mutex<HashMap<ComputerId, HeldComputer>>,
}

struct HeldComputer {
    resources: Resources,
    env: BTreeMap<String, String>,
    egress: EgressPolicy,
    boot_digest: Option<String>,
    reserved: bool,
    memory_file: bool,
    memory_file_mib: Option<u64>,
    suspend_reserved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InventoryEntry {
    computer_id: ComputerId,
    resources: Resources,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    egress: EgressPolicy,
    #[serde(default)]
    boot_digest: Option<String>,
    #[serde(default = "default_reserved")]
    reserved: bool,
    #[serde(default)]
    memory_file: bool,
    #[serde(default)]
    memory_file_mib: Option<u64>,
}

fn default_reserved() -> bool {
    true
}

fn boot_digest_for_boot(boot: &BootSource) -> Option<String> {
    match boot {
        BootSource::Oci { digest, .. } if !digest.is_empty() => Some(digest.clone()),
        _ => None,
    }
}

fn inventory_temp_path(path: &Path) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(".tmp");
    PathBuf::from(raw)
}

impl CapacityTracker {
    fn new(capacity: Capacity) -> Self {
        Self {
            vcpus_total: capacity.vcpus_total,
            memory_mib_total: capacity.memory_mib_total,
            disk_gib_total: capacity.disk_gib_total,
            held: Mutex::new(HashMap::new()),
        }
    }

    fn reserve(
        &self,
        id: ComputerId,
        resources: Resources,
        env: BTreeMap<String, String>,
        egress: EgressPolicy,
        boot_digest: Option<String>,
    ) -> bool {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        if held.contains_key(&id) {
            return false;
        }
        held.insert(
            id,
            HeldComputer {
                resources,
                env,
                egress,
                boot_digest,
                reserved: true,
                memory_file: false,
                memory_file_mib: None,
                suspend_reserved: false,
            },
        );
        true
    }

    fn release(&self, id: ComputerId) {
        self.held
            .lock()
            .expect("capacity mutex poisoned")
            .remove(&id);
    }

    fn mark_suspended(&self, id: ComputerId, bytes: Option<u64>) {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        if let Some(computer) = held.get_mut(&id) {
            computer.reserved = false;
            computer.memory_file = true;
            computer.memory_file_mib = bytes.map(bytes_to_mib);
            computer.suspend_reserved = false;
        }
    }

    fn cancel_suspend(&self, id: ComputerId) {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        if let Some(computer) = held.get_mut(&id) {
            computer.suspend_reserved = false;
        }
    }

    fn set_memory_file(&self, id: ComputerId, counted: bool) -> bool {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        let Some(computer) = held.get_mut(&id) else {
            return false;
        };
        let changed = computer.memory_file != counted
            || (!counted && (computer.memory_file_mib.is_some() || computer.suspend_reserved));
        computer.memory_file = counted;
        if !counted {
            computer.memory_file_mib = None;
            computer.suspend_reserved = false;
        }
        changed
    }

    fn set_reserved(&self, id: ComputerId, reserved: bool) {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        if let Some(computer) = held.get_mut(&id) {
            computer.reserved = reserved;
        }
    }

    fn reserve_for_start(&self, id: ComputerId) -> StartReservation {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        let Some(computer) = held.get(&id) else {
            return StartReservation::NotNeeded;
        };
        if computer.reserved {
            return StartReservation::AlreadyReserved;
        }
        let resources = computer.resources;
        let vcpus_used = held
            .values()
            .filter(|computer| computer.reserved)
            .fold(0_u32, |total, computer| {
                total.saturating_add(u32::from(computer.resources.vcpus))
            });
        let memory_used = held
            .values()
            .filter(|computer| computer.reserved)
            .fold(0_u64, |total, computer| {
                total.saturating_add(u64::from(computer.resources.memory_mib))
            });
        if vcpus_used.saturating_add(u32::from(resources.vcpus)) > self.vcpus_total
            || memory_used.saturating_add(u64::from(resources.memory_mib)) > self.memory_mib_total
        {
            return StartReservation::Full;
        }
        if let Some(computer) = held.get_mut(&id) {
            computer.reserved = true;
        }
        StartReservation::Reserved
    }

    fn reserve_suspend(&self, id: ComputerId) -> Option<SuspendReservation<'_>> {
        let mut held = self.held.lock().expect("capacity mutex poisoned");
        let Some(computer) = held.get(&id) else {
            return Some(SuspendReservation {
                capacity: self,
                id,
                active: false,
            });
        };
        let used_mib = held.values().fold(0_u64, |total, computer| {
            total.saturating_add(disk_mib_for(computer))
        });
        let total_mib = self.disk_gib_total.saturating_mul(MIB_PER_GIB);
        if total_mib.saturating_sub(used_mib) < u64::from(computer.resources.memory_mib) {
            return None;
        }
        if let Some(computer) = held.get_mut(&id) {
            computer.suspend_reserved = true;
        }
        drop(held);
        Some(SuspendReservation {
            capacity: self,
            id,
            active: true,
        })
    }

    fn snapshot(&self) -> Capacity {
        let held = self.held.lock().expect("capacity mutex poisoned");
        let mut vcpus_used = 0_u32;
        let mut memory_mib_used = 0_u64;
        let mut disk_mib_used = 0_u64;
        for computer in held.values() {
            let resources = computer.resources;
            if computer.reserved {
                vcpus_used = vcpus_used.saturating_add(u32::from(resources.vcpus));
                memory_mib_used = memory_mib_used.saturating_add(u64::from(resources.memory_mib));
            }
            disk_mib_used = disk_mib_used.saturating_add(disk_mib_for(computer));
        }
        let disk_gib_free = self
            .disk_gib_total
            .saturating_mul(MIB_PER_GIB)
            .saturating_sub(disk_mib_used)
            / MIB_PER_GIB;
        Capacity {
            vcpus_total: self.vcpus_total,
            vcpus_free: self.vcpus_total.saturating_sub(vcpus_used),
            memory_mib_total: self.memory_mib_total,
            memory_mib_free: self.memory_mib_total.saturating_sub(memory_mib_used),
            disk_gib_total: self.disk_gib_total,
            disk_gib_free,
        }
    }
}

enum StartReservation {
    NotNeeded,
    AlreadyReserved,
    Reserved,
    Full,
}

struct SuspendReservation<'a> {
    capacity: &'a CapacityTracker,
    id: ComputerId,
    active: bool,
}

impl SuspendReservation<'_> {
    fn commit(mut self, bytes: Option<u64>) {
        self.capacity.mark_suspended(self.id, bytes);
        self.active = false;
    }
}

impl Drop for SuspendReservation<'_> {
    fn drop(&mut self) {
        if self.active {
            self.capacity.cancel_suspend(self.id);
        }
    }
}

fn bytes_to_mib(bytes: u64) -> u64 {
    bytes.div_ceil(MIB_BYTES)
}

fn state_keeps_memory_file(state: &ComputerState) -> bool {
    matches!(
        state,
        ComputerState::Running | ComputerState::Paused | ComputerState::Suspended
    )
}

fn disk_mib_for(computer: &HeldComputer) -> u64 {
    let mut disk_mib = u64::from(computer.resources.disk_gib).saturating_mul(MIB_PER_GIB);
    if computer.memory_file {
        let memory_mib = computer
            .memory_file_mib
            .unwrap_or(u64::from(computer.resources.memory_mib));
        disk_mib = disk_mib.saturating_add(memory_mib);
    }
    if computer.suspend_reserved {
        disk_mib = disk_mib.saturating_add(u64::from(computer.resources.memory_mib));
    }
    disk_mib
}

fn cpu_sample_interval(busy_window: Duration) -> Duration {
    if busy_window.is_zero() {
        DEFAULT_CPU_SAMPLE_INTERVAL
    } else if busy_window < DEFAULT_CPU_SAMPLE_INTERVAL {
        busy_window
    } else {
        DEFAULT_CPU_SAMPLE_INTERVAL
    }
}

fn load_inventory(capacity: &CapacityTracker, path: &Path) -> Vec<InventoryEntry> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to read saved computer inventory"
            );
            return Vec::new();
        }
    };
    let entries: Vec<InventoryEntry> = match serde_json::from_slice(&bytes) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to parse saved computer inventory"
            );
            return Vec::new();
        }
    };
    let mut held = capacity.held.lock().expect("capacity mutex poisoned");
    for entry in &entries {
        held.insert(
            entry.computer_id,
            HeldComputer {
                resources: entry.resources,
                env: entry.env.clone(),
                egress: entry.egress.clone(),
                boot_digest: entry.boot_digest.clone(),
                reserved: entry.reserved,
                memory_file: entry.memory_file,
                memory_file_mib: if entry.memory_file {
                    entry.memory_file_mib
                } else {
                    None
                },
                suspend_reserved: false,
            },
        );
    }
    entries
}

impl Dispatcher {
    /// Creates a dispatcher backed by `backend` and `guests`.
    pub fn new(backend: Arc<dyn ComputeBackend>, guests: Arc<GuestConnections>) -> Self {
        Self::with_capacity(
            backend,
            guests,
            Capacity {
                vcpus_total: 0,
                vcpus_free: 0,
                memory_mib_total: 0,
                memory_mib_free: 0,
                disk_gib_total: 0,
                disk_gib_free: 0,
            },
        )
    }

    /// Creates a dispatcher that advertises `capacity` to the control plane.
    pub fn with_capacity(
        backend: Arc<dyn ComputeBackend>,
        guests: Arc<GuestConnections>,
        capacity: Capacity,
    ) -> Self {
        Self::with_capacity_and_inventory(backend, guests, capacity, None)
    }

    /// Creates a dispatcher that also remembers held computers in `inventory_path`.
    pub(crate) fn with_capacity_and_inventory(
        backend: Arc<dyn ComputeBackend>,
        guests: Arc<GuestConnections>,
        capacity: Capacity,
        inventory_path: Option<PathBuf>,
    ) -> Self {
        Self::with_capacity_inventory_and_suspend(
            backend,
            guests,
            capacity,
            inventory_path,
            SuspendConfig::default(),
            Arc::new(NoCpuTimeReader),
        )
    }

    /// Creates a dispatcher with suspend checks configured.
    pub(crate) fn with_capacity_inventory_and_suspend(
        backend: Arc<dyn ComputeBackend>,
        guests: Arc<GuestConnections>,
        capacity: Capacity,
        inventory_path: Option<PathBuf>,
        suspend: SuspendConfig,
        cpu_time: Arc<dyn CpuTimeReader>,
    ) -> Self {
        let capacity = CapacityTracker::new(capacity);
        let egress_policies = default_egress_policies();
        let boot_digests = Mutex::new(HashMap::new());
        if let Some(path) = &inventory_path {
            for entry in load_inventory(&capacity, path) {
                egress_policies.insert(entry.computer_id, entry.egress.clone());
                if let Some(digest) = &entry.boot_digest {
                    boot_digests
                        .lock()
                        .expect("boot digests mutex poisoned")
                        .insert(entry.computer_id, digest.clone());
                }
                guests.set_environment(entry.computer_id, entry.env);
            }
        }
        Self {
            backend,
            guests,
            cache: Mutex::new(CommandCache {
                order: VecDeque::new(),
                outcomes: HashMap::new(),
            }),
            computer_locks: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            capacity,
            inventory_path,
            egress_policies,
            final_secret_uses: Mutex::new(Vec::new()),
            boot_digests,
            suspend,
            cpu_time,
            cpu_samples: Mutex::new(HashMap::new()),
        }
    }

    /// Returns whether the node currently holds `computer_id`.
    pub(crate) fn holds(&self, computer_id: ComputerId) -> bool {
        self.capacity
            .held
            .lock()
            .expect("capacity mutex poisoned")
            .contains_key(&computer_id)
    }

    /// Takes the final secret uses recorded for computers that went away.
    pub(crate) fn take_final_secret_uses(&self) -> Vec<(ComputerId, Vec<SecretUse>)> {
        let mut pending = self
            .final_secret_uses
            .lock()
            .expect("final secret uses mutex poisoned");
        std::mem::take(&mut *pending)
    }

    fn remove_computer_state(&self, computer_id: ComputerId) {
        self.egress_policies.remove(computer_id);
        forget_computer_tokens(computer_id);
        self.drop_computer_secrets(computer_id);
        self.clear_cpu_samples(computer_id);
    }

    fn clear_cpu_samples(&self, computer_id: ComputerId) {
        self.cpu_samples
            .lock()
            .expect("cpu samples mutex poisoned")
            .remove(&computer_id);
    }

    /// Samples the CPU time of every running computer once.
    pub(crate) async fn sample_cpu_once(&self) {
        if self.suspend.busy_window.is_zero() || !self.cpu_time.has_host_process() {
            return;
        }
        let ids: Vec<ComputerId> = {
            let held = self.capacity.held.lock().expect("capacity mutex poisoned");
            held.keys().copied().collect()
        };
        let mut memory_cleared = false;
        for computer_id in ids {
            let state = self.backend.state(computer_id).await;
            match &state {
                Ok(ComputerState::Running) => {}
                Ok(observed) => {
                    self.clear_cpu_samples(computer_id);
                    if !state_keeps_memory_file(observed)
                        && self.capacity.set_memory_file(computer_id, false)
                    {
                        memory_cleared = true;
                    }
                    continue;
                }
                Err(_) => {
                    self.clear_cpu_samples(computer_id);
                    continue;
                }
            }
            let reading = self.cpu_time.cpu_millis(computer_id);
            let now = Instant::now();
            let still_held = self
                .capacity
                .held
                .lock()
                .expect("capacity mutex poisoned")
                .contains_key(&computer_id);
            if !still_held {
                self.clear_cpu_samples(computer_id);
                continue;
            }
            let mut histories = self.cpu_samples.lock().expect("cpu samples mutex poisoned");
            let history = histories.entry(computer_id).or_default();
            history.samples.push_back(CpuSample {
                at: now,
                cpu_millis: reading,
            });
            let window = self.suspend.busy_window;
            while history.samples.len() >= 2
                && now.saturating_duration_since(history.samples[1].at) >= window
            {
                history.samples.pop_front();
            }
        }
        if memory_cleared {
            self.persist_inventory();
        }
    }

    /// Samples running computers on the node until `shutdown` is cancelled.
    pub(crate) async fn run_cpu_sampler(self: Arc<Self>, shutdown: CancellationToken) {
        if self.suspend.busy_window.is_zero() || !self.cpu_time.has_host_process() {
            return;
        }
        let interval = cpu_sample_interval(self.suspend.busy_window);
        let mut ticker = tokio::time::interval_at(Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        self.sample_cpu_once().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => self.sample_cpu_once().await,
            }
        }
    }

    fn drop_computer_secrets(&self, computer_id: ComputerId) {
        let uses = default_secret_store().remove(computer_id);
        if !uses.is_empty() {
            self.final_secret_uses
                .lock()
                .expect("final secret uses mutex poisoned")
                .push((computer_id, uses));
        }
    }

    /// Returns the current capacity with free values reduced by held computers.
    pub fn capacity(&self) -> Capacity {
        self.capacity.snapshot()
    }

    /// Returns every computer this node still holds, with its current backend state.
    pub async fn computer_reports(&self) -> Vec<ComputerReport> {
        let mut ids: Vec<ComputerId> = {
            let held = self.capacity.held.lock().expect("capacity mutex poisoned");
            held.keys().copied().collect()
        };
        ids.sort();
        let mut reports = Vec::with_capacity(ids.len());
        let mut stale = Vec::new();
        let mut memory_cleared = false;
        for computer_id in ids {
            match self.backend.state(computer_id).await {
                Ok(state) => {
                    if !state_keeps_memory_file(&state)
                        && self.capacity.set_memory_file(computer_id, false)
                    {
                        memory_cleared = true;
                    }
                    reports.push(ComputerReport { computer_id, state });
                }
                Err(BackendError::NotFound) => stale.push(computer_id),
                Err(error) => tracing::warn!(
                    computer_id = %computer_id,
                    error = %error,
                    "failed to read computer state for inventory"
                ),
            }
        }
        if !stale.is_empty() {
            for computer_id in stale {
                self.capacity.release(computer_id);
                self.guests.remove_environment(computer_id);
                self.remove_computer_state(computer_id);
            }
            memory_cleared = true;
        }
        if memory_cleared {
            self.persist_inventory();
        }
        reports
    }

    /// Writes the current computer inventory to disk.
    pub(crate) fn flush_inventory(&self) {
        self.persist_inventory();
    }

    fn persist_inventory(&self) {
        use std::io::Write as _;

        let Some(path) = &self.inventory_path else {
            return;
        };
        let held = self.capacity.held.lock().expect("capacity mutex poisoned");
        let mut entries: Vec<InventoryEntry> = held
            .iter()
            .map(|(id, computer)| InventoryEntry {
                computer_id: *id,
                resources: computer.resources,
                env: computer.env.clone(),
                egress: computer.egress.clone(),
                boot_digest: computer.boot_digest.clone(),
                reserved: computer.reserved,
                memory_file: computer.memory_file,
                memory_file_mib: if computer.memory_file {
                    computer.memory_file_mib
                } else {
                    None
                },
            })
            .collect();
        entries.sort_by_key(|entry| entry.computer_id);
        let bytes = match serde_json::to_vec(&entries) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(error = %error, "failed to encode computer inventory");
                return;
            }
        };
        let tmp = inventory_temp_path(path);
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)?;
            if let Some(parent) = path.parent()
                && let Ok(dir) = std::fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to save computer inventory"
            );
        }
    }

    /// Sends an events acknowledgement to the session's computer.
    pub async fn events_ack(
        &self,
        session_id: SessionId,
        local_seq: u64,
    ) -> Result<(), GuestError> {
        let Some(computer_id) = self.session_computer(session_id) else {
            tracing::debug!(session_id = %session_id, "events ack for unknown session");
            return Ok(());
        };
        self.guests
            .send_request(
                computer_id,
                GuestRequest::EventsAck {
                    session_id,
                    local_seq,
                },
            )
            .await
    }

    pub(crate) fn session_computer(&self, session_id: SessionId) -> Option<ComputerId> {
        self.sessions
            .lock()
            .expect("session map mutex poisoned")
            .get(&session_id)
            .copied()
    }

    /// Returns the OCI boot digest reported for `computer_id`, when one was requested.
    pub(crate) fn boot_digest(&self, computer_id: ComputerId) -> Option<String> {
        self.boot_digests
            .lock()
            .expect("boot digests mutex poisoned")
            .get(&computer_id)
            .cloned()
    }

    fn remember_session(&self, session_id: SessionId, computer_id: ComputerId) {
        self.sessions
            .lock()
            .expect("session map mutex poisoned")
            .insert(session_id, computer_id);
    }

    fn forget_session(&self, session_id: SessionId) {
        self.sessions
            .lock()
            .expect("session map mutex poisoned")
            .remove(&session_id);
    }

    /// Handles one command, returning the cached outcome when `command_id` repeats.
    ///
    /// Commands for one computer run one at a time. A retry of a command that is
    /// still running waits here, then finds the cached outcome.
    pub async fn handle(&self, command_id: u64, command: Command) -> CommandOutcome {
        let lock = command_computer_id(&command).map(|id| self.computer_lock(id));
        let _guard = match &lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Some(outcome) = self.cached_outcome(command_id) {
            return outcome;
        }
        let destroyed = match &command {
            Command::DestroyComputer { computer_id } => Some(*computer_id),
            _ => None,
        };
        let outcome = self.execute(command).await;
        if let Some(computer_id) = destroyed {
            self.forget_computer_lock(computer_id);
        }
        self.remember_outcome(command_id, outcome.clone());
        outcome
    }

    fn computer_lock(&self, id: ComputerId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .computer_locks
            .lock()
            .expect("computer locks mutex poisoned");
        Arc::clone(locks.entry(id).or_default())
    }

    fn forget_computer_lock(&self, id: ComputerId) {
        self.computer_locks
            .lock()
            .expect("computer locks mutex poisoned")
            .remove(&id);
    }

    fn cached_outcome(&self, command_id: u64) -> Option<CommandOutcome> {
        let cache = self.cache.lock().expect("command cache mutex poisoned");
        cache.outcomes.get(&command_id).cloned()
    }

    fn remember_outcome(&self, command_id: u64, outcome: CommandOutcome) {
        let mut cache = self.cache.lock().expect("command cache mutex poisoned");
        if cache.outcomes.contains_key(&command_id) {
            return;
        }
        cache.order.push_back(command_id);
        cache.outcomes.insert(command_id, outcome);
        while cache.order.len() > MAX_CACHED_COMMANDS {
            if let Some(oldest) = cache.order.pop_front() {
                cache.outcomes.remove(&oldest);
            }
        }
    }

    async fn execute(&self, command: Command) -> CommandOutcome {
        match command {
            Command::CreateComputer { computer_id, spec } => {
                let env = spec.env.clone();
                let boot_digest = boot_digest_for_boot(&spec.boot);
                let egress = spec.egress.clone();
                let reserved = self.capacity.reserve(
                    computer_id,
                    spec.resources,
                    env.clone(),
                    egress.clone(),
                    boot_digest.clone(),
                );
                if reserved {
                    self.persist_inventory();
                }
                if let Err(error) = self.backend.create(computer_id, spec).await {
                    if reserved {
                        self.capacity.release(computer_id);
                        self.guests.remove_environment(computer_id);
                        self.remove_computer_state(computer_id);
                        self.persist_inventory();
                    }
                    return error_outcome(error);
                }
                match self.backend.start(computer_id).await {
                    Ok(()) => {
                        self.clear_cpu_samples(computer_id);
                        self.egress_policies.insert(computer_id, egress);
                        if let Some(digest) = boot_digest {
                            self.boot_digests
                                .lock()
                                .expect("boot digests mutex poisoned")
                                .insert(computer_id, digest);
                        }
                        if reserved {
                            self.guests.set_environment(computer_id, env);
                        }
                        if let Err(error) = self.guests.ensure_ca(computer_id).await {
                            tracing::warn!(
                                computer_id = %computer_id,
                                error = %error,
                                "failed to write node certificate authority into guest"
                            );
                        }
                        CommandOutcome::Ok
                    }
                    Err(error) => {
                        match self.backend.destroy(computer_id).await {
                            Ok(()) => {
                                if reserved {
                                    self.capacity.release(computer_id);
                                    self.guests.remove_environment(computer_id);
                                    self.persist_inventory();
                                }
                                self.remove_computer_state(computer_id);
                            }
                            Err(cleanup_error) => {
                                tracing::warn!(
                                    computer_id = %computer_id,
                                    error = %cleanup_error,
                                    "failed to destroy computer after start failure"
                                );
                            }
                        }
                        error_outcome(error)
                    }
                }
            }
            Command::StartComputer { computer_id } => {
                let previous_state = self.backend.state(computer_id).await.ok();
                if let Some(state) = &previous_state
                    && !state_keeps_memory_file(state)
                    && self.capacity.set_memory_file(computer_id, false)
                {
                    self.persist_inventory();
                }
                let reservation = self.capacity.reserve_for_start(computer_id);
                if matches!(reservation, StartReservation::Full) {
                    return CommandOutcome::Error {
                        code: ErrorCode::NoCapacity,
                        message: "node is out of capacity".to_owned(),
                    };
                }
                let outcome = unit_outcome(self.backend.start(computer_id).await);
                if matches!(outcome, CommandOutcome::Ok) {
                    self.clear_cpu_samples(computer_id);
                    if matches!(previous_state, Some(ComputerState::Suspended)) {
                        self.capacity.set_memory_file(computer_id, true);
                    }
                    self.persist_inventory();
                    if let Err(error) = self.guests.ensure_ca(computer_id).await {
                        tracing::warn!(
                            computer_id = %computer_id,
                            error = %error,
                            "failed to write node certificate authority into guest"
                        );
                    }
                } else if matches!(reservation, StartReservation::Reserved) {
                    self.capacity.set_reserved(computer_id, false);
                }
                outcome
            }
            Command::StopComputer { computer_id, mode } => {
                let reservation = if mode == StopMode::Suspend {
                    match self.check_can_suspend(computer_id).await {
                        Ok(reservation) => reservation,
                        Err(outcome) => return outcome,
                    }
                } else {
                    None
                };
                let outcome = unit_outcome(self.backend.stop(computer_id, mode).await);
                if matches!(outcome, CommandOutcome::Ok) {
                    self.clear_cpu_samples(computer_id);
                    match mode {
                        StopMode::Suspend => {
                            let bytes = match self.backend.suspended_bytes(computer_id).await {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    tracing::warn!(
                                        computer_id = %computer_id,
                                        error = %error,
                                        "failed to read suspended memory file size; charging full memory"
                                    );
                                    None
                                }
                            };
                            if let Some(reservation) = reservation {
                                reservation.commit(bytes);
                            } else {
                                self.capacity.mark_suspended(computer_id, bytes);
                            }
                            self.drop_computer_secrets(computer_id);
                            self.persist_inventory();
                        }
                        StopMode::Pause => {}
                        StopMode::Shutdown | StopMode::Kill => {
                            let _ = self.capacity.set_memory_file(computer_id, false);
                            forget_computer_tokens(computer_id);
                            self.persist_inventory();
                        }
                    }
                    self.guests.close(computer_id).await;
                }
                outcome
            }
            Command::DestroyComputer { computer_id } => {
                let outcome = unit_outcome(self.backend.destroy(computer_id).await);
                if matches!(outcome, CommandOutcome::Ok) {
                    self.capacity.release(computer_id);
                    self.guests.remove_environment(computer_id);
                    self.boot_digests
                        .lock()
                        .expect("boot digests mutex poisoned")
                        .remove(&computer_id);
                    self.persist_inventory();
                    self.remove_computer_state(computer_id);
                    self.guests.close(computer_id).await;
                }
                outcome
            }
            Command::SnapshotComputer {
                computer_id,
                snapshot_id,
                include_memory,
            } => match self
                .backend
                .snapshot(computer_id, snapshot_id, include_memory)
                .await
            {
                Ok(info) => CommandOutcome::Snapshot(info),
                Err(error) => error_outcome(error),
            },
            Command::MountGoalFiles { computer_id } => {
                match self.guests.mount_goal_files(computer_id, "/goal").await {
                    Ok(()) => CommandOutcome::Ok,
                    Err(error) => guest_error_outcome(error),
                }
            }
            Command::StartSession {
                computer_id,
                session_id,
                agent,
                model,
                gateway_url,
                gateway_token,
                goal_file_token,
                gateway_api,
                cwd,
                instructions,
                goal_tools,
                memory_tools,
                resume,
                next_local_seq,
            } => {
                let request = GuestRequest::SessionStart {
                    session_id,
                    agent,
                    model,
                    gateway_url,
                    gateway_token,
                    goal_file_token: goal_file_token.clone(),
                    gateway_api,
                    cwd,
                    instructions,
                    goal_tools,
                    memory_tools,
                    resume,
                    next_local_seq,
                };
                self.remember_session(session_id, computer_id);
                if let Some(token) = goal_file_token.filter(|token| !token.is_empty()) {
                    remember_session_token(computer_id, session_id, token);
                } else {
                    forget_session_token(computer_id, session_id);
                }
                match self.guests.send_request(computer_id, request).await {
                    Ok(()) => CommandOutcome::Ok,
                    Err(error) => {
                        self.forget_session(session_id);
                        forget_session_token(computer_id, session_id);
                        guest_error_outcome(error)
                    }
                }
            }
            Command::AttachSession {
                computer_id,
                session_id,
                goal_file_token,
            } => {
                self.remember_session(session_id, computer_id);
                if let Some(token) = goal_file_token.filter(|token| !token.is_empty()) {
                    remember_session_token(computer_id, session_id, token);
                }
                match self.guests.attach_session(computer_id, session_id).await {
                    Ok(Ok(())) => CommandOutcome::Ok,
                    Ok(Err(message)) => {
                        let code = match message.as_str() {
                            "session is not running" => ErrorCode::NotFound,
                            "session is already starting" => ErrorCode::InvalidState,
                            _ => ErrorCode::Internal,
                        };
                        CommandOutcome::Error { code, message }
                    }
                    Err(error) => guest_error_outcome(error),
                }
            }
            Command::Prompt {
                session_id,
                run_id,
                text,
            } => {
                self.send_session_request(
                    session_id,
                    GuestRequest::SessionPrompt {
                        session_id,
                        run_id,
                        text,
                    },
                )
                .await
            }
            Command::CancelRun { session_id } => {
                self.send_session_request(session_id, GuestRequest::SessionCancel { session_id })
                    .await
            }
            Command::RespondApproval {
                session_id,
                approval_id,
                allowed,
            } => {
                self.send_session_request(
                    session_id,
                    GuestRequest::ApprovalRespond {
                        session_id,
                        approval_id,
                        allowed,
                    },
                )
                .await
            }
        }
    }

    async fn check_can_suspend(
        &self,
        computer_id: ComputerId,
    ) -> Result<Option<SuspendReservation<'_>>, CommandOutcome> {
        match self.backend.state(computer_id).await {
            Ok(ComputerState::Running) => {}
            Ok(state) => {
                if !state_keeps_memory_file(&state)
                    && self.capacity.set_memory_file(computer_id, false)
                {
                    self.persist_inventory();
                }
                return Ok(None);
            }
            Err(_) => return Ok(None),
        }
        let Some(reservation) = self.capacity.reserve_suspend(computer_id) else {
            return Err(CommandOutcome::Error {
                code: ErrorCode::InvalidState,
                message: "not enough disk to suspend computer".to_owned(),
            });
        };
        if self.suspend.busy_window.is_zero() || !self.cpu_time.has_host_process() {
            return Ok(Some(reservation));
        }
        self.check_cpu_quiet(computer_id)?;
        Ok(Some(reservation))
    }

    fn check_cpu_quiet(&self, computer_id: ComputerId) -> Result<(), CommandOutcome> {
        let window = self.suspend.busy_window;
        let interval = cpu_sample_interval(window);
        let now = Instant::now();
        let histories = self.cpu_samples.lock().expect("cpu samples mutex poisoned");
        let Some(history) = histories.get(&computer_id) else {
            return Err(computer_busy());
        };
        let Some(latest) = history.samples.back() else {
            return Err(computer_busy());
        };
        let Some(latest_millis) = latest.cpu_millis else {
            return Ok(());
        };
        if now.saturating_duration_since(latest.at) > interval {
            return Err(computer_busy());
        }
        let Some(anchor) = history.samples.iter().rev().find(|sample| {
            now.saturating_duration_since(sample.at) >= window
                && latest.at.saturating_duration_since(sample.at) >= window
        }) else {
            return Err(computer_busy());
        };
        let Some(anchor_millis) = anchor.cpu_millis else {
            return Ok(());
        };
        if latest_millis.saturating_sub(anchor_millis) > self.suspend.busy_cpu_millis {
            return Err(computer_busy());
        }
        Ok(())
    }

    async fn send_session_request(
        &self,
        session_id: SessionId,
        request: GuestRequest,
    ) -> CommandOutcome {
        let Some(computer_id) = self.session_computer(session_id) else {
            return CommandOutcome::Error {
                code: ErrorCode::NotFound,
                message: "unknown session".to_owned(),
            };
        };
        match self.guests.send_request(computer_id, request).await {
            Ok(()) => CommandOutcome::Ok,
            Err(error) => guest_error_outcome(error),
        }
    }
}

fn computer_busy() -> CommandOutcome {
    CommandOutcome::Error {
        code: ErrorCode::InvalidState,
        message: "computer busy".to_owned(),
    }
}

fn command_computer_id(command: &Command) -> Option<ComputerId> {
    match command {
        Command::CreateComputer { computer_id, .. }
        | Command::StartComputer { computer_id }
        | Command::StopComputer { computer_id, .. }
        | Command::DestroyComputer { computer_id }
        | Command::SnapshotComputer { computer_id, .. }
        | Command::MountGoalFiles { computer_id }
        | Command::StartSession { computer_id, .. }
        | Command::AttachSession { computer_id, .. } => Some(*computer_id),
        Command::Prompt { .. } | Command::CancelRun { .. } | Command::RespondApproval { .. } => {
            None
        }
    }
}

fn unit_outcome(result: Result<(), BackendError>) -> CommandOutcome {
    match result {
        Ok(()) => CommandOutcome::Ok,
        Err(error) => error_outcome(error),
    }
}

fn error_outcome(error: BackendError) -> CommandOutcome {
    let code = match &error {
        BackendError::Unsupported(_) => ErrorCode::Unsupported,
        BackendError::NotFound => ErrorCode::NotFound,
        BackendError::NoCapacity => ErrorCode::NoCapacity,
        BackendError::InvalidState(_) => ErrorCode::InvalidState,
        BackendError::IncompatibleSnapshot(_) => ErrorCode::IncompatibleSnapshot,
        BackendError::Transient(_) => ErrorCode::Transient,
        _ => ErrorCode::Internal,
    };
    CommandOutcome::Error {
        code,
        message: error.to_string(),
    }
}

fn guest_error_outcome(error: GuestError) -> CommandOutcome {
    match error {
        GuestError::Backend(error) => error_outcome(error),
        GuestError::Unsupported(message) => CommandOutcome::Error {
            code: ErrorCode::Unsupported,
            message,
        },
        other => CommandOutcome::Error {
            code: ErrorCode::Internal,
            message: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use sf_compute::fake::FakeBackend;
    use sf_core::{
        compute::{
            BootSource, ComputerSpec, ComputerState, EgressDefault, EgressPolicy, IsolationLevel,
            Resources, Retention, StopMode,
        },
        ids::{ApprovalId, ComputerId, RunId, SessionId, SnapshotId},
    };
    use sf_proto::{
        PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
        node::{CommandOutcome, SecretInjection, SecretRule, SecretUse},
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::guest::{GuestConnections, StreamEvent};

    fn spec() -> ComputerSpec {
        ComputerSpec {
            boot: BootSource::Oci {
                reference: "ghcr.io/acme/dev".to_owned(),
                digest: "sha256:abc".to_owned(),
            },
            resources: Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: 1,
            },
            retention: Retention::Ephemeral { ttl_secs: 60 },
            egress: EgressPolicy::default(),
            env: Default::default(),
            min_isolation: IsolationLevel::Container,
            arch: None,
            node_selector: Default::default(),
        }
    }

    fn backend() -> Arc<FakeBackend> {
        Arc::new(FakeBackend::new(
            FakeBackend::default_capabilities(),
            Arc::new(|_id, stream| drop(stream)),
        ))
    }

    fn test_capacity() -> Capacity {
        Capacity {
            vcpus_total: 4,
            vcpus_free: 4,
            memory_mib_total: 8192,
            memory_mib_free: 8192,
            disk_gib_total: 100,
            disk_gib_free: 100,
        }
    }

    fn spec_with_resources(resources: Resources) -> ComputerSpec {
        let mut spec = spec();
        spec.resources = resources;
        spec
    }

    fn new_dispatcher(backend: Arc<FakeBackend>) -> Dispatcher {
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(backend.clone(), updates_tx));
        Dispatcher::with_capacity(backend, guests, test_capacity())
    }

    fn assert_error_code(outcome: CommandOutcome, expected: ErrorCode) -> String {
        match outcome {
            CommandOutcome::Error { code, message } => {
                assert_eq!(code, expected);
                message
            }
            other => panic!("expected error outcome, got {other:?}"),
        }
    }

    /// A second run of the same create would fail with `InvalidState`.
    #[tokio::test]
    async fn concurrent_retry_of_a_command_runs_it_once() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let computer_id = ComputerId::new();
        let command = Command::CreateComputer {
            computer_id,
            spec: spec(),
        };

        let (first, second) = tokio::join!(
            dispatcher.handle(7, command.clone()),
            dispatcher.handle(7, command),
        );

        assert_eq!(first, CommandOutcome::Ok);
        assert_eq!(second, CommandOutcome::Ok);
    }

    #[tokio::test]
    async fn create_leaves_computer_running() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();

        let outcome = dispatcher
            .handle(
                1,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec(),
                },
            )
            .await;

        assert_eq!(outcome, CommandOutcome::Ok);
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
    }

    #[tokio::test]
    async fn stop_start_and_destroy_change_computer_state() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();

        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec(),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Pause,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Paused
        );
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(
            dispatcher
                .handle(4, Command::DestroyComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert!(matches!(
            backend.state(id).await,
            Err(BackendError::NotFound)
        ));
    }

    #[tokio::test]
    async fn free_capacity_tracks_create_stop_and_destroy() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        let reduced = Capacity {
            vcpus_total: 4,
            vcpus_free: 3,
            memory_mib_total: 8192,
            memory_mib_free: 7680,
            disk_gib_total: 100,
            disk_gib_free: 99,
        };

        assert_eq!(dispatcher.capacity(), test_capacity());
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec(),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.capacity(), reduced);
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Pause,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.capacity(), reduced);
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(
                    4,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Shutdown,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.capacity(), reduced);
        assert_eq!(
            dispatcher
                .handle(5, Command::DestroyComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.capacity(), test_capacity());
    }

    #[tokio::test]
    async fn failed_create_returns_reserved_capacity() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("seed computer");

        let outcome = dispatcher
            .handle(
                1,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec_with_resources(Resources {
                        vcpus: 3,
                        memory_mib: 4096,
                        disk_gib: 10,
                    }),
                },
            )
            .await;

        assert_error_code(outcome, ErrorCode::InvalidState);
        assert_eq!(dispatcher.capacity(), test_capacity());
    }

    #[tokio::test]
    async fn failed_duplicate_create_keeps_existing_capacity() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec(),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        let reduced = dispatcher.capacity();

        let outcome = dispatcher
            .handle(
                2,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec_with_resources(Resources {
                        vcpus: 2,
                        memory_mib: 1024,
                        disk_gib: 2,
                    }),
                },
            )
            .await;

        assert_error_code(outcome, ErrorCode::InvalidState);
        assert_eq!(dispatcher.capacity(), reduced);
    }

    #[tokio::test]
    async fn free_capacity_saturates_at_zero() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();

        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec_with_resources(Resources {
                            vcpus: 8,
                            memory_mib: 16384,
                            disk_gib: 200,
                        }),
                    },
                )
                .await,
            CommandOutcome::Ok
        );

        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 0,
                memory_mib_total: 8192,
                memory_mib_free: 0,
                disk_gib_total: 100,
                disk_gib_free: 0,
            }
        );
    }

    #[tokio::test]
    async fn snapshot_returns_snapshot_outcome() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        let snapshot_id = SnapshotId::new();
        dispatcher
            .handle(
                1,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec(),
                },
            )
            .await;

        let outcome = dispatcher
            .handle(
                2,
                Command::SnapshotComputer {
                    computer_id: id,
                    snapshot_id,
                    include_memory: true,
                },
            )
            .await;

        match outcome {
            CommandOutcome::Snapshot(info) => {
                assert_eq!(info.id, snapshot_id);
                assert!(info.has_memory);
                assert_eq!(info.backend, "fake");
            }
            other => panic!("expected snapshot outcome, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn backend_errors_map_to_error_codes() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));

        let not_found = assert_error_code(
            dispatcher
                .handle(
                    1,
                    Command::StartComputer {
                        computer_id: ComputerId::new(),
                    },
                )
                .await,
            ErrorCode::NotFound,
        );
        assert_eq!(not_found, "not found");

        let id = ComputerId::new();
        dispatcher
            .handle(
                2,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec(),
                },
            )
            .await;
        let invalid = assert_error_code(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            ErrorCode::InvalidState,
        );
        assert!(invalid.contains("invalid state"), "message was {invalid:?}");

        let mut capabilities = FakeBackend::default_capabilities();
        capabilities.memory_snapshot = false;
        let no_memory = Arc::new(FakeBackend::new(
            capabilities,
            Arc::new(|_id, stream| drop(stream)),
        ));
        let no_memory_dispatcher = new_dispatcher(Arc::clone(&no_memory));
        let no_memory_id = ComputerId::new();
        no_memory_dispatcher
            .handle(
                1,
                Command::CreateComputer {
                    computer_id: no_memory_id,
                    spec: spec(),
                },
            )
            .await;
        let unsupported = assert_error_code(
            no_memory_dispatcher
                .handle(
                    2,
                    Command::SnapshotComputer {
                        computer_id: no_memory_id,
                        snapshot_id: SnapshotId::new(),
                        include_memory: true,
                    },
                )
                .await,
            ErrorCode::Unsupported,
        );
        assert_eq!(
            unsupported,
            "operation not supported by this backend: memory snapshot"
        );
    }

    #[tokio::test]
    async fn create_keeps_egress_policy_and_destroy_drops_it() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        let policy = EgressPolicy {
            default: EgressDefault::Allow,
            allow_hosts: vec!["example.com".to_owned()],
            deny_hosts: vec!["blocked.example".to_owned()],
        };
        let mut spec = spec();
        spec.egress = policy.clone();

        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(default_egress_policies().get(id), Some(policy));
        assert_eq!(
            dispatcher
                .handle(2, Command::DestroyComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(default_egress_policies().get(id), None);
    }

    fn secret_rule(name: &str, host: &str) -> SecretRule {
        SecretRule {
            name: name.to_owned(),
            hosts: vec![host.to_owned()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: "rollback-secret-marker".to_owned(),
        }
    }

    #[tokio::test]
    async fn failed_create_rollback_drops_secrets_and_reports_uses() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("seed computer");
        default_secret_store().set_rules(id, vec![secret_rule("token", "rollback.test")]);
        default_secret_store().record_use(id, "token", "rollback.test");

        let outcome = dispatcher
            .handle(
                1,
                Command::CreateComputer {
                    computer_id: id,
                    spec: spec_with_resources(Resources {
                        vcpus: 3,
                        memory_mib: 4096,
                        disk_gib: 10,
                    }),
                },
            )
            .await;

        assert_error_code(outcome, ErrorCode::InvalidState);
        assert!(!default_secret_store().contains(id));
        assert_eq!(default_egress_policies().get(id), None);
        assert_eq!(
            dispatcher.take_final_secret_uses(),
            vec![(
                id,
                vec![SecretUse {
                    name: "token".to_owned(),
                    host: "rollback.test".to_owned(),
                    count: 1,
                }]
            )]
        );
    }

    #[tokio::test]
    async fn reconcile_drops_stale_computer_egress_and_secrets() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec(),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        default_secret_store().set_rules(id, vec![secret_rule("token", "stale.test")]);
        default_secret_store().record_use(id, "token", "stale.test");
        backend
            .destroy(id)
            .await
            .expect("destroy behind dispatcher");

        let reports = dispatcher.computer_reports().await;

        assert!(reports.is_empty());
        assert_eq!(default_egress_policies().get(id), None);
        assert!(!default_secret_store().contains(id));
        assert_eq!(
            dispatcher.take_final_secret_uses(),
            vec![(
                id,
                vec![SecretUse {
                    name: "token".to_owned(),
                    host: "stale.test".to_owned(),
                    count: 1,
                }]
            )]
        );
    }

    #[tokio::test]
    async fn repeated_command_id_returns_cached_outcome_without_backend_call() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        let command = Command::CreateComputer {
            computer_id: id,
            spec: spec(),
        };

        assert_eq!(
            dispatcher.handle(42, command.clone()).await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.handle(42, command).await, CommandOutcome::Ok);
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
    }

    #[tokio::test]
    async fn session_commands_for_unknown_session_return_not_found() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let dispatcher = new_dispatcher(backend());
            let session_id = SessionId::new();
            let commands = [
                Command::Prompt {
                    session_id,
                    run_id: RunId::new(),
                    text: "hello".to_owned(),
                },
                Command::CancelRun { session_id },
                Command::RespondApproval {
                    session_id,
                    approval_id: ApprovalId::new(),
                    allowed: true,
                },
            ];

            for (index, command) in commands.into_iter().enumerate() {
                let outcome = dispatcher.handle(index as u64 + 1, command).await;
                match outcome {
                    CommandOutcome::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
                    other => panic!("expected not found, got {other:?}"),
                }
            }
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn session_commands_are_forwarded_to_the_guest() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (request_tx, mut request_rx) = mpsc::unbounded_channel();
            let fake = Arc::new(FakeBackend::new(
                FakeBackend::default_capabilities(),
                Arc::new(move |_id, stream| {
                    let request_tx = request_tx.clone();
                    tokio::spawn(async move {
                        let mut guest = GuestSide::new(stream);
                        loop {
                            match guest.recv().await {
                                Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                                    guest
                                        .send(&GuestResponse::Hello {
                                            protocol_version: PROTOCOL_VERSION,
                                            agent_version: "test".to_owned(),
                                            goal_files: true,
                                        })
                                        .await
                                        .expect("send hello");
                                }
                                Ok(Some(Incoming::Message(request))) => {
                                    let _ = request_tx.send(request);
                                }
                                Ok(Some(Incoming::Data { .. })) => {}
                                Ok(None) | Err(_) => break,
                            }
                        }
                    });
                }),
            ));
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::new(fake.clone(), guests);
            let computer_id = ComputerId::new();
            fake.create(computer_id, spec()).await.expect("create");
            fake.start(computer_id).await.expect("start");
            let session_id = SessionId::new();

            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::StartSession {
                            computer_id,
                            session_id,
                            agent: "opencode".to_owned(),
                            model: "openai/gpt".to_owned(),
                            gateway_url: "http://gateway".to_owned(),
                            gateway_token: "token".to_owned(),
                            goal_file_token: None,
                            gateway_api: sf_proto::GatewayApi::default(),
                            cwd: "/workspace".to_owned(),
                            instructions: "node-forwards-instructions-188".to_owned(),
                            goal_tools: false,
                            memory_tools: false,
                            resume: true,
                            next_local_seq: 23,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            let run_id = RunId::new();
            let approval_id = ApprovalId::new();
            assert_eq!(
                dispatcher
                    .handle(
                        2,
                        Command::Prompt {
                            session_id,
                            run_id,
                            text: "hello".to_owned(),
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(
                dispatcher
                    .handle(3, Command::CancelRun { session_id })
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(
                dispatcher
                    .handle(
                        4,
                        Command::RespondApproval {
                            session_id,
                            approval_id,
                            allowed: true,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );

            let mut requests = Vec::new();
            for _ in 0..4 {
                let request = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
                    .await
                    .expect("request timeout")
                    .expect("request channel");
                requests.push(request);
            }
            assert_eq!(
                requests,
                vec![
                    GuestRequest::SessionStart {
                        session_id,
                        agent: "opencode".to_owned(),
                        model: "openai/gpt".to_owned(),
                        gateway_url: "http://gateway".to_owned(),
                        gateway_token: "token".to_owned(),
                        goal_file_token: None,
                        gateway_api: sf_proto::GatewayApi::default(),
                        cwd: "/workspace".to_owned(),
                        instructions: "node-forwards-instructions-188".to_owned(),
                        goal_tools: false,
                        memory_tools: false,
                        resume: true,
                        next_local_seq: 23,
                    },
                    GuestRequest::SessionPrompt {
                        session_id,
                        run_id,
                        text: "hello".to_owned(),
                    },
                    GuestRequest::SessionCancel { session_id },
                    GuestRequest::ApprovalRespond {
                        session_id,
                        approval_id,
                        allowed: true,
                    },
                ]
            );
        })
        .await
        .expect("test timed out");
    }

    fn attach_guest_backend(message: Option<String>) -> (Arc<FakeBackend>, Arc<GuestConnections>) {
        let fake = Arc::new(FakeBackend::new(
            FakeBackend::default_capabilities(),
            Arc::new(move |_id, stream| {
                let message = message.clone();
                tokio::spawn(async move {
                    let mut guest = GuestSide::new(stream);
                    loop {
                        match guest.recv().await {
                            Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                                guest
                                    .send(&GuestResponse::Hello {
                                        protocol_version: PROTOCOL_VERSION,
                                        agent_version: "test".to_owned(),
                                        goal_files: true,
                                    })
                                    .await
                                    .expect("send hello");
                            }
                            Ok(Some(Incoming::Message(GuestRequest::SessionAttach {
                                session_id,
                            }))) => {
                                if let Some(message) = &message {
                                    guest
                                        .send(&GuestResponse::SessionError {
                                            session_id,
                                            message: message.clone(),
                                        })
                                        .await
                                        .expect("send session error");
                                }
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => break,
                        }
                    }
                });
            }),
        ));
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
        (fake, guests)
    }

    #[tokio::test]
    async fn attach_session_records_mapping_and_relays_guest_errors() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let computer_id = ComputerId::new();
            for (message, expected) in [
                ("session is not running", Some(ErrorCode::NotFound)),
                ("session is already starting", Some(ErrorCode::InvalidState)),
                ("unexpected failure", Some(ErrorCode::Internal)),
                ("", None),
            ] {
                let (fake, guests) =
                    attach_guest_backend((!message.is_empty()).then(|| message.to_owned()));
                let dispatcher = Dispatcher::new(fake.clone(), guests);
                fake.create(computer_id, spec()).await.expect("create");
                fake.start(computer_id).await.expect("start");
                let session_id = SessionId::new();
                let outcome = dispatcher
                    .handle(
                        1,
                        Command::AttachSession {
                            computer_id,
                            session_id,
                            goal_file_token: None,
                        },
                    )
                    .await;
                match expected {
                    Some(code) => {
                        let _ = assert_error_code(outcome, code);
                    }
                    None => assert_eq!(outcome, CommandOutcome::Ok),
                }
                assert_eq!(dispatcher.session_computer(session_id), Some(computer_id));
            }
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn persisted_computer_environment_survives_node_restart() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (env_tx, mut env_rx) = mpsc::unbounded_channel();
            let fake = Arc::new(FakeBackend::new(
                FakeBackend::default_capabilities(),
                Arc::new(move |_id, stream| {
                    let env_tx = env_tx.clone();
                    tokio::spawn(async move {
                        let mut guest = GuestSide::new(stream);
                        loop {
                            match guest.recv().await {
                                Ok(Some(Incoming::Message(GuestRequest::Hello { .. }))) => {
                                    guest
                                        .send(&GuestResponse::Hello {
                                            protocol_version: PROTOCOL_VERSION,
                                            agent_version: "test".to_owned(),
                                            goal_files: true,
                                        })
                                        .await
                                        .expect("send hello");
                                }
                                Ok(Some(Incoming::Message(GuestRequest::Exec {
                                    stream_id,
                                    env,
                                    ..
                                }))) => {
                                    let _ = env_tx.send(env);
                                    guest
                                        .send(&GuestResponse::Exited { stream_id, code: 0 })
                                        .await
                                        .expect("send exited");
                                }
                                Ok(Some(_)) => {}
                                Ok(None) | Err(_) => break,
                            }
                        }
                    });
                }),
            ));
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let inventory = std::env::temp_dir().join(format!(
                "sf-node-inventory-{}-{nanos}.json",
                std::process::id()
            ));
            let computer_id = ComputerId::new();
            {
                let (updates_tx, mut updates_rx) = mpsc::channel(16);
                tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
                let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
                let dispatcher = Dispatcher::with_capacity_and_inventory(
                    fake.clone(),
                    guests,
                    test_capacity(),
                    Some(inventory.clone()),
                );
                let mut request = spec();
                request.env = BTreeMap::from([
                    ("GREETING".to_owned(), "hola".to_owned()),
                    ("PATH_EXTRA".to_owned(), "x".to_owned()),
                ]);
                assert_eq!(
                    dispatcher
                        .handle(
                            1,
                            Command::CreateComputer {
                                computer_id,
                                spec: request,
                            },
                        )
                        .await,
                    CommandOutcome::Ok
                );
            }

            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let _dispatcher = Dispatcher::with_capacity_and_inventory(
                fake.clone(),
                guests.clone(),
                test_capacity(),
                Some(inventory.clone()),
            );
            let mut stream = guests
                .exec(computer_id, vec!["true".into()], None, None)
                .await
                .expect("exec");
            assert_eq!(stream.recv().await, Some(StreamEvent::Exited { code: 0 }));
            stream.forget();
            let env = tokio::time::timeout(Duration::from_secs(5), env_rx.recv())
                .await
                .expect("env timeout")
                .expect("env channel");
            assert_eq!(
                env,
                BTreeMap::from([
                    ("GREETING".to_owned(), "hola".to_owned()),
                    ("PATH_EXTRA".to_owned(), "x".to_owned()),
                ])
            );
            let _ = std::fs::remove_file(inventory);
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn inventory_entry_round_trips_egress_and_boot_digest() {
        let policy = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec!["api.example.com".to_owned()],
            deny_hosts: vec!["blocked.example".to_owned()],
        };
        let entry = InventoryEntry {
            computer_id: ComputerId::new(),
            resources: Resources {
                vcpus: 2,
                memory_mib: 1024,
                disk_gib: 4,
            },
            env: BTreeMap::from([("KEY".to_owned(), "value".to_owned())]),
            egress: policy.clone(),
            boot_digest: Some("sha256:roundtrip".to_owned()),
            reserved: false,
            memory_file: true,
            memory_file_mib: Some(500),
        };
        let encoded = serde_json::to_vec(&entry).expect("encode inventory");
        let decoded: InventoryEntry = serde_json::from_slice(&encoded).expect("decode inventory");
        assert_eq!(decoded, entry);
        assert_eq!(decoded.egress, policy);
        assert_eq!(decoded.boot_digest.as_deref(), Some("sha256:roundtrip"));
        assert_eq!(decoded.memory_file_mib, Some(500));
    }

    #[tokio::test]
    async fn restart_restores_adopted_computer_egress_policy() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let inventory = std::env::temp_dir().join(format!(
            "sf-node-egress-inventory-{}-{nanos}.json",
            std::process::id()
        ));
        let fake = backend();
        let computer_id = ComputerId::new();
        let policy = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec!["allowed.example".to_owned()],
            deny_hosts: vec!["denied.example".to_owned()],
        };
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_and_inventory(
                fake.clone(),
                guests,
                test_capacity(),
                Some(inventory.clone()),
            );
            let mut request = spec();
            request.egress = policy.clone();
            request.boot = BootSource::Oci {
                reference: "ghcr.io/acme/dev".to_owned(),
                digest: "sha256:persisted".to_owned(),
            };
            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::CreateComputer {
                            computer_id,
                            spec: request,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(
                default_egress_policies().get(computer_id),
                Some(policy.clone())
            );
            assert_eq!(
                dispatcher.boot_digest(computer_id).as_deref(),
                Some("sha256:persisted")
            );
        }
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
        let dispatcher = Dispatcher::with_capacity_and_inventory(
            fake.clone(),
            guests,
            test_capacity(),
            Some(inventory.clone()),
        );
        let reports = dispatcher.computer_reports().await;
        assert_eq!(
            reports,
            vec![ComputerReport {
                computer_id,
                state: ComputerState::Running,
            }]
        );
        assert_eq!(default_egress_policies().get(computer_id), Some(policy));
        assert_eq!(
            dispatcher.boot_digest(computer_id).as_deref(),
            Some("sha256:persisted")
        );
        let _ = std::fs::remove_file(inventory);
    }

    #[tokio::test]
    async fn restart_reports_crashed_computer_and_keeps_egress_policy() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let inventory = std::env::temp_dir().join(format!(
            "sf-node-crashed-inventory-{}-{nanos}.json",
            std::process::id()
        ));
        let fake = backend();
        let computer_id = ComputerId::new();
        let policy = EgressPolicy {
            default: EgressDefault::Deny,
            allow_hosts: vec!["allowed.example".to_owned()],
            deny_hosts: vec!["denied.example".to_owned()],
        };
        let crashed = ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_and_inventory(
                fake.clone(),
                guests,
                test_capacity(),
                Some(inventory.clone()),
            );
            let mut request = spec();
            request.egress = policy.clone();
            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::CreateComputer {
                            computer_id,
                            spec: request,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            fake.crash(computer_id, "firecracker exited unexpectedly");
        }
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
        let dispatcher = Dispatcher::with_capacity_and_inventory(
            fake.clone(),
            guests,
            test_capacity(),
            Some(inventory.clone()),
        );
        let reports = dispatcher.computer_reports().await;
        assert_eq!(
            reports,
            vec![ComputerReport {
                computer_id,
                state: crashed.clone(),
            }]
        );
        assert_eq!(
            default_egress_policies().get(computer_id),
            Some(policy.clone())
        );
        assert_eq!(
            dispatcher
                .handle(2, Command::StartComputer { computer_id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            fake.state(computer_id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(default_egress_policies().get(computer_id), Some(policy));
        let _ = std::fs::remove_file(inventory);
    }

    #[tokio::test]
    async fn truncated_temporary_inventory_file_leaves_previous_inventory_readable() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(5, |duration| duration.as_nanos());
        let inventory = std::env::temp_dir().join(format!(
            "sf-node-truncated-inventory-{}-{nanos}.json",
            std::process::id()
        ));
        let fake = backend();
        let computer_id = ComputerId::new();
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_and_inventory(
                fake.clone(),
                guests,
                test_capacity(),
                Some(inventory.clone()),
            );
            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::CreateComputer {
                            computer_id,
                            spec: spec(),
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
        }
        let before = std::fs::read(&inventory).expect("read inventory");
        let temp = inventory_temp_path(&inventory);
        std::fs::write(&temp, b"[{\"computer_id\":").expect("write truncated temp inventory");
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
        let dispatcher = Dispatcher::with_capacity_and_inventory(
            fake.clone(),
            guests,
            test_capacity(),
            Some(inventory.clone()),
        );
        let reports = dispatcher.computer_reports().await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].computer_id, computer_id);
        assert_eq!(std::fs::read(&inventory).expect("read inventory"), before);
        let _ = std::fs::remove_file(temp);
        let _ = std::fs::remove_file(inventory);
    }

    fn capacity_with_disk(disk_gib_total: u64) -> Capacity {
        Capacity {
            vcpus_total: 4,
            vcpus_free: 4,
            memory_mib_total: 8192,
            memory_mib_free: 8192,
            disk_gib_total,
            disk_gib_free: disk_gib_total,
        }
    }

    fn new_dispatcher_with_suspend(
        backend: Arc<FakeBackend>,
        capacity: Capacity,
        suspend: SuspendConfig,
        cpu_time: Arc<dyn CpuTimeReader>,
    ) -> Dispatcher {
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        let guests = Arc::new(GuestConnections::new(backend.clone(), updates_tx));
        Dispatcher::with_capacity_inventory_and_suspend(
            backend, guests, capacity, None, suspend, cpu_time,
        )
    }

    struct ScriptedCpuTime {
        readings: Mutex<VecDeque<Option<u64>>>,
        calls: AtomicUsize,
    }

    impl ScriptedCpuTime {
        fn new(readings: impl IntoIterator<Item = Option<u64>>) -> Arc<Self> {
            Arc::new(Self {
                readings: Mutex::new(readings.into_iter().collect()),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl CpuTimeReader for ScriptedCpuTime {
        fn cpu_millis(&self, _computer_id: ComputerId) -> Option<u64> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.readings
                .lock()
                .expect("cpu readings mutex poisoned")
                .pop_front()
                .flatten()
        }
    }

    fn memory_spec(memory_mib: u32, disk_gib: u32) -> ComputerSpec {
        spec_with_resources(Resources {
            vcpus: 1,
            memory_mib,
            disk_gib,
        })
    }

    fn charged_disk_mib(dispatcher: &Dispatcher, id: ComputerId) -> u64 {
        let held = dispatcher
            .capacity
            .held
            .lock()
            .expect("capacity mutex poisoned");
        disk_mib_for(held.get(&id).expect("held computer"))
    }

    fn held_memory_file_mib(dispatcher: &Dispatcher, id: ComputerId) -> Option<u64> {
        let held = dispatcher
            .capacity
            .held
            .lock()
            .expect("capacity mutex poisoned");
        let computer = held.get(&id).expect("held computer");
        assert!(computer.memory_file);
        computer.memory_file_mib
    }

    fn temp_inventory_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        std::env::temp_dir().join(format!(
            "sf-node-{label}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    fn new_guests(backend: Arc<FakeBackend>) -> Arc<GuestConnections> {
        let (updates_tx, mut updates_rx) = mpsc::channel(16);
        tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
        Arc::new(GuestConnections::new(backend, updates_tx))
    }

    async fn create_computer(dispatcher: &Dispatcher, command_id: u64, id: ComputerId) {
        let outcome = dispatcher
            .handle(
                command_id,
                Command::CreateComputer {
                    computer_id: id,
                    spec: memory_spec(2048, 1),
                },
            )
            .await;
        assert_eq!(outcome, CommandOutcome::Ok);
    }

    async fn sample_after(dispatcher: &Dispatcher, elapsed: Duration) {
        tokio::time::advance(elapsed).await;
        dispatcher.sample_cpu_once().await;
    }

    fn cpu_sample_count(dispatcher: &Dispatcher, computer_id: ComputerId) -> usize {
        dispatcher
            .cpu_samples
            .lock()
            .expect("cpu samples mutex poisoned")
            .get(&computer_id)
            .map_or(0, |history| history.samples.len())
    }

    #[test]
    fn cpu_sample_interval_keeps_short_windows_covered() {
        assert_eq!(
            cpu_sample_interval(Duration::from_secs(60)),
            Duration::from_secs(10)
        );
        assert_eq!(
            cpu_sample_interval(Duration::from_secs(10)),
            Duration::from_secs(10)
        );
        assert_eq!(
            cpu_sample_interval(Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(
            cpu_sample_interval(Duration::from_millis(250)),
            Duration::from_millis(250)
        );
        assert_eq!(cpu_sample_interval(Duration::ZERO), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn suspend_charges_real_memory_file_size_rounded_up_to_mib() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);

        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES));
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
        assert_eq!(held_memory_file_mib(&dispatcher, id), Some(500));
        assert_eq!(dispatcher.capacity().disk_gib_free, 8);

        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);

        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES + 1));
        assert_eq!(
            dispatcher
                .handle(
                    4,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 501);
        assert_eq!(held_memory_file_mib(&dispatcher, id), Some(501));

        assert_eq!(
            dispatcher
                .handle(5, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(
                    6,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Shutdown,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);
        assert_eq!(dispatcher.capacity().disk_gib_free, 9);
    }

    #[tokio::test]
    async fn concurrent_suspends_with_room_for_one_full_file_allow_only_one() {
        let backend = backend();
        let dispatcher = Arc::new(new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(5),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        ));
        let first = ComputerId::new();
        let second = ComputerId::new();
        create_computer(&dispatcher, 1, first).await;
        create_computer(&dispatcher, 2, second).await;
        backend.set_suspended_bytes(first, Some(500 * MIB_BYTES));
        let gate = backend.hold_suspend(first);
        let task = tokio::spawn({
            let dispatcher = Arc::clone(&dispatcher);
            async move {
                dispatcher
                    .handle(
                        3,
                        Command::StopComputer {
                            computer_id: first,
                            mode: StopMode::Suspend,
                        },
                    )
                    .await
            }
        });
        gate.reached().await;
        assert_eq!(charged_disk_mib(&dispatcher, first), 1024 + 2048);
        assert_eq!(dispatcher.capacity().disk_gib_free, 1);

        let second_outcome = dispatcher
            .handle(
                4,
                Command::StopComputer {
                    computer_id: second,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(second_outcome, ErrorCode::InvalidState),
            "not enough disk to suspend computer"
        );
        assert_eq!(
            backend.state(second).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(charged_disk_mib(&dispatcher, second), 1024);

        gate.release();
        assert_eq!(task.await.expect("suspend task"), CommandOutcome::Ok);
        assert_eq!(
            backend.state(first).await.expect("state"),
            ComputerState::Suspended
        );
        assert_eq!(charged_disk_mib(&dispatcher, first), 1024 + 500);
        assert_eq!(charged_disk_mib(&dispatcher, second), 1024);
    }

    #[tokio::test]
    async fn failed_suspend_releases_reservation_and_preserves_earlier_charge() {
        let backend = backend();
        let dispatcher = Arc::new(new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        ));
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;

        backend.fail_next_suspend(id, "first snapshot failed");
        let outcome = dispatcher
            .handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(outcome, ErrorCode::Transient),
            "transient backend failure: first snapshot failed"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);

        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES));
        assert_eq!(
            dispatcher
                .handle(
                    3,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
        assert_eq!(
            dispatcher
                .handle(4, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);

        backend.fail_next_suspend(id, "second snapshot failed");
        let gate = backend.hold_suspend(id);
        let task = tokio::spawn({
            let dispatcher = Arc::clone(&dispatcher);
            async move {
                dispatcher
                    .handle(
                        5,
                        Command::StopComputer {
                            computer_id: id,
                            mode: StopMode::Suspend,
                        },
                    )
                    .await
            }
        });
        gate.reached().await;
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500 + 2048);
        gate.release();
        let outcome = task.await.expect("suspend task");
        assert_eq!(
            assert_error_code(outcome, ErrorCode::Transient),
            "transient backend failure: second snapshot failed"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
        assert_eq!(held_memory_file_mib(&dispatcher, id), Some(500));
    }

    #[tokio::test]
    async fn cancelled_suspend_releases_reservation() {
        let backend = backend();
        let dispatcher = Arc::new(new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        ));
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        let gate = backend.hold_suspend(id);
        let task = tokio::spawn({
            let dispatcher = Arc::clone(&dispatcher);
            async move {
                dispatcher
                    .handle(
                        2,
                        Command::StopComputer {
                            computer_id: id,
                            mode: StopMode::Suspend,
                        },
                    )
                    .await
            }
        });
        gate.reached().await;
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 2048);
        task.abort();
        assert!(task.await.expect_err("task was aborted").is_cancelled());
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES));
        assert_eq!(
            dispatcher
                .handle(
                    3,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
    }

    #[tokio::test]
    async fn second_suspend_needs_room_for_full_file_beside_mapped_charge() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(3),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES));
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
        assert_eq!(held_memory_file_mib(&dispatcher, id), Some(500));
        let before = dispatcher.capacity();

        let outcome = dispatcher
            .handle(
                4,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(outcome, ErrorCode::InvalidState),
            "not enough disk to suspend computer"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(dispatcher.capacity(), before);
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
    }

    #[tokio::test]
    async fn suspended_bytes_error_charges_full_memory_size() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        backend.fail_suspended_bytes(id, "disk probe failed");
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 2048);
        assert_eq!(held_memory_file_mib(&dispatcher, id), None);
        assert_eq!(dispatcher.capacity().disk_gib_free, 7);
    }

    #[tokio::test]
    async fn huge_reported_suspended_bytes_saturates_free_disk_to_zero() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        backend.set_suspended_bytes(id, Some(u64::MAX));
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(dispatcher.capacity().disk_gib_free, 0);
        assert_eq!(dispatcher.capacity().disk_gib_total, 10);
    }

    #[tokio::test]
    async fn old_inventory_without_memory_file_mib_charges_full_memory_size() {
        let inventory = temp_inventory_path("old-memory-file-inventory");
        let id = ComputerId::new();
        let legacy = InventoryEntry {
            computer_id: id,
            resources: Resources {
                vcpus: 1,
                memory_mib: 2048,
                disk_gib: 1,
            },
            env: BTreeMap::new(),
            egress: EgressPolicy::default(),
            boot_digest: None,
            reserved: false,
            memory_file: true,
            memory_file_mib: None,
        };
        let mut entry = serde_json::to_value(legacy).expect("encode legacy entry");
        assert!(
            entry
                .as_object_mut()
                .expect("entry object")
                .remove("memory_file_mib")
                .is_some()
        );
        std::fs::write(
            &inventory,
            serde_json::to_vec(&[entry]).expect("encode legacy inventory"),
        )
        .expect("write legacy inventory");
        let fake = backend();
        let guests = new_guests(Arc::clone(&fake));
        let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
            fake,
            guests,
            capacity_with_disk(10),
            Some(inventory.clone()),
            SuspendConfig::default(),
            Arc::new(NoCpuTimeReader),
        );

        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 2048);
        assert_eq!(held_memory_file_mib(&dispatcher, id), None);
        assert_eq!(dispatcher.capacity().disk_gib_free, 7);
        let _ = std::fs::remove_file(inventory);
    }

    #[tokio::test]
    async fn restart_preserves_real_memory_file_charge() {
        let inventory = temp_inventory_path("real-memory-file-inventory");
        let fake = backend();
        let id = ComputerId::new();
        {
            let guests = new_guests(Arc::clone(&fake));
            let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
                fake.clone(),
                guests,
                capacity_with_disk(10),
                Some(inventory.clone()),
                SuspendConfig {
                    busy_window: Duration::ZERO,
                    busy_cpu_millis: 3000,
                },
                Arc::new(NoCpuTimeReader),
            );
            create_computer(&dispatcher, 1, id).await;
            fake.set_suspended_bytes(id, Some(500 * MIB_BYTES));
            assert_eq!(
                dispatcher
                    .handle(
                        2,
                        Command::StopComputer {
                            computer_id: id,
                            mode: StopMode::Suspend,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
        }
        {
            let guests = new_guests(Arc::clone(&fake));
            let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
                fake.clone(),
                guests,
                capacity_with_disk(10),
                Some(inventory.clone()),
                SuspendConfig {
                    busy_window: Duration::ZERO,
                    busy_cpu_millis: 3000,
                },
                Arc::new(NoCpuTimeReader),
            );
            assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);
            assert_eq!(held_memory_file_mib(&dispatcher, id), Some(500));
            assert_eq!(dispatcher.capacity().disk_gib_free, 8);
            assert_eq!(
                dispatcher
                    .handle(3, Command::DestroyComputer { computer_id: id })
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(dispatcher.capacity().disk_gib_free, 10);
        }
        let _ = std::fs::remove_file(inventory);
    }

    #[tokio::test]
    async fn crash_clears_memory_file_charge() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        backend.set_suspended_bytes(id, Some(500 * MIB_BYTES));
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024 + 500);

        backend.crash(id, "firecracker exited unexpectedly");
        let reports = dispatcher.computer_reports().await;
        assert_eq!(
            reports,
            vec![ComputerReport {
                computer_id: id,
                state: ComputerState::Crashed {
                    reason: "firecracker exited unexpectedly".to_owned(),
                },
            }]
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);
        assert_eq!(dispatcher.capacity().disk_gib_free, 9);
        assert_eq!(
            dispatcher
                .handle(4, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(charged_disk_mib(&dispatcher, id), 1024);
    }

    #[tokio::test]
    async fn suspend_accounts_for_its_memory_file_until_the_next_stop() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();

        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: memory_spec(2048, 1),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 3,
                memory_mib_total: 8192,
                memory_mib_free: 6144,
                disk_gib_total: 10,
                disk_gib_free: 9,
            }
        );
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 4,
                memory_mib_total: 8192,
                memory_mib_free: 8192,
                disk_gib_total: 10,
                disk_gib_free: 7,
            }
        );
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 3,
                memory_mib_total: 8192,
                memory_mib_free: 6144,
                disk_gib_total: 10,
                disk_gib_free: 7,
            }
        );
        assert_eq!(
            dispatcher
                .handle(
                    4,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Shutdown,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 3,
                memory_mib_total: 8192,
                memory_mib_free: 6144,
                disk_gib_total: 10,
                disk_gib_free: 9,
            }
        );
    }

    #[tokio::test]
    async fn suspend_without_enough_disk_is_refused_and_keeps_computer_running() {
        let backend = backend();
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig::default(),
            Arc::new(NoCpuTimeReader),
        );
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: memory_spec(2048, 9),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        let before = dispatcher.capacity();

        let outcome = dispatcher
            .handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;

        assert_eq!(
            assert_error_code(outcome, ErrorCode::InvalidState),
            "not enough disk to suspend computer"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(dispatcher.capacity(), before);
    }

    #[tokio::test]
    async fn suspend_proceeds_immediately_when_growth_is_below_the_threshold() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(1000), Some(1100), Some(1200), Some(1300)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;

        let before = tokio::time::Instant::now();
        let outcome = dispatcher
            .handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        let after = tokio::time::Instant::now();

        assert_eq!(outcome, CommandOutcome::Ok);
        assert_eq!(before, after);
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn suspend_refuses_a_busy_computer_over_the_cpu_threshold() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(1000), Some(1500), Some(2500), Some(4001)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        let before = dispatcher.capacity();

        let before_time = tokio::time::Instant::now();
        let outcome = dispatcher
            .handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        let after_time = tokio::time::Instant::now();

        assert_eq!(after_time, before_time);
        assert_eq!(
            assert_error_code(outcome, ErrorCode::InvalidState),
            "computer busy"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(dispatcher.capacity(), before);
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn suspend_proceeds_when_cpu_growth_equals_the_threshold() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(1000), Some(2000), Some(3000), Some(4000)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;

        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn suspend_refuses_until_samples_cover_the_window() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(1000), Some(1100), Some(1200), Some(1300)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;

        let no_samples = dispatcher
            .handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(no_samples, ErrorCode::InvalidState),
            "computer busy"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;

        let partial = dispatcher
            .handle(
                3,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(partial, ErrorCode::InvalidState),
            "computer busy"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        sample_after(&dispatcher, Duration::from_secs(10)).await;

        assert_eq!(
            dispatcher
                .handle(
                    4,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn another_command_is_not_delayed_by_the_suspend_window() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(1000), Some(1100), Some(1200), Some(1300)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        let snapshot_id = SnapshotId::new();

        let before = tokio::time::Instant::now();
        let (suspend, snapshot) = tokio::join!(
            dispatcher.handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            ),
            dispatcher.handle(
                3,
                Command::SnapshotComputer {
                    computer_id: id,
                    snapshot_id,
                    include_memory: true,
                },
            )
        );
        let after = tokio::time::Instant::now();

        assert_eq!(suspend, CommandOutcome::Ok);
        match snapshot {
            CommandOutcome::Snapshot(info) => assert_eq!(info.id, snapshot_id),
            other => panic!("expected snapshot outcome, got {other:?}"),
        }
        assert_eq!(before, after);
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn samples_are_dropped_on_stop_and_restart_needs_a_fresh_window() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([
            Some(1000),
            Some(1100),
            Some(1200),
            Some(1300),
            Some(1400),
            Some(1500),
            Some(1600),
            Some(1700),
        ]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        assert_eq!(cpu_sample_count(&dispatcher, id), 4);

        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Shutdown,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);

        let restarted = dispatcher
            .handle(
                4,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(restarted, ErrorCode::InvalidState),
            "computer busy"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        assert_eq!(
            dispatcher
                .handle(
                    5,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);
        assert_eq!(cpu.calls(), 8);
    }

    #[tokio::test]
    async fn samples_are_dropped_on_suspend_and_resume_needs_a_fresh_window() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(100), Some(200), Some(300), Some(400)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;

        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);
        assert_eq!(
            dispatcher
                .handle(3, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);

        let resumed = dispatcher
            .handle(
                4,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(resumed, ErrorCode::InvalidState),
            "computer busy"
        );
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn samples_are_dropped_on_destroy() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(100), Some(200), Some(300), Some(400)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        assert_eq!(cpu_sample_count(&dispatcher, id), 4);

        assert_eq!(
            dispatcher
                .handle(2, Command::DestroyComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);
        assert_eq!(cpu.calls(), 4);
    }

    #[tokio::test]
    async fn samples_are_dropped_when_a_computer_crashes() {
        tokio::time::pause();
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(100), Some(200), Some(300), Some(400)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_secs(30),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        dispatcher.sample_cpu_once().await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        sample_after(&dispatcher, Duration::from_secs(10)).await;
        assert_eq!(cpu_sample_count(&dispatcher, id), 4);

        backend.crash(id, "firecracker exited unexpectedly");
        dispatcher.sample_cpu_once().await;
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);
        assert_eq!(cpu.calls(), 4);
        assert_eq!(
            dispatcher
                .handle(2, Command::StartComputer { computer_id: id })
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(cpu_sample_count(&dispatcher, id), 0);

        let restarted = dispatcher
            .handle(
                3,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            )
            .await;
        assert_eq!(
            assert_error_code(restarted, ErrorCode::InvalidState),
            "computer busy"
        );
    }

    #[tokio::test]
    async fn background_sampler_records_readings_on_the_window_interval() {
        let backend = backend();
        let cpu = ScriptedCpuTime::new((0..8).map(|index| Some(1000 + index * 100)));
        let dispatcher = Arc::new(new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::from_millis(50),
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        ));
        let id = ComputerId::new();
        create_computer(&dispatcher, 1, id).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(Arc::clone(&dispatcher).run_cpu_sampler(shutdown.clone()));

        tokio::time::timeout(Duration::from_secs(5), async {
            while cpu.calls() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("sampler did not tick on its interval");
        assert!(cpu_sample_count(&dispatcher, id) >= 2);

        shutdown.cancel();
        task.await.expect("sampler task");
    }

    #[tokio::test]
    async fn zero_busy_window_skips_the_cpu_check_and_wait() {
        let backend = backend();
        let cpu = ScriptedCpuTime::new([Some(0), Some(1_000_000)]);
        let dispatcher = new_dispatcher_with_suspend(
            Arc::clone(&backend),
            capacity_with_disk(10),
            SuspendConfig {
                busy_window: Duration::ZERO,
                busy_cpu_millis: 3000,
            },
            cpu.clone(),
        );
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: memory_spec(2048, 1),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        dispatcher.sample_cpu_once().await;

        let outcome = tokio::time::timeout(
            Duration::from_millis(200),
            dispatcher.handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            ),
        )
        .await
        .expect("zero window suspend waited");

        assert_eq!(outcome, CommandOutcome::Ok);
        assert_eq!(cpu.calls(), 0);
    }

    #[tokio::test]
    async fn suspend_without_a_cpu_reading_skips_the_check() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: memory_spec(2048, 1),
                    },
                )
                .await,
            CommandOutcome::Ok
        );

        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            dispatcher.handle(
                2,
                Command::StopComputer {
                    computer_id: id,
                    mode: StopMode::Suspend,
                },
            ),
        )
        .await
        .expect("fake backend suspend waited for the busy window");

        assert_eq!(outcome, CommandOutcome::Ok);
    }

    #[tokio::test]
    async fn resume_reserves_again_and_fails_when_the_node_is_full() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let suspended = ComputerId::new();
        let filler = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: suspended,
                        spec: memory_spec(2048, 1),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: suspended,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 4,
                memory_mib_total: 8192,
                memory_mib_free: 8192,
                disk_gib_total: 100,
                disk_gib_free: 97,
            }
        );
        assert_eq!(
            dispatcher
                .handle(
                    3,
                    Command::CreateComputer {
                        computer_id: filler,
                        spec: spec_with_resources(Resources {
                            vcpus: 4,
                            memory_mib: 8192,
                            disk_gib: 1,
                        }),
                    },
                )
                .await,
            CommandOutcome::Ok
        );

        let outcome = dispatcher
            .handle(
                4,
                Command::StartComputer {
                    computer_id: suspended,
                },
            )
            .await;

        assert_error_code(outcome, ErrorCode::NoCapacity);
        assert_eq!(
            backend.state(suspended).await.expect("state"),
            ComputerState::Suspended
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 0,
                memory_mib_total: 8192,
                memory_mib_free: 0,
                disk_gib_total: 100,
                disk_gib_free: 96,
            }
        );
        assert_eq!(
            dispatcher
                .handle(
                    5,
                    Command::DestroyComputer {
                        computer_id: filler
                    }
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher
                .handle(
                    6,
                    Command::StartComputer {
                        computer_id: suspended
                    }
                )
                .await,
            CommandOutcome::Ok
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                vcpus_total: 4,
                vcpus_free: 3,
                memory_mib_total: 8192,
                memory_mib_free: 6144,
                disk_gib_total: 100,
                disk_gib_free: 97,
            }
        );
    }

    #[tokio::test]
    async fn suspend_drops_secret_rules_and_reports_recorded_uses() {
        let backend = backend();
        let dispatcher = new_dispatcher(Arc::clone(&backend));
        let id = ComputerId::new();
        assert_eq!(
            dispatcher
                .handle(
                    1,
                    Command::CreateComputer {
                        computer_id: id,
                        spec: spec(),
                    },
                )
                .await,
            CommandOutcome::Ok
        );
        default_secret_store().set_rules(id, vec![secret_rule("token", "suspended.test")]);
        default_secret_store().record_use(id, "token", "suspended.test");

        assert_eq!(
            dispatcher
                .handle(
                    2,
                    Command::StopComputer {
                        computer_id: id,
                        mode: StopMode::Suspend,
                    },
                )
                .await,
            CommandOutcome::Ok
        );

        assert!(!default_secret_store().contains(id));
        assert_eq!(
            dispatcher.take_final_secret_uses(),
            vec![(
                id,
                vec![SecretUse {
                    name: "token".to_owned(),
                    host: "suspended.test".to_owned(),
                    count: 1,
                }]
            )]
        );
    }

    #[tokio::test]
    async fn restart_keeps_suspended_and_resumed_disk_accounting() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let inventory = std::env::temp_dir().join(format!(
            "sf-node-suspend-inventory-{}-{nanos}.json",
            std::process::id()
        ));
        let fake = backend();
        let computer_id = ComputerId::new();
        let suspended_capacity = Capacity {
            vcpus_total: 4,
            vcpus_free: 4,
            memory_mib_total: 8192,
            memory_mib_free: 8192,
            disk_gib_total: 10,
            disk_gib_free: 7,
        };
        let resumed_capacity = Capacity {
            vcpus_total: 4,
            vcpus_free: 3,
            memory_mib_total: 8192,
            memory_mib_free: 6144,
            disk_gib_total: 10,
            disk_gib_free: 7,
        };
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
                fake.clone(),
                guests,
                capacity_with_disk(10),
                Some(inventory.clone()),
                SuspendConfig::default(),
                Arc::new(NoCpuTimeReader),
            );
            assert_eq!(
                dispatcher
                    .handle(
                        1,
                        Command::CreateComputer {
                            computer_id,
                            spec: memory_spec(2048, 1),
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            default_secret_store()
                .set_rules(computer_id, vec![secret_rule("token", "restart.test")]);
            assert_eq!(
                dispatcher
                    .handle(
                        2,
                        Command::StopComputer {
                            computer_id,
                            mode: StopMode::Suspend,
                        },
                    )
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(dispatcher.capacity(), suspended_capacity);
        }
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
                fake.clone(),
                guests,
                capacity_with_disk(10),
                Some(inventory.clone()),
                SuspendConfig::default(),
                Arc::new(NoCpuTimeReader),
            );
            assert_eq!(dispatcher.capacity(), suspended_capacity);
            assert_eq!(
                dispatcher.computer_reports().await,
                vec![ComputerReport {
                    computer_id,
                    state: ComputerState::Suspended,
                }]
            );
            assert!(!default_secret_store().contains(computer_id));
            assert_eq!(
                dispatcher
                    .handle(3, Command::StartComputer { computer_id })
                    .await,
                CommandOutcome::Ok
            );
            assert_eq!(dispatcher.capacity(), resumed_capacity);
        }
        {
            let (updates_tx, mut updates_rx) = mpsc::channel(16);
            tokio::spawn(async move { while updates_rx.recv().await.is_some() {} });
            let guests = Arc::new(GuestConnections::new(fake.clone(), updates_tx));
            let dispatcher = Dispatcher::with_capacity_inventory_and_suspend(
                fake.clone(),
                guests,
                capacity_with_disk(10),
                Some(inventory.clone()),
                SuspendConfig::default(),
                Arc::new(NoCpuTimeReader),
            );
            assert_eq!(dispatcher.capacity(), resumed_capacity);
            assert_eq!(
                dispatcher
                    .handle(4, Command::DestroyComputer { computer_id })
                    .await,
                CommandOutcome::Ok
            );
        }
        let _ = std::fs::remove_file(inventory);
    }
}
