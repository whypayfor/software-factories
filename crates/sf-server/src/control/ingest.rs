//! Ingestion of node reports into storage, sessions and the event bus.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use sf_core::{
    ids::{ComputerId, NodeId, SessionId},
    session::{EventBody, NewSessionEvent, SessionEvent, SessionStatus},
    store::{BusMessage, EventBus, EventStore, StoreError},
};
use sf_db::{Computers, Sessions};
use sf_proto::node::ComputerReport;
use time::OffsetDateTime;
use tracing::warn;

use crate::nodes::{NodeEvents, NodeHub};

/// Handles node reports and node loss for the control plane.
#[derive(Clone)]
pub struct ControlEvents {
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    event_store: Arc<dyn EventStore>,
    event_bus: Arc<dyn EventBus>,
    node_loss_grace: Duration,
    hub: Arc<Mutex<Option<NodeHub>>>,
    /// Per-session facts needed on the hot path, so a message delta does not
    /// cost a database query. Entries are dropped when a session ends.
    session_cache: Arc<Mutex<HashMap<SessionId, CachedSession>>>,
}

#[derive(Clone, Copy)]
struct CachedSession {
    /// Node hosting the session's computer when the entry was loaded.
    node: NodeId,
    /// Sequence number of the last stored event.
    last_seq: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn status_for_event(body: &EventBody) -> Option<SessionStatus> {
    match body {
        EventBody::SessionStarted { .. }
        | EventBody::RunCompleted { .. }
        | EventBody::RunFailed { .. } => Some(SessionStatus::Idle),
        EventBody::RunStarted => Some(SessionStatus::Running),
        EventBody::ApprovalRequested { .. } => Some(SessionStatus::AwaitingApproval),
        EventBody::ApprovalResolved { .. } => Some(SessionStatus::Running),
        EventBody::SessionEnded { status, .. } => Some(*status),
        _ => None,
    }
}

fn end_reason(state: &sf_core::compute::ComputerState) -> Option<String> {
    match state {
        sf_core::compute::ComputerState::Failed { reason } if reason.is_empty() => {
            Some("computer failed".to_owned())
        }
        sf_core::compute::ComputerState::Failed { reason } => {
            Some(format!("computer failed: {reason}"))
        }
        sf_core::compute::ComputerState::Destroyed => Some("computer destroyed".to_owned()),
        sf_core::compute::ComputerState::Stopped => Some("computer stopped".to_owned()),
        _ => None,
    }
}

impl ControlEvents {
    /// Creates a handler from storage handles and the node loss grace period.
    pub fn new(
        computers: Computers,
        sessions: Sessions,
        event_store: Arc<dyn EventStore>,
        event_bus: Arc<dyn EventBus>,
        node_loss_grace: Duration,
    ) -> Self {
        Self {
            computers: Arc::new(computers),
            sessions: Arc::new(sessions),
            event_store,
            event_bus,
            node_loss_grace,
            hub: Arc::new(Mutex::new(None)),
            session_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns the cached facts for `session` if `node` is the node hosting
    /// its computer, loading them on first use.
    ///
    /// Nodes are not trusted to name arbitrary sessions: a node in one org's
    /// private pool must not be able to write into another org's session.
    async fn session_on_node(&self, node: NodeId, session: SessionId) -> Option<CachedSession> {
        if let Some(cached) = lock(&self.session_cache).get(&session).copied()
            && cached.node == node
        {
            return Some(cached);
        }
        let computer_id = match self.sessions.get(session).await {
            Ok(Some(row)) => row.computer_id?,
            Ok(None) => return None,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to load session");
                return None;
            }
        };
        let hosting_node = match self.computers.get(computer_id).await {
            Ok(Some(row)) => row.node_id?,
            Ok(None) => return None,
            Err(error) => {
                warn!(computer_id = %computer_id, error = %error, "failed to load computer");
                return None;
            }
        };
        if hosting_node != node {
            return None;
        }
        let last_seq = match self.event_store.last_seq(session).await {
            Ok(last_seq) => last_seq,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to read session last seq");
                return None;
            }
        };
        let cached = CachedSession { node, last_seq };
        lock(&self.session_cache).insert(session, cached);
        Some(cached)
    }

