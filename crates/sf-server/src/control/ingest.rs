//! Ingestion of node reports into storage, sessions and the event bus.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::Value;
use sf_core::{
    compute::ComputerState,
    ids::{ComputerId, NodeId, RunId, SessionId},
    session::{
        Channel, EventBody, NewSessionEvent, Role, Session, SessionEvent, SessionStatus,
        UserMessagePart,
    },
    store::{BusMessage, EventBus, EventStore, StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, ComputerRow, Computers, GithubStore, GoalStore, Sessions,
};
use sf_gateway::token::TokenSigner;
use sf_proto::{
    files::{FileSessionRequest, FileSessionResponse, decode_file_frame, encode_file_frame},
    node::{Command, CommandOutcome, ComputerReport, ErrorCode, SecretUse, TunnelTarget},
};
use time::OffsetDateTime;
use tracing::{debug, warn};

use crate::{
    control::{
        CRASHED_RUN_ERROR, SecretDeliverer, orchestrator::SESSION_START_QUEUE,
        pending_responses_for_session, record_approval_resolution,
    },
    github::rules::gitconfig_content,
    nodes::{NodeEvents, NodeHub, TunnelEvent},
};

const LOST_ON_RECONNECT_REASON: &str = "lost: not present on node after reconnect";
const AGENT_NOT_RUNNING_REASON: &str = "agent not running after node restart";
const DESTROY_TIMEOUT: Duration = Duration::from_secs(30);
const MOUNT_GOAL_FILES_TIMEOUT: Duration = Duration::from_secs(30);
const GITCONFIG_TIMEOUT: Duration = Duration::from_secs(30);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
const ATTACH_RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_ATTACH_ATTEMPTS: u32 = 5;

/// Handles node reports and node loss for the control plane.
#[derive(Clone)]
pub struct ControlEvents {
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    event_store: Arc<dyn EventStore>,
    event_bus: Arc<dyn EventBus>,
    goals: GoalStore,
    node_loss_grace: Duration,
    hub: Arc<Mutex<Option<NodeHub>>>,
    secret_delivery: Arc<Mutex<Option<Arc<SecretDeliverer>>>>,
    /// Per-session facts needed on the hot path, so a message delta does not
    /// cost a database query. Entries are dropped when a session ends.
    session_cache: Arc<Mutex<HashMap<SessionId, CachedSession>>>,
    signer: Option<Arc<TokenSigner>>,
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

fn session_environment_value(node: NodeId, environment: sf_proto::SessionEnvironment) -> Value {
    let node_id = environment.node_id.unwrap_or(node);
    serde_json::json!({
        "node_id": node_id.to_string(),
        "node_agent_version": environment.node_agent_version,
        "kernel_sha256": environment.kernel_sha256,
        "rootfs_sha256": environment.rootfs_sha256,
        "agent_image_sha256": environment.agent_image_sha256,
        "boot_digest": environment.boot_digest,
        "guest_agent_version": environment.guest_agent_version,
        "acp_agent_name": environment.acp_agent_name,
        "acp_agent_version": environment.acp_agent_version,
    })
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

async fn write_gitconfig_file(
    hub: NodeHub,
    node: NodeId,
    computer_id: ComputerId,
    content: String,
) -> Result<(), String> {
    let write = async {
        let mut tunnel = hub
            .open_tunnel(node, computer_id, TunnelTarget::Files)
            .await
            .map_err(|error| error.to_string())?;
        let handle = tunnel.handle();
        let request = FileSessionRequest::Write {
            path: "/etc/gitconfig".to_owned(),
            mode: 0o644,
        };
        handle
            .send(encode_file_frame(&request).map_err(|error| error.to_string())?)
            .await
            .map_err(|error| error.to_string())?;
        if !content.is_empty() {
            handle
                .send(content.as_bytes().to_vec())
                .await
                .map_err(|error| error.to_string())?;
        }
        handle
            .send(Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        let mut buffer = Vec::new();
        let mut delivered = 0_u64;
        let response = loop {
            if let Some((response, _)) = decode_file_frame::<FileSessionResponse>(&buffer)
                .map_err(|error| error.to_string())?
            {
                break response;
            }
            match tunnel.recv().await {
                Some(TunnelEvent::Data(data)) => {
                    buffer.extend_from_slice(&data);
                    delivered = delivered.saturating_add(data.len() as u64);
                    let _ = handle.ack(delivered).await;
                }
                Some(TunnelEvent::Closed { error }) => {
                    return Err(error.unwrap_or_else(|| "file session closed".to_owned()));
                }
                Some(TunnelEvent::Exited { code }) => {
                    return Err(format!("file session exited with code {code}"));
                }
                None => return Err("file session closed".to_owned()),
            }
        };
        handle.close().await;
        let expected = u64::try_from(content.len()).unwrap_or(u64::MAX);
        match response {
            FileSessionResponse::Write { size } if size == expected => Ok(()),
            FileSessionResponse::Write { size } => {
                Err(format!("gitconfig write size mismatch: wrote {size}"))
            }
            FileSessionResponse::Error { error } => {
                Err(format!("gitconfig write failed: {}", error.message))
            }
            _ => Err("unexpected file response".to_owned()),
        }
    };
    match tokio::time::timeout(GITCONFIG_TIMEOUT, write).await {
        Ok(result) => result,
        Err(_) => Err("gitconfig write timed out".to_owned()),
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
        let goals = GoalStore::new(sessions.audit_log().db());
        Self {
            computers: Arc::new(computers),
            sessions: Arc::new(sessions),
            event_store,
            event_bus,
            goals,
            node_loss_grace,
            hub: Arc::new(Mutex::new(None)),
            secret_delivery: Arc::new(Mutex::new(None)),
            session_cache: Arc::new(Mutex::new(HashMap::new())),
            signer: None,
        }
    }

    /// Uses `signer` to derive goal file attribution tokens for reattached sessions.
    #[must_use]
    pub fn with_signer(mut self, signer: Arc<TokenSigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    fn attach_command(&self, computer_id: ComputerId, session_id: SessionId) -> Command {
        Command::AttachSession {
            computer_id,
            session_id,
            goal_file_token: self
                .signer
                .as_ref()
                .map(|signer| signer.mint_goal_file_token(computer_id, session_id)),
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

    /// Returns the computer when `node` is the node it is assigned to.
    async fn computer_on_node(&self, node: NodeId, computer: ComputerId) -> Option<ComputerRow> {
        match self.computers.get(computer).await {
            Ok(Some(row)) if row.node_id == Some(node) => Some(row),
            Ok(_) => None,
            Err(error) => {
                warn!(computer_id = %computer, error = %error, "failed to load computer");
                None
            }
        }
    }

    fn mount_goal_files(&self, node: NodeId, computer_id: ComputerId) {
        let hub = { lock(&self.hub).clone() };
        let Some(hub) = hub else {
            return;
        };
        tokio::spawn(async move {
            if !hub.supports_goal_files(node) {
                tracing::debug!(
                    node_id = %node,
                    computer_id = %computer_id,
                    "node does not support goal file mounts"
                );
                return;
            }
            match hub
                .send_command(
                    node,
                    Command::MountGoalFiles { computer_id },
                    MOUNT_GOAL_FILES_TIMEOUT,
                )
                .await
            {
                Ok(CommandOutcome::Ok) => {}
                Ok(CommandOutcome::Error { code, message }) => warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    code = ?code,
                    message = %message,
                    "failed to mount goal files in computer"
                ),
                Ok(CommandOutcome::Snapshot(_)) => warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    "unexpected snapshot outcome while mounting goal files"
                ),
                Err(error) => warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    error = %error,
                    "failed to send goal file mount command"
                ),
            }
        });
    }

    fn write_gitconfig(&self, node: NodeId, computer_id: ComputerId) {
        let hub = { lock(&self.hub).clone() };
        let Some(hub) = hub else {
            return;
        };
        let db = self.computers.audit_log().db();
        tokio::spawn(async move {
            let app = match GithubStore::read_app(db).await {
                Ok(Some(app)) => app,
                Ok(None) => return,
                Err(error) => {
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        error = %error,
                        "failed to load github app for gitconfig"
                    );
                    return;
                }
            };
            let content = gitconfig_content(&app);
            if let Err(error) = write_gitconfig_file(hub, node, computer_id, content).await {
                warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    error = %error,
                    "failed to write gitconfig in goal computer"
                );
            }
        });
    }

    /// Attaches the node hub used to check whether a node reconnected.
    pub fn set_hub(&self, hub: NodeHub) {
        *lock(&self.hub) = Some(hub);
    }

    /// Attaches the secret deliverer used on node reconnect and use reports.
    pub fn set_secret_delivery(&self, delivery: Arc<SecretDeliverer>) {
        *lock(&self.secret_delivery) = Some(delivery);
    }

    async fn maybe_end_idle_session(
        &self,
        session: SessionId,
        status: SessionStatus,
        reason: Option<String>,
        finished_run: Option<RunId>,
    ) {
        match self
            .sessions
            .end_idle_session(session, status, reason.as_deref(), finished_run)
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to end idle session");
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
                self.forget_session(session);
            }
            Err(error) => warn!(
                session_id = %session,
                error = %error,
                "failed to append session.ended event"
            ),
        }
    }

    async fn end_session_failed(&self, session: SessionId, reason: &str) {
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason.to_owned()),
            },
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
            }
            Err(error) => warn!(
                session_id = %session,
                error = %error,
                "failed to append session.ended event"
            ),
        }
        self.forget_session(session);
        if let Err(error) = self
            .sessions
            .set_status_ended(session, SessionStatus::Failed, Some(reason))
            .await
        {
            warn!(
                session_id = %session,
                error = %error,
                "failed to mark session failed"
            );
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
            self.end_session_failed(session.id, reason).await;
        }
    }

    async fn active_run_id(&self, session: SessionId) -> Option<RunId> {
        const PAGE: u64 = 200;
        const PAGE_LIMIT: u32 = 200;
        let last_seq = match self.event_store.last_seq(session).await {
            Ok(last_seq) => last_seq,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to read session last seq");
                return None;
            }
        };
        let mut end = last_seq;
        while end > 0 {
            let start = end.saturating_sub(PAGE);
            let events = match self.event_store.read(session, start, PAGE_LIMIT).await {
                Ok(events) => events,
                Err(error) => {
                    warn!(session_id = %session, error = %error, "failed to read session events");
                    return None;
                }
            };
            for event in events.iter().rev() {
                match &event.body {
                    EventBody::RunStarted => return event.run_id,
                    EventBody::RunCompleted { .. }
                    | EventBody::RunFailed { .. }
                    | EventBody::SessionEnded { .. }
                    | EventBody::SessionStarted { .. } => return None,
                    _ => {}
                }
            }
            end = start;
        }
        None
    }

    async fn fail_current_run(&self, session: SessionId, message: &str) {
        let run_id = self.active_run_id(session).await;
        self.record_run_failed(session, run_id, message).await;
    }

    async fn fail_open_run(&self, session: SessionId, message: &str) {
        if let Some(run_id) = self.active_run_id(session).await {
            self.record_run_failed(session, Some(run_id), message).await;
        }
    }

    async fn record_run_failed(&self, session: SessionId, run_id: Option<RunId>, message: &str) {
        let event = NewSessionEvent {
            run_id,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::RunFailed {
                error: message.to_owned(),
            },
        };
        match self.event_store.append(session, vec![event]).await {
            Ok(stored) => {
                if let Some(last) = stored.last() {
                    self.remember_last_seq(session, last.seq);
                    if let Err(error) = self
                        .event_bus
                        .publish(session, BusMessage::Appended { last_seq: last.seq })
                        .await
                    {
                        warn!(
                            session_id = %session,
                            error = %error,
                            "failed to publish failed run"
                        );
                    }
                }
            }
            Err(error) => {
                warn!(
                    session_id = %session,
                    error = %error,
                    "failed to append run.failed event"
                );
                return;
            }
        }
        if let Err(error) = self.sessions.set_status(session, SessionStatus::Idle).await {
            warn!(
                session_id = %session,
                error = %error,
                "failed to mark session idle after failed run"
            );
        }
        if let Err(error) = self
            .goals
            .queue_agent_idle_wakeup_after_turn(session, Some(message))
            .await
        {
            warn!(
                session_id = %session,
                error = %error,
                "failed to queue goal agent idle wake-up after failed run"
            );
        }
    }

    async fn handle_crashed_computer(&self, computer_id: ComputerId) {
        let sessions = match self.sessions.list_active_on_computer(computer_id).await {
            Ok(sessions) => sessions,
            Err(error) => {
                warn!(
                    computer_id = %computer_id,
                    error = %error,
                    "failed to list active sessions on crashed computer"
                );
                Vec::new()
            }
        };
        for session in sessions {
            self.fail_open_run(session.id, CRASHED_RUN_ERROR).await;
        }
        let db = self.sessions.audit_log().db();
        crate::control::enqueue_computer_restart(&db, computer_id).await;
    }

    async fn deliver_computer_secrets(&self, computer_id: ComputerId) {
        let delivery = { lock(&self.secret_delivery).clone() };
        if let Some(delivery) = delivery
            && let Err(error) = delivery.deliver_computer(computer_id).await
        {
            warn!(
                computer_id = %computer_id,
                error = %error,
                "failed to deliver computer secrets"
            );
        }
    }

    async fn apply_computer_state(&self, node: NodeId, report: ComputerReport) {
        let computer_id = report.computer_id;
        let Some(computer) = self.computer_on_node(node, computer_id).await else {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring state report for a computer not assigned to this node"
            );
            return;
        };
        if matches!(computer.state, ComputerState::Failed { .. })
            && report.state == ComputerState::Destroyed
        {
            return;
        }
        if report.state == ComputerState::Suspended && computer.state == ComputerState::Creating {
            debug!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring suspended report while computer is resuming"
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
        if matches!(report.state, ComputerState::Crashed { .. }) {
            self.handle_crashed_computer(computer_id).await;
        }
        if let Some(reason) = end_reason(&report.state) {
            self.end_sessions_on_computer(computer_id, &reason).await;
        }
        if report.state == sf_core::compute::ComputerState::Running {
            if !matches!(
                computer.state,
                ComputerState::Pending | ComputerState::Creating | ComputerState::Running
            ) {
                self.deliver_computer_secrets(computer_id).await;
            }
            if computer.goal_id.is_some() {
                self.mount_goal_files(node, computer_id);
                self.write_gitconfig(node, computer_id);
            }
        }
    }

    async fn attach_session_on_computer(
        &self,
        node: NodeId,
        computer_id: ComputerId,
        session: Session,
    ) {
        let hub = { lock(&self.hub).clone() };
        for attempt in 1..=MAX_ATTACH_ATTEMPTS {
            let Some(hub) = hub.as_ref() else {
                warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    session_id = %session.id,
                    "cannot attach session without a node hub"
                );
                return;
            };
            let outcome = hub
                .send_command(
                    node,
                    self.attach_command(computer_id, session.id),
                    ATTACH_TIMEOUT,
                )
                .await;
            match outcome {
                Ok(CommandOutcome::Ok) => return,
                Ok(CommandOutcome::Error {
                    code: ErrorCode::InvalidState,
                    message,
                }) => {
                    if attempt < MAX_ATTACH_ATTEMPTS {
                        tokio::time::sleep(ATTACH_RETRY_DELAY).await;
                        continue;
                    }
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        session_id = %session.id,
                        error = %message,
                        "session attach still invalid after retries"
                    );
                    return;
                }
                Ok(CommandOutcome::Error {
                    code: ErrorCode::NotFound,
                    message,
                }) => {
                    self.handle_attach_not_found(node, session.id, &message)
                        .await;
                    return;
                }
                Ok(CommandOutcome::Error { code, message }) => {
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        session_id = %session.id,
                        code = ?code,
                        error = %message,
                        "failed to attach session on node"
                    );
                    return;
                }
                Ok(CommandOutcome::Snapshot(_)) => {
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        session_id = %session.id,
                        "unexpected snapshot outcome while attaching session"
                    );
                    return;
                }
                Err(error) => {
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        session_id = %session.id,
                        error = %error,
                        "failed to send session attach command"
                    );
                    return;
                }
            }
        }
    }

    /// Whether the session's start job is still queued or being worked on.
    ///
    /// While it is, the start has not reached the guest yet and will be
    /// delivered by the job itself, with the working directory it carries.
    async fn session_start_is_queued(&self, session_id: SessionId) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM jobs
                 WHERE queue = $1 AND payload->>'session_id' = $2
             )",
        )
        .bind(SESSION_START_QUEUE)
        .bind(session_id.to_string())
        .fetch_one(self.sessions.audit_log().db().pool())
        .await
    }

    async fn handle_attach_not_found(&self, node: NodeId, session_id: SessionId, message: &str) {
        let session = match self.sessions.get(session_id).await {
            Ok(Some(session)) => session,
            Ok(None) => return,
            Err(error) => {
                warn!(session_id = %session_id, error = %error, "failed to load session after attach");
                return;
            }
        };
        if session.status.is_terminal() {
            return;
        }
        if session.status == SessionStatus::Starting {
            match self.session_start_is_queued(session_id).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    warn!(
                        node_id = %node,
                        session_id = %session_id,
                        error = %error,
                        "failed to look up the session start job after attach"
                    );
                    return;
                }
            }
        }
        warn!(
            node_id = %node,
            session_id = %session_id,
            message = %message,
            "session agent not running after node reconnect"
        );
        self.end_session_failed(session_id, AGENT_NOT_RUNNING_REASON)
            .await;
    }

    async fn attach_sessions_on_computer(&self, node: NodeId, computer_id: ComputerId) {
        let sessions = match self.sessions.list_active_on_computer(computer_id).await {
            Ok(sessions) => sessions,
            Err(error) => {
                warn!(
                    node_id = %node,
                    computer_id = %computer_id,
                    error = %error,
                    "failed to list active sessions for attach"
                );
                return;
            }
        };
        for session in sessions {
            self.attach_session_on_computer(node, computer_id, session)
                .await;
        }
    }

    async fn destroy_on_node(&self, node: NodeId, computer_id: ComputerId, hub: &Option<NodeHub>) {
        let Some(hub) = hub else {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "cannot destroy stale computer without a node hub"
            );
            return;
        };
        match hub
            .send_command(
                node,
                Command::DestroyComputer { computer_id },
                DESTROY_TIMEOUT,
            )
            .await
        {
            Ok(CommandOutcome::Ok | CommandOutcome::Snapshot(_)) => {}
            Ok(CommandOutcome::Error { message, .. }) => warn!(
                node_id = %node,
                computer_id = %computer_id,
                message = %message,
                "node failed to destroy stale computer"
            ),
            Err(error) => warn!(
                node_id = %node,
                computer_id = %computer_id,
                error = %error,
                "failed to send destroy command for stale computer"
            ),
        }
    }

    /// Reconciles stored computers with the inventory reported in a node's hello.
    pub async fn reconcile_node(
        &self,
        node: NodeId,
        inventory: Vec<ComputerReport>,
        expected: &[ComputerId],
    ) {
        let reported = inventory.len();
        let inventory: HashMap<ComputerId, sf_core::compute::ComputerState> = inventory
            .into_iter()
            .map(|report| (report.computer_id, report.state))
            .collect();
        let mut failed = 0usize;
        let mut destroyed = 0usize;
        let mut updated = 0usize;
        let live = match self.computers.list_live_on_node(node).await {
            Ok(live) => live,
            Err(error) => {
                warn!(
                    node_id = %node,
                    error = %error,
                    "failed to list computers for reconciliation"
                );
                return;
            }
        };
        for row in live {
            if inventory.contains_key(&row.id) || !expected.contains(&row.id) {
                continue;
            }
            if let Err(error) = self
                .computers
                .set_state(
                    row.id,
                    &sf_core::compute::ComputerState::Failed {
                        reason: LOST_ON_RECONNECT_REASON.to_owned(),
                    },
                )
                .await
            {
                warn!(
                    node_id = %node,
                    computer_id = %row.id,
                    error = %error,
                    "failed to mark missing computer failed"
                );
                continue;
            }
            failed += 1;
            self.end_sessions_on_computer(row.id, LOST_ON_RECONNECT_REASON)
                .await;
        }

        let hub = { lock(&self.hub).clone() };
        let mut attachable = Vec::new();
        for (computer_id, state) in inventory {
            let row = match self.computers.get(computer_id).await {
                Ok(row) => row,
                Err(error) => {
                    warn!(
                        node_id = %node,
                        computer_id = %computer_id,
                        error = %error,
                        "failed to load computer for reconciliation"
                    );
                    continue;
                }
            };
            let stale = match &row {
                None => true,
                Some(row) => {
                    row.node_id != Some(node)
                        || row.state == sf_core::compute::ComputerState::Destroyed
                        || matches!(row.state, sf_core::compute::ComputerState::Failed { .. })
                }
            };
            if stale {
                destroyed += 1;
                self.destroy_on_node(node, computer_id, &hub).await;
                continue;
            }
            updated += 1;
            if matches!(state, ComputerState::Running | ComputerState::Paused) {
                attachable.push(computer_id);
            }
            self.apply_computer_state(node, ComputerReport { computer_id, state })
                .await;
        }
        let org = match self.computers.org_for_node(node).await {
            Ok(org) => org,
            Err(error) => {
                warn!(node_id = %node, error = %error, "failed to find node org");
                None
            }
        };
        if let Err(error) = crate::audit::record_now(
            &self.computers.audit_log(),
            org,
            AuditActor::System,
            AuditAction::NodeComputersReconciled,
            &node.to_string(),
            serde_json::json!({
                "reported": reported,
                "failed": failed,
                "destroyed": destroyed,
                "updated": updated,
            }),
            &AuditContext::default(),
        )
        .await
        {
            warn!(node_id = %node, error = %error, "failed to record audit event");
        }
        for computer_id in attachable {
            self.attach_sessions_on_computer(node, computer_id).await;
        }
    }

    /// Gives every node that holds live computers the usual grace period to
    /// reconnect after the control plane has started.
    pub async fn expect_nodes(&self) -> StoreResult<()> {
        for node in self.computers.nodes_with_live_computers().await? {
            crate::control::note_node_offline(node, self.node_loss_grace);
        }
        Ok(())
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

    async fn maybe_append_session_resumed(
        &self,
        session: SessionId,
        first_local_seq: u64,
        event_count: usize,
    ) {
        if event_count == 0 {
            return;
        }
        let last_local = match self.event_store.last_local_seq(session).await {
            Ok(last_local) => last_local,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to read last local seq");
                return;
            }
        };
        let last_incoming = first_local_seq.saturating_add(
            u64::try_from(event_count)
                .unwrap_or(u64::MAX)
                .saturating_sub(1),
        );
        if last_incoming <= last_local {
            return;
        }
        let pending = match self.sessions.take_resume_pending(session).await {
            Ok(pending) => pending,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to read resume flag");
                return;
            }
        };
        if !pending {
            return;
        }
        let computer_id = match self.sessions.get(session).await {
            Ok(Some(row)) => row.computer_id,
            Ok(None) => None,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to load session for resume");
                None
            }
        };
        let Some(computer_id) = computer_id else {
            return;
        };
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionResumed { computer_id },
        };
        match self.event_store.append(session, vec![event]).await {
            Ok(stored) => {
                if let Some(last) = stored.last() {
                    self.remember_last_seq(session, last.seq);
                    if let Err(error) = self
                        .event_bus
                        .publish(session, BusMessage::Appended { last_seq: last.seq })
                        .await
                    {
                        warn!(
                            session_id = %session,
                            error = %error,
                            "failed to publish session resumed"
                        );
                    }
                }
            }
            Err(error) => warn!(
                session_id = %session,
                error = %error,
                "failed to append session.resumed event"
            ),
        }
    }
}

