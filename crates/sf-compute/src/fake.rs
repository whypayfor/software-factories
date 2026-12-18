//! An in-memory backend for tests that need no hypervisor.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use sf_core::{
    compute::{
        Arch, BackendCapabilities, ComputerSpec, ComputerState, IsolationLevel, SnapshotInfo,
        StopMode,
    },
    ids::{ComputerId, SnapshotId},
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::{BackendError, BackendEvent, BackendResult, ComputeBackend, GuestDial, GuestStream};

/// Callback invoked with a computer id and the guest end of a new stream.
pub type GuestHandler = Arc<dyn Fn(ComputerId, tokio::io::DuplexStream) + Send + Sync>;

/// In-memory backend that tracks computer state and connects guests over
/// in-process duplex streams.
pub struct FakeBackend {
    capabilities: BackendCapabilities,
    guest: GuestHandler,
    event_tx: UnboundedSender<BackendEvent>,
    dial_tx: UnboundedSender<GuestDial>,
    state: Mutex<State>,
}

struct State {
    computers: HashMap<ComputerId, ComputerState>,
    snapshots: HashMap<SnapshotId, SnapshotInfo>,
    events_rx: Option<UnboundedReceiver<BackendEvent>>,
    dials_rx: Option<UnboundedReceiver<GuestDial>>,
}

impl FakeBackend {
    /// Creates a fake backend with the given capabilities and guest handler.
    pub fn new(capabilities: BackendCapabilities, guest: GuestHandler) -> Self {
        let (event_tx, events_rx) = mpsc::unbounded_channel();
        let (dial_tx, dials_rx) = mpsc::unbounded_channel();
        Self {
            capabilities,
            guest,
            event_tx,
            dial_tx,
            state: Mutex::new(State {
                computers: HashMap::new(),
                snapshots: HashMap::new(),
                events_rx: Some(events_rx),
                dials_rx: Some(dials_rx),
            }),
        }
    }

    /// Capabilities reported by a default fake backend.
    pub fn default_capabilities() -> BackendCapabilities {
        BackendCapabilities {
            backend: "fake".to_owned(),
            isolation: IsolationLevel::Container,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: true,
            docker_in_guest: true,
        }
    }

    /// Injects an unsolicited event and applies it to the stored state.
    pub fn inject_event(&self, event: BackendEvent) {
        let BackendEvent::StateChanged { id, state } = &event;
        self.lock().computers.insert(*id, state.clone());
        let _ = self.event_tx.send(event);
    }

    /// Puts a computer into `Crashed` with `reason`, as if its process exited.
    pub fn crash(&self, id: ComputerId, reason: impl Into<String>) {
        self.lock().computers.insert(
            id,
            ComputerState::Crashed {
                reason: reason.into(),
            },
        );
    }

    /// Simulates a computer dialling `port` on its node, and returns the
    /// computer's end of the connection. The node's end appears on
    /// [`ComputeBackend::guest_dials`].
    pub fn inject_dial(&self, computer: ComputerId, port: u32) -> tokio::io::DuplexStream {
        let (guest, node) = tokio::io::duplex(64 * 1024);
        let _ = self.dial_tx.send(GuestDial {
            computer,
            port,
            stream: Box::new(node),
        });
        guest
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("state mutex poisoned")
    }
}

#[async_trait]
impl ComputeBackend for FakeBackend {
    fn capabilities(&self) -> &BackendCapabilities {
        &self.capabilities
    }

    async fn create(&self, id: ComputerId, _spec: ComputerSpec) -> BackendResult<()> {
        let mut state = self.lock();
        if let Some(current) = state.computers.get(&id) {
            return Err(BackendError::InvalidState(format!(
                "computer {id} already exists in state {current:?}"
            )));
        }
        state.computers.insert(id, ComputerState::Stopped);
        Ok(())
    }