    fn remember_last_seq(&self, session: SessionId, last_seq: u64) {
        if let Some(cached) = lock(&self.session_cache).get_mut(&session) {
            cached.last_seq = last_seq;
        }
    }

    fn forget_session(&self, session: SessionId) {
        lock(&self.session_cache).remove(&session);
    }

    /// Whether `node` is the node the computer is assigned to.
    async fn computer_on_node(&self, node: NodeId, computer: ComputerId) -> bool {
        match self.computers.get(computer).await {
            Ok(Some(row)) => row.node_id == Some(node),
            Ok(None) => false,
            Err(error) => {
                warn!(computer_id = %computer, error = %error, "failed to load computer");
                false
            }
        }
    }

    /// Attaches the node hub used to check whether a node reconnected.
    pub fn set_hub(&self, hub: NodeHub) {
        *lock(&self.hub) = Some(hub);
    }

    async fn maybe_end_idle_session(
        &self,
        session: SessionId,
        status: SessionStatus,
        reason: Option<String>,
    ) {
        match self.sessions.end_when_idle(session).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to read session end_when_idle");
                return;
            }
        }
        match self.sessions.has_pending_prompt(session).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to check pending prompts");
                return;
            }
        }
        match self.sessions.get(session).await {
            Ok(Some(row)) if !row.status.is_terminal() => {}
            Ok(_) => return,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to load session before ending");
                return;
            }
        }
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionEnded { status, reason },
        };
        match self.event_store.append(session, vec![event]).await {
            Ok(stored) => {
                if let Some(last) = stored.last()
                    && let Err(error) = self
                        .event_bus
                        .publish(session, BusMessage::Appended { last_seq: last.seq })
                        .await
                {
                    warn!(session_id = %session, error = %error, "failed to publish session end");
                }
                if let Err(error) = self.sessions.set_status(session, status).await {
                    warn!(session_id = %session, error = %error, "failed to mark session ended");
                }
                self.forget_session(session);
            }
            Err(error) => warn!(
                session_id = %session,
                error = %error,
                "failed to append session.ended event"
            ),
        }
    }

    async fn end_sessions_on_computer(&self, computer_id: ComputerId, reason: &str) {
        let sessions = match self.sessions.list_active_on_computer(computer_id).await {
            Ok(sessions) => sessions,
            Err(error) => {
                warn!(
                    computer_id = %computer_id,
                    error = %error,
                    "failed to list active sessions on computer"
                );
                return;
            }
        };
        for session in sessions {
            let event = NewSessionEvent {
                run_id: None,
                ts: OffsetDateTime::now_utc(),
                body: EventBody::SessionEnded {
                    status: SessionStatus::Failed,
                    reason: Some(reason.to_owned()),
                },
            };
            match self.event_store.append(session.id, vec![event]).await {
                Ok(stored) => {
                    if let Some(last) = stored.last()
                        && let Err(error) = self
                            .event_bus
                            .publish(session.id, BusMessage::Appended { last_seq: last.seq })
                            .await
                    {
                        warn!(session_id = %session.id, error = %error, "failed to publish session end");
                    }
                }
                Err(error) => warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to append session.ended event"
                ),
            }
            self.forget_session(session.id);
            if let Err(error) = self
                .sessions
                .set_status(session.id, SessionStatus::Failed)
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
    }

    async fn handle_node_offline(&self, node: NodeId) {
        let hub = {
            let guard = lock(&self.hub);
            guard.clone()
        };
        let Some(hub) = hub else {
            warn!(node_id = %node, "node loss timer fired before hub was attached");
            return;
        };
        if hub.is_connected(node) {
            return;
        }
        let computers = match self.computers.mark_node_lost(node).await {
            Ok(computers) => computers,
            Err(error) => {
                warn!(
                    node_id = %node,
                    error = %error,
                    "failed to mark node computers lost"
                );
                return;
            }
        };
        for computer_id in computers {
            self.end_sessions_on_computer(computer_id, "node lost")
                .await;
        }
    }
}