#[async_trait]
impl NodeEvents for ControlEvents {
    async fn computer_state(&self, node: NodeId, report: ComputerReport) {
        self.apply_computer_state(node, report).await;
    }

    async fn computers_expected_on(&self, node: NodeId) -> Vec<ComputerId> {
        match self.computers.list_live_on_node(node).await {
            Ok(live) => live.into_iter().map(|row| row.id).collect(),
            Err(error) => {
                warn!(
                    node_id = %node,
                    error = %error,
                    "failed to list computers before reconciliation"
                );
                Vec::new()
            }
        }
    }

    async fn reconcile_node(
        &self,
        node: NodeId,
        computers: Vec<ComputerReport>,
        expected: Vec<ComputerId>,
    ) {
        ControlEvents::reconcile_node(self, node, computers, &expected).await;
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
        let run_ids: Vec<RunId> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::MessageCompleted {
                    role: Role::User,
                    channel: Channel::Text,
                    ..
                } => event.run_id,
                _ => None,
            })
            .collect();
        let mut events = events;
        if !run_ids.is_empty() {
            match self.goals.prompt_parts_for(session, &run_ids).await {
                Ok(mut parts_by_run) => {
                    for event in &mut events {
                        if let EventBody::MessageCompleted {
                            role: Role::User,
                            channel: Channel::Text,
                            text,
                        } = &event.body
                            && let Some(run_id) = event.run_id
                            && let Some(parts) = parts_by_run.remove(&run_id)
                        {
                            let text = text.clone();
                            let parts = parts
                                .into_iter()
                                .map(|part| UserMessagePart {
                                    author: part.author,
                                    text: part.text,
                                })
                                .collect();
                            event.body = EventBody::UserMessage { text, parts };
                        }
                    }
                }
                Err(error) => warn!(
                    session_id = %session,
                    error = %error,
                    "failed to load goal prompt authors"
                ),
            }
        }
        if events
            .iter()
            .any(|event| matches!(event.body, EventBody::SessionStarted { .. }))
        {
            self.maybe_append_session_resumed(session, first_local_seq, events.len())
                .await;
        }
        for pending in pending_responses_for_session(session) {
            if let Err(error) = record_approval_resolution(
                &self.sessions,
                self.event_store.as_ref(),
                self.event_bus.as_ref(),
                &pending,
            )
            .await
            {
                warn!(
                    node_id = %node,
                    session_id = %session,
                    error = %error,
                    "failed to record approval resolution"
                );
            }
        }
        let append_result = self
            .event_store
            .append_from_guest(session, first_local_seq, events)
            .await;
        if !run_ids.is_empty()
            && let Err(error) = self.goals.delete_prompt_parts(session, &run_ids).await
        {
            warn!(
                session_id = %session,
                error = %error,
                "failed to clear goal prompt authors"
            );
        }
        match append_result {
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
                    let mut turn_finished = false;
                    let mut turn_failure: Option<String> = None;
                    for event in &stored {
                        match &event.body {
                            EventBody::SessionEnded { .. } => {
                                self.forget_session(session);
                                idle_end = None;
                                turn_finished = false;
                                turn_failure = None;
                            }
                            EventBody::RunStarted => {
                                turn_finished = false;
                                turn_failure = None;
                            }
                            EventBody::RunCompleted { .. } => {
                                idle_end = Some((SessionStatus::Completed, None, event.run_id));
                                turn_finished = true;
                                turn_failure = None;
                            }
                            EventBody::RunFailed { error } => {
                                idle_end = Some((
                                    SessionStatus::Failed,
                                    Some(error.clone()),
                                    event.run_id,
                                ));
                                turn_finished = true;
                                turn_failure = Some(error.clone());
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
                        let ended_reason = match &event.body {
                            EventBody::SessionEnded { reason, .. } => reason.as_deref(),
                            _ => None,
                        };
                        if let Some(status) = status_for_event(&event.body) {
                            let result = if matches!(event.body, EventBody::SessionEnded { .. }) {
                                self.sessions
                                    .set_status_ended(session, status, ended_reason)
                                    .await
                            } else {
                                self.sessions.set_status(session, status).await
                            };
                            if let Err(error) = result {
                                warn!(
                                    node_id = %node,
                                    session_id = %session,
                                    error = %error,
                                    "failed to update session status"
                                );
                            }
                        }
                    }
                    if let Some((status, reason, finished_run)) = idle_end {
                        self.maybe_end_idle_session(session, status, reason, finished_run)
                            .await;
                    }
                    if turn_finished
                        && let Err(error) = self
                            .goals
                            .queue_agent_idle_wakeup_after_turn(session, turn_failure.as_deref())
                            .await
                    {
                        warn!(
                            node_id = %node,
                            session_id = %session,
                            error = %error,
                            "failed to queue goal agent idle wake-up"
                        );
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

    async fn session_events_with_environment(
        &self,
        node: NodeId,
        session: SessionId,
        first_local_seq: u64,
        events: Vec<NewSessionEvent>,
        environment: Option<sf_proto::SessionEnvironment>,
    ) -> Option<u64> {
        let starts_session = events
            .iter()
            .any(|event| matches!(event.body, EventBody::SessionStarted { .. }));
        let ack = self
            .session_events(node, session, first_local_seq, events)
            .await;
        if starts_session && let Some(environment) = environment {
            let resolved = session_environment_value(node, environment);
            if let Err(error) = self.sessions.resolve_manifest(session, resolved).await {
                warn!(
                    node_id = %node,
                    session_id = %session,
                    error = %error,
                    "failed to resolve session manifest"
                );
            }
        }
        ack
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

    async fn session_failed(&self, node: NodeId, session: SessionId, message: String) {
        if self.session_on_node(node, session).await.is_none() {
            warn!(
                node_id = %node,
                session_id = %session,
                "ignoring session failure for a session not hosted on this node"
            );
            return;
        }
        let row = match self.sessions.get(session).await {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                warn!(session_id = %session, error = %error, "failed to load session");
                return;
            }
        };
        if row.status.is_terminal() {
            return;
        }
        if let Err(error) = self.sessions.take_resume_pending(session).await {
            warn!(session_id = %session, error = %error, "failed to clear resume flag");
        }
        if row.status == SessionStatus::Starting {
            self.end_session_failed(session, &message).await;
        } else {
            self.fail_current_run(session, &message).await;
        }
    }

    async fn secrets_used(&self, node: NodeId, computer_id: ComputerId, uses: Vec<SecretUse>) {
        let delivery = { lock(&self.secret_delivery).clone() };
        let Some(delivery) = delivery else {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                "ignoring secret use report without a secret deliverer"
            );
            return;
        };
        if let Err(error) = delivery.record_uses(node, computer_id, uses).await {
            warn!(
                node_id = %node,
                computer_id = %computer_id,
                error = %error,
                "failed to record secret use report"
            );
        }
    }

    async fn node_offline(&self, node: NodeId) {
        crate::control::note_node_offline(node, self.node_loss_grace);
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(this.node_loss_grace).await;
            this.handle_node_offline(node).await;
        });
    }

    async fn node_registered(&self, node: NodeId, pool: sf_core::ids::PoolId, agent_version: &str) {
        let org = self.computers.org_for_pool(pool).await.unwrap_or(None);
        if let Err(error) = crate::audit::record_now(
            &self.computers.audit_log(),
            org,
            AuditActor::System,
            AuditAction::NodeRegistered,
            &node.to_string(),
            serde_json::json!({
                "pool_id": pool.to_string(),
                "agent_version": agent_version,
            }),
            &AuditContext::default(),
        )
        .await
        {
            warn!(node_id = %node, error = %error, "failed to record node registration");
        }
    }

    async fn node_connected(&self, node: NodeId) {
        crate::control::note_node_connected(node);
        let org = self.computers.org_for_node(node).await.unwrap_or(None);
        if let Err(error) = crate::audit::record_now(
            &self.computers.audit_log(),
            org,
            AuditActor::System,
            AuditAction::NodeConnected,
            &node.to_string(),
            serde_json::json!({}),
            &AuditContext::default(),
        )
        .await
        {
            warn!(node_id = %node, error = %error, "failed to record node connection");
        }
        let delivery = { lock(&self.secret_delivery).clone() };
        if let Some(delivery) = delivery
            && let Err(error) = delivery.deliver_node(node).await
        {
            warn!(
                node_id = %node,
                error = %error,
                "failed to deliver secrets after node reconnect"
            );
        }
    }

    async fn node_disconnected(&self, node: NodeId) {
        crate::control::note_node_offline(node, self.node_loss_grace);
        let org = self.computers.org_for_node(node).await.unwrap_or(None);
        if let Err(error) = crate::audit::record_now(
            &self.computers.audit_log(),
            org,
            AuditActor::System,
            AuditAction::NodeDisconnected,
            &node.to_string(),
            serde_json::json!({}),
            &AuditContext::default(),
        )
        .await
        {
            warn!(node_id = %node, error = %error, "failed to record node disconnection");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use futures::StreamExt;
    use serde_json::Value;
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        authz::Principal,
        compute::ComputerState,
        ids::{ApprovalId, NodeId, UserId},
        memory::MemoryEventBus,
        session::{Channel, EventBody, NewSessionEvent, Role, SessionStatus, StopReason},
        store::{BusMessage, EventBus, EventStore, JobQueue},
    };
    use sf_db::{
        Computers, Db, InboxKind, PgEventStore, PgJobQueue, Sessions, insert_test_node,
        insert_test_pool, test_db,
    };
    use sf_proto::{
        SessionEnvironment,
        node::{Command, CommandOutcome, ComputerReport},
    };
    use time::OffsetDateTime;
    use tokio::task::JoinHandle;

    use super::ControlEvents;
    use crate::{
        control::test_support::{
            IdentityFile, RunningNode, WAIT_TIMEOUT, create_computer, create_session, fixtures,
            spawn_node, test_backend, test_spec, wait_until,
        },
        nodes::{HubConfig, MemoryNodeRegistry, NodeEvents, NodeHub, NodeRegistry, router},
        pg::PgNodeRegistry,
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
                lease_secs: 120,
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
    async fn session_failed_for_starting_session_ends_it_failed_and_lists_it_in_inbox() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let mut stream = env.bus.subscribe(session.id).await.expect("subscribes");
        let message = "failed to spawn /nix/store/abc/bin/opencode: No such file or directory";

        env.events
            .session_failed(node, session.id, message.to_owned())
            .await;

        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 1);
        match &stored[0].body {
            EventBody::SessionEnded { status, reason } => {
                assert_eq!(*status, SessionStatus::Failed);
                assert_eq!(reason.as_deref(), Some(message));
            }
            other => panic!("expected session.ended, got {other:?}"),
        }
        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Failed);
        let bus_message = tokio::time::timeout(WAIT_TIMEOUT, stream.next())
            .await
            .expect("message arrives")
            .expect("stream yields a message");
        assert_eq!(bus_message, BusMessage::Appended { last_seq: 1 });
        let inbox = env
            .sessions
            .inbox(project, user)
            .await
            .expect("lists inbox");
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(inbox.items[0].kind, InboxKind::Failed);
        assert_eq!(inbox.items[0].session_id, session.id);
        assert_eq!(inbox.items[0].summary, message);
    }

    #[tokio::test]
    async fn session_failed_from_a_node_that_does_not_host_the_session_is_ignored() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let host = host_session(&env, org, project, user, session.id).await;
        let other_pool = insert_test_pool(&env.db, None).await;
        let intruder = insert_test_node(&env.db, other_pool).await;
        assert_ne!(host, intruder);

        env.events
            .session_failed(intruder, session.id, "boom".to_owned())
            .await;

        assert!(
            env.store
                .read(session.id, 0, 10)
                .await
                .expect("reads")
                .is_empty()
        );
        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Starting);
    }

    #[tokio::test]
    async fn session_failed_for_idle_session_fails_run_and_leaves_session_open() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("sets idle")
        );
        let mut stream = env.bus.subscribe(session.id).await.expect("subscribes");

        env.events
            .session_failed(node, session.id, "session is not running".to_owned())
            .await;

        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 1);
        match &stored[0].body {
            EventBody::RunFailed { error } => assert_eq!(error, "session is not running"),
            other => panic!("expected run.failed, got {other:?}"),
        }
        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Idle);
        let bus_message = tokio::time::timeout(WAIT_TIMEOUT, stream.next())
            .await
            .expect("message arrives")
            .expect("stream yields a message");
        assert_eq!(bus_message, BusMessage::Appended { last_seq: 1 });
    }

    #[tokio::test]
    async fn session_failed_for_running_session_fails_the_active_run() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let run_id = sf_core::ids::RunId::new();
        env.store
            .append(
                session.id,
                vec![NewSessionEvent {
                    run_id: Some(run_id),
                    ts: OffsetDateTime::UNIX_EPOCH,
                    body: EventBody::RunStarted,
                }],
            )
            .await
            .expect("appends run started");
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Running)
                .await
                .expect("sets running")
        );

        env.events
            .session_failed(node, session.id, "prompt failed".to_owned())
            .await;

        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].run_id, Some(run_id));
        assert_eq!(
            stored[1].body,
            EventBody::RunFailed {
                error: "prompt failed".to_owned(),
            }
        );
        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Idle);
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
    async fn session_started_environment_resolves_manifest_once_and_records_changes() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        let started = || {
            vec![event(EventBody::SessionStarted {
                agent: "opencode".to_owned(),
                model: "anthropic/claude".to_owned(),
            })]
        };
        let first = SessionEnvironment {
            node_id: Some(node),
            node_agent_version: Some("node-v1".to_owned()),
            kernel_sha256: Some("kernel-1".to_owned()),
            rootfs_sha256: Some("rootfs-1".to_owned()),
            agent_image_sha256: Some("agent-1".to_owned()),
            boot_digest: Some("sha256:image-1".to_owned()),
            guest_agent_version: Some("guest-v1".to_owned()),
            acp_agent_name: Some("fake-agent".to_owned()),
            acp_agent_version: Some("0.1.0".to_owned()),
        };
        let ack = env
            .events
            .session_events_with_environment(node, session.id, 1, started(), Some(first))
            .await;
        assert_eq!(ack, Some(1));
        let manifest = env
            .sessions
            .manifest(session.id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        let resolved = manifest.resolved.expect("resolved half");
        assert_eq!(resolved["node_id"], node.to_string());
        assert_eq!(resolved["kernel_sha256"], "kernel-1");
        assert_eq!(resolved["acp_agent_name"], "fake-agent");
        let second = SessionEnvironment {
            node_id: Some(node),
            node_agent_version: Some("node-v2".to_owned()),
            kernel_sha256: Some("kernel-2".to_owned()),
            rootfs_sha256: Some("rootfs-2".to_owned()),
            agent_image_sha256: Some("agent-2".to_owned()),
            boot_digest: Some("sha256:image-2".to_owned()),
            guest_agent_version: Some("guest-v2".to_owned()),
            acp_agent_name: Some("fake-agent".to_owned()),
            acp_agent_version: Some("0.2.0".to_owned()),
        };
        let ack = env
            .events
            .session_events_with_environment(node, session.id, 2, started(), Some(second))
            .await;
        assert_eq!(ack, Some(2));
        let unchanged = env
            .sessions
            .manifest(session.id)
            .await
            .expect("reads manifest")
            .expect("manifest exists");
        assert_eq!(unchanged.resolved, Some(resolved));
        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'session.environment_changed' AND target = $1",
        )
        .bind(session.id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads environment_changed detail");
        assert_eq!(
            detail["keys"],
            serde_json::json!([
                "acp_agent_version",
                "agent_image_sha256",
                "boot_digest",
                "guest_agent_version",
                "kernel_sha256",
                "node_agent_version",
                "rootfs_sha256",
            ])
        );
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

    struct Server {
        task: JoinHandle<()>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct ReconcileEnv {
        db: Db,
        computers: Computers,
        sessions: Sessions,
        store: Arc<PgEventStore>,
        hub: NodeHub,
        registry: Arc<dyn NodeRegistry>,
        pool: sf_core::ids::PoolId,
        join_token: String,
        url: String,
        identity: IdentityFile,
        _server: Server,
    }

    impl ReconcileEnv {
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
            let store = Arc::new(PgEventStore::new(db.clone()));
            let events = Arc::new(ControlEvents::new(
                Computers::new(db.clone()),
                Sessions::new(db.clone()),
                store.clone(),
                Arc::new(MemoryEventBus::default()),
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
                sessions,
                store,
                hub,
                registry,
                pool,
                join_token,
                url: format!("ws://{addr}/v1/node/connect"),
                identity: IdentityFile::new("reconcile"),
                _server: Server { task },
            }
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

        async fn reconnect(&self, node_id: NodeId) {
            assert!(self.hub.disconnect_node(node_id));
            wait_until(|| async { !self.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
            wait_until(|| async { self.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        }
    }

    #[tokio::test]
    async fn reconcile_leaves_a_computer_placed_after_the_node_connected() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db.clone()).await;
        let (org, project, user) = fixtures(&db).await;
        let running = env.spawn_node(test_backend());
        let node_id = env.wait_node_online().await;
        let pool = env.pool;
        let computers = Computers::new(db.clone());
        let sessions = Sessions::new(db.clone());
        let events = ControlEvents::new(
            Computers::new(db.clone()),
            Sessions::new(db.clone()),
            Arc::new(PgEventStore::new(db.clone())),
            Arc::new(MemoryEventBus::default()),
            Duration::from_secs(30),
        );

        let before = create_computer(&db, pool, org, project, user, test_spec()).await;
        let after = create_computer(&db, pool, org, project, user, test_spec()).await;
        for computer in [&before, &after] {
            assert!(
                computers
                    .assign_node(computer.id, node_id)
                    .await
                    .expect("assigns node")
            );
            assert!(
                computers
                    .set_state(computer.id, &ComputerState::Running)
                    .await
                    .expect("sets running")
            );
        }
        let session = create_session(&db, org, project, user).await;
        assert!(
            sessions
                .attach_computer(session.id, after.id)
                .await
                .expect("attaches session")
        );

        events
            .reconcile_node(node_id, Vec::new(), &[before.id])
            .await;

        let before_row = computers.get(before.id).await.expect("gets").expect("row");
        assert!(matches!(before_row.state, ComputerState::Failed { .. }));
        let after_row = computers.get(after.id).await.expect("gets").expect("row");
        assert_eq!(after_row.state, ComputerState::Running);
        let session_row = sessions.get(session.id).await.expect("gets").expect("row");
        assert!(!session_row.status.is_terminal());

        running.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reconcile_fails_missing_computer_and_ends_its_session() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(backend);
        let node_id = env.wait_node_online().await;

        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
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

        env.reconnect(node_id).await;

        let lost_reason = "lost: not present on node after reconnect".to_owned();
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
                                reason: lost_reason.clone(),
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

        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 1);
        match &stored[0].body {
            EventBody::SessionEnded { status, reason } => {
                assert_eq!(*status, SessionStatus::Failed);
                assert_eq!(reason.as_deref(), Some(lost_reason.as_str()));
            }
            other => panic!("expected session.ended, got {other:?}"),
        }

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reconcile_destroys_unknown_foreign_and_destroyed_computers() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;

        let unknown = sf_core::ids::ComputerId::new();
        let foreign = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        let other_node = insert_test_node(&env.db, env.pool).await;
        assert!(
            env.computers
                .assign_node(foreign.id, other_node)
                .await
                .expect("assigns other node")
        );
        let destroyed = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(destroyed.id, node_id)
                .await
                .expect("assigns node")
        );
        assert!(
            env.computers
                .set_state(destroyed.id, &ComputerState::Destroyed)
                .await
                .expect("destroys")
        );

        for computer_id in [unknown, foreign.id, destroyed.id] {
            let outcome = env
                .hub
                .send_command(
                    node_id,
                    Command::CreateComputer {
                        computer_id,
                        spec: test_spec(),
                    },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("create command completes");
            assert_eq!(outcome, CommandOutcome::Ok);
            assert_eq!(
                backend.state(computer_id).await.expect("backend state"),
                ComputerState::Running
            );
        }

        env.reconnect(node_id).await;

        wait_until(
            || async {
                let mut all_gone = true;
                for computer_id in [unknown, foreign.id, destroyed.id] {
                    if backend.state(computer_id).await.is_ok() {
                        all_gone = false;
                    }
                }
                all_gone
            },
            WAIT_TIMEOUT,
        )
        .await;

        let foreign_row = env
            .computers
            .get(foreign.id)
            .await
            .expect("gets foreign")
            .expect("foreign exists");
        assert_eq!(foreign_row.node_id, Some(other_node));
        let destroyed_row = env
            .computers
            .get(destroyed.id)
            .await
            .expect("gets destroyed")
            .expect("destroyed exists");
        assert_eq!(destroyed_row.state, ComputerState::Destroyed);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reconcile_updates_present_computer_state_from_inventory() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;

        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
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
                    spec: test_spec(),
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
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Stopped)
                .await
                .expect("sets stopped")
        );

        env.reconnect(node_id).await;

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

        node.stop().await.expect("node stops");
    }
    #[tokio::test]
    async fn running_goal_computer_receives_gitconfig_with_bot_identity() {
        use sf_db::{
            AuditActor, AuditContext, GithubStore, GoalStore, GoalVisibility, NewGithubApp,
            NewGoal, Placement, SecretKey, insert_test_node, insert_test_pool,
        };
        use sf_proto::files::{
            FileSessionRequest, FileSessionResponse, decode_file_frame, encode_file_frame,
        };
        use sf_proto::node::{ControlMessage, TunnelTarget};

        use crate::github::TEST_PRIVATE_KEY_PEM;
        use crate::nodes::hub::LinkOutgoing;

        let Some(db) = test_db().await else { return };
        let env = setup(db.clone(), Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&db).await;
        let pool = insert_test_pool(&db, Some(org)).await;
        let node = insert_test_node(&db, pool).await;
        let (connection_id, mut control_rx, _cancel) = env.hub.connect(node);
        let key =
            SecretKey::from_hex("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .expect("valid key");
        GithubStore::new(db.clone(), key)
            .create_app_audited(
                NewGithubApp {
                    app_id: 4242,
                    slug: "software-factory".to_owned(),
                    client_id: "Iv1.fake-client".to_owned(),
                    bot_user_id: 777,
                    web_url: "https://github.com".to_owned(),
                    api_url: "https://api.github.com".to_owned(),
                    private_key: TEST_PRIVATE_KEY_PEM.to_owned(),
                    client_secret: "client-secret".to_owned(),
                    webhook_secret: "webhook-secret".to_owned(),
                    webhooks_enabled: false,
                    created_by: user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("creates app");
        let goal = GoalStore::new(db.clone())
            .create_audited(
                org,
                AuditActor::System,
                user,
                NewGoal {
                    project_id: project,
                    name: "Gitconfig goal".to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    default_placement: Placement::Fresh,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                    orchestrator_model: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates goal");
        let computer = create_computer(&db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        sqlx::query("UPDATE computers SET goal_id = $2 WHERE id = $1")
            .bind(computer.id.as_uuid())
            .bind(goal.id.as_uuid())
            .execute(db.pool())
            .await
            .expect("assigns goal");
        let hub = env.hub.clone();
        let computer_id = computer.id;
        let expected_content = "[user]\n\tname = software-factory[bot]\n\temail = 777+software-factory[bot]@users.noreply.github.com\n[credential]\n\thelper =\n";
        let fake_node = tokio::spawn(async move {
            loop {
                match control_rx.recv().await.expect("control channel open") {
                    LinkOutgoing::Message(ControlMessage::OpenTunnel {
                        tunnel_id,
                        computer_id: target_computer,
                        target: TunnelTarget::Files,
                    }) => {
                        assert_eq!(target_computer, computer_id);
                        let mut input = Vec::new();
                        loop {
                            match control_rx.recv().await.expect("tunnel input") {
                                LinkOutgoing::Binary(frame) => {
                                    let payload = frame[8..].to_vec();
                                    if payload.is_empty() {
                                        break;
                                    }
                                    input.extend_from_slice(&payload);
                                }
                                LinkOutgoing::Message(ControlMessage::TunnelAck { .. }) => {}
                                _ => panic!("unexpected tunnel message"),
                            }
                        }
                        let (request, consumed) = decode_file_frame::<FileSessionRequest>(&input)
                            .expect("decodes request")
                            .expect("complete request");
                        assert_eq!(
                            request,
                            FileSessionRequest::Write {
                                path: "/etc/gitconfig".to_owned(),
                                mode: 0o644,
                            }
                        );
                        let content = input[consumed..].to_vec();
                        assert_eq!(String::from_utf8_lossy(&content), expected_content);
                        let response = FileSessionResponse::Write {
                            size: u64::try_from(content.len()).expect("size"),
                        };
                        let encoded = encode_file_frame(&response).expect("encodes response");
                        let mut frame = tunnel_id.to_be_bytes().to_vec();
                        frame.extend_from_slice(&encoded);
                        hub.tunnel_binary(node, connection_id, &frame).await;
                        hub.tunnel_closed(node, connection_id, tunnel_id, None);
                        return content;
                    }
                    LinkOutgoing::Message(ControlMessage::TunnelAck { .. })
                    | LinkOutgoing::Message(ControlMessage::CloseTunnel { .. }) => {}
                    _ => {}
                }
            }
        });
        env.events
            .computer_state(
                node,
                ComputerReport {
                    computer_id: computer.id,
                    state: ComputerState::Running,
                },
            )
            .await;
        let content = tokio::time::timeout(WAIT_TIMEOUT, fake_node)
            .await
            .expect("gitconfig write timeout")
            .expect("fake node task");
        assert_eq!(String::from_utf8_lossy(&content), expected_content);
    }

    #[tokio::test]
    async fn reconcile_attaches_active_sessions_and_handles_not_found() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use sf_proto::{
            PROTOCOL_VERSION,
            codec::{GuestSide, Incoming},
            guest::{GuestRequest, GuestResponse},
        };

        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let attach_count = Arc::new(AtomicUsize::new(0));
        let guest_count = Arc::clone(&attach_count);
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let guest_count = Arc::clone(&guest_count);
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
                                .expect("sends hello");
                        }
                        Ok(Some(Incoming::Message(GuestRequest::SessionAttach { session_id }))) => {
                            guest_count.fetch_add(1, Ordering::SeqCst);
                            guest
                                .send(&GuestResponse::SessionError {
                                    session_id,
                                    message: "session is not running".to_owned(),
                                })
                                .await
                                .expect("sends session error");
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            });
        });
        let backend = Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest));
        let node = env.spawn_node(backend);
        let node_id = env.wait_node_online().await;

        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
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
                    spec: test_spec(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("creates computer on node");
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

        let running_session = create_session(&env.db, org, project, user).await;
        let starting_session = create_session(&env.db, org, project, user).await;
        let completed_session = create_session(&env.db, org, project, user).await;
        for session in [&running_session, &starting_session, &completed_session] {
            assert!(
                env.sessions
                    .attach_computer(session.id, computer.id)
                    .await
                    .expect("attaches session")
            );
        }
        env.sessions
            .set_status(running_session.id, SessionStatus::Running)
            .await
            .expect("sets running");
        env.sessions
            .set_status(completed_session.id, SessionStatus::Completed)
            .await
            .expect("completes session");

        sqlx::query(
            "INSERT INTO jobs (id, queue, payload, run_at)
             VALUES ($1, 'session_start', $2, now() + interval '1 hour')",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(serde_json::json!({
            "session_id": starting_session.id,
            "cwd": "/workspace/orchestrator",
        }))
        .execute(env.db.pool())
        .await
        .expect("queues the start job");

        env.reconnect(node_id).await;

        wait_until(
            || async {
                attach_count.load(Ordering::SeqCst) >= 2
                    && env
                        .sessions
                        .get(running_session.id)
                        .await
                        .expect("gets session")
                        .is_some_and(|row| row.status == SessionStatus::Failed)
            },
            WAIT_TIMEOUT,
        )
        .await;
        assert_eq!(attach_count.load(Ordering::SeqCst), 2);

        let stored = env
            .store
            .read(running_session.id, 0, 10)
            .await
            .expect("reads events");
        assert_eq!(stored.len(), 1);
        match &stored[0].body {
            EventBody::SessionEnded { status, reason } => {
                assert_eq!(*status, SessionStatus::Failed);
                assert_eq!(
                    reason.as_deref(),
                    Some("agent not running after node restart")
                );
            }
            other => panic!("expected session ended, got {other:?}"),
        }
        assert_eq!(
            env.sessions
                .get(starting_session.id)
                .await
                .expect("gets session")
                .expect("session exists")
                .status,
            SessionStatus::Starting
        );
        let session_id = starting_session.id.to_string();
        let payloads: Vec<Value> =
            sqlx::query_scalar("SELECT payload FROM jobs WHERE queue = 'session_start'")
                .fetch_all(env.db.pool())
                .await
                .expect("reads jobs");
        let starts: Vec<&Value> = payloads
            .iter()
            .filter(|payload| payload["session_id"].as_str() == Some(session_id.as_str()))
            .collect();
        assert_eq!(starts.len(), 1, "start jobs were {payloads:?}");
        assert_eq!(starts[0]["cwd"], "/workspace/orchestrator");
        let completed = env
            .sessions
            .get(completed_session.id)
            .await
            .expect("gets completed session")
            .expect("session exists");
        assert_eq!(completed.status, SessionStatus::Completed);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reconcile_destroys_failed_computer_reported_live() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let computer = create_computer(&env.db, env.pool, org, project, user, test_spec()).await;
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
                    spec: test_spec(),
                },
                WAIT_TIMEOUT,
            )
            .await
            .expect("creates computer on node");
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
        let failed = ComputerState::Failed {
            reason: "node lost".to_owned(),
        };
        assert!(
            env.computers
                .set_state(computer.id, &failed)
                .await
                .expect("marks failed")
        );

        env.reconnect(node_id).await;

        wait_until(
            || async { backend.state(computer.id).await.is_err() },
            WAIT_TIMEOUT,
        )
        .await;
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, failed);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn end_when_idle_keeps_session_open_while_prompt_job_is_claimed() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        assert!(
            env.sessions
                .set_end_when_idle(session.id, true)
                .await
                .expect("sets end_when_idle")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("marks idle")
        );
        let jobs = PgJobQueue::new(env.db.clone());
        jobs.enqueue(
            "session_prompt",
            serde_json::json!({
                "session_id": session.id,
                "run_id": sf_core::ids::RunId::new(),
                "text": "tool",
            }),
            None,
        )
        .await
        .expect("enqueues prompt");
        let claimed = jobs
            .claim("session_prompt", 60)
            .await
            .expect("claims prompt")
            .expect("prompt job exists");
        assert_eq!(claimed.queue, "session_prompt");

        let completed = event(EventBody::RunCompleted {
            stop_reason: StopReason::EndTurn,
        });
        let ack = env
            .events
            .session_events(node, session.id, 1, vec![completed])
            .await;
        assert_eq!(ack, Some(1));

        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Idle);
        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 1, "events were {stored:?}");
        assert!(matches!(
            stored[0].body,
            EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn
            }
        ));
    }

    #[tokio::test]
    async fn end_when_idle_ends_session_when_only_the_finished_runs_job_remains() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let session = create_session(&env.db, org, project, user).await;
        let node = host_session(&env, org, project, user, session.id).await;
        assert!(
            env.sessions
                .set_end_when_idle(session.id, true)
                .await
                .expect("sets end_when_idle")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("marks idle")
        );
        let finished_run = sf_core::ids::RunId::new();
        let jobs = PgJobQueue::new(env.db.clone());
        jobs.enqueue(
            "session_prompt",
            serde_json::json!({
                "session_id": session.id,
                "run_id": finished_run,
                "text": "tool",
            }),
            None,
        )
        .await
        .expect("enqueues prompt");
        let claimed = jobs
            .claim("session_prompt", 60)
            .await
            .expect("claims prompt")
            .expect("prompt job exists");
        assert_eq!(claimed.queue, "session_prompt");

        let completed = NewSessionEvent {
            run_id: Some(finished_run),
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn,
            },
        };
        let ack = env
            .events
            .session_events(node, session.id, 1, vec![completed])
            .await;
        assert_eq!(ack, Some(1));

        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Completed);
        let stored = env.store.read(session.id, 0, 10).await.expect("reads");
        assert!(
            stored
                .iter()
                .any(|event| matches!(event.body, EventBody::SessionEnded { .. })),
            "events were {stored:?}"
        );
    }

    #[tokio::test]
    async fn suspended_report_during_resume_does_not_regress_creating_computer() {
        let Some(db) = test_db().await else { return };
        let env = setup(db, Duration::from_millis(200)).await;
        let (org, project, user) = fixtures(&env.db).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        let node = assign_to_node(&env, pool, computer.id).await;
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        assert!(
            env.computers
                .begin_resume(computer.id)
                .await
                .expect("begins resume")
        );

        env.events
            .computer_state(
                node,
                ComputerReport {
                    computer_id: computer.id,
                    state: ComputerState::Suspended,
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

        env.events
            .computer_state(
                node,
                ComputerReport {
                    computer_id: computer.id,
                    state: ComputerState::Running,
                },
            )
            .await;
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
    }

    #[tokio::test]
    async fn crashed_report_fails_open_run_and_queues_one_restart() {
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
        let running = create_session(&env.db, org, project, user).await;
        let idle = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(running.id, computer.id)
                .await
                .expect("attaches running session")
        );
        assert!(
            env.sessions
                .attach_computer(idle.id, computer.id)
                .await
                .expect("attaches idle session")
        );
        env.sessions
            .set_status(running.id, SessionStatus::Running)
            .await
            .expect("sets running");
        env.sessions
            .set_status(idle.id, SessionStatus::Idle)
            .await
            .expect("sets idle");
        let run_id = sf_core::ids::RunId::new();
        env.store
            .append(
                running.id,
                vec![NewSessionEvent {
                    run_id: Some(run_id),
                    ts: OffsetDateTime::UNIX_EPOCH,
                    body: EventBody::RunStarted,
                }],
            )
            .await
            .expect("appends run started");
        let report = ComputerReport {
            computer_id: computer.id,
            state: ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            },
        };

        env.events.computer_state(node, report.clone()).await;
        env.events.computer_state(node, report).await;

        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            row.state,
            ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned()
            }
        );
        let stored = env.store.read(running.id, 0, 10).await.expect("reads");
        assert_eq!(stored.len(), 2, "events were {stored:?}");
        assert_eq!(stored[1].run_id, Some(run_id));
        assert_eq!(
            stored[1].body,
            EventBody::RunFailed {
                error: "computer stopped unexpectedly during this turn; changes made in the turn may be incomplete"
                    .to_owned()
            }
        );
        let running_row = env
            .sessions
            .get(running.id)
            .await
            .expect("gets running session")
            .expect("running session exists");
        assert_eq!(running_row.status, SessionStatus::Idle);
        assert!(
            env.store
                .read(idle.id, 0, 10)
                .await
                .expect("reads idle")
                .is_empty()
        );
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
             WHERE queue = 'computer_restart' AND payload->>'computer_id' = $1",
        )
        .bind(computer.id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts restart jobs");
        assert_eq!(queued, 1);
    }

    #[tokio::test]
    async fn crash_while_a_restart_is_being_handled_queues_another_restart() {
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
        let report = ComputerReport {
            computer_id: computer.id,
            state: ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            },
        };

        env.events.computer_state(node, report.clone()).await;
        let claimed: i64 = sqlx::query_scalar(
            "WITH claimed AS (
                 UPDATE jobs
                 SET leased_until = now() + interval '60 seconds'
                 WHERE queue = 'computer_restart' AND payload->>'computer_id' = $1
                 RETURNING 1
             )
             SELECT count(*) FROM claimed",
        )
        .bind(computer.id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("leases the restart job");
        assert_eq!(claimed, 1);
        env.events.computer_state(node, report.clone()).await;
        env.events.computer_state(node, report).await;

        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
             WHERE queue = 'computer_restart'
               AND payload->>'computer_id' = $1
               AND leased_until IS NULL",
        )
        .bind(computer.id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts waiting restart jobs");
        assert_eq!(waiting, 1);
    }

    #[tokio::test]
    async fn reconcile_fails_missing_persistent_computer_and_ends_its_session() {
        let Some(db) = test_db().await else { return };
        let env = ReconcileEnv::start(db).await;
        let (org, project, user) = fixtures(&env.db).await;
        let backend = test_backend();
        let node = env.spawn_node(backend);
        let node_id = env.wait_node_online().await;

        let mut spec = test_spec();
        spec.retention = sf_core::compute::Retention::Persistent {
            idle_suspend_secs: 60,
        };
        let computer = create_computer(&env.db, env.pool, org, project, user, spec).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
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

        env.reconnect(node_id).await;

        let lost_reason = "lost: not present on node after reconnect".to_owned();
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
                                reason: lost_reason.clone(),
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

        node.stop().await.expect("node stops");
    }
}