    async fn start(&self, id: ComputerId) -> BackendResult<()> {
        let mut state = self.lock();
        let computer = state.computers.get_mut(&id).ok_or(BackendError::NotFound)?;
        let current = computer.clone();
        match current {
            ComputerState::Stopped
            | ComputerState::Paused
            | ComputerState::Suspended
            | ComputerState::Crashed { .. } => {
                *computer = ComputerState::Running;
                Ok(())
            }
            other => Err(BackendError::InvalidState(format!(
                "cannot start computer {id} from state {other:?}"
            ))),
        }
    }

    async fn stop(&self, id: ComputerId, mode: StopMode) -> BackendResult<()> {
        let mut state = self.lock();
        let computer = state.computers.get_mut(&id).ok_or(BackendError::NotFound)?;
        let current = computer.clone();
        let next = match (mode, &current) {
            (StopMode::Pause, ComputerState::Running) => ComputerState::Paused,
            (StopMode::Suspend, ComputerState::Running) => ComputerState::Suspended,
            (
                StopMode::Shutdown | StopMode::Kill,
                ComputerState::Running | ComputerState::Paused,
            ) => ComputerState::Stopped,
            _ => {
                return Err(BackendError::InvalidState(format!(
                    "cannot stop computer {id} with {mode:?} from state {current:?}"
                )));
            }
        };
        *computer = next;
        Ok(())
    }

    async fn destroy(&self, id: ComputerId) -> BackendResult<()> {
        self.lock().computers.remove(&id);
        Ok(())
    }

    async fn state(&self, id: ComputerId) -> BackendResult<ComputerState> {
        self.lock()
            .computers
            .get(&id)
            .cloned()
            .ok_or(BackendError::NotFound)
    }

    async fn snapshot(
        &self,
        id: ComputerId,
        snapshot: SnapshotId,
        include_memory: bool,
    ) -> BackendResult<SnapshotInfo> {
        let mut state = self.lock();
        let current = state
            .computers
            .get(&id)
            .cloned()
            .ok_or(BackendError::NotFound)?;
        if include_memory && !self.capabilities.memory_snapshot {
            return Err(BackendError::Unsupported("memory snapshot"));
        }
        if include_memory && current == ComputerState::Stopped {
            return Err(BackendError::InvalidState(format!(
                "cannot snapshot memory of computer {id} in state {current:?}"
            )));
        }
        let info = SnapshotInfo {
            id: snapshot,
            backend: "fake".to_owned(),
            engine_version: "0".to_owned(),
            arch: self.capabilities.arch,
            has_memory: include_memory,
            parent: None,
            size_bytes: 0,
        };
        state.snapshots.insert(snapshot, info.clone());
        Ok(info)
    }

    async fn delete_snapshot(&self, snapshot: SnapshotId) -> BackendResult<()> {
        self.lock().snapshots.remove(&snapshot);
        Ok(())
    }

