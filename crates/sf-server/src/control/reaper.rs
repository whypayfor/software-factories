//! Reaper: destroys ephemeral computers whose sessions ended or whose TTL passed.

use std::{sync::Arc, time::Duration};

use sf_core::{
    compute::Retention,
    ids::ComputerId,
    session::{EventBody, NewSessionEvent, SessionStatus},
    store::{BusMessage, EventBus, EventStore, StoreResult},
};
use sf_db::{AuditActor, AuditContext, Computers, Sessions};
use sf_proto::node::{Command, CommandOutcome};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::nodes::NodeHub;

const DESTROY_TIMEOUT: Duration = Duration::from_secs(30);
const REAP_INTERVAL: Duration = Duration::from_secs(5);
const GOAL_AGENT_IDLE_MINUTES: i64 = 30;

/// Destroys ephemeral computers that are idle or past their TTL.
pub struct Reaper {
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    event_store: Arc<dyn EventStore>,
    event_bus: Arc<dyn EventBus>,
    hub: NodeHub,
}

impl Reaper {
    /// Creates a reaper from storage handles and the node hub.
    pub fn new(
        computers: Computers,
        sessions: Sessions,
        event_store: Arc<dyn EventStore>,
        event_bus: Arc<dyn EventBus>,
        hub: NodeHub,
    ) -> Self {
        Self {
            computers: Arc::new(computers),
            sessions: Arc::new(sessions),
            event_store,
            event_bus,
            hub,
        }
    }

    /// Reaps eligible ephemeral computers and returns how many were destroyed.
    pub async fn run_once(&self) -> StoreResult<usize> {
        self.end_idle_goal_agents().await?;
        let computers = self.computers.list_live_ephemeral().await?;
        let now = OffsetDateTime::now_utc();
        let mut reaped = 0;

        for computer in computers {
            let ttl_expired = match computer.spec.retention {
                Retention::Ephemeral { ttl_secs } => {
                    let ttl = i64::try_from(ttl_secs).unwrap_or(i64::MAX);
                    now - computer.created_at > time::Duration::seconds(ttl)
                }
                Retention::Persistent { .. } => false,
            };
            let sessions = self.sessions.list_on_computer(computer.id).await?;
            let all_terminal =
                !sessions.is_empty() && sessions.iter().all(|session| session.status.is_terminal());
            let session_owned = self.computers.is_session_owned(computer.id).await?;
            if !ttl_expired && !(all_terminal && session_owned) {
                continue;
            }
            let node = match computer.node_id {
                Some(node) => {
                    if !self.hub.is_connected(node) {
                        continue;
                    }
                    Some(node)
                }
                None => None,
            };
            if ttl_expired {
                self.end_active_sessions(computer.id, "computer ttl expired")
                    .await?;
            }
            if let Some(node) = node {
                match self
                    .hub
                    .send_command(
                        node,
                        Command::DestroyComputer {
                            computer_id: computer.id,
                        },
                        DESTROY_TIMEOUT,
                    )
                    .await
                {
                    Ok(CommandOutcome::Ok | CommandOutcome::Snapshot(_)) => {}
                    Ok(CommandOutcome::Error { message, .. }) => {
                        warn!(
                            computer_id = %computer.id,
                            node_id = %node,
                            message = %message,
                            "node failed to destroy reaped computer"
                        );
                        continue;
                    }
                    Err(error) => {
                        warn!(
                            computer_id = %computer.id,
                            node_id = %node,
                            error = %error,
                            "failed to send destroy command to node"
                        );
                        continue;
                    }
                }
            }
            let context = AuditContext {
                computer_id: Some(computer.id),
                ..AuditContext::default()
            };
            self.computers
                .delete_audited(
                    computer.id,
                    serde_json::json!({
                        "reason": if ttl_expired { "ttl_expired" } else { "session_ended" },
                    }),
                    AuditActor::System,
                    &context,
                )
                .await?;
            reaped += 1;
        }
        Ok(reaped)
    }