#[async_trait]
impl NodeEvents for ControlEvents {
    async fn computer_state(&self, node: NodeId, report: ComputerReport) {
        let computer_id = report.computer_id;
        if !self.computer_on_node(node, computer_id).await {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring state report for a computer not assigned to this node"
            );
            return;
        }
        if let Err(error) = self.computers.set_state(computer_id, &report.state).await {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                error = %error,
                "failed to apply computer state"
            );
            return;
        }
        if let Some(reason) = end_reason(&report.state) {
            self.end_sessions_on_computer(computer_id, &reason).await;
        }
    }

    async fn session_events(
        &self,
        node: NodeId,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
    ) -> Option<u64> {
        if self.session_on_node(node, session).await.is_none() {
            warn!(
                node_id = %node,
                session_id = %session,
                "ignoring events for a session not hosted on this node"
            );
            return None;
        }
        let count = events.len() as u64;
        let ack = first_local_seq.saturating_add(count).saturating_sub(1);
        match self
            .event_store
            .append_from_guest(session, first_local_seq, events)
            .await
        {
            Ok(stored) => {
                if let Some(last) = stored.last() {
                    self.remember_last_seq(session, last.seq);
                    if let Err(error) = self
                        .event_bus
                        .publish(session, BusMessage::Appended { last_seq: last.seq })
                        .await
                    {
                        warn!(
                            node_id = %node,
                            session_id = %session,
                            error = %error,
                            "failed to publish appended events"
                        );
                    }
                    let mut idle_end = None;
                    for event in &stored {
                        match &event.body {
                            EventBody::SessionEnded { .. } => {
                                self.forget_session(session);
                                idle_end = None;
                            }
                            EventBody::RunCompleted { .. } => {
                                idle_end = Some((SessionStatus::Completed, None));
                            }
                            EventBody::RunFailed { error } => {
                                idle_end = Some((SessionStatus::Failed, Some(error.clone())));
                            }
                            EventBody::ApprovalRequested {
                                approval_id,
                                summary,
                            } => {
                                if let Err(error) = self
                                    .sessions
                                    .record_approval(session, *approval_id, summary)
                                    .await
                                {
                                    warn!(
                                        node_id = %node,
                                        session_id = %session,
                                        approval_id = %approval_id,
                                        error = %error,
                                        "failed to record approval"
                                    );
                                }
                            }
                            _ => {}
                        }
                        if let Some(status) = status_for_event(&event.body)
                            && let Err(error) = self.sessions.set_status(session, status).await
                        {
                            warn!(
                                node_id = %node,
                                session_id = %session,
                                error = %error,
                                "failed to update session status"
                            );
                        }
                    }
                    if let Some((status, reason)) = idle_end {
                        self.maybe_end_idle_session(session, status, reason).await;
                    }
                }
                Some(ack)
            }
            Err(StoreError::Conflict(_)) => match self.event_store.last_local_seq(session).await {
                Ok(mark) => Some(mark),
                Err(error) => {
                    warn!(
                        node_id = %node,
                        session_id = %session,
                        error = %error,
                        "failed to read last local seq after conflict"
                    );
                    None
                }
            },
            Err(error) => {
                warn!(
                    node_id = %node,
                    session_id = %session,
                    error = %error,
                    "failed to append session events"
                );
                None
            }
        }
    }

    async fn session_live(&self, node: NodeId, session: SessionId, event: NewSessionEvent) {
        let Some(cached) = self.session_on_node(node, session).await else {
            return;
        };
        let last_seq = cached.last_seq;
        let session_event = SessionEvent {
            session_id: session,
            seq: last_seq,
            run_id: event.run_id,
            ts: event.ts,
            body: event.body,
        };
        if let Err(error) = self
            .event_bus
            .publish(session, BusMessage::Live(Box::new(session_event)))
            .await
        {
            warn!(
                node_id = %node,
                session_id = %session,
                error = %error,
                "failed to publish live session event"
            );
        }
    }

    async fn node_offline(&self, node: NodeId) {
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(this.node_loss_grace).await;
            this.handle_node_offline(node).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use futures::StreamExt;
    use sf_core::{
        authz::Principal,
        compute::ComputerState,
        ids::{ApprovalId, NodeId, UserId},
        memory::MemoryEventBus,
        session::{Channel, EventBody, NewSessionEvent, Role, SessionStatus, StopReason},
        store::{BusMessage, EventBus, EventStore},
    };
    use sf_db::{
        Computers, Db, PgEventStore, Sessions, insert_test_node, insert_test_pool, test_db,
    };
    use sf_proto::node::ComputerReport;
    use time::OffsetDateTime;

    use super::ControlEvents;
    use crate::{
        control::test_support::{
            WAIT_TIMEOUT, create_computer, create_session, fixtures, test_spec, wait_until,
        },
        nodes::{HubConfig, MemoryNodeRegistry, NodeEvents, NodeHub},
    };

    struct IngestEnv {
        db: Db,
        computers: Computers,
        sessions: Sessions,
        store: Arc<PgEventStore>,
        bus: MemoryEventBus,
        events: Arc<ControlEvents>,
        hub: NodeHub,
    }

    async fn setup(db: Db, grace: Duration) -> IngestEnv {
        let computers = Computers::new(db.clone());
        let sessions = Sessions::new(db.clone());
        let store = Arc::new(PgEventStore::new(db.clone()));
        let bus = MemoryEventBus::default();
        let events = Arc::new(ControlEvents::new(
            Computers::new(db.clone()),
            Sessions::new(db.clone()),
            store.clone(),
            Arc::new(bus.clone()),
            grace,
        ));
        let hub = NodeHub::new(
            Arc::new(MemoryNodeRegistry::default()),
            events.clone(),
            HubConfig {
                heartbeat_secs: 1,
                lease_secs: 5,
            },
        );
        events.set_hub(hub.clone());
        IngestEnv {
            db,
            computers,
            sessions,
            store,
            bus,
            events,
            hub,
        }
    }

    /// Assigns the computer to a new node in `pool` and returns that node.
    async fn assign_to_node(
        env: &IngestEnv,
        pool: sf_core::ids::PoolId,
        computer: sf_core::ids::ComputerId,
    ) -> NodeId {
        let node = insert_test_node(&env.db, pool).await;
        assert!(
            env.computers
                .assign_node(computer, node)
                .await
                .expect("assigns node")
        );
        node
    }

    /// Gives the session a computer hosted on a new node and returns that node.
    async fn host_session(
        env: &IngestEnv,
        org: sf_core::ids::OrgId,
        project: sf_core::ids::ProjectId,
        user: UserId,
        session: sf_core::ids::SessionId,
    ) -> NodeId {
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        let node = assign_to_node(env, pool, computer.id).await;
        assert!(
            env.sessions
                .attach_computer(session, computer.id)
                .await
                .expect("attaches computer")
        );
        node
    }

    #[tokio::test]
    async fn reports_from_a_node_that_does_not_host_the_session_are_ignored() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let host = host_session(&env, org, project, user, session.id).await;
        let other_pool = insert_test_pool(&env.db, None).await;
        let intruder = insert_test_node(&env.db, other_pool).await;
        assert_ne!(host, intruder);

        let ack = env
            .events
            .session_events(intruder, session.id, 1, vec![event(EventBody::RunStarted)])
            .await;

        assert_eq!(ack, None);
        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert!(stored.is_empty());
    }

    #[tokio::test]
    async fn state_report_from_a_node_that_does_not_host_the_computer_is_ignored() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        let _host = assign_to_node(&env, pool, computer.id).await;
        let intruder = insert_test_node(&env.db, pool).await;

        env.events
            .computer_state(
                intruder,
                ComputerReport {
                    computer_id: computer.id,
                    state: ComputerState::Destroyed,
                },
            )
            .await;

        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Creating);
    }

    fn event(body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    #[tokio::test]
    async fn session_events_stores_acknowledges_and_publishes_appended() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let mut stream = env.bus.subscribe(session.id).await.expect("subscribes");

        let events = vec![
            event(EventBody::RunStarted),
            event(EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "hello".to_owned(),
            }),
        ];
        let ack = env.events.session_events(node, session.id, 1, events).await;
        assert_eq!(ack, Some(2));

        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].body, EventBody::RunStarted);
        assert_eq!(
            stored[1].body,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: "hello".to_owned(),
            }
        );

        let message = tokio::time::timeout(WAIT_TIMEOUT, stream.next())
            .await
            .expect("message arrives")
            .expect("stream yields a message");
        assert_eq!(message, BusMessage::Appended { last_seq: 2 });

        let updated = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(updated.status, SessionStatus::Running);
    }

    #[tokio::test]
    async fn redelivered_batch_returns_same_ack_and_stores_nothing() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let batch = vec![
            event(EventBody::RunStarted),
            event(EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn,
            }),
        ];

        let first = env
            .events
            .session_events(node, session.id, 1, batch.clone())
            .await;
        assert_eq!(first, Some(2));
        assert_eq!(env.store.last_seq(session.id).await.expect("last seq"), 2);

        let second = env.events.session_events(node, session.id, 1, batch).await;
        assert_eq!(second, first);
        assert_eq!(
            env.store
                .read(session.id, 0, 10)
                .await
                .expect("reads")
                .len(),
            2
        );
        assert_eq!(env.store.last_seq(session.id).await.expect("last seq"), 2);
    }

    #[tokio::test]
    async fn approval_requested_event_records_pending_approval_once() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let approval = ApprovalId::new();
        let batch = vec![event(EventBody::ApprovalRequested {
            approval_id: approval,
            summary: "push to main".to_owned(),
        })];

        let first = env
            .events
            .session_events(node, session.id, 1, batch.clone())
            .await;
        assert_eq!(first, Some(1));
        assert_eq!(
            env.sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![(approval, "push to main".to_owned())]
        );

        let redelivered = env.events.session_events(node, session.id, 1, batch).await;
        assert_eq!(redelivered, Some(1));
        assert_eq!(
            env.sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![(approval, "push to main".to_owned())]
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM approvals WHERE session_id = $1")
            .bind(session.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts approvals");
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn batch_with_gap_returns_store_mark() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;

        let first = env
            .events
            .session_events(
                node,
                session.id,
                1,
                vec![
                    event(EventBody::RunStarted),
                    event(EventBody::MessageCompleted {
                        role: Role::User,
                        channel: Channel::Text,
                        text: "first".to_owned(),
                    }),
                ],
            )
            .await;
        assert_eq!(first, Some(2));

        let gap = env
            .events
            .session_events(node, session.id, 4, vec![event(EventBody::RunStarted)])
            .await;
        assert_eq!(gap, Some(2));
        assert_eq!(
            env.store.last_local_seq(session.id).await.expect("local"),
            2
        );
        assert_eq!(
            env.store
                .read(session.id, 0, 10)
                .await
                .expect("reads")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn session_events_applies_each_status_mapping() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let cases = vec![
            (
                SessionStatus::Starting,
                EventBody::SessionStarted {
                    agent: "opencode".to_owned(),
                    model: "anthropic/claude".to_owned(),
                },
                SessionStatus::Idle,
            ),
            (
                SessionStatus::Running,
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                },
                SessionStatus::Idle,
            ),
            (
                SessionStatus::Running,
                EventBody::RunFailed {
                    error: "boom".to_owned(),
                },
                SessionStatus::Idle,
            ),
            (
                SessionStatus::Idle,
                EventBody::RunStarted,
                SessionStatus::Running,
            ),
            (
                SessionStatus::Running,
                EventBody::ApprovalRequested {
                    approval_id: ApprovalId::new(),
                    summary: "push to main".to_owned(),
                },
                SessionStatus::AwaitingApproval,
            ),
            (
                SessionStatus::AwaitingApproval,
                EventBody::ApprovalResolved {
                    approval_id: ApprovalId::new(),
                    allowed: true,
                    decided_by: Principal::User(UserId::new()),
                },
                SessionStatus::Running,
            ),
            (
                SessionStatus::Running,
                EventBody::SessionEnded {
                    status: SessionStatus::Completed,
                    reason: None,
                },
                SessionStatus::Completed,
            ),
            (
                SessionStatus::Running,
                EventBody::SessionEnded {
                    status: SessionStatus::Cancelled,
                    reason: Some("cancelled".to_owned()),
                },
                SessionStatus::Cancelled,
            ),
        ];

        for (initial, body, expected) in cases {
            let session = create_session(&env.db, org, project, user).await;
            let node = host_session(&env, org, project, user, session.id).await;
            if initial != SessionStatus::Starting {
                assert!(
                    env.sessions
                        .set_status(session.id, initial)
                        .await
                        .expect("sets initial status")
                );
            }
            let ack = env
                .events
                .session_events(node, session.id, 1, vec![event(body)])
                .await;
            assert_eq!(ack, Some(1));
            let stored = env
                .sessions
                .get(session.id)
                .await
                .expect("gets session")
                .expect("session exists");
            assert_eq!(stored.status, expected);
        }
    }

    #[tokio::test]
    async fn session_live_reaches_subscriber_and_is_not_stored() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        env.store
            .append(
                session.id,
                vec![
                    event(EventBody::RunStarted),
                    event(EventBody::MessageCompleted {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text: "done".to_owned(),
                    }),
                ],
            )
            .await
            .expect("appends events");
        let mut stream = env.bus.subscribe(session.id).await.expect("subscribes");

        let live = event(EventBody::MessageDelta {
            role: Role::Assistant,
            channel: Channel::Text,
            text: "hel".to_owned(),
        });
        env.events
            .session_live(node, session.id, live.clone())
            .await;

        let message = tokio::time::timeout(WAIT_TIMEOUT, stream.next())
            .await
            .expect("message arrives")
            .expect("stream yields a message");
        match message {
            BusMessage::Live(session_event) => {
                assert_eq!(session_event.session_id, session.id);
                assert_eq!(session_event.seq, 2);
                assert_eq!(session_event.run_id, live.run_id);
                assert_eq!(session_event.ts, live.ts);
                assert_eq!(session_event.body, live.body);
            }
            other => panic!("expected live message, got {other:?}"),
        }
        assert_eq!(
            env.store
                .read(session.id, 0, 10)
                .await
                .expect("reads")
                .len(),
            2
        );
        assert_eq!(env.store.last_seq(session.id).await.expect("last seq"), 2);
    }

    #[tokio::test]
    async fn computer_failure_ends_active_sessions() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        let node = assign_to_node(&env, pool, computer.id).await;
        let active = create_session(&env.db, org, project, user).await;
        let finished = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(active.id, computer.id)
                .await
                .expect("attaches active")
        );
        assert!(
            env.sessions
                .attach_computer(finished.id, computer.id)
                .await
                .expect("attaches finished")
        );
        env.sessions
            .set_status(active.id, SessionStatus::Running)
            .await
            .expect("sets active running");
        env.sessions
            .set_status(finished.id, SessionStatus::Completed)
            .await
            .expect("completes finished");

        env.events
            .computer_state(
                node,
                ComputerReport {
                    computer_id: computer.id,
                    state: ComputerState::Failed {
                        reason: "boom".to_owned(),
                    },
                },
            )
            .await;

        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            row.state,
            ComputerState::Failed {
                reason: "boom".to_owned()
            }
        );
        let active_session = env
            .sessions
            .get(active.id)
            .await
            .expect("gets active")
            .expect("active exists");
        assert_eq!(active_session.status, SessionStatus::Failed);
        let ended = env.store.read(active.id, 0, 10).await.expect("reads");
        assert_eq!(ended.len(), 1);
        match &ended[0].body {
            EventBody::SessionEnded { status, reason } => {
                assert_eq!(*status, SessionStatus::Failed);
                let reason = reason.as_deref().expect("reason is present");
                assert!(reason.contains("failed"), "reason was {reason:?}");
                assert!(reason.contains("boom"), "reason was {reason:?}");
            }
            other => panic!("expected session.ended, got {other:?}"),
        }

        let finished_session = env
            .sessions
            .get(finished.id)
            .await
            .expect("gets finished")
            .expect("finished exists");
        assert_eq!(finished_session.status, SessionStatus::Completed);
        assert!(
            env.store
                .read(finished.id, 0, 10)
                .await
                .expect("reads")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stopped_and_destroyed_computers_end_active_sessions() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;

        for state in [ComputerState::Stopped, ComputerState::Destroyed] {
            let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
            let node = assign_to_node(&env, pool, computer.id).await;
            let session = create_session(&env.db, org, project, user).await;
            assert!(
                env.sessions
                    .attach_computer(session.id, computer.id)
                    .await
                    .expect("attaches session")
            );
            env.sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("sets running");

            env.events
                .computer_state(
                    node,
                    ComputerReport {
                        computer_id: computer.id,
                        state: state.clone(),
                    },
                )
                .await;

            let session_row = env
                .sessions
                .get(session.id)
                .await
                .expect("gets session")
                .expect("session exists");
            assert_eq!(session_row.status, SessionStatus::Failed);
            let ended = env.store.read(session.id, 0, 10).await.expect("reads");
            assert_eq!(ended.len(), 1);
            match &ended[0].body {
                EventBody::SessionEnded { status, reason } => {
                    assert_eq!(*status, SessionStatus::Failed);
                    let reason = reason.as_deref().expect("reason is present");
                    assert!(!reason.is_empty());
                }
                other => panic!("expected session.ended, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn node_offline_marks_lost_computers_and_ends_sessions_after_grace() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches session")
        );
        env.sessions
            .set_status(session.id, SessionStatus::Running)
            .await
            .expect("sets session running");

        env.events.node_offline(node).await;
        wait_until(
            || async {
                let computer_failed = env
                    .computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| {
                        row.state
                            == ComputerState::Failed {
                                reason: "node lost".to_owned(),
                            }
                    });
                let session_failed = env
                    .sessions
                    .get(session.id)
                    .await
                    .expect("gets session")
                    .is_some_and(|row| row.status == SessionStatus::Failed);
                computer_failed && session_failed
            },
            WAIT_TIMEOUT,
        )
        .await;

        let session_row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Failed);
        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 1);
        match &stored[0].body {
            EventBody::SessionEnded { status, reason } => {
                assert_eq!(*status, SessionStatus::Failed);
                assert_eq!(reason.as_deref(), Some("node lost"));
            }
            other => panic!("expected session.ended, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn node_reconnecting_within_grace_loses_nothing() {
        let Some(db) = test_db().await else { return };
        let grace = Duration::from_millis(200);
        let env = setup(db, grace).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches session")
        );
        env.sessions
            .set_status(session.id, SessionStatus::Running)
            .await
            .expect("sets session running");

        env.events.node_offline(node).await;
        let (_connection_id, _rx, _cancel) = env.hub.connect(node);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            let row = env
                .computers
                .get(computer.id)
                .await
                .expect("gets computer")
                .expect("computer exists");
            assert_eq!(row.state, ComputerState::Running);
            let session_row = env
                .sessions
                .get(session.id)
                .await
                .expect("gets session")
                .expect("session exists");
            assert_eq!(session_row.status, SessionStatus::Running);
            assert!(
                env.store
                    .read(session.id, 0, 10)
                    .await
                    .expect("reads")
                    .is_empty()
            );
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
