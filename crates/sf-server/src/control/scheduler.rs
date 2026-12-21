//! Scheduler: places pending computers on connected nodes.

use std::{sync::Arc, time::Duration};

use sf_core::{authz::Principal, compute::ComputerState, store::StoreResult};
use sf_db::{Computers, InstanceSettingsStore};
use sf_proto::node::{Command, CommandOutcome};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{
    placement::{PersonalPool, PlacementRequest, place_computer},
    secrets::SecretDeliverer,
};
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
        let db = self.computers.audit_log().db();
        let personal_nodes_enabled = InstanceSettingsStore::new(db.clone())
            .personal_nodes_enabled()
            .await?;
        let pending = self.computers.list_pending(PENDING_LIMIT).await?;
        let mut nodes = self.registry.list().await?;
        let mut assigned = 0;

        for computer in pending {
            let connected: Vec<NodeRecord> = nodes
                .iter()
                .filter(|node| self.hub.is_connected(node.node_id))
                .cloned()
                .collect();
            let owner = match computer.created_by {
                Principal::User(id) => Some(id),
                Principal::ServiceAccount(_) => None,
            };
            let personal_pool = match (personal_nodes_enabled, owner) {
                (true, Some(owner)) => sf_db::personal_pool(&db, computer.org_id, owner)
                    .await?
                    .map(|pool| PersonalPool {
                        pool_id: pool.pool_id,
                        preferred: pool.preferred,
                    }),
                _ => None,
            };
            let request = PlacementRequest {
                spec: &computer.spec,
                pool_id: computer.pool_id,
                owner,
                personal_pool,
                personal_nodes_enabled,
            };
            let Some(node_id) = place_computer(&request, &connected).map(|node| node.node_id)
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
        authz::Principal,
        compute::{Arch, BackendCapabilities, ComputerState, IsolationLevel, Resources},
        ids::{NodeId, PoolId},
        memory::MemoryEventBus,
        store::{EventBus, EventStore},
    };
    use sf_db::{
        AuditActor, AuditContext, Computers, Db, InstanceSettingsStore, NewComputer, PgEventStore,
        Sessions, Tenancy, test_db,
    };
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

        async fn wait_online_in_pool(&self, pool: PoolId) -> NodeId {
            wait_until(
                || async {
                    self.registry
                        .list()
                        .await
                        .expect("lists nodes")
                        .iter()
                        .any(|node| {
                            node.pool_id == pool
                                && node.online
                                && self.hub.is_connected(node.node_id)
                        })
                },
                WAIT_TIMEOUT,
            )
            .await;
            self.registry
                .list()
                .await
                .expect("lists nodes")
                .into_iter()
                .find(|node| {
                    node.pool_id == pool && node.online && self.hub.is_connected(node.node_id)
                })
                .expect("online node in pool")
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

    async fn personal_setup(
        env: &TestEnv,
        org: sf_core::ids::OrgId,
        user: sf_core::ids::UserId,
    ) -> (PoolId, String) {
        let pg = PgNodeRegistry::new(env.db.clone());
        let pool = pg
            .ensure_personal_pool(org, user)
            .await
            .expect("ensures personal pool");
        let token = pg
            .create_join_token(pool, time::Duration::minutes(5))
            .await
            .expect("creates personal join token");
        (pool, token)
    }

    #[tokio::test]
    async fn owner_computer_prefers_personal_node_and_keeps_its_pool() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (personal_pool, token) = personal_setup(&env, org, user).await;
        let backend = test_backend();
        let identity = IdentityFile::new("scheduler-personal");
        let personal = spawn_node(
            env.url.clone(),
            &identity,
            Some(token),
            Arc::clone(&backend),
        );
        let personal_id = env.wait_online_in_pool(personal_pool).await;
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
                        row.state == ComputerState::Running && row.node_id == Some(personal_id)
                    })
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
        assert_eq!(row.node_id, Some(personal_id));
        assert_eq!(row.pool_id, env.pool);

        personal.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn personal_node_is_not_used_for_other_users_or_service_accounts() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (personal_pool, token) = personal_setup(&env, org, user).await;
        let backend = test_backend();
        let identity = IdentityFile::new("scheduler-personal-only");
        let personal = spawn_node(
            env.url.clone(),
            &identity,
            Some(token),
            Arc::clone(&backend),
        );
        let _personal_id = env.wait_online_in_pool(personal_pool).await;

        let other = Tenancy::new(env.db.clone())
            .create_user("other-scheduler@example.com", "Other", false)
            .await
            .expect("creates other user");
        let other_computer =
            create_computer(&env.db, env.pool, org, project, other.id, test_spec()).await;
        let service_account = sf_core::ids::ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(org.as_uuid())
            .bind("scheduler-bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");
        let service_computer = env
            .computers
            .create(NewComputer {
                org_id: org,
                project_id: project,
                pool_id: env.pool,
                name: None,
                spec: test_spec(),
                created_by: Principal::ServiceAccount(service_account),
                requested_by: None,
            })
            .await
            .expect("creates service account computer");

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 0);
        for computer in [other_computer.id, service_computer.id] {
            let row = env
                .computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Pending);
            assert_eq!(row.node_id, None);
        }

        personal.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn personal_node_falls_back_to_shared_when_disabled_or_not_preferred() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (personal_pool, token) = personal_setup(&env, org, user).await;
        let personal_backend = test_backend();
        let personal_identity = IdentityFile::new("scheduler-personal-fallback");
        let personal = spawn_node(
            env.url.clone(),
            &personal_identity,
            Some(token),
            personal_backend,
        );
        let _personal_id = env.wait_online_in_pool(personal_pool).await;
        let shared_backend = test_backend();
        let shared_identity = IdentityFile::new("scheduler-shared-fallback");
        let shared = spawn_node(
            env.url.clone(),
            &shared_identity,
            Some(env.join_token.clone()),
            shared_backend,
        );
        let shared_id = env.wait_online_in_pool(env.pool).await;

        InstanceSettingsStore::new(env.db.clone())
            .set_personal_nodes_enabled_audited(false, AuditActor::System, &AuditContext::default())
            .await
            .expect("disables personal nodes");
        let disabled_computer =
            create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(disabled_computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.node_id == Some(shared_id))
            },
            WAIT_TIMEOUT,
        )
        .await;

        InstanceSettingsStore::new(env.db.clone())
            .set_personal_nodes_enabled_audited(true, AuditActor::System, &AuditContext::default())
            .await
            .expect("enables personal nodes");
        PgNodeRegistry::new(env.db.clone())
            .set_personal_preferred_audited(
                org,
                user,
                false,
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("updates preference");
        let not_preferred_computer =
            create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(not_preferred_computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.node_id == Some(shared_id))
            },
            WAIT_TIMEOUT,
        )
        .await;

        shared.stop().await.expect("node stops");
        personal.stop().await.expect("node stops");
    }

    fn backend_with(capabilities: BackendCapabilities) -> Arc<FakeBackend> {
        let guest: sf_compute::fake::GuestHandler = Arc::new(|_id, stream| drop(stream));
        Arc::new(FakeBackend::new(capabilities, guest))
    }

    #[tokio::test]
    async fn personal_node_below_isolation_or_with_wrong_arch_is_skipped() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (personal_pool, token) = personal_setup(&env, org, user).await;
        let mut weak_caps = BackendCapabilities {
            backend: "fake".to_owned(),
            isolation: IsolationLevel::MicroVm,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: false,
            docker_in_guest: false,
        };
        weak_caps.isolation = IsolationLevel::Container;
        let weak_identity = IdentityFile::new("scheduler-personal-weak");
        let weak = spawn_node(
            env.url.clone(),
            &weak_identity,
            Some(token),
            backend_with(weak_caps),
        );
        env.wait_online_in_pool(personal_pool).await;
        let second_token = PgNodeRegistry::new(env.db.clone())
            .create_join_token(personal_pool, time::Duration::minutes(5))
            .await
            .expect("creates second personal join token");
        let mut wrong_arch_caps = BackendCapabilities {
            backend: "fake".to_owned(),
            isolation: IsolationLevel::MicroVm,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: false,
            docker_in_guest: false,
        };
        wrong_arch_caps.arch = Arch::Aarch64;
        let wrong_identity = IdentityFile::new("scheduler-personal-arch");
        let wrong = spawn_node(
            env.url.clone(),
            &wrong_identity,
            Some(second_token),
            backend_with(wrong_arch_caps),
        );
        wait_until(
            || async {
                env.registry
                    .list()
                    .await
                    .expect("lists nodes")
                    .iter()
                    .filter(|node| node.pool_id == personal_pool && node.online)
                    .count()
                    >= 2
            },
            WAIT_TIMEOUT,
        )
        .await;
        let mut shared_caps = BackendCapabilities {
            backend: "fake".to_owned(),
            isolation: IsolationLevel::MicroVm,
            arch: Arch::X86_64,
            disk_snapshot: true,
            memory_snapshot: true,
            pause: true,
            fork: false,
            docker_in_guest: false,
        };
        shared_caps.isolation = IsolationLevel::MicroVm;
        let shared_identity = IdentityFile::new("scheduler-shared-unfit");
        let shared = spawn_node(
            env.url.clone(),
            &shared_identity,
            Some(env.join_token.clone()),
            backend_with(shared_caps),
        );
        let shared_id = env.wait_online_in_pool(env.pool).await;

        let mut spec = test_spec();
        spec.min_isolation = IsolationLevel::MicroVm;
        spec.arch = Some(Arch::X86_64);
        let computer = create_computer(&env.db, env.pool, org, project, user, spec).await;
        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.node_id == Some(shared_id))
            },
            WAIT_TIMEOUT,
        )
        .await;

        shared.stop().await.expect("node stops");
        wrong.stop().await.expect("node stops");
        weak.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn personal_node_falls_back_to_shared_when_offline() {
        let Some(db) = test_db().await else { return };
        let env = TestEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let (_personal_pool, _token) = personal_setup(&env, org, user).await;
        let shared_backend = test_backend();
        let shared_identity = IdentityFile::new("scheduler-shared-offline");
        let shared = spawn_node(
            env.url.clone(),
            &shared_identity,
            Some(env.join_token.clone()),
            shared_backend,
        );
        let shared_id = env.wait_online_in_pool(env.pool).await;
        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;

        let assigned = env.scheduler().run_once().await.expect("runs once");
        assert_eq!(assigned, 1);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.node_id == Some(shared_id))
            },
            WAIT_TIMEOUT,
        )
        .await;

        shared.stop().await.expect("node stops");
    }
}
