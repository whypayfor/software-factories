//! Scheduler: places pending computers on connected nodes.

use std::{sync::Arc, time::Duration};

use sf_core::{compute::ComputerState, store::StoreResult};
use sf_db::Computers;
use sf_proto::node::{Command, CommandOutcome};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{placement::pick_node, secrets::SecretDeliverer};
use crate::nodes::{NodeHub, NodeRecord, NodeRegistry};

const PENDING_LIMIT: u32 = 50;
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const CREATE_TIMEOUT: Duration = Duration::from_secs(120);

/// Places pending computers on nodes and sends them create commands.
pub struct Scheduler {
    computers: Arc<Computers>,
    registry: Arc<dyn NodeRegistry>,
    hub: NodeHub,
    secret_delivery: Option<Arc<SecretDeliverer>>,
}

impl Scheduler {
    /// Creates a scheduler backed by computer storage, a node registry and a hub.
    pub fn new(computers: Computers, registry: Arc<dyn NodeRegistry>, hub: NodeHub) -> Self {
        Self {
            computers: Arc::new(computers),
            registry,
            hub,
            secret_delivery: None,
        }
    }

    /// Attaches the deliverer that sends secrets after a node accepts a computer.
    pub fn with_secret_delivery(mut self, delivery: Arc<SecretDeliverer>) -> Self {
        self.secret_delivery = Some(delivery);
        self
    }

    /// Runs one placement pass and returns how many computers were assigned.
    pub async fn run_once(&self) -> StoreResult<usize> {
        let pending = self.computers.list_pending(PENDING_LIMIT).await?;
        let mut nodes = self.registry.list().await?;
        let mut assigned = 0;

        for computer in pending {
            let connected: Vec<NodeRecord> = nodes
                .iter()
                .filter(|node| self.hub.is_connected(node.node_id))
                .cloned()
                .collect();
            let Some(node_id) =
                pick_node(&computer.spec, computer.pool_id, &connected).map(|node| node.node_id)
            else {
                continue;
            };

            if !self.computers.assign_node(computer.id, node_id).await? {
                continue;
            }

            if let Some(node) = nodes.iter_mut().find(|node| node.node_id == node_id) {
                node.capacity.vcpus_free = node
                    .capacity
                    .vcpus_free
                    .saturating_sub(u32::from(computer.spec.resources.vcpus));
                node.capacity.memory_mib_free = node
                    .capacity
                    .memory_mib_free
                    .saturating_sub(u64::from(computer.spec.resources.memory_mib));
                node.capacity.disk_gib_free = node
                    .capacity
                    .disk_gib_free
                    .saturating_sub(u64::from(computer.spec.resources.disk_gib));
            }

            assigned += 1;
            let computers = Arc::clone(&self.computers);
            let hub = self.hub.clone();
            let secret_delivery = self.secret_delivery.clone();
            let computer_id = computer.id;
            let spec = computer.spec;
            tokio::spawn(async move {
                let outcome = hub
                    .send_command(
                        node_id,
                        Command::CreateComputer { computer_id, spec },
                        CREATE_TIMEOUT,
                    )
                    .await;
                let failure = match outcome {
                    Ok(CommandOutcome::Ok) => {
                        if let Some(delivery) = secret_delivery
                            && let Err(error) = delivery.deliver_computer(computer_id).await
                        {
                            warn!(
                                node_id = %node_id,
                                computer_id = %computer_id,
                                error = %error,
                                "failed to deliver computer secrets"
                            );
                        }
                        None
                    }
                    Ok(CommandOutcome::Error { message, .. }) => Some(message),
                    Ok(CommandOutcome::Snapshot(_)) => {
                        Some("unexpected snapshot outcome from create".to_owned())
                    }
                    Err(error) => Some(error.to_string()),
                };
                if let Some(reason) = failure {
                    warn!(
                        node_id = %node_id,
                        computer_id = %computer_id,
                        reason = %reason,
                        "failed to create computer on node"
                    );
                    if let Err(error) = computers
                        .set_state(computer_id, &ComputerState::Failed { reason })
                        .await
                    {
                        warn!(
                            node_id = %node_id,
                            computer_id = %computer_id,
                            error = %error,
                            "failed to mark computer failed"
                        );
                    }
                }
            });
        }

        Ok(assigned)
    }

