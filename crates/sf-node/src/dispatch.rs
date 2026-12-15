//! Dispatch of node commands to a compute backend.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use sf_compute::{BackendError, ComputeBackend};
use sf_core::ids::ComputerId;
use sf_proto::node::{Command, CommandOutcome, ErrorCode};

const MAX_CACHED_COMMANDS: usize = 1024;
const SESSIONS_UNSUPPORTED: &str = "sessions are not supported by this node agent build";

/// Executes commands against a compute backend, caching outcomes by command id.
pub struct Dispatcher {
    backend: Arc<dyn ComputeBackend>,
    cache: Mutex<CommandCache>,
    computer_locks: Mutex<HashMap<ComputerId, Arc<tokio::sync::Mutex<()>>>>,
}

struct CommandCache {
    order: VecDeque<u64>,
    outcomes: HashMap<u64, CommandOutcome>,
}

impl Dispatcher {
    /// Creates a dispatcher backed by `backend`.
    pub fn new(backend: Arc<dyn ComputeBackend>) -> Self {
        Self {
            backend,
            cache: Mutex::new(CommandCache {
                order: VecDeque::new(),
                outcomes: HashMap::new(),
            }),
            computer_locks: Mutex::new(HashMap::new()),
        }
    }

    /// Handles one command, returning the cached outcome when `command_id` repeats.
    pub async fn handle(&self, command_id: u64, command: Command) -> CommandOutcome {
        // Commands for one computer run one at a time. A retry of a command
        // that is still running waits here, then finds the cached outcome.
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
                if let Err(error) = self.backend.create(computer_id, spec).await {
                    return error_outcome(error);
                }
                match self.backend.start(computer_id).await {
                    Ok(()) => CommandOutcome::Ok,
                    Err(error) => {
                        if let Err(cleanup_error) = self.backend.destroy(computer_id).await {
                            tracing::warn!(
                                computer_id = %computer_id,
                                error = %cleanup_error,
                                "failed to destroy computer after start failure"
                            );
                        }
                        error_outcome(error)
                    }
                }
            }
            Command::StartComputer { computer_id } => {
                unit_outcome(self.backend.start(computer_id).await)
            }
            Command::StopComputer { computer_id, mode } => {
                unit_outcome(self.backend.stop(computer_id, mode).await)
            }
            Command::DestroyComputer { computer_id } => {
                unit_outcome(self.backend.destroy(computer_id).await)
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
            Command::StartSession { .. }
            | Command::Prompt { .. }
            | Command::CancelRun { .. }
            | Command::RespondApproval { .. } => CommandOutcome::Error {
                code: ErrorCode::Unsupported,
                message: SESSIONS_UNSUPPORTED.to_owned(),
            },
        }
    }
}

fn command_computer_id(command: &Command) -> Option<ComputerId> {
    match command {
        Command::CreateComputer { computer_id, .. }
        | Command::StartComputer { computer_id }
        | Command::StopComputer { computer_id, .. }
        | Command::DestroyComputer { computer_id }
        | Command::SnapshotComputer { computer_id, .. }
        | Command::StartSession { computer_id, .. } => Some(*computer_id),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sf_compute::fake::FakeBackend;
    use sf_core::{
        compute::{
            BootSource, ComputerSpec, ComputerState, EgressPolicy, IsolationLevel, Resources,
            Retention, StopMode,
        },
        ids::{ApprovalId, ComputerId, RunId, SessionId, SnapshotId},
    };
    use sf_proto::node::CommandOutcome;

    use super::*;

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

    fn new_dispatcher(backend: Arc<FakeBackend>) -> Dispatcher {
        Dispatcher::new(backend)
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

        // A second run of the same create would fail with `InvalidState`.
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
    async fn session_commands_are_unsupported() {
        let dispatcher = new_dispatcher(backend());
        let session_id = SessionId::new();
        let commands = [
            Command::StartSession {
                computer_id: ComputerId::new(),
                session_id,
                agent: "opencode".to_owned(),
                model: "openai/gpt".to_owned(),
                gateway_url: "http://gateway".to_owned(),
                gateway_token: "token".to_owned(),
                cwd: "/workspace".to_owned(),
            },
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
            assert_eq!(
                outcome,
                CommandOutcome::Error {
                    code: ErrorCode::Unsupported,
                    message: "sessions are not supported by this node agent build".to_owned(),
                }
            );
        }
    }
}