    /// Reaps ephemeral computers every 5 seconds until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(0) => {}
                Ok(count) => info!(count, "reaped ephemeral computers"),
                Err(error) => warn!(error = %error, "reaper pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(REAP_INTERVAL) => {}
            }
        }
    }

    async fn end_idle_goal_agents(&self) -> StoreResult<()> {
        let cutoff = OffsetDateTime::now_utc() - time::Duration::minutes(GOAL_AGENT_IDLE_MINUTES);
        let idle = self.sessions.list_idle_goal_agents(cutoff).await?;
        let reason = "idle for 30 minutes";
        for session in idle {
            let event = NewSessionEvent {
                run_id: None,
                ts: OffsetDateTime::now_utc(),
                body: EventBody::SessionEnded {
                    status: SessionStatus::Completed,
                    reason: Some(reason.to_owned()),
                },
            };
            let stored = self.event_store.append(session.id, vec![event]).await?;
            if let Some(last) = stored.last()
                && let Err(error) = self
                    .event_bus
                    .publish(session.id, BusMessage::Appended { last_seq: last.seq })
                    .await
            {
                warn!(
                    session_id = %session.id,
                    error = %error,
                    "failed to publish idle goal agent end"
                );
            }
            if let Err(error) = self
                .sessions
                .set_status_ended(session.id, SessionStatus::Completed, Some(reason))
                .await
            {
                warn!(
                    session_id = %session.id,
                    error = %error,
                    "failed to mark idle goal agent completed"
                );
            }
        }
        Ok(())
    }

    async fn end_active_sessions(&self, computer_id: ComputerId, reason: &str) -> StoreResult<()> {
        let active = self.sessions.list_active_on_computer(computer_id).await?;
        for session in active {
            let event = NewSessionEvent {
                run_id: None,
                ts: OffsetDateTime::now_utc(),
                body: EventBody::SessionEnded {
                    status: SessionStatus::Failed,
                    reason: Some(reason.to_owned()),
                },
            };
            let stored = self.event_store.append(session.id, vec![event]).await?;
            if let Some(last) = stored.last()
                && let Err(error) = self
                    .event_bus
                    .publish(session.id, BusMessage::Appended { last_seq: last.seq })
                    .await
            {
                warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to publish session end"
                );
            }
            if let Err(error) = self
                .sessions
                .set_status_ended(session.id, SessionStatus::Failed, Some(reason))
                .await
            {
                warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to mark session failed"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        compute::{ComputerState, Retention},
        memory::MemoryEventBus,
        store::{EventBus, EventStore},
    };
    use sf_db::{Computers, Db, PgEventStore, Sessions, test_db};
    use sf_proto::node::{Command, CommandOutcome};
    use tokio::task::JoinHandle;

    use super::Reaper;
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

    struct ReaperEnv {
        db: Db,
        computers: Computers,
        event_store: Arc<dyn EventStore>,
        event_bus: Arc<dyn EventBus>,
        hub: NodeHub,
        registry: Arc<dyn NodeRegistry>,
        pool: sf_core::ids::PoolId,
        join_token: String,
        url: String,
        identity: IdentityFile,
        _server: Server,
    }

    impl ReaperEnv {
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
            let event_store: Arc<dyn EventStore> = Arc::new(PgEventStore::new(db.clone()));
            let event_bus: Arc<dyn EventBus> = Arc::new(MemoryEventBus::default());
            let events = Arc::new(ControlEvents::new(
                Computers::new(db.clone()),
                Sessions::new(db.clone()),
                event_store.clone(),
                event_bus.clone(),
                Duration::from_secs(30),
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
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds listener");
            let addr = listener.local_addr().expect("listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                db,
                computers,
                event_store,
                event_bus,
                hub,
                registry,
                pool,
                join_token,
                url: format!("ws://{addr}/v1/node/connect"),
                identity: IdentityFile::new("reaper"),
                _server: Server { task },
            }
        }

        fn reaper(&self) -> Reaper {
            Reaper::new(
                Computers::new(self.db.clone()),
                Sessions::new(self.db.clone()),
                self.event_store.clone(),
                self.event_bus.clone(),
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

        async fn wait_node_online(&self) -> sf_core::ids::NodeId {
            wait_until(
                || async {
                    self.registry
                        .list()
                        .await
                        .expect("lists nodes")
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
    async fn reaper_skips_offline_node_and_destroys_after_reconnect() {
        let Some(db) = test_db().await else { return };
        let env = ReaperEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;

        let mut spec = test_spec();
        spec.retention = Retention::Ephemeral { ttl_secs: 0 };
        let computer = create_computer(&env.db, env.pool, org, project, user, spec.clone()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
                .await
                .expect("assigns node")
        );
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id: computer.id,
                    spec,
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("create command completes");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;

        assert!(env.hub.disconnect_node(node_id));
        wait_until(|| async { !env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;

        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 0);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        assert_eq!(
            backend.state(computer.id).await.expect("backend state"),
            ComputerState::Running
        );

        wait_until(|| async { env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;

        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 1);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Destroyed);
        assert!(backend.state(computer.id).await.is_err());

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reaper_honours_custom_ttl() {
        let Some(db) = test_db().await else { return };
        let env = ReaperEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let mut spec = test_spec();
        spec.retention = Retention::Ephemeral { ttl_secs: 120 };
        let computer = create_computer(&env.db, env.pool, org, project, user, spec).await;

        let created = time::OffsetDateTime::now_utc() - time::Duration::seconds(60);
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(computer.id.as_uuid())
            .bind(created)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
        assert_eq!(env.reaper().run_once().await.expect("reaps"), 0);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Pending);

        let expired = time::OffsetDateTime::now_utc() - time::Duration::seconds(121);
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(computer.id.as_uuid())
            .bind(expired)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
        assert_eq!(env.reaper().run_once().await.expect("reaps"), 1);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Destroyed);
    }

    #[tokio::test]
    async fn reaper_destroys_a_suspended_ephemeral_computer() {
        let Some(db) = test_db().await else { return };
        let env = ReaperEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let mut spec = test_spec();
        spec.retention = Retention::Ephemeral { ttl_secs: 0 };
        let computer = create_computer(&env.db, env.pool, org, project, user, spec.clone()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
                .await
                .expect("assigns node")
        );
        let outcome = env
            .hub
            .send_command(
                node_id,
                Command::CreateComputer {
                    computer_id: computer.id,
                    spec,
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("create command completes");
        assert_eq!(outcome, CommandOutcome::Ok);
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;
        backend
            .stop(computer.id, sf_core::compute::StopMode::Suspend)
            .await
            .expect("suspends backend computer");
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );

        assert_eq!(env.reaper().run_once().await.expect("reaps"), 1);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Destroyed);
        assert!(backend.state(computer.id).await.is_err());

        node.stop().await.expect("node stops");
    }
}