    /// Runs placement passes every 500 ms until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = self.run_once().await {
                warn!(error = %error, "scheduler pass failed");
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{ComputerState, IsolationLevel, Resources},
        ids::{NodeId, PoolId},
        memory::MemoryEventBus,
        store::{EventBus, EventStore},
    };
    use sf_db::{Computers, Db, PgEventStore, Sessions, test_db};
    use tokio::{net::TcpListener, task::JoinHandle};

    use super::Scheduler;
    use crate::{
        control::{
            ingest::ControlEvents,
            test_support::{
                IdentityFile, RunningNode, WAIT_TIMEOUT, create_computer, fixtures, spawn_node,
                test_backend, test_spec, wait_until,
            },
        },
        nodes::{HubConfig, NodeHub, NodeRegistry, router},
        pg::PgNodeRegistry,
    };

    struct Server {
        task: JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct TestEnv {
        db: Db,
        computers: Computers,
        hub: NodeHub,
        registry: Arc<dyn NodeRegistry>,
        pool: PoolId,
        join_token: String,
        url: String,
        identity: IdentityFile,
        _server: Server,
    }

    impl TestEnv {
        async fn start(db: Db) -> Self {
            let pg_registry = PgNodeRegistry::new(db.clone());
            let pool = pg_registry
                .create_pool(None, "default")
                .await
                .expect("creates pool");
            let join_token = pg_registry
                .create_join_token(pool, time::Duration::minutes(5))
                .await
                .expect("creates join token");
            let registry: Arc<dyn NodeRegistry> = Arc::new(pg_registry);
            let computers = Computers::new(db.clone());
            let sessions = Sessions::new(db.clone());
            let event_store: Arc<dyn EventStore> = Arc::new(PgEventStore::new(db.clone()));
            let event_bus: Arc<dyn EventBus> = Arc::new(MemoryEventBus::default());
            let events = Arc::new(ControlEvents::new(
                Computers::new(db.clone()),
                sessions,
                event_store,
                event_bus,
                Duration::from_millis(200),
            ));
            let hub = NodeHub::new(
                registry.clone(),
                events.clone(),
                HubConfig {
                    heartbeat_secs: 1,
                    lease_secs: 120,
                },
            );
            events.set_hub(hub.clone());
            let app = router(hub.clone());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds test listener");
            let addr = listener.local_addr().expect("test listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                db,
                computers,
                hub,
                registry,
                pool,
                join_token,
                url: format!("ws://{addr}/v1/node/connect"),
                identity: IdentityFile::new("scheduler"),
                _server: Server { task },
            }
        }

        fn scheduler(&self) -> Scheduler {
            Scheduler::new(
                Computers::new(self.db.clone()),
                self.registry.clone(),
                self.hub.clone(),
            )
        }

        fn spawn_node(&self, backend: Arc<FakeBackend>) -> RunningNode {
            spawn_node(
                self.url.clone(),
                &self.identity,
                Some(self.join_token.clone()),
                backend,
            )
        }

        async fn wait_node_online(&self) -> NodeId {
            wait_until(
                || async {
                    let listed = self.registry.list().await.expect("lists nodes");
                    listed
                        .iter()
                        .any(|node| node.online && self.hub.is_connected(node.node_id))
                },
                WAIT_TIMEOUT,
            )
            .await;
            self.registry
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| node.online && self.hub.is_connected(node.node_id))
                .expect("online node")
                .node_id
        }
    }

    #[tokio::test]
    async fn pending_computer_becomes_running_after_run_once_and_node_report() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let (org, project, user) = fixtures(&env.db).await;
        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| {
                        row.state == ComputerState::Running && row.node_id == Some(node_id)
                    })
            },
            WAIT_TIMEOUT,
        )
        .await;

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn pending_computer_stays_pending_without_a_node() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 0);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Pending);
        assert_eq!(row.node_id, None);
    }

    #[tokio::test]
    async fn microvm_spec_is_not_placed_on_container_node() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let _node_id = env.wait_node_online().await;
        let (org, project, user) = fixtures(&env.db).await;
        let mut spec = test_spec();
        spec.min_isolation = IsolationLevel::MicroVm;
        let computer = create_computer(&env.db, env.pool, org, project, user, spec).await;

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 0);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Pending);
        assert_eq!(row.node_id, None);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn one_pass_does_not_place_two_four_vcpu_computers_on_four_vcpu_node() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let _node_id = env.wait_node_online().await;
        let (org, project, user) = fixtures(&env.db).await;
        let mut spec = test_spec();
        spec.resources = Resources {
            vcpus: 4,
            memory_mib: 1024,
            disk_gib: 1,
        };
        let first = create_computer(&env.db, env.pool, org, project, user, spec.clone()).await;
        let second = create_computer(&env.db, env.pool, org, project, user, spec).await;

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                let first_row = env
                    .computers
                    .get(first.id)
                    .await
                    .expect("gets first")
                    .expect("first exists");
                let second_row = env
                    .computers
                    .get(second.id)
                    .await
                    .expect("gets second")
                    .expect("second exists");
                (first_row.state == ComputerState::Running
                    && second_row.state == ComputerState::Pending)
                    || (second_row.state == ComputerState::Running
                        && first_row.state == ComputerState::Pending)
            },
            WAIT_TIMEOUT,
        )
        .await;

        let first_row = env
            .computers
            .get(first.id)
            .await
            .expect("gets first")
            .expect("first exists");
        let second_row = env
            .computers
            .get(second.id)
            .await
            .expect("gets second")
            .expect("second exists");
        let placed = [first_row, second_row]
            .into_iter()
            .filter(|row| row.state == ComputerState::Running)
            .count();
        assert_eq!(placed, 1);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn failed_create_on_node_marks_computer_failed_with_message() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let _node_id = env.wait_node_online().await;
        let (org, project, user) = fixtures(&env.db).await;
        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        backend
            .create(computer.id, test_spec())
            .await
            .expect("pre-creates on backend");
        backend
            .start(computer.id)
            .await
            .expect("pre-starts on backend");

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| matches!(row.state, ComputerState::Failed { .. }))
            },
            WAIT_TIMEOUT,
        )
        .await;

        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        match row.state {
            ComputerState::Failed { reason } => {
                assert!(reason.contains("already exists"), "reason was {reason:?}");
            }
            other => panic!("expected failed computer, got {other:?}"),
        }

        node.stop().await.expect("node stops");
    }
}