    async fn connect_guest(&self, id: ComputerId) -> BackendResult<Box<dyn GuestStream>> {
        let current = self
            .lock()
            .computers
            .get(&id)
            .cloned()
            .ok_or(BackendError::NotFound)?;
        if current != ComputerState::Running {
            return Err(BackendError::InvalidState(format!(
                "cannot connect to guest of computer {id} in state {current:?}"
            )));
        }
        let (client, server) = tokio::io::duplex(64 * 1024);
        (self.guest)(id, server);
        Ok(Box::new(client))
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use sf_core::compute::{BootSource, EgressPolicy, Resources, Retention};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    fn echo_handler() -> GuestHandler {
        Arc::new(|_id, stream| {
            tokio::spawn(async move {
                let (mut reader, mut writer) = tokio::io::split(stream);
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        })
    }

    fn backend() -> FakeBackend {
        FakeBackend::new(FakeBackend::default_capabilities(), echo_handler())
    }

    async fn assert_invalid(result: BackendResult<()>, state: &str) {
        match result {
            Err(BackendError::InvalidState(message)) => {
                assert!(
                    message.contains(state),
                    "expected message {message:?} to name state {state:?}"
                );
            }
            other => panic!("expected invalid state error, got {other:?}"),
        }
    }

    #[test]
    fn default_capabilities_describe_fake_backend() {
        let caps = FakeBackend::default_capabilities();
        assert_eq!(caps.backend, "fake");
        assert_eq!(caps.isolation, IsolationLevel::Container);
        assert_eq!(caps.arch, Arch::X86_64);
        assert!(caps.disk_snapshot);
        assert!(caps.memory_snapshot);
        assert!(caps.pause);
        assert!(caps.fork);
        assert!(caps.docker_in_guest);
    }

    #[tokio::test]
    async fn injected_dial_reaches_guest_dials_and_carries_bytes() {
        let backend = FakeBackend::new(
            FakeBackend::default_capabilities(),
            Arc::new(|_id, stream| drop(stream)),
        );
        let mut dials = backend.guest_dials();
        let computer = ComputerId::new();

        let mut guest = backend.inject_dial(computer, 53);
        let dial = dials.next().await.expect("dial arrives");
        assert_eq!(dial.computer, computer);
        assert_eq!(dial.port, 53);

        let mut node = dial.stream;
        guest.write_all(b"ping").await.expect("guest writes");
        let mut buf = [0_u8; 4];
        node.read_exact(&mut buf).await.expect("node reads");
        assert_eq!(&buf, b"ping");
    }

    #[tokio::test]
    async fn happy_path_through_lifecycle() {
        let backend = backend();
        let id = ComputerId::new();

        backend.create(id, spec()).await.expect("create");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );

        backend.start(id).await.expect("start");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        backend.stop(id, StopMode::Pause).await.expect("pause");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Paused
        );

        backend.start(id).await.expect("resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Suspended
        );

        backend.start(id).await.expect("resume");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );

        backend
            .stop(id, StopMode::Shutdown)
            .await
            .expect("shutdown");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );

        backend.destroy(id).await.expect("destroy");
        assert!(matches!(
            backend.state(id).await,
            Err(BackendError::NotFound)
        ));
    }

    #[tokio::test]
    async fn create_rejects_duplicate_id() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        match backend.create(id, spec()).await {
            Err(BackendError::InvalidState(message)) => {
                assert!(message.contains("Running"), "message was {message:?}");
            }
            other => panic!("expected invalid state error, got {other:?}"),
        }
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
    }

    #[tokio::test]
    async fn start_rejects_running_computer() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        assert_invalid(backend.start(id).await, "Running").await;
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
    }

    #[tokio::test]
    async fn stop_rejects_invalid_modes_and_states() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");

        assert_invalid(backend.stop(id, StopMode::Pause).await, "Stopped").await;
        assert_invalid(backend.stop(id, StopMode::Suspend).await, "Stopped").await;
        assert_invalid(backend.stop(id, StopMode::Shutdown).await, "Stopped").await;
        assert_invalid(backend.stop(id, StopMode::Kill).await, "Stopped").await;

        backend.start(id).await.expect("start");
        backend.stop(id, StopMode::Pause).await.expect("pause");
        assert_invalid(backend.stop(id, StopMode::Pause).await, "Paused").await;
        assert_invalid(backend.stop(id, StopMode::Suspend).await, "Paused").await;
        backend.start(id).await.expect("resume");
        backend.stop(id, StopMode::Suspend).await.expect("suspend");
        assert_invalid(backend.stop(id, StopMode::Pause).await, "Suspended").await;
        assert_invalid(backend.stop(id, StopMode::Suspend).await, "Suspended").await;
        assert_invalid(backend.stop(id, StopMode::Shutdown).await, "Suspended").await;
        assert_invalid(backend.stop(id, StopMode::Kill).await, "Suspended").await;
    }

    #[tokio::test]
    async fn kill_and_shutdown_stop_running_or_paused_computers() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        backend.stop(id, StopMode::Kill).await.expect("kill");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );

        backend.start(id).await.expect("start");
        backend.stop(id, StopMode::Pause).await.expect("pause");
        backend
            .stop(id, StopMode::Shutdown)
            .await
            .expect("shutdown");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Stopped
        );
    }

    #[tokio::test]
    async fn start_from_crashed_computer_gives_running() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");
        backend.crash(id, "firecracker exited unexpectedly");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned()
            }
        );

        backend.start(id).await.expect("restart crashed computer");
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Running
        );
    }

    #[tokio::test]
    async fn destroy_succeeds_for_unknown_id() {
        let backend = backend();
        let id = ComputerId::new();
        backend.destroy(id).await.expect("destroy unknown");
    }

    #[tokio::test]
    async fn state_of_unknown_id_is_not_found() {
        let backend = backend();
        assert!(matches!(
            backend.state(ComputerId::new()).await,
            Err(BackendError::NotFound)
        ));
    }

    #[tokio::test]
    async fn snapshot_records_metadata_and_rejects_memory_snapshot_when_stopped() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");

        let stopped_memory = backend.snapshot(id, SnapshotId::new(), true).await;
        match stopped_memory {
            Err(BackendError::InvalidState(message)) => {
                assert!(message.contains("Stopped"), "message was {message:?}");
            }
            other => panic!("expected invalid state error, got {other:?}"),
        }

        let disk = backend
            .snapshot(id, SnapshotId::new(), false)
            .await
            .expect("disk snapshot");
        assert_eq!(disk.backend, "fake");
        assert_eq!(disk.engine_version, "0");
        assert_eq!(disk.arch, Arch::X86_64);
        assert!(!disk.has_memory);
        assert_eq!(disk.parent, None);
        assert_eq!(disk.size_bytes, 0);

        backend.start(id).await.expect("start");
        let snapshot_id = SnapshotId::new();
        let memory = backend
            .snapshot(id, snapshot_id, true)
            .await
            .expect("memory snapshot");
        assert_eq!(memory.id, snapshot_id);
        assert!(memory.has_memory);
        backend.delete_snapshot(snapshot_id).await.expect("delete");
        backend
            .delete_snapshot(SnapshotId::new())
            .await
            .expect("delete unknown");
    }

    #[tokio::test]
    async fn snapshot_memory_unsupported_when_capability_is_false() {
        let mut caps = FakeBackend::default_capabilities();
        caps.memory_snapshot = false;
        let backend = FakeBackend::new(caps, echo_handler());
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        assert!(matches!(
            backend.snapshot(id, SnapshotId::new(), true).await,
            Err(BackendError::Unsupported("memory snapshot"))
        ));
    }

    #[tokio::test]
    async fn connect_guest_round_trips_bytes_through_handler() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let mut stream = backend.connect_guest(id).await.expect("connect");
        stream.write_all(b"hello guest").await.expect("write");
        let mut buf = [0u8; 11];
        stream.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"hello guest");
    }

    #[tokio::test]
    async fn connect_guest_rejects_stopped_computer() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");

        match backend.connect_guest(id).await {
            Err(BackendError::InvalidState(message)) => {
                assert!(message.contains("Stopped"), "message was {message:?}");
            }
            Err(other) => panic!("expected invalid state error, got {other:?}"),
            Ok(_) => panic!("expected invalid state error, got a stream"),
        }
    }

    #[tokio::test]
    async fn inject_event_is_observed_and_updates_state() {
        let backend = backend();
        let id = ComputerId::new();
        backend.create(id, spec()).await.expect("create");
        backend.start(id).await.expect("start");

        let mut events = backend.events();
        let event = BackendEvent::StateChanged {
            id,
            state: ComputerState::Failed {
                reason: "boom".to_owned(),
            },
        };
        backend.inject_event(event.clone());
        assert_eq!(events.next().await, Some(event));
        assert_eq!(
            backend.state(id).await.expect("state"),
            ComputerState::Failed {
                reason: "boom".to_owned()
            }
        );

        let mut second = backend.events();
        assert_eq!(second.next().await, None);
    }
}
