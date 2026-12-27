//! Session orchestration: creation, prompts, cancellation, approvals and jobs.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use tokio::time::Instant;

use serde::Deserialize;
use sf_core::{
    authz::Principal,
    compute::{
        BootSource, ComputerSpec, ComputerState, EgressDefault, EgressPolicy, IsolationLevel,
        Resources, Retention,
    },
    ids::{ApprovalId, ComputerId, NodeId, OrgId, ProjectId, RunId, SessionId, UserId},
    policy::Policy,
    session::{EventBody, NewSessionEvent, Session, SessionStatus},
    store::{BusMessage, EventBus, EventStore, Job, JobQueue, StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, Computers, GoalRole, NewComputer, NewSession,
    ProviderKind as DbProviderKind, Providers, RestartDecision, Sessions,
};
use sf_gateway::token::{SESSION_TOKEN_TTL, TokenSigner};
use sf_proto::{
    GatewayApi,
    node::{Command, CommandOutcome, ErrorCode},
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    nodes::{HubError, NodeHub},
    pg::PgNodeRegistry,
};

use super::{
    COMPUTER_RESTART_QUEUE, RESTART_LIMIT_REASON, SecretDeliverer, begin_approval_response,
    finish_approval_response, record_approval_resolution,
    wake::{WAKE_POLL_INTERVAL, WAKE_TIMEOUT, WakeTrigger},
};

pub(crate) const SESSION_START_QUEUE: &str = "session_start";
const SESSION_PROMPT_QUEUE: &str = "session_prompt";
const JOB_LEASE_SECS: u32 = 60;
const START_TIMEOUT: Duration = Duration::from_secs(60);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_WAIT: Duration = Duration::from_millis(200);
const MAX_ATTEMPTS: u32 = 5;

/// Configuration for [`SessionOrchestrator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorConfig {
    /// Base URL of the inference gateway given to agents.
    pub gateway_url: String,
    /// Working directory for the agent inside its computer.
    pub workspace_dir: String,
    /// Default egress policy for new computers.
    pub default_egress: EgressDefault,
}

/// Fields needed to create and start a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionRequest {
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Who started the session.
    pub created_by: Principal,
    /// The person who requested it when it runs as a minion.
    pub requested_by: Option<UserId>,
    /// Standing instructions stored with the session.
    pub instructions: String,
    /// Boot source for the session's new computer, or the default when `None`.
    pub boot: Option<BootSource>,
    /// Egress policy for the session's new computer, or the policy default.
    pub egress: Option<EgressPolicy>,
    /// ACP agent to launch.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Short human-readable title.
    pub title: String,
    /// Policy resolved and frozen for the session.
    pub policy: Policy,
    /// Resources for the session's computer.
    pub resources: Resources,
    /// Optional first prompt.
    pub prompt: Option<String>,
    /// Whether to end the session once its runs complete.
    pub end_when_idle: bool,
    /// Existing running computer to attach to instead of creating one.
    pub computer_id: Option<ComputerId>,
    /// Working directory for the agent, or the default when `None`.
    pub cwd: Option<String>,
}

/// Why a session operation could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    /// The policy does not allow the requested model.
    #[error("model is not allowed by policy")]
    ModelNotAllowed,
    /// The org has no default pool and there is no shared pool.
    #[error("org has no pool")]
    NoPool,
    /// The session or approval does not exist.
    #[error("not found")]
    NotFound,
    /// The session has already ended.
    #[error("session has ended")]
    SessionEnded,
    /// The session has no connected node or is not running.
    #[error("session is not running")]
    NotRunning,
    /// Storage failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The node hub failed.
    #[error(transparent)]
    Hub(#[from] HubError),
    /// The node rejected a command.
    #[error("node command failed: {0}")]
    Command(String),
    /// The computer is not running.
    #[error("computer is not running")]
    ComputerNotRunning,
    /// The computer's node is offline.
    #[error("node_offline")]
    NodeOffline,
    /// The computer already hosts an active session.
    #[error("computer_busy")]
    ComputerBusy,
    /// The computer did not reach `running` before the wake timeout.
    #[error("timed out waiting for computer to resume")]
    ResumeTimeout,
}

enum RestartOutcome {
    Restarted,
    AlreadyRunning,
    InProgress,
    Skipped,
    NodeOffline,
    Retry(String),
}

#[derive(Debug, Deserialize)]
struct SessionStartPayload {
    session_id: SessionId,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ComputerRestartPayload {
    computer_id: ComputerId,
}

#[derive(Debug, Deserialize)]
struct SessionPromptPayload {
    session_id: SessionId,
    run_id: RunId,
    text: String,
    #[serde(default)]
    parts: Vec<sf_db::GoalPromptPart>,
}

/// Creates sessions, sends prompts and approvals, and processes background jobs.
pub struct SessionOrchestrator {
    sessions: Arc<Sessions>,
    computers: Arc<Computers>,
    providers: Providers,
    registry: Arc<PgNodeRegistry>,
    hub: NodeHub,
    jobs: Arc<dyn JobQueue>,
    event_store: Arc<dyn EventStore>,
    event_bus: Arc<dyn EventBus>,
    signer: Arc<TokenSigner>,
    secret_delivery: Option<Arc<SecretDeliverer>>,
    config: OrchestratorConfig,
}

impl SessionOrchestrator {
    /// Creates an orchestrator from its storage, node and token handles.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sessions: Sessions,
        computers: Computers,
        providers: Providers,
        registry: Arc<PgNodeRegistry>,
        hub: NodeHub,
        jobs: Arc<dyn JobQueue>,
        event_store: Arc<dyn EventStore>,
        event_bus: Arc<dyn EventBus>,
        signer: Arc<TokenSigner>,
        config: OrchestratorConfig,
    ) -> Self {
        Self {
            sessions: Arc::new(sessions),
            computers: Arc::new(computers),
            providers,
            registry,
            hub,
            jobs,
            event_store,
            event_bus,
            signer,
            secret_delivery: None,
            config,
        }
    }

    /// Attaches the deliverer that sends secrets after a computer restart.
    pub fn with_secret_delivery(mut self, delivery: Arc<SecretDeliverer>) -> Self {
        self.secret_delivery = Some(delivery);
        self
    }

    /// Wakes a suspended computer, waits for `running`, and records the resume.
    ///
    /// One caller wins the database compare-and-set and sends `SetComputerSecrets`
    /// before `StartComputer`; other callers wait for the node to report `running`.
    pub(crate) async fn ensure_running(
        &self,
        computer_id: ComputerId,
        trigger: WakeTrigger,
    ) -> Result<(), OrchestratorError> {
        let deadline = Instant::now() + WAKE_TIMEOUT;
        let mut started_at: Option<Instant> = None;
        loop {
            let Some(computer) = self.computers.get(computer_id).await? else {
                return Err(OrchestratorError::ComputerNotRunning);
            };
            let needs_node = matches!(
                &computer.state,
                ComputerState::Running
                    | ComputerState::Creating
                    | ComputerState::Suspended
                    | ComputerState::Crashed { .. }
            );
            if needs_node
                && !computer
                    .node_id
                    .is_some_and(|node| self.hub.is_connected(node))
            {
                return Err(OrchestratorError::NodeOffline);
            }
            match &computer.state {
                ComputerState::Running => {
                    if let Some(started) = started_at {
                        self.computers.touch_activity(computer_id).await?;
                        let duration_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let context = AuditContext {
                            computer_id: Some(computer_id),
                            ..AuditContext::default()
                        };
                        crate::audit::record_now(
                            &self.computers.audit_log(),
                            Some(computer.org_id),
                            AuditActor::System,
                            AuditAction::ComputerResumed,
                            &computer_id.to_string(),
                            serde_json::json!({
                                "duration_ms": duration_ms,
                                "trigger": trigger.as_str(),
                            }),
                            &context,
                        )
                        .await?;
                        tracing::info!(
                            computer_id = %computer_id,
                            trigger = trigger.as_str(),
                            duration_ms,
                            "computer resumed"
                        );
                    }
                    return Ok(());
                }
                ComputerState::Suspended => {
                    if self.computers.begin_resume(computer_id).await? {
                        started_at = Some(Instant::now());
                        self.start_resumed_computer(&computer).await?;
                    }
                }
                ComputerState::Creating => {}
                ComputerState::Crashed { .. } => match self.restart_computer(computer_id).await? {
                    RestartOutcome::Retry(message) => {
                        let db = self.sessions.audit_log().db();
                        crate::control::enqueue_computer_restart(&db, computer_id).await;
                        return Err(OrchestratorError::Command(message));
                    }
                    RestartOutcome::NodeOffline => return Err(OrchestratorError::NodeOffline),
                    RestartOutcome::Restarted
                    | RestartOutcome::AlreadyRunning
                    | RestartOutcome::InProgress
                    | RestartOutcome::Skipped => {}
                },
                ComputerState::Pending
                | ComputerState::Paused
                | ComputerState::Stopped
                | ComputerState::Destroyed
                | ComputerState::Failed { .. } => {
                    return Err(OrchestratorError::ComputerNotRunning);
                }
            }
            if Instant::now() >= deadline {
                return Err(OrchestratorError::ResumeTimeout);
            }
            tokio::time::sleep(WAKE_POLL_INTERVAL).await;
        }
    }

    async fn start_resumed_computer(
        &self,
        computer: &sf_db::ComputerRow,
    ) -> Result<(), OrchestratorError> {
        let computer_id = computer.id;
        let Some(node_id) = computer.node_id else {
            self.computers.abort_resume(computer_id).await?;
            return Err(OrchestratorError::NodeOffline);
        };
        if !self.hub.is_connected(node_id) {
            self.computers.abort_resume(computer_id).await?;
            return Err(OrchestratorError::NodeOffline);
        }
        if let Some(delivery) = &self.secret_delivery
            && let Err(error) = delivery.deliver_computer(computer_id).await
        {
            self.computers.abort_resume(computer_id).await?;
            return Err(error.into());
        }
        match self
            .hub
            .send_command(
                node_id,
                Command::StartComputer { computer_id },
                START_TIMEOUT,
            )
            .await
        {
            Ok(CommandOutcome::Ok) => {
                if computer.suspended_at.is_some() {
                    self.reattach_resumed_sessions(node_id, computer_id).await?;
                }
                Ok(())
            }
            Ok(CommandOutcome::Error {
                code: ErrorCode::InvalidState,
                message,
            }) => {
                let Some(fresh) = self.computers.get(computer_id).await? else {
                    return Err(OrchestratorError::ComputerNotRunning);
                };
                match fresh.state {
                    ComputerState::Running => Ok(()),
                    ComputerState::Creating => {
                        if self
                            .computers
                            .set_state(computer_id, &ComputerState::Running)
                            .await?
                        {
                            Ok(())
                        } else {
                            Err(OrchestratorError::ComputerNotRunning)
                        }
                    }
                    ComputerState::Crashed { .. } => Ok(()),
                    ComputerState::Destroyed | ComputerState::Failed { .. } => {
                        Err(OrchestratorError::ComputerNotRunning)
                    }
                    _ => Err(OrchestratorError::Command(message)),
                }
            }
            Ok(CommandOutcome::Error {
                code: ErrorCode::IncompatibleSnapshot,
                message,
            }) => {
                self.computers
                    .set_state(
                        computer_id,
                        &ComputerState::Crashed {
                            reason: message.clone(),
                        },
                    )
                    .await?;
                match self.restart_computer(computer_id).await? {
                    RestartOutcome::Retry(error) => {
                        let db = self.sessions.audit_log().db();
                        crate::control::enqueue_computer_restart(&db, computer_id).await;
                        Err(OrchestratorError::Command(error))
                    }
                    RestartOutcome::Restarted
                    | RestartOutcome::AlreadyRunning
                    | RestartOutcome::InProgress
                    | RestartOutcome::Skipped => Ok(()),
                    RestartOutcome::NodeOffline => Err(OrchestratorError::NodeOffline),
                }
            }
            Ok(CommandOutcome::Error { message, .. }) => {
                self.computers.abort_resume(computer_id).await?;
                Err(OrchestratorError::Command(message))
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.computers.abort_resume(computer_id).await?;
                Err(OrchestratorError::Command(
                    "unexpected snapshot outcome from start computer".to_owned(),
                ))
            }
            Err(error) => {
                self.computers.abort_resume(computer_id).await?;
                Err(map_hub_error(error))
            }
        }
    }

    async fn reattach_resumed_sessions(
        &self,
        node_id: NodeId,
        computer_id: ComputerId,
    ) -> StoreResult<()> {
        for session in self.sessions.list_active_on_computer(computer_id).await? {
            match self
                .hub
                .send_command(
                    node_id,
                    Command::AttachSession {
                        computer_id,
                        session_id: session.id,
                        goal_file_token: Some(
                            self.signer.mint_goal_file_token(computer_id, session.id),
                        ),
                    },
                    COMMAND_TIMEOUT,
                )
                .await
            {
                Ok(CommandOutcome::Ok) => {}
                Ok(CommandOutcome::Error { message, .. }) => debug!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %message,
                    "could not reattach session after resume"
                ),
                Ok(CommandOutcome::Snapshot(_)) => warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    "unexpected snapshot outcome from attach session"
                ),
                Err(error) => warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to send attach session after resume"
                ),
            }
        }
        Ok(())
    }

    /// Creates a session, attaching to an existing computer when asked, and
    /// enqueues its start.
    pub async fn create(&self, request: NewSessionRequest) -> Result<Session, OrchestratorError> {
        self.create_audited(request, &AuditContext::default()).await
    }

    /// Creates a session and records the request context.
    pub async fn create_audited(
        &self,
        request: NewSessionRequest,
        context: &AuditContext,
    ) -> Result<Session, OrchestratorError> {
        if !request.policy.allows_model(&request.model) {
            return Err(OrchestratorError::ModelNotAllowed);
        }
        let session = if let Some(computer_id) = request.computer_id {
            let computer = self
                .computers
                .get(computer_id)
                .await?
                .ok_or(OrchestratorError::NotFound)?;
            if computer.org_id != request.org_id || computer.project_id != request.project_id {
                return Err(OrchestratorError::NotFound);
            }
            if computer.state != ComputerState::Running {
                return Err(OrchestratorError::ComputerNotRunning);
            }
            let node_id = computer.node_id.ok_or(OrchestratorError::NodeOffline)?;
            if !self.hub.is_connected(node_id) {
                return Err(OrchestratorError::NodeOffline);
            }
            self.sessions
                .create_attached_audited(
                    NewSession {
                        org_id: request.org_id,
                        project_id: request.project_id,
                        created_by: request.created_by,
                        requested_by: request.requested_by,
                        instructions: request.instructions.clone(),
                        agent: request.agent,
                        model: request.model,
                        policy: request.policy,
                        title: request.title,
                    },
                    computer.id,
                    true,
                    context,
                )
                .await?
                .ok_or(OrchestratorError::ComputerBusy)?
        } else {
            let pool_id = self
                .registry
                .default_pool_for_org(request.org_id)
                .await?
                .ok_or(OrchestratorError::NoPool)?;
            let spec = ComputerSpec {
                boot: request.boot.unwrap_or_else(|| BootSource::Oci {
                    reference: "sf/dev".to_owned(),
                    digest: String::new(),
                }),
                resources: request.resources,
                retention: Retention::Ephemeral { ttl_secs: 3600 },
                egress: request
                    .egress
                    .or_else(|| request.policy.egress.clone())
                    .unwrap_or_else(|| EgressPolicy {
                        default: self.config.default_egress,
                        allow_hosts: Vec::new(),
                        deny_hosts: Vec::new(),
                    }),
                env: BTreeMap::new(),
                min_isolation: request
                    .policy
                    .min_isolation
                    .unwrap_or(IsolationLevel::MicroVm),
                arch: None,
                node_selector: BTreeMap::new(),
            };
            let computer = self
                .computers
                .create_for_session_audited(
                    NewComputer {
                        org_id: request.org_id,
                        project_id: request.project_id,
                        pool_id,
                        name: None,
                        spec,
                        created_by: request.created_by,
                        requested_by: request.requested_by,
                    },
                    context,
                )
                .await?;
            self.sessions
                .create_attached_audited(
                    NewSession {
                        org_id: request.org_id,
                        project_id: request.project_id,
                        created_by: request.created_by,
                        requested_by: request.requested_by,
                        instructions: request.instructions.clone(),
                        agent: request.agent,
                        model: request.model,
                        policy: request.policy,
                        title: request.title,
                    },
                    computer.id,
                    false,
                    context,
                )
                .await?
                .ok_or(OrchestratorError::Store(StoreError::NotFound))?
        };
        if request.end_when_idle {
            self.sessions.set_end_when_idle(session.id, true).await?;
        }
        self.jobs
            .enqueue(
                SESSION_START_QUEUE,
                serde_json::json!({
                    "session_id": session.id,
                    "cwd": request.cwd,
                }),
                None,
            )
            .await?;
        if let Some(text) = request.prompt {
            let run_id = RunId::new();
            self.jobs
                .enqueue(
                    SESSION_PROMPT_QUEUE,
                    serde_json::json!({
                        "session_id": session.id,
                        "run_id": run_id,
                        "text": text,
                    }),
                    None,
                )
                .await?;
        }
        Ok(session)
    }

    /// Enqueues a prompt for a non-terminal session and returns its run id.
    pub async fn prompt(
        &self,
        session: SessionId,
        text: impl Into<String>,
    ) -> Result<RunId, OrchestratorError> {
        let Some(stored) = self.sessions.get(session).await? else {
            return Err(OrchestratorError::NotFound);
        };
        if stored.status.is_terminal() {
            return Err(OrchestratorError::SessionEnded);
        }
        let run_id = RunId::new();
        self.jobs
            .enqueue(
                SESSION_PROMPT_QUEUE,
                serde_json::json!({
                    "session_id": session,
                    "run_id": run_id,
                    "text": text.into(),
                }),
                None,
            )
            .await?;
        Ok(run_id)
    }

    /// Cancels the session's current run on its node.
    pub async fn cancel(&self, session: SessionId) -> Result<(), OrchestratorError> {
        self.cancel_audited(session, AuditActor::System, &AuditContext::default())
            .await
    }

    /// Cancels the session's current run and records who cancelled it.
    pub async fn cancel_audited(
        &self,
        session: SessionId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(), OrchestratorError> {
        self.cancel_inner(session, actor, context, false).await
    }

    /// Cancels and ends a goal's session, used when stopping agents or closing a goal.
    pub async fn stop_goal_session_audited(
        &self,
        session: SessionId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(), OrchestratorError> {
        self.cancel_inner(session, actor, context, true).await
    }

    async fn cancel_inner(
        &self,
        session: SessionId,
        actor: AuditActor,
        context: &AuditContext,
        end_goal_session: bool,
    ) -> Result<(), OrchestratorError> {
        let Some(stored) = self.sessions.get(session).await? else {
            return Err(OrchestratorError::NotFound);
        };
        if stored.status.is_terminal() {
            return Ok(());
        }
        let extras = self.sessions.extras(session).await?.unwrap_or_default();
        let goal_session = extras.goal_id.is_some()
            && matches!(
                extras.goal_role,
                Some(GoalRole::Agent) | Some(GoalRole::Orchestrator)
            );
        let should_end = extras.goal_role == Some(GoalRole::Agent)
            || (end_goal_session && extras.goal_role == Some(GoalRole::Orchestrator));
        if should_end {
            self.end_session_cancelled(session).await?;
        }
        let node_id = self.node_for_session(&stored).await?;
        if let Some(node_id) = node_id
            && self.hub.is_connected(node_id)
        {
            let result = self
                .hub
                .send_command(
                    node_id,
                    Command::CancelRun {
                        session_id: session,
                    },
                    COMMAND_TIMEOUT,
                )
                .await;
            match result {
                Ok(outcome) => {
                    if !goal_session {
                        command_outcome(outcome)?;
                    }
                }
                Err(error) => {
                    if !goal_session {
                        return Err(map_hub_error(error));
                    }
                }
            }
        } else if !goal_session {
            return Err(OrchestratorError::NotRunning);
        }
        let mut audit_context = context.clone();
        audit_context.session_id = Some(session);
        audit_context.computer_id = stored.computer_id;
        crate::audit::record_now(
            &self.computers.audit_log(),
            Some(stored.org_id),
            actor,
            AuditAction::SessionCancelled,
            &session.to_string(),
            serde_json::json!({}),
            &audit_context,
        )
        .await?;
        Ok(())
    }

    async fn end_session_cancelled(&self, session: SessionId) -> StoreResult<()> {
        let reason = "cancelled";
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionEnded {
                status: SessionStatus::Cancelled,
                reason: Some(reason.to_owned()),
            },
        };
        let stored = self.event_store.append(session, vec![event]).await?;
        if let Some(last) = stored.last() {
            self.event_bus
                .publish(session, BusMessage::Appended { last_seq: last.seq })
                .await?;
        }
        self.sessions
            .set_status_ended(session, SessionStatus::Cancelled, Some(reason))
            .await?;
        Ok(())
    }

    /// Tells the node an approval decision and records it once delivered.
    pub async fn respond_approval(
        &self,
        session: SessionId,
        approval: ApprovalId,
        allowed: bool,
        decided_by: UserId,
    ) -> Result<(), OrchestratorError> {
        self.respond_approval_audited(
            session,
            approval,
            allowed,
            decided_by,
            &AuditContext::default(),
        )
        .await
    }

    /// Tells the node an approval decision, records it, and adds request context.
    pub async fn respond_approval_audited(
        &self,
        session: SessionId,
        approval: ApprovalId,
        allowed: bool,
        decided_by: UserId,
        context: &AuditContext,
    ) -> Result<(), OrchestratorError> {
        let Some(stored) = self.sessions.get(session).await? else {
            return Err(OrchestratorError::NotFound);
        };
        if !self
            .sessions
            .pending_approvals(session)
            .await?
            .iter()
            .any(|(id, _)| *id == approval)
        {
            return Err(OrchestratorError::NotFound);
        }
        let node_id = self
            .node_for_session(&stored)
            .await?
            .ok_or(OrchestratorError::NotRunning)?;
        if !self.hub.is_connected(node_id) {
            return Err(OrchestratorError::NotRunning);
        }
        let mut audit_context = context.clone();
        audit_context.session_id = Some(session);
        audit_context.computer_id = stored.computer_id;
        let pending =
            begin_approval_response(session, approval, allowed, decided_by, &audit_context);
        let outcome = self
            .hub
            .send_command(
                node_id,
                Command::RespondApproval {
                    session_id: session,
                    approval_id: approval,
                    allowed,
                },
                COMMAND_TIMEOUT,
            )
            .await
            .map_err(map_hub_error);
        let delivered = match outcome {
            Ok(outcome) => command_outcome(outcome),
            Err(error) => Err(error),
        };
        if let Err(error) = delivered {
            finish_approval_response(session, approval);
            return Err(error);
        }
        let recorded = record_approval_resolution(
            &self.sessions,
            self.event_store.as_ref(),
            self.event_bus.as_ref(),
            &pending,
        )
        .await;
        finish_approval_response(session, approval);
        if !recorded? {
            return Err(OrchestratorError::NotFound);
        }
        Ok(())
    }

    /// Claims and handles at most one job from each queue.
    pub async fn run_once(&self) -> StoreResult<usize> {
        let mut handled = 0;
        if let Some(job) = self.jobs.claim(SESSION_START_QUEUE, JOB_LEASE_SECS).await? {
            self.handle_start(job).await?;
            handled += 1;
        }
        if let Some(job) = self
            .jobs
            .claim(COMPUTER_RESTART_QUEUE, JOB_LEASE_SECS)
            .await?
        {
            self.handle_restart(job).await?;
            handled += 1;
        }
        if let Some(job) = self
            .jobs
            .claim(SESSION_PROMPT_QUEUE, JOB_LEASE_SECS)
            .await?
        {
            self.handle_prompt(job).await?;
            handled += 1;
        }
        Ok(handled)
    }

    /// Processes jobs until `shutdown` is cancelled, waiting 200 ms when idle.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(0) => {
                    if wait_or_shutdown(&shutdown).await {
                        break;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(error = %error, "orchestrator pass failed");
                    if wait_or_shutdown(&shutdown).await {
                        break;
                    }
                }
            }
        }
    }

    async fn node_for_session(&self, session: &Session) -> StoreResult<Option<NodeId>> {
        let Some(computer_id) = session.computer_id else {
            return Ok(None);
        };
        let Some(computer) = self.computers.get(computer_id).await? else {
            return Ok(None);
        };
        Ok(computer.node_id)
    }

    async fn gateway_api_for(&self, session: &Session) -> StoreResult<GatewayApi> {
        let Some((provider_name, _)) = session.model.split_once('/') else {
            return Ok(GatewayApi::default());
        };
        let kind = self
            .providers
            .resolve(session.org_id, provider_name)
            .await?
            .map(|provider| provider.kind);
        Ok(match kind {
            Some(DbProviderKind::Anthropic) => GatewayApi::AnthropicMessages,
            Some(
                DbProviderKind::OpenAi | DbProviderKind::OpenAiCompatible | DbProviderKind::Bedrock,
            )
            | None => GatewayApi::OpenAiChat,
        })
    }

    async fn end_session_failed(&self, session: SessionId, reason: &str) -> StoreResult<()> {
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason.to_owned()),
            },
        };
        let stored = self.event_store.append(session, vec![event]).await?;
        if let Some(last) = stored.last() {
            self.event_bus
                .publish(session, BusMessage::Appended { last_seq: last.seq })
                .await?;
        }
        self.sessions
            .set_status_ended(session, SessionStatus::Failed, Some(reason))
            .await?;
        Ok(())
    }

    async fn handle_start(&self, job: Job) -> StoreResult<()> {
        let payload: SessionStartPayload = match serde_json::from_value(job.payload.clone()) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(job_id = %job.id, error = %error, "invalid session_start payload");
                return self.jobs.complete(job.id).await;
            }
        };
        let Some(session) = self.sessions.get(payload.session_id).await? else {
            debug!(session_id = %payload.session_id, "session_start for unknown session");
            return self.jobs.complete(job.id).await;
        };
        if session.status.is_terminal() {
            return self.jobs.complete(job.id).await;
        }
        let Some(computer_id) = session.computer_id else {
            self.end_session_failed(session.id, "session has no computer")
                .await?;
            return self.jobs.complete(job.id).await;
        };
        let Some(computer) = self.computers.get(computer_id).await? else {
            self.end_session_failed(session.id, "computer not found")
                .await?;
            return self.jobs.complete(job.id).await;
        };
        match computer.state {
            ComputerState::Failed { reason } => {
                let reason = if reason.is_empty() {
                    "computer failed".to_owned()
                } else {
                    reason
                };
                self.end_session_failed(session.id, &reason).await?;
                return self.jobs.complete(job.id).await;
            }
            ComputerState::Destroyed => {
                self.end_session_failed(session.id, "computer destroyed")
                    .await?;
                return self.jobs.complete(job.id).await;
            }
            ComputerState::Running => {}
            _ => {
                debug!(
                    session_id = %session.id,
                    computer_id = %computer.id,
                    "waiting for session computer to run"
                );
                return self.jobs.fail(job.id, "computer is not running", 1).await;
            }
        }
        let Some(node_id) = computer.node_id else {
            return self
                .retry_or_fail_start(&job, &session, "computer has no node")
                .await;
        };
        if !self.hub.is_connected(node_id) {
            if crate::control::node_within_loss_grace(node_id) {
                if let Err(error) = self.decrement_job_attempts(job.id).await {
                    warn!(
                        job_id = %job.id,
                        error = %error,
                        "failed to reset start attempt count during node disconnect"
                    );
                }
                return self
                    .jobs
                    .fail(job.id, crate::control::NODE_OFFLINE_REASON, 2)
                    .await;
            }
            self.end_session_failed(session.id, crate::control::NODE_OFFLINE_REASON)
                .await?;
            return self.jobs.complete(job.id).await;
        }
        let command = self
            .build_start_command(&session, computer_id, payload.cwd, false, 0)
            .await?;
        match self.hub.send_command(node_id, command, START_TIMEOUT).await {
            Ok(CommandOutcome::Ok) => self.jobs.complete(job.id).await,
            Ok(CommandOutcome::Error { message, .. }) => {
                self.retry_or_fail_start(&job, &session, &message).await
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.retry_or_fail_start(
                    &job,
                    &session,
                    "unexpected snapshot outcome from start session",
                )
                .await
            }
            Err(error) => {
                self.retry_or_fail_start(&job, &session, &error.to_string())
                    .await
            }
        }
    }

    async fn build_start_command(
        &self,
        session: &Session,
        computer_id: ComputerId,
        cwd: Option<String>,
        resume: bool,
        next_local_seq: u64,
    ) -> StoreResult<Command> {
        let gateway_api = self.gateway_api_for(session).await?;
        let extras = self.sessions.extras(session.id).await?.unwrap_or_default();
        let mut instructions = extras.instructions;
        let goal_tools = extras.goal_id.is_some();
        if goal_tools && !instructions.contains(crate::goals::GOAL_FILES_INSTRUCTIONS) {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(crate::goals::GOAL_FILES_INSTRUCTIONS);
        }
        let memory_tools = match sf_db::MemoryStore::new(self.sessions.audit_log().db())
            .memories_enabled(session.org_id)
            .await
        {
            Ok(enabled) => enabled,
            Err(error) => {
                return Err(StoreError::Backend(Box::new(error)));
            }
        };
        if memory_tools && !instructions.contains(crate::memories::MEMORY_TOOLS_INSTRUCTIONS) {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(crate::memories::MEMORY_TOOLS_INSTRUCTIONS);
        }
        let token = self
            .signer
            .mint(session.id, OffsetDateTime::now_utc() + SESSION_TOKEN_TTL);
        let goal_file_token = Some(self.signer.mint_goal_file_token(computer_id, session.id));
        let cwd = cwd
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or_else(|| self.config.workspace_dir.clone());
        Ok(Command::StartSession {
            computer_id,
            session_id: session.id,
            agent: session.agent.clone(),
            model: session.model.clone(),
            gateway_url: self.config.gateway_url.clone(),
            gateway_token: token,
            goal_file_token,
            gateway_api,
            cwd,
            instructions,
            goal_tools,
            memory_tools,
            resume,
            next_local_seq,
        })
    }

    async fn retry_or_fail_start(
        &self,
        job: &Job,
        session: &Session,
        message: &str,
    ) -> StoreResult<()> {
        if job.attempts >= MAX_ATTEMPTS {
            warn!(
                session_id = %session.id,
                error = %message,
                "session failed to start"
            );
            self.end_session_failed(session.id, message).await?;
            self.jobs.complete(job.id).await
        } else {
            warn!(
                session_id = %session.id,
                error = %message,
                "failed to start session; retrying"
            );
            self.jobs.fail(job.id, message, 2).await
        }
    }

    async fn handle_restart(&self, job: Job) -> StoreResult<()> {
        let payload: ComputerRestartPayload = match serde_json::from_value(job.payload.clone()) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(job_id = %job.id, error = %error, "invalid computer_restart payload");
                return self.jobs.complete(job.id).await;
            }
        };
        match self.restart_computer(payload.computer_id).await? {
            RestartOutcome::Retry(message) => {
                warn!(
                    computer_id = %payload.computer_id,
                    error = %message,
                    "failed to start crashed computer; retrying"
                );
                self.jobs.fail(job.id, &message, 2).await
            }
            RestartOutcome::NodeOffline => {
                debug!(
                    computer_id = %payload.computer_id,
                    "computer node offline; leaving restart for reconnect"
                );
                self.jobs.complete(job.id).await
            }
            RestartOutcome::Restarted
            | RestartOutcome::AlreadyRunning
            | RestartOutcome::InProgress
            | RestartOutcome::Skipped => self.jobs.complete(job.id).await,
        }
    }

    async fn restart_computer(&self, computer_id: ComputerId) -> StoreResult<RestartOutcome> {
        let Some(computer) = self.computers.get(computer_id).await? else {
            debug!(computer_id = %computer_id, "computer_restart for unknown computer");
            return Ok(RestartOutcome::Skipped);
        };
        let crash_reason = match &computer.state {
            ComputerState::Running => return Ok(RestartOutcome::AlreadyRunning),
            ComputerState::Destroyed | ComputerState::Failed { .. } => {
                return Ok(RestartOutcome::Skipped);
            }
            ComputerState::Crashed { reason } => reason.clone(),
            _ => return Ok(RestartOutcome::InProgress),
        };
        let Some(node_id) = computer.node_id else {
            return Ok(RestartOutcome::Retry("computer has no node".to_owned()));
        };
        if !self.hub.is_connected(node_id) {
            return Ok(RestartOutcome::NodeOffline);
        }
        if !self.computers.begin_restart(computer_id).await? {
            return Ok(RestartOutcome::InProgress);
        }
        let decision = self
            .computers
            .record_restart(computer_id, OffsetDateTime::now_utc())
            .await?;
        if decision == RestartDecision::Refused {
            warn!(
                computer_id = %computer_id,
                reason = RESTART_LIMIT_REASON,
                "refusing computer restart over the hourly limit"
            );
            if let Err(error) = self
                .computers
                .set_state(
                    computer_id,
                    &ComputerState::Failed {
                        reason: RESTART_LIMIT_REASON.to_owned(),
                    },
                )
                .await
            {
                warn!(
                    computer_id = %computer_id,
                    error = %error,
                    "failed to mark crashed computer failed"
                );
            }
            for session in self.sessions.list_active_on_computer(computer_id).await? {
                self.end_session_failed(session.id, RESTART_LIMIT_REASON)
                    .await?;
            }
            return Ok(RestartOutcome::Skipped);
        }
        match self
            .hub
            .send_command(
                node_id,
                Command::StartComputer { computer_id },
                START_TIMEOUT,
            )
            .await
        {
            Ok(CommandOutcome::Ok) => {}
            Ok(CommandOutcome::Error { message, .. }) => {
                self.computers
                    .abort_restart(computer_id, &crash_reason)
                    .await?;
                return Ok(RestartOutcome::Retry(message));
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.computers
                    .abort_restart(computer_id, &crash_reason)
                    .await?;
                return Ok(RestartOutcome::Retry(
                    "unexpected snapshot outcome from start computer".to_owned(),
                ));
            }
            Err(HubError::NotConnected | HubError::Disconnected) => {
                self.computers
                    .abort_restart(computer_id, &crash_reason)
                    .await?;
                return Ok(RestartOutcome::NodeOffline);
            }
            Err(error) => {
                self.computers
                    .abort_restart(computer_id, &crash_reason)
                    .await?;
                return Ok(RestartOutcome::Retry(error.to_string()));
            }
        }
        if let Some(delivery) = &self.secret_delivery
            && let Err(error) = delivery.deliver_computer(computer_id).await
        {
            warn!(
                computer_id = %computer_id,
                error = %error,
                "failed to deliver secrets after computer restart"
            );
        }
        for session in self.sessions.list_active_on_computer(computer_id).await? {
            self.resume_session(&session, computer_id, node_id).await?;
        }
        Ok(RestartOutcome::Restarted)
    }

    async fn resume_session(
        &self,
        session: &Session,
        computer_id: ComputerId,
        node_id: NodeId,
    ) -> StoreResult<()> {
        if session.status.is_terminal() {
            return Ok(());
        }
        if session.status == SessionStatus::Starting && self.start_is_queued(session.id).await? {
            return Ok(());
        }
        let last_local_seq = self.event_store.last_local_seq(session.id).await?;
        self.sessions.set_resume_pending(session.id, true).await?;
        if !self
            .sessions
            .set_status(session.id, SessionStatus::Starting)
            .await?
        {
            self.sessions.set_resume_pending(session.id, false).await?;
            return Ok(());
        }
        let next_local_seq = last_local_seq.saturating_add(1);
        let command = self
            .build_start_command(session, computer_id, None, true, next_local_seq)
            .await?;
        match self.hub.send_command(node_id, command, START_TIMEOUT).await {
            Ok(CommandOutcome::Ok) => Ok(()),
            Ok(CommandOutcome::Error { message, .. }) => {
                warn!(
                    session_id = %session.id,
                    error = %message,
                    "failed to send resume start for session"
                );
                self.end_session_failed(session.id, &message).await
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.end_session_failed(
                    session.id,
                    "unexpected snapshot outcome from start session",
                )
                .await
            }
            Err(error) => {
                let message = error.to_string();
                self.end_session_failed(session.id, &message).await
            }
        }
    }

    async fn start_is_queued(&self, session_id: SessionId) -> StoreResult<bool> {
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
        .map_err(|error| StoreError::Backend(Box::new(error)))
    }

    async fn handle_prompt(&self, job: Job) -> StoreResult<()> {
        let payload: SessionPromptPayload = match serde_json::from_value(job.payload.clone()) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(job_id = %job.id, error = %error, "invalid session_prompt payload");
                return self.jobs.complete(job.id).await;
            }
        };
        let Some(session) = self.sessions.get(payload.session_id).await? else {
            debug!(session_id = %payload.session_id, "session_prompt for unknown session");
            return self.jobs.complete(job.id).await;
        };
        if session.status.is_terminal() {
            return self.jobs.complete(job.id).await;
        }
        if session.status != SessionStatus::Idle {
            debug!(
                session_id = %session.id,
                status = ?session.status,
                "session not idle; retrying prompt"
            );
            return self.jobs.fail(job.id, "session is not idle", 1).await;
        }
        let Some(computer_id) = session.computer_id else {
            return self
                .retry_or_fail_prompt(&job, &payload, "session has no node", None, false)
                .await;
        };
        let computer_node = self
            .computers
            .get(computer_id)
            .await?
            .and_then(|computer| computer.node_id);
        if let Err(error) = self.ensure_running(computer_id, WakeTrigger::Prompt).await {
            let not_connected = matches!(
                error,
                OrchestratorError::NodeOffline
                    | OrchestratorError::Hub(HubError::NotConnected)
                    | OrchestratorError::Hub(HubError::Disconnected)
            );
            let message = if not_connected {
                crate::control::NODE_OFFLINE_REASON.to_owned()
            } else {
                error.to_string()
            };
            return self
                .retry_or_fail_prompt(&job, &payload, &message, computer_node, not_connected)
                .await;
        }
        let Some(session) = self.sessions.get(payload.session_id).await? else {
            return self.jobs.complete(job.id).await;
        };
        if session.status.is_terminal() {
            return self.jobs.complete(job.id).await;
        }
        if session.status != SessionStatus::Idle {
            debug!(
                session_id = %session.id,
                status = ?session.status,
                "session not idle after waking computer; retrying prompt"
            );
            return self.jobs.fail(job.id, "session is not idle", 1).await;
        }
        let Some(node_id) = self.node_for_session(&session).await? else {
            return self
                .retry_or_fail_prompt(&job, &payload, "session has no node", None, false)
                .await;
        };
        if !payload.parts.is_empty() {
            let goals = sf_db::GoalStore::new(self.sessions.audit_log().db());
            if let Err(error) = goals
                .store_prompt_parts(session.id, payload.run_id, &payload.parts)
                .await
            {
                return Err(match error {
                    sf_db::GoalError::Store(error) => error,
                    other => StoreError::Conflict(other.to_string()),
                });
            }
        }
        if !self.sessions.begin_run(session.id).await? {
            let Some(current) = self.sessions.get(session.id).await? else {
                return self.jobs.complete(job.id).await;
            };
            if current.status.is_terminal() {
                return self.jobs.complete(job.id).await;
            }
            return self.jobs.fail(job.id, "session is not idle", 1).await;
        }
        let command = Command::Prompt {
            session_id: session.id,
            run_id: payload.run_id,
            text: payload.text.clone(),
        };
        match self
            .hub
            .send_command(node_id, command, PROMPT_TIMEOUT)
            .await
        {
            Ok(CommandOutcome::Ok) => self.jobs.complete(job.id).await,
            Ok(CommandOutcome::Error { message, .. }) => {
                self.sessions
                    .set_status(session.id, SessionStatus::Idle)
                    .await?;
                self.retry_or_fail_prompt(&job, &payload, &message, Some(node_id), false)
                    .await
            }
            Ok(CommandOutcome::Snapshot(_)) => {
                self.sessions
                    .set_status(session.id, SessionStatus::Idle)
                    .await?;
                self.retry_or_fail_prompt(
                    &job,
                    &payload,
                    "unexpected snapshot outcome from prompt",
                    Some(node_id),
                    false,
                )
                .await
            }
            Err(error) => {
                let not_connected =
                    matches!(error, HubError::NotConnected | HubError::Disconnected);
                let message = if not_connected {
                    crate::control::NODE_OFFLINE_REASON.to_owned()
                } else {
                    error.to_string()
                };
                self.sessions
                    .set_status(session.id, SessionStatus::Idle)
                    .await?;
                self.retry_or_fail_prompt(&job, &payload, &message, Some(node_id), not_connected)
                    .await
            }
        }
    }

    async fn decrement_job_attempts(&self, job_id: sf_core::ids::JobId) -> StoreResult<()> {
        sqlx::query("UPDATE jobs SET attempts = GREATEST(attempts - 1, 0) WHERE id = $1")
            .bind(job_id.as_uuid())
            .execute(self.sessions.audit_log().db().pool())
            .await
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        Ok(())
    }

    async fn retry_or_fail_prompt(
        &self,
        job: &Job,
        payload: &SessionPromptPayload,
        message: &str,
        node_id: Option<NodeId>,
        not_connected: bool,
    ) -> StoreResult<()> {
        let within_grace =
            not_connected && node_id.is_some_and(crate::control::node_within_loss_grace);
        if within_grace {
            if let Err(error) = self.decrement_job_attempts(job.id).await {
                warn!(
                    job_id = %job.id,
                    error = %error,
                    "failed to reset prompt attempt count during node disconnect"
                );
            }
            warn!(
                session_id = %payload.session_id,
                run_id = %payload.run_id,
                error = %message,
                "node disconnected within grace; retrying prompt without counting attempt"
            );
            return self.jobs.fail(job.id, message, 2).await;
        }
        if not_connected || job.attempts >= MAX_ATTEMPTS {
            warn!(
                session_id = %payload.session_id,
                run_id = %payload.run_id,
                error = %message,
                "prompt failed"
            );
            let event = NewSessionEvent {
                run_id: Some(payload.run_id),
                ts: OffsetDateTime::now_utc(),
                body: EventBody::RunFailed {
                    error: message.to_owned(),
                },
            };
            let stored = self
                .event_store
                .append(payload.session_id, vec![event])
                .await?;
            if let Some(last) = stored.last() {
                self.event_bus
                    .publish(
                        payload.session_id,
                        BusMessage::Appended { last_seq: last.seq },
                    )
                    .await?;
            }
            self.jobs.complete(job.id).await
        } else {
            warn!(
                session_id = %payload.session_id,
                run_id = %payload.run_id,
                error = %message,
                "failed to send prompt; retrying"
            );
            self.jobs.fail(job.id, message, 2).await
        }
    }
}

fn map_hub_error(error: HubError) -> OrchestratorError {
    match error {
        HubError::NotConnected => OrchestratorError::NotRunning,
        other => OrchestratorError::Hub(other),
    }
}

fn command_outcome(outcome: CommandOutcome) -> Result<(), OrchestratorError> {
    match outcome {
        CommandOutcome::Ok => Ok(()),
        CommandOutcome::Error { message, .. } => Err(OrchestratorError::Command(message)),
        CommandOutcome::Snapshot(_) => Err(OrchestratorError::Command(
            "unexpected snapshot outcome".to_owned(),
        )),
    }
}

async fn wait_or_shutdown(shutdown: &CancellationToken) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(IDLE_WAIT) => false,
    }
}

/// Keeps the scheduler import used by the test harness below.
#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        future::Future,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use async_trait::async_trait;
    use axum::serve;
    use futures::stream::BoxStream;
    use sf_compute::{
        BackendError, BackendEvent, BackendResult, ComputeBackend, GuestDial, GuestStream,
        fake::FakeBackend,
    };
    use sf_core::{
        authz::Principal,
        compute::{
            BackendCapabilities, ComputerSpec, ComputerState, EgressDefault, IsolationLevel,
            Resources, Retention, SnapshotInfo, StopMode,
        },
        ids::{
            ApprovalId, ComputerId, NodeId, OrgId, ProjectId, RunId, SessionId, SnapshotId, UserId,
        },
        memory::MemoryEventBus,
        policy::Policy,
        session::{
            Channel, EventBody, NewSessionEvent, Role, SessionEvent, SessionStatus, StopReason,
        },
        store::{EventBus, EventStore, JobQueue},
    };
    use sf_db::{
        AuditActor, AuditContext, AuditLog, Computers, Db, PgEventStore, PgJobQueue,
        ProviderKind as DbProviderKind, Providers, SecretKey, SecretOwner, Secrets, Sessions,
        Tenancy, insert_test_node, insert_test_pool, test_db,
    };
    use sf_gateway::token::TokenSigner;
    use sf_guest::{SessionHost, SessionHostOptions};
    use sf_proto::{
        GatewayApi, PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
        node::{
            Command, CommandOutcome, ComputerReport, ControlMessage, ErrorCode, SecretInjection,
        },
    };
    use time::OffsetDateTime;
    use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::Instant as TokioInstant};
    use tokio_util::sync::CancellationToken;

    use super::{
        NewSessionRequest, OrchestratorConfig, OrchestratorError, SESSION_START_QUEUE,
        SessionOrchestrator,
    };
    use crate::{
        control::{
            Reaper, SecretDeliverer, WakeTrigger,
            ingest::ControlEvents,
            scheduler::Scheduler,
            test_support::{
                IdentityFile, RunningNode, create_computer, create_session, fixtures, spawn_node,
                spawn_node_with_backend, test_backend, test_spec, wait_until,
            },
        },
        nodes::{HubConfig, NodeEvents, NodeHub, NodeRegistry, hub::LinkOutgoing, router},
        pg::PgNodeRegistry,
    };

    const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
    const GATEWAY_URL: &str = "http://gateway.test";
    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    const PROVIDER_KEY_HEX: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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
        sessions: Sessions,
        computers: Computers,
        providers: Providers,
        secrets: Arc<Secrets>,
        secret_delivery: Arc<SecretDeliverer>,
        events: Arc<ControlEvents>,
        registry: Arc<dyn NodeRegistry>,
        hub: NodeHub,
        scheduler: Scheduler,
        orchestrator: Arc<SessionOrchestrator>,
        store: Arc<PgEventStore>,
        event_bus: Arc<dyn EventBus>,
        signer: Arc<TokenSigner>,
        join_token: Option<String>,
        url: String,
        identity: IdentityFile,
        _server: Server,
    }

    impl TestEnv {
        async fn start(db: Db, pool_org: Option<OrgId>) -> Self {
            Self::start_with_grace(db, pool_org, Duration::from_millis(200)).await
        }

        async fn start_with_grace(db: Db, pool_org: Option<OrgId>, grace: Duration) -> Self {
            let pg_registry = Arc::new(PgNodeRegistry::new(db.clone()));
            let join_token = if let Some(org) = pool_org {
                let pool = pg_registry
                    .create_pool(Some(org), "default")
                    .await
                    .expect("creates pool");
                Some(
                    pg_registry
                        .create_join_token(pool, time::Duration::minutes(5))
                        .await
                        .expect("creates join token"),
                )
            } else {
                None
            };
            let registry: Arc<dyn NodeRegistry> = pg_registry.clone();
            let computers = Computers::new(db.clone());
            let sessions = Sessions::new(db.clone());
            let store = Arc::new(PgEventStore::new(db.clone()));
            let jobs = Arc::new(PgJobQueue::new(db.clone()));
            let bus = MemoryEventBus::default();
            let event_store: Arc<dyn EventStore> = store.clone();
            let event_bus: Arc<dyn EventBus> = Arc::new(bus);
            let events = Arc::new(ControlEvents::new(
                Computers::new(db.clone()),
                Sessions::new(db.clone()),
                event_store.clone(),
                event_bus.clone(),
                grace,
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
                let _ = serve(listener, app).await;
            });
            let signer = Arc::new(TokenSigner::new(SECRET).expect("valid secret"));
            let providers = Providers::new(
                db.clone(),
                SecretKey::from_hex(PROVIDER_KEY_HEX).expect("valid provider key"),
            );
            let secrets = Arc::new(Secrets::new(
                db.clone(),
                SecretKey::from_hex(PROVIDER_KEY_HEX).expect("valid secret key"),
            ));
            let secret_delivery = Arc::new(SecretDeliverer::new(
                Arc::clone(&secrets),
                Arc::new(Computers::new(db.clone())),
                Arc::new(Sessions::new(db.clone())),
                hub.clone(),
                AuditLog::new(db.clone()),
            ));
            events.set_secret_delivery(Arc::clone(&secret_delivery));
            let jobs_dyn: Arc<dyn JobQueue> = jobs.clone();
            let orchestrator = Arc::new(
                SessionOrchestrator::new(
                    Sessions::new(db.clone()),
                    Computers::new(db.clone()),
                    providers.clone(),
                    Arc::clone(&pg_registry),
                    hub.clone(),
                    jobs_dyn,
                    event_store,
                    Arc::clone(&event_bus),
                    Arc::clone(&signer),
                    OrchestratorConfig {
                        gateway_url: GATEWAY_URL.to_owned(),
                        workspace_dir: std::env::temp_dir().to_string_lossy().into_owned(),
                        default_egress: EgressDefault::Deny,
                    },
                )
                .with_secret_delivery(Arc::clone(&secret_delivery)),
            );
            let scheduler =
                Scheduler::new(Computers::new(db.clone()), registry.clone(), hub.clone());
            Self {
                db,
                sessions,
                computers,
                providers,
                secrets,
                secret_delivery,
                events,
                registry,
                hub,
                scheduler,
                orchestrator,
                store,
                event_bus,
                signer,
                join_token,
                url: format!("ws://{addr}/v1/node/connect"),
                identity: IdentityFile::new("orchestrator"),
                _server: Server { task },
            }
        }

        fn new_orchestrator(&self) -> Arc<SessionOrchestrator> {
            Arc::new(
                SessionOrchestrator::new(
                    Sessions::new(self.db.clone()),
                    Computers::new(self.db.clone()),
                    self.providers.clone(),
                    Arc::new(PgNodeRegistry::new(self.db.clone())),
                    self.hub.clone(),
                    Arc::new(PgJobQueue::new(self.db.clone())),
                    self.store.clone(),
                    Arc::clone(&self.event_bus),
                    Arc::clone(&self.signer),
                    OrchestratorConfig {
                        gateway_url: GATEWAY_URL.to_owned(),
                        workspace_dir: std::env::temp_dir().to_string_lossy().into_owned(),
                        default_egress: EgressDefault::Deny,
                    },
                )
                .with_secret_delivery(Arc::clone(&self.secret_delivery)),
            )
        }

        fn spawn_node(&self, backend: Arc<FakeBackend>) -> RunningNode {
            spawn_node(
                self.url.clone(),
                &self.identity,
                self.join_token.clone(),
                backend,
            )
        }

        fn reaper(&self) -> Reaper {
            Reaper::new(
                Computers::new(self.db.clone()),
                Sessions::new(self.db.clone()),
                self.store.clone(),
                Arc::clone(&self.event_bus),
                self.hub.clone(),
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

        async fn events(&self, session: SessionId) -> Vec<SessionEvent> {
            self.store
                .read(session, 0, 1000)
                .await
                .expect("reads events")
        }

        async fn status(&self, session: SessionId) -> SessionStatus {
            self.sessions
                .get(session)
                .await
                .expect("gets session")
                .expect("session exists")
                .status
        }

        async fn drive_until<F, Fut>(&self, mut condition: F)
        where
            F: FnMut() -> Fut,
            Fut: Future<Output = bool>,
        {
            let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
            loop {
                self.scheduler.run_once().await.expect("scheduler runs");
                self.orchestrator
                    .run_once()
                    .await
                    .expect("orchestrator runs");
                if condition().await {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "condition was not met within {WAIT_TIMEOUT:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    fn find_on_path(program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(metadata) = candidate.metadata()
                        && metadata.permissions().mode() & 0o111 != 0
                    {
                        return Some(candidate);
                    }
                }
                #[cfg(not(unix))]
                {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn session_host() -> Option<Arc<SessionHost>> {
        let python = find_on_path("python3")?;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sf-guest/tests/fake_agent.py");
        let argv = vec![
            python.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
        ];
        Some(Arc::new(SessionHost::with_agent_commands(BTreeMap::from(
            [("opencode".to_owned(), argv)],
        ))))
    }

    fn real_guest_backend(host: Arc<SessionHost>) -> Arc<FakeBackend> {
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                let _ = sf_guest::serve(stream, host).await;
            });
        });
        Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest))
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "sf-server-orch-{name}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn session_host_with_env(
        env: BTreeMap<String, String>,
        pid_file: &Path,
    ) -> Option<Arc<SessionHost>> {
        let python = find_on_path("python3")?;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sf-guest/tests/fake_agent.py");
        let shell = format!(
            "echo $$ > '{}'; exec '{}' '{}'",
            pid_file.display(),
            python.display(),
            script.display()
        );
        let argv = vec!["sh".to_owned(), "-c".to_owned(), shell];
        Some(Arc::new(SessionHost::with_options(SessionHostOptions {
            agent_commands: BTreeMap::from([("opencode".to_owned(), argv)]),
            defaults: sf_guest::config::ImageDefaults {
                env,
                ..Default::default()
            },
            gateway_override: None,
            egress_proxy: None,
            agent_image: Default::default(),
        })))
    }

    fn conversation_prompts(path: &Path) -> Option<u64> {
        let raw = std::fs::read_to_string(path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        value.get("ses_fake")?.get("prompts")?.as_u64()
    }

    fn assert_contiguous(events: &[SessionEvent]) {
        for (index, event) in events.iter().enumerate() {
            assert_eq!(
                event.seq,
                u64::try_from(index).expect("index fits u64") + 1,
                "non-contiguous event sequence: {events:?}"
            );
        }
    }

    #[derive(Default)]
    struct GuestCrashControl {
        links: Mutex<HashMap<ComputerId, Vec<CancellationToken>>>,
    }

    impl GuestCrashControl {
        fn register(&self, computer_id: ComputerId) -> CancellationToken {
            let token = CancellationToken::new();
            self.links
                .lock()
                .expect("guest crash control lock")
                .entry(computer_id)
                .or_default()
                .push(token.clone());
            token
        }

        fn cancel_computer(&self, computer_id: ComputerId) {
            let tokens = self
                .links
                .lock()
                .expect("guest crash control lock")
                .remove(&computer_id)
                .unwrap_or_default();
            for token in tokens {
                token.cancel();
            }
        }
    }

    fn crashable_guest_backend(
        host: Arc<SessionHost>,
    ) -> (Arc<FakeBackend>, Arc<GuestCrashControl>) {
        let control = Arc::new(GuestCrashControl::default());
        let control_for_guest = Arc::clone(&control);
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |id, stream| {
            let host = Arc::clone(&host);
            let cancel = control_for_guest.register(id);
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = sf_guest::serve(stream, host) => {}
                }
            });
        });
        (
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest)),
            control,
        )
    }

    async fn kill_agent_process(pid_file: &Path) {
        let raw = std::fs::read_to_string(pid_file).expect("reads paused agent pid");
        let pid: u32 = raw.trim().parse().expect("agent pid parses");
        let status = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("kills agent process");
        assert!(status.success(), "kill agent failed: {status}");
        let deadline = TokioInstant::now() + Duration::from_secs(2);
        while Path::new(&format!("/proc/{pid}")).exists() && TokioInstant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn crash_computer(
        backend: &FakeBackend,
        control: &GuestCrashControl,
        computer_id: ComputerId,
        pid_file: &Path,
    ) {
        control.cancel_computer(computer_id);
        kill_agent_process(pid_file).await;
        backend.inject_event(BackendEvent::StateChanged {
            id: computer_id,
            state: ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            },
        });
    }

    struct IncompatibleResumeBackend {
        inner: Arc<FakeBackend>,
        fail_next_resume: std::sync::atomic::AtomicBool,
    }

    impl IncompatibleResumeBackend {
        fn new(inner: Arc<FakeBackend>) -> Self {
            Self {
                inner,
                fail_next_resume: std::sync::atomic::AtomicBool::new(true),
            }
        }
    }

    #[async_trait]
    impl ComputeBackend for IncompatibleResumeBackend {
        fn capabilities(&self) -> &BackendCapabilities {
            self.inner.capabilities()
        }

        async fn create(&self, id: ComputerId, spec: ComputerSpec) -> BackendResult<()> {
            self.inner.create(id, spec).await
        }

        async fn start(&self, id: ComputerId) -> BackendResult<()> {
            if self.inner.state(id).await? == ComputerState::Suspended
                && self
                    .fail_next_resume
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.inner.crash(id, "snapshot image digest changed");
                return Err(BackendError::IncompatibleSnapshot(
                    "snapshot image digest changed".to_owned(),
                ));
            }
            self.inner.start(id).await
        }

        async fn stop(&self, id: ComputerId, mode: StopMode) -> BackendResult<()> {
            self.inner.stop(id, mode).await
        }

        async fn destroy(&self, id: ComputerId) -> BackendResult<()> {
            self.inner.destroy(id).await
        }

        async fn state(&self, id: ComputerId) -> BackendResult<ComputerState> {
            self.inner.state(id).await
        }

        async fn snapshot(
            &self,
            id: ComputerId,
            snapshot: SnapshotId,
            include_memory: bool,
        ) -> BackendResult<SnapshotInfo> {
            self.inner.snapshot(id, snapshot, include_memory).await
        }

        async fn delete_snapshot(&self, snapshot: SnapshotId) -> BackendResult<()> {
            self.inner.delete_snapshot(snapshot).await
        }

        async fn connect_guest(&self, id: ComputerId) -> BackendResult<Box<dyn GuestStream>> {
            self.inner.connect_guest(id).await
        }

        fn events(&self) -> BoxStream<'static, BackendEvent> {
            self.inner.events()
        }

        fn guest_dials(&self) -> BoxStream<'static, GuestDial> {
            self.inner.guest_dials()
        }
    }

    async fn idle_session_on_node(
        env: &TestEnv,
        org: OrgId,
        project: ProjectId,
        user: UserId,
    ) -> (NodeId, ComputerId, SessionId) {
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node)
                .await
                .expect("assigns node")
        );
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches computer")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("marks session idle")
        );
        (node, computer.id, session.id)
    }

    struct StartedSession {
        session_id: SessionId,
        resume: bool,
        next_local_seq: u64,
    }

    struct RestartCycle {
        actions: Vec<&'static str>,
        session_starts: Vec<StartedSession>,
    }

    async fn run_restart_cycle(
        env: &TestEnv,
        node_id: NodeId,
        connection_id: u64,
        rx: &mut mpsc::Receiver<LinkOutgoing>,
        expected_secret: Option<(&str, &str)>,
    ) -> RestartCycle {
        let orchestrator = Arc::clone(&env.orchestrator);
        let run = tokio::spawn(async move { orchestrator.run_once().await });
        let mut actions = Vec::new();
        let mut session_starts = Vec::new();
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            match outgoing {
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command,
                }) => match command {
                    Command::StartComputer { .. } => {
                        actions.push("start_computer");
                        env.hub.complete_command(
                            node_id,
                            connection_id,
                            command_id,
                            CommandOutcome::Ok,
                        );
                    }
                    Command::StartSession {
                        session_id,
                        resume,
                        next_local_seq,
                        gateway_token,
                        ..
                    } => {
                        actions.push("start_session");
                        assert_eq!(
                            env.signer
                                .verify(&gateway_token, OffsetDateTime::now_utc())
                                .expect("minted token verifies"),
                            session_id
                        );
                        session_starts.push(StartedSession {
                            session_id,
                            resume,
                            next_local_seq,
                        });
                        env.hub.complete_command(
                            node_id,
                            connection_id,
                            command_id,
                            CommandOutcome::Ok,
                        );
                    }
                    other => panic!("unexpected command {other:?}"),
                },
                LinkOutgoing::Message(ControlMessage::SetComputerSecrets { rules, .. }) => {
                    actions.push("set_secrets");
                    if let Some((name, value)) = expected_secret {
                        let rule = rules
                            .iter()
                            .find(|rule| rule.name == name)
                            .expect("expected secret rule");
                        assert_eq!(rule.value, value);
                    }
                }
                _ => panic!("unexpected outgoing message"),
            }
            if actions.last() == Some(&"start_session") {
                break;
            }
        }
        let handled = run
            .await
            .expect("restart run task")
            .expect("processes restart job");
        assert!(handled >= 1, "restart job was not counted");
        RestartCycle {
            actions,
            session_starts,
        }
    }

    fn recording_backend() -> (Arc<FakeBackend>, mpsc::UnboundedReceiver<GuestRequest>) {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let guest: sf_compute::fake::GuestHandler = Arc::new(move |_id, stream| {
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
        });
        (
            Arc::new(FakeBackend::new(FakeBackend::default_capabilities(), guest)),
            request_rx,
        )
    }

    fn test_policy() -> Policy {
        Policy {
            min_isolation: Some(IsolationLevel::Container),
            ..Policy::default()
        }
    }

    async fn capture_session_start(
        env: &TestEnv,
        requests: &mut mpsc::UnboundedReceiver<GuestRequest>,
        session_id: SessionId,
    ) -> GuestRequest {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            env.scheduler.run_once().await.expect("scheduler runs");
            env.orchestrator
                .run_once()
                .await
                .expect("orchestrator runs");
            while let Ok(request) = requests.try_recv() {
                if let GuestRequest::SessionStart {
                    session_id: started,
                    ..
                } = &request
                    && *started == session_id
                {
                    return request;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "session start was not captured"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn request(
        org: OrgId,
        project: ProjectId,
        user: UserId,
        prompt: Option<&str>,
    ) -> NewSessionRequest {
        NewSessionRequest {
            org_id: org,
            project_id: project,
            created_by: Principal::User(user),
            requested_by: None,
            instructions: String::new(),
            boot: None,
            egress: None,
            agent: "opencode".to_owned(),
            model: "test/model".to_owned(),
            title: "Test session".to_owned(),
            policy: test_policy(),
            resources: Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: 1,
            },
            prompt: prompt.map(str::to_owned),
            end_when_idle: false,
            computer_id: None,
            cwd: None,
        }
    }

    fn end_when_idle_request(
        org: OrgId,
        project: ProjectId,
        user: UserId,
        prompt: Option<&str>,
    ) -> NewSessionRequest {
        let mut request = request(org, project, user, prompt);
        request.end_when_idle = true;
        request
    }

    async fn ready_session(
        env: &TestEnv,
        org: OrgId,
        project: ProjectId,
        user: UserId,
    ) -> SessionId {
        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && !env.events(session.id).await.is_empty()
        })
        .await;
        session.id
    }

    async fn running_computer_on_node(
        env: &TestEnv,
        backend: &Arc<FakeBackend>,
        node_id: NodeId,
        org: OrgId,
        project: ProjectId,
        user: UserId,
    ) -> ComputerId {
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
                .await
                .expect("assigns node")
        );
        backend
            .create(computer.id, test_spec())
            .await
            .expect("creates backend computer");
        backend
            .start(computer.id)
            .await
            .expect("starts backend computer");
        env.computers
            .set_state(computer.id, &ComputerState::Running)
            .await
            .expect("sets computer running");
        computer.id
    }

    #[tokio::test]
    async fn attach_session_uses_existing_computer_and_sends_requested_cwd() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let computer = running_computer_on_node(&env, &backend, node_id, org, project, user).await;
        let before = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");

        let mut new_session = request(org, project, user, None);
        new_session.computer_id = Some(computer);
        new_session.cwd = Some("/app".to_owned());
        let session = env
            .orchestrator
            .create(new_session)
            .await
            .expect("attaches session");
        assert_eq!(session.computer_id, Some(computer));
        let computers = env
            .computers
            .list_for_project(project, 10)
            .await
            .expect("lists computers");
        assert_eq!(computers.len(), 1);
        assert_eq!(
            env.computers
                .get(computer)
                .await
                .expect("gets computer")
                .expect("computer exists"),
            before
        );

        let start = capture_session_start(&env, &mut requests, session.id).await;
        let GuestRequest::SessionStart {
            cwd, agent, model, ..
        } = start
        else {
            panic!("expected a session start request");
        };
        assert_eq!(cwd, "/app");
        assert_eq!(agent, "opencode");
        assert_eq!(model, "test/model");

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn attached_session_ends_itself_but_leaves_computer_untouched_and_allows_next() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let computer = running_computer_on_node(&env, &backend, node_id, org, project, user).await;
        let before = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");

        let mut new_session = end_when_idle_request(org, project, user, Some("hello"));
        new_session.computer_id = Some(computer);
        let session = env
            .orchestrator
            .create(new_session)
            .await
            .expect("attaches first session");
        assert_eq!(session.computer_id, Some(computer));

        let mut second = request(org, project, user, None);
        second.computer_id = Some(computer);
        assert!(matches!(
            env.orchestrator.create(second).await,
            Err(OrchestratorError::ComputerBusy)
        ));

        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Completed
                && env.events(session.id).await.last().is_some_and(|event| {
                    matches!(
                        event.body,
                        EventBody::SessionEnded {
                            status: SessionStatus::Completed,
                            ..
                        }
                    )
                })
        })
        .await;

        assert_eq!(env.reaper().run_once().await.expect("reaps"), 0);
        let after = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(after, before);
        assert_eq!(after.state, ComputerState::Running);
        assert_eq!(
            backend.state(computer).await.expect("backend state"),
            ComputerState::Running
        );

        let mut third = request(org, project, user, None);
        third.computer_id = Some(computer);
        let next = env
            .orchestrator
            .create(third)
            .await
            .expect("allows session after previous ended");
        assert_eq!(next.computer_id, Some(computer));

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn attach_defaults_cwd_to_workspace_dir_and_rejects_unavailable_computers() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let computer = running_computer_on_node(&env, &backend, node_id, org, project, user).await;

        let mut missing = request(org, project, user, None);
        missing.computer_id = Some(ComputerId::new());
        assert!(matches!(
            env.orchestrator.create(missing).await,
            Err(OrchestratorError::NotFound)
        ));

        let pool = insert_test_pool(&env.db, Some(org)).await;
        let stopped = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        let mut not_running = request(org, project, user, None);
        not_running.computer_id = Some(stopped.id);
        assert!(matches!(
            env.orchestrator.create(not_running).await,
            Err(OrchestratorError::ComputerNotRunning)
        ));

        let offline = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        env.computers
            .set_state(offline.id, &ComputerState::Running)
            .await
            .expect("sets running");
        let mut offline_request = request(org, project, user, None);
        offline_request.computer_id = Some(offline.id);
        assert!(matches!(
            env.orchestrator.create(offline_request).await,
            Err(OrchestratorError::NodeOffline)
        ));

        let mut new_session = request(org, project, user, None);
        new_session.computer_id = Some(computer);
        let session = env
            .orchestrator
            .create(new_session)
            .await
            .expect("attaches session");
        let start = capture_session_start(&env, &mut requests, session.id).await;
        let GuestRequest::SessionStart { cwd, .. } = start else {
            panic!("expected a session start request");
        };
        assert_eq!(cwd, std::env::temp_dir().to_string_lossy());

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn create_with_prompt_runs_to_idle_with_expected_events() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session");
        assert!(session.computer_id.is_some());
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && env.events(session.id).await.len() >= 5
        })
        .await;

        let events = env.events(session.id).await;
        assert_eq!(events.len(), 5, "events were {events:?}");
        assert!(matches!(
            &events[0].body,
            EventBody::SessionStarted { agent, model }
                if agent == "opencode" && model == "test/model"
        ));
        assert!(matches!(events[1].body, EventBody::RunStarted));
        assert!(matches!(
            &events[2].body,
            EventBody::MessageCompleted {
                role: Role::User,
                channel: Channel::Text,
                text,
            } if text == "hello"
        ));
        assert!(matches!(
            &events[3].body,
            EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text,
            } if text == "hello world"
        ));
        assert!(matches!(
            events[4].body,
            EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn
            }
        ));
        assert_eq!(env.status(session.id).await, SessionStatus::Idle);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn second_prompt_runs_tool_call() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && env.events(session.id).await.len() >= 5
        })
        .await;

        env.orchestrator
            .prompt(session.id, "tool")
            .await
            .expect("enqueues prompt");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && env
                    .events(session.id)
                    .await
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::RunCompleted { .. }))
                    .count()
                    == 2
        })
        .await;

        let events = env.events(session.id).await;
        assert!(
            events[5..]
                .iter()
                .any(|event| matches!(event.body, EventBody::ToolCall { .. }))
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::RunCompleted { .. }))
                .count(),
            2
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn create_without_prompt_reaches_idle_with_only_session_started() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && !env.events(session.id).await.is_empty()
        })
        .await;

        let events = env.events(session.id).await;
        assert_eq!(events.len(), 1, "events were {events:?}");
        assert!(matches!(events[0].body, EventBody::SessionStarted { .. }));
        assert_eq!(env.status(session.id).await, SessionStatus::Idle);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn cancel_ends_slow_run_as_cancelled() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;

        env.orchestrator
            .prompt(session, "slow")
            .await
            .expect("enqueues slow prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Running
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            text,
                            ..
                        } if text == "slow"
                    )
                })
        })
        .await;

        env.orchestrator.cancel(session).await.expect("cancels run");
        env.drive_until(|| async {
            env.events(session).await.iter().any(|event| {
                matches!(
                    event.body,
                    EventBody::RunCompleted {
                        stop_reason: StopReason::Cancelled
                    }
                )
            })
        })
        .await;
        let events = env.events(session).await;
        assert!(matches!(
            events.last().expect("last event").body,
            EventBody::RunCompleted {
                stop_reason: StopReason::Cancelled
            }
        ));
        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn approval_request_waits_and_allow_resolves_it() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;

        env.orchestrator
            .prompt(session, "ask")
            .await
            .expect("enqueues ask prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::AwaitingApproval
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::ApprovalRequested { .. }))
        })
        .await;
        let approval = env
            .events(session)
            .await
            .into_iter()
            .find_map(|event| match event.body {
                EventBody::ApprovalRequested { approval_id, .. } => Some(approval_id),
                _ => None,
            })
            .expect("approval requested");

        env.orchestrator
            .respond_approval(session, approval, true, user)
            .await
            .expect("responds to approval");
        env.drive_until(|| async {
            let events = env.events(session).await;
            env.status(session).await == SessionStatus::Idle
                && events
                    .iter()
                    .any(|event| matches!(event.body, EventBody::ApprovalResolved { .. }))
                && events
                    .iter()
                    .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        })
        .await;

        let events = env.events(session).await;
        let resolved = events
            .iter()
            .position(|event| matches!(event.body, EventBody::ApprovalResolved { .. }))
            .expect("approval resolved");
        let completed = events
            .iter()
            .position(|event| matches!(event.body, EventBody::RunCompleted { .. }))
            .expect("run completed");
        assert!(resolved < completed);
        assert!(matches!(
            env.orchestrator
                .respond_approval(session, approval, true, user)
                .await,
            Err(OrchestratorError::NotFound)
        ));

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn approval_resolving_before_run_completion_keeps_events_ordered_and_session_idle() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node_id = insert_test_node(&env.db, pool).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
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
                .expect("attaches computer")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::AwaitingApproval)
                .await
                .expect("marks awaiting approval")
        );
        let approval = ApprovalId::new();
        env.sessions
            .record_approval(session.id, approval, "Delete file")
            .await
            .expect("records approval");
        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let orchestrator = Arc::clone(&env.orchestrator);
        let respond = tokio::spawn(async move {
            orchestrator
                .respond_approval(session.id, approval, true, user)
                .await
        });
        let command_id = loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            if let LinkOutgoing::Message(ControlMessage::Command {
                command_id,
                command:
                    Command::RespondApproval {
                        session_id,
                        approval_id,
                        allowed,
                    },
            }) = outgoing
            {
                assert_eq!(session_id, session.id);
                assert_eq!(approval_id, approval);
                assert!(allowed);
                break command_id;
            }
        };
        let completed = NewSessionEvent {
            run_id: Some(RunId::new()),
            ts: OffsetDateTime::now_utc(),
            body: EventBody::RunCompleted {
                stop_reason: StopReason::EndTurn,
            },
        };
        let ack = env
            .events
            .session_events(node_id, session.id, 1, vec![completed])
            .await;
        assert_eq!(ack, Some(1));
        env.hub
            .complete_command(node_id, connection_id, command_id, CommandOutcome::Ok);
        respond
            .await
            .expect("respond task joins")
            .expect("responds to approval");

        let events = env.events(session.id).await;
        let resolved = events
            .iter()
            .position(|event| matches!(event.body, EventBody::ApprovalResolved { .. }))
            .expect("approval resolved");
        let completed = events
            .iter()
            .position(|event| matches!(event.body, EventBody::RunCompleted { .. }))
            .expect("run completed");
        assert!(resolved < completed, "events were {events:?}");
        assert_eq!(env.status(session.id).await, SessionStatus::Idle);
        cancel.cancel();
    }

    #[tokio::test]
    async fn failed_approval_send_keeps_approval_pending_without_resolved_event() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(test_backend());
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");
        env.scheduler.run_once().await.expect("schedules computer");
        let approval = ApprovalId::new();
        env.sessions
            .record_approval(session.id, approval, "push to main")
            .await
            .expect("records approval");

        let result = env
            .orchestrator
            .respond_approval(session.id, approval, true, user)
            .await;
        assert!(
            matches!(result, Err(OrchestratorError::Command(_))),
            "result was {result:?}"
        );
        assert_eq!(
            env.sessions
                .pending_approvals(session.id)
                .await
                .expect("lists pending"),
            vec![(approval, "push to main".to_owned())]
        );
        let events = env.events(session.id).await;
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.body, EventBody::ApprovalResolved { .. })),
            "events were {events:?}"
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn two_prompts_run_one_after_the_other_in_order() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;

        env.orchestrator
            .prompt(session, "hello")
            .await
            .expect("enqueues first prompt");
        env.orchestrator
            .prompt(session, "tool")
            .await
            .expect("enqueues second prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::RunCompleted { .. }))
                    .count()
                    == 2
        })
        .await;

        let events = env.events(session).await;
        let user_messages: Vec<&str> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::MessageCompleted {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_messages, vec!["hello", "tool"]);
        let starts: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                matches!(event.body, EventBody::RunStarted).then_some(index)
            })
            .collect();
        let completed: Vec<usize> = events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                matches!(event.body, EventBody::RunCompleted { .. }).then_some(index)
            })
            .collect();
        assert_eq!(starts.len(), 2);
        assert_eq!(completed.len(), 2);
        assert!(starts[0] < completed[0]);
        assert!(completed[0] < starts[1]);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn create_and_prompt_report_policy_pool_and_lifecycle_errors() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;

        let mut denied = request(org, project, user, None);
        denied.policy.allowed_models = Some(vec!["other/model".to_owned()]);
        assert!(matches!(
            env.orchestrator.create(denied).await,
            Err(OrchestratorError::ModelNotAllowed)
        ));

        let other_org = Tenancy::new(env.db.clone())
            .create_org("other", "Other")
            .await
            .expect("creates other org");
        assert!(matches!(
            env.orchestrator
                .create(request(other_org.id, project, user, None))
                .await,
            Err(OrchestratorError::NoPool)
        ));

        assert!(matches!(
            env.orchestrator.prompt(SessionId::new(), "hello").await,
            Err(OrchestratorError::NotFound)
        ));

        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");
        env.sessions
            .set_status(session.id, SessionStatus::Completed)
            .await
            .expect("completes session");
        assert!(matches!(
            env.orchestrator.prompt(session.id, "hello").await,
            Err(OrchestratorError::SessionEnded)
        ));
    }

    #[tokio::test]
    async fn failed_computer_before_running_ends_session_failed() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;

        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");
        let computer = session.computer_id.expect("computer attached");
        env.computers
            .set_state(
                computer,
                &ComputerState::Failed {
                    reason: "boom".to_owned(),
                },
            )
            .await
            .expect("marks computer failed");

        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Failed
                && env
                    .events(session.id)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionEnded { .. }))
        })
        .await;

        let events = env.events(session.id).await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            } if reason == "boom"
        ));
        assert_eq!(env.status(session.id).await, SessionStatus::Failed);
    }

    #[tokio::test]
    async fn start_session_sends_a_verifiable_token_for_the_session() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(backend);
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates session");

        let start = capture_session_start(&env, &mut requests, session.id).await;
        let GuestRequest::SessionStart {
            session_id,
            agent,
            model,
            gateway_url,
            gateway_token: token,
            goal_file_token,
            gateway_api,
            cwd,
            instructions,
            goal_tools,
            ..
        } = start
        else {
            panic!("expected a session start request");
        };
        assert_eq!(session_id, session.id);
        let goal_file_token = goal_file_token.expect("goal file token is sent");
        assert!(env.signer.verify_goal_file_token(
            &goal_file_token,
            session.computer_id.expect("computer"),
            session.id
        ));
        assert_eq!(agent, "opencode");
        assert_eq!(model, "test/model");
        assert_eq!(instructions, crate::memories::MEMORY_TOOLS_INSTRUCTIONS);
        assert!(!goal_tools);
        assert_eq!(gateway_url, GATEWAY_URL);
        assert_eq!(gateway_api, GatewayApi::OpenAiChat);
        assert_eq!(cwd, std::env::temp_dir().to_string_lossy());
        assert_eq!(
            env.signer
                .verify(&token, OffsetDateTime::now_utc())
                .expect("token verifies"),
            session.id
        );
        for age in [time::Duration::minutes(61), time::Duration::days(30)] {
            assert_eq!(
                env.signer
                    .verify(&token, OffsetDateTime::now_utc() + age)
                    .expect("token outlives the session"),
                session.id
            );
        }

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn start_session_sends_stored_instructions_on_start_and_restart() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(backend);
        env.wait_node_online().await;

        let marker = "restart-instructions-marker-188";
        let mut new_session = request(org, project, user, None);
        new_session.instructions = marker.to_owned();
        let session = env
            .orchestrator
            .create(new_session)
            .await
            .expect("creates session");
        let first = capture_session_start(&env, &mut requests, session.id).await;
        let notice = crate::memories::MEMORY_TOOLS_INSTRUCTIONS;
        let GuestRequest::SessionStart { instructions, .. } = &first else {
            panic!("expected a session start request");
        };
        assert_eq!(instructions, &format!("{marker}\n\n{notice}"));

        PgJobQueue::new(env.db.clone())
            .enqueue(
                SESSION_START_QUEUE,
                serde_json::json!({
                    "session_id": session.id,
                    "cwd": null,
                }),
                None,
            )
            .await
            .expect("enqueues restart");
        let restarted = capture_session_start(&env, &mut requests, session.id).await;
        let GuestRequest::SessionStart { instructions, .. } = restarted else {
            panic!("expected a restart session start request");
        };
        assert_eq!(instructions, format!("{marker}\n\n{notice}"));

        let events = env.events(session.id).await;
        assert!(!format!("{events:?}").contains(marker));
        let audit_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit rows");
        assert!(
            audit_rows.iter().all(|row| !row.contains(marker)),
            "audit row leaked instructions"
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn start_session_sets_memory_tools_and_notice_when_memories_are_enabled() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(backend);
        env.wait_node_online().await;
        let notice = crate::memories::MEMORY_TOOLS_INSTRUCTIONS;
        let memory_marker = "SESSION-MEMORY-TEXT-MARKER-337";
        sf_db::MemoryStore::new(env.db.clone())
            .create_audited(
                org,
                sf_db::MemoryScope::Org,
                None,
                Some(user),
                memory_marker,
                None,
                AuditActor::User(user),
                &AuditContext::default(),
            )
            .await
            .expect("creates org memory");

        let mut new_session = request(org, project, user, None);
        new_session.instructions = "Base instructions.".to_owned();
        let session = env
            .orchestrator
            .create(new_session)
            .await
            .expect("creates session");
        let start = capture_session_start(&env, &mut requests, session.id).await;
        let GuestRequest::SessionStart {
            instructions,
            memory_tools,
            ..
        } = start
        else {
            panic!("expected a session start request");
        };
        assert!(memory_tools);
        assert_eq!(instructions, format!("Base instructions.\n\n{notice}"));
        assert_eq!(instructions.matches(notice).count(), 1);
        assert!(!instructions.contains(memory_marker));

        let stored: String = sqlx::query_scalar("SELECT instructions FROM sessions WHERE id = $1")
            .bind(session.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads stored instructions");
        assert_eq!(stored, "Base instructions.");
        assert!(!stored.contains(memory_marker));
        assert!(!stored.contains(notice));

        sqlx::query("UPDATE orgs SET memories_enabled = false WHERE id = $1")
            .bind(org.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("disables org memories");
        let disabled_session = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates disabled session");
        let start = capture_session_start(&env, &mut requests, disabled_session.id).await;
        let GuestRequest::SessionStart {
            instructions,
            memory_tools,
            ..
        } = start
        else {
            panic!("expected a session start request");
        };
        assert!(!memory_tools);
        assert!(!instructions.contains(notice));
        assert!(!instructions.contains(memory_marker));

        sqlx::query("UPDATE orgs SET memories_enabled = true WHERE id = $1")
            .bind(org.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("enables org memories");
        sqlx::query("UPDATE instance_settings SET memories_enabled = false")
            .execute(env.db.pool())
            .await
            .expect("disables instance memories");
        let instance_disabled = env
            .orchestrator
            .create(request(org, project, user, None))
            .await
            .expect("creates instance-disabled session");
        let start = capture_session_start(&env, &mut requests, instance_disabled.id).await;
        let GuestRequest::SessionStart {
            instructions,
            memory_tools,
            ..
        } = start
        else {
            panic!("expected a session start request");
        };
        assert!(!memory_tools);
        assert!(!instructions.contains(notice));

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn start_session_sends_gateway_api_matching_provider_kind() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, mut requests) = recording_backend();
        let node = env.spawn_node(backend);
        env.wait_node_online().await;
        env.providers
            .create(
                Some(org),
                "anthropic",
                DbProviderKind::Anthropic,
                None,
                "anthropic-key",
            )
            .await
            .expect("creates anthropic provider");
        env.providers
            .create(
                Some(org),
                "openai",
                DbProviderKind::OpenAi,
                None,
                "openai-key",
            )
            .await
            .expect("creates openai provider");
        env.providers
            .create(
                Some(org),
                "compatible",
                DbProviderKind::OpenAiCompatible,
                Some("http://upstream.test/v1"),
                "compatible-key",
            )
            .await
            .expect("creates compatible provider");

        for (model, expected) in [
            ("anthropic/claude-sonnet", GatewayApi::AnthropicMessages),
            ("openai/gpt-4o", GatewayApi::OpenAiChat),
            ("compatible/model", GatewayApi::OpenAiChat),
            ("missing/model", GatewayApi::OpenAiChat),
        ] {
            let mut new_session = request(org, project, user, None);
            new_session.model = model.to_owned();
            let session = env
                .orchestrator
                .create(new_session)
                .await
                .expect("creates session");

            let start = capture_session_start(&env, &mut requests, session.id).await;
            let GuestRequest::SessionStart {
                gateway_api,
                model: started_model,
                ..
            } = start
            else {
                panic!("expected a session start request");
            };
            assert_eq!(started_model, model);
            assert_eq!(gateway_api, expected, "model {model}");
        }

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn end_when_idle_session_completes_and_reaper_destroys_its_computer() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(end_when_idle_request(org, project, user, Some("hello")))
            .await
            .expect("creates session");
        let computer = session.computer_id.expect("computer attached");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Completed
                && env.events(session.id).await.last().is_some_and(|event| {
                    matches!(
                        event.body,
                        EventBody::SessionEnded {
                            status: SessionStatus::Completed,
                            ..
                        }
                    )
                })
        })
        .await;

        let events = env.events(session.id).await;
        assert!(matches!(
            events.last().expect("last event").body,
            EventBody::SessionEnded {
                status: SessionStatus::Completed,
                reason: None,
            }
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        );

        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 1);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Destroyed);
        wait_until(
            || async { backend.state(computer).await.is_err() },
            WAIT_TIMEOUT,
        )
        .await;

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn session_without_end_when_idle_stays_idle_and_computer_running() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session");
        let computer = session.computer_id.expect("computer attached");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && env.events(session.id).await.len() >= 5
        })
        .await;

        let events = env.events(session.id).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.body, EventBody::SessionEnded { .. }))
        );
        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 0);
        assert_eq!(env.status(session.id).await, SessionStatus::Idle);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        assert_eq!(
            backend.state(computer).await.expect("backend state"),
            ComputerState::Running
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn end_when_idle_waits_for_queued_prompt_before_ending() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(end_when_idle_request(org, project, user, None))
            .await
            .expect("creates session");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Idle
                && !env.events(session.id).await.is_empty()
        })
        .await;

        env.orchestrator
            .prompt(session.id, "hello")
            .await
            .expect("enqueues first prompt");
        env.orchestrator
            .prompt(session.id, "tool")
            .await
            .expect("enqueues second prompt");
        env.drive_until(|| async {
            env.events(session.id)
                .await
                .iter()
                .filter(|event| matches!(event.body, EventBody::RunCompleted { .. }))
                .count()
                == 1
        })
        .await;

        let events = env.events(session.id).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.body, EventBody::SessionEnded { .. }))
        );
        assert_ne!(env.status(session.id).await, SessionStatus::Completed);

        env.drive_until(|| async {
            let events = env.events(session.id).await;
            env.status(session.id).await == SessionStatus::Completed
                && events
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::RunCompleted { .. }))
                    .count()
                    == 2
                && events
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionEnded { .. }))
        })
        .await;

        let events = env.events(session.id).await;
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::SessionEnded { .. }))
                .count(),
            1
        );
        assert!(matches!(
            events.last().expect("last event").body,
            EventBody::SessionEnded {
                status: SessionStatus::Completed,
                ..
            }
        ));
        let user_messages: Vec<&str> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::MessageCompleted {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_messages, vec!["hello", "tool"]);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn run_failed_with_end_when_idle_ends_session_failed() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let node = env.spawn_node(real_guest_backend(host));
        env.wait_node_online().await;

        let session = env
            .orchestrator
            .create(end_when_idle_request(org, project, user, Some("boom")))
            .await
            .expect("creates session");
        env.drive_until(|| async {
            env.status(session.id).await == SessionStatus::Failed
                && env.events(session.id).await.last().is_some_and(|event| {
                    matches!(
                        event.body,
                        EventBody::SessionEnded {
                            status: SessionStatus::Failed,
                            ..
                        }
                    )
                })
        })
        .await;

        let events = env.events(session.id).await;
        assert!(matches!(
            events.last().expect("last event").body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(_),
            }
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event.body, EventBody::RunFailed { .. }))
        );

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn reaper_destroys_expired_ephemeral_computer_and_ends_its_session() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let mut spec = test_spec();
        spec.retention = Retention::Ephemeral { ttl_secs: 0 };
        let computer = create_computer(&env.db, pool, org, project, user, spec).await;
        env.computers
            .set_state(computer.id, &ComputerState::Running)
            .await
            .expect("sets computer running");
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

        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 1);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Destroyed);
        let session_row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Failed);
        let events = env.store.read(session.id, 0, 10).await.expect("reads");
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            } if reason == "computer ttl expired"
        ));
    }

    #[tokio::test]
    async fn reaper_never_destroys_persistent_computer() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let mut spec = test_spec();
        spec.retention = Retention::Persistent {
            idle_suspend_secs: 60,
        };
        let computer = create_computer(&env.db, pool, org, project, user, spec).await;
        env.computers
            .set_state(computer.id, &ComputerState::Running)
            .await
            .expect("sets computer running");
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches session")
        );
        env.sessions
            .set_status(session.id, SessionStatus::Completed)
            .await
            .expect("completes session");

        let reaped = env.reaper().run_once().await.expect("reaps");
        assert_eq!(reaped, 0);
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
    }

    #[tokio::test]
    async fn prompt_retries_do_not_count_attempts_within_node_loss_grace() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start_with_grace(db, Some(org), Duration::from_secs(10)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;

        node.stop().await.expect("node stops");
        wait_until(|| async { !env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        env.orchestrator
            .prompt(session, "hello")
            .await
            .expect("enqueues prompt");
        for _ in 0..6 {
            sqlx::query("UPDATE jobs SET run_at = now() WHERE queue = 'session_prompt'")
                .execute(env.db.pool())
                .await
                .expect("makes prompt job due");
            env.orchestrator.run_once().await.expect("runs once");
            let attempts: i32 =
                sqlx::query_scalar("SELECT attempts FROM jobs WHERE queue = 'session_prompt'")
                    .fetch_optional(env.db.pool())
                    .await
                    .expect("reads attempts")
                    .expect("prompt job still pending");
            assert_eq!(attempts, 0);
        }

        let _second = env.spawn_node(Arc::clone(&backend));
        wait_until(|| async { env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        sqlx::query("UPDATE jobs SET run_at = now() WHERE queue = 'session_prompt'")
            .execute(env.db.pool())
            .await
            .expect("makes prompt job due");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        })
        .await;
    }

    #[tokio::test]
    async fn crashed_mid_turn_fails_run_once_resumes_session_and_keeps_conversation() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let dir = TempDir::new("crash-mid-turn");
        let conversations = dir.path.join("conversations.json");
        let pid_file = dir.path.join("agent.pid");
        let Some(host) = session_host_with_env(
            BTreeMap::from([
                (
                    "SF_FAKE_AGENT_SESSIONS_FILE".to_owned(),
                    conversations.to_string_lossy().into_owned(),
                ),
                (
                    "SF_FAKE_AGENT_CAPABILITIES".to_owned(),
                    "resume,load".to_owned(),
                ),
            ]),
            &pid_file,
        ) else {
            return;
        };
        let (backend, crash) = crashable_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;
        let computer = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .computer_id
            .expect("session computer");

        env.orchestrator
            .prompt(session, "slow")
            .await
            .expect("enqueues slow prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Running
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted { role: Role::User, text, .. } if text == "slow"
                    )
                })
        })
        .await;
        wait_until(
            || async { conversation_prompts(&conversations) == Some(1) },
            WAIT_TIMEOUT,
        )
        .await;

        crash_computer(&backend, &crash, computer, &pid_file).await;
        env.drive_until(|| async {
            let events = env.events(session).await;
            env.status(session).await == SessionStatus::Idle
                && events
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionResumed { .. }))
                && events
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::SessionStarted { .. }))
                    .count()
                    >= 2
        })
        .await;

        let events = env.events(session).await;
        assert_contiguous(&events);
        let run_id = events
            .iter()
            .find_map(|event| match event.body {
                EventBody::RunStarted => event.run_id,
                _ => None,
            })
            .expect("initial run started");
        let failures: Vec<&SessionEvent> = events
            .iter()
            .filter(|event| matches!(event.body, EventBody::RunFailed { .. }))
            .collect();
        assert_eq!(failures.len(), 1, "events were {events:?}");
        assert_eq!(failures[0].run_id, Some(run_id));
        assert_eq!(
            failures[0].body,
            EventBody::RunFailed {
                error: "computer stopped unexpectedly during this turn; changes made in the turn may be incomplete"
                    .to_owned()
            }
        );
        let failed_index = events
            .iter()
            .position(|event| matches!(event.body, EventBody::RunFailed { .. }))
            .expect("run.failed present");
        let resumed_index = events
            .iter()
            .position(|event| matches!(event.body, EventBody::SessionResumed { .. }))
            .expect("session.resumed present");
        let restarted_index = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event.body, EventBody::SessionStarted { .. }))
            .map(|(index, _)| index)
            .nth(1)
            .expect("second session.started present");
        assert!(failed_index < resumed_index, "events were {events:?}");
        assert!(resumed_index < restarted_index, "events were {events:?}");
        assert_eq!(
            events[resumed_index].body,
            EventBody::SessionResumed {
                computer_id: computer
            }
        );

        env.orchestrator
            .prompt(session, "count")
            .await
            .expect("enqueues count prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            channel: Channel::Text,
                            text,
                        } if text == "prompts: 2"
                    )
                })
        })
        .await;
        let events = env.events(session).await;
        assert_contiguous(&events);
        assert!(conversation_prompts(&conversations) == Some(2));

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn crashed_idle_session_is_resumed_without_a_failed_run() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let dir = TempDir::new("crash-idle");
        let conversations = dir.path.join("conversations.json");
        let pid_file = dir.path.join("agent.pid");
        let Some(host) = session_host_with_env(
            BTreeMap::from([
                (
                    "SF_FAKE_AGENT_SESSIONS_FILE".to_owned(),
                    conversations.to_string_lossy().into_owned(),
                ),
                (
                    "SF_FAKE_AGENT_CAPABILITIES".to_owned(),
                    "resume,load".to_owned(),
                ),
            ]),
            &pid_file,
        ) else {
            return;
        };
        let (backend, crash) = crashable_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        env.wait_node_online().await;
        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session")
            .id;
        let computer = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .computer_id
            .expect("session computer");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        })
        .await;

        crash_computer(&backend, &crash, computer, &pid_file).await;
        env.drive_until(|| async {
            let events = env.events(session).await;
            env.status(session).await == SessionStatus::Idle
                && events
                    .iter()
                    .any(|event| matches!(event.body, EventBody::SessionResumed { .. }))
                && events
                    .iter()
                    .filter(|event| matches!(event.body, EventBody::SessionStarted { .. }))
                    .count()
                    >= 2
        })
        .await;

        let events = env.events(session).await;
        assert_contiguous(&events);
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.body, EventBody::RunFailed { .. })),
            "idle crash produced a failed run: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::SessionResumed { .. }))
                .count(),
            1
        );

        env.orchestrator
            .prompt(session, "count")
            .await
            .expect("enqueues count prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            channel: Channel::Text,
                            text,
                        } if text == "prompts: 2"
                    )
                })
        })
        .await;

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn fourth_crash_within_an_hour_fails_computer_and_ends_sessions() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let (backend, _requests) = recording_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
        assert!(
            env.computers
                .assign_node(computer.id, node_id)
                .await
                .expect("assigns node")
        );
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, computer.id)
                .await
                .expect("attaches computer")
        );
        assert!(
            env.sessions
                .set_status(session.id, SessionStatus::Idle)
                .await
                .expect("marks session idle")
        );

        let crashed = || ComputerState::Crashed {
            reason: "firecracker exited unexpectedly".to_owned(),
        };
        for _ in 0..3 {
            backend.inject_event(BackendEvent::StateChanged {
                id: computer.id,
                state: crashed(),
            });
            wait_until(
                || async {
                    env.computers
                        .get(computer.id)
                        .await
                        .expect("gets computer")
                        .is_some_and(|row| row.state == crashed())
                },
                WAIT_TIMEOUT,
            )
            .await;
            env.drive_until(|| async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            })
            .await;
        }
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 3);

        backend.inject_event(BackendEvent::StateChanged {
            id: computer.id,
            state: crashed(),
        });
        wait_until(
            || async {
                env.computers
                    .get(computer.id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == crashed())
            },
            WAIT_TIMEOUT,
        )
        .await;
        env.drive_until(|| async {
            let computer_failed = env
                .computers
                .get(computer.id)
                .await
                .expect("gets computer")
                .is_some_and(|row| {
                    row.state
                        == ComputerState::Failed {
                            reason: "crashed 3 times within an hour".to_owned(),
                        }
                });
            let session_failed = env
                .sessions
                .get(session.id)
                .await
                .expect("gets session")
                .is_some_and(|row| row.status == SessionStatus::Failed);
            computer_failed && session_failed
        })
        .await;

        let events = env.events(session.id).await;
        assert_contiguous(&events);
        assert!(matches!(
            events.last().expect("session ended").body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(ref reason),
            } if reason == "crashed 3 times within an hour"
        ));
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'computer_restart'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts restart jobs");
        assert_eq!(pending, 0);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn control_plane_restart_between_crash_and_job_still_restarts_computer() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let mut env = TestEnv::start(db, None).await;
        let (node_id, computer, session) = idle_session_on_node(&env, org, project, user).await;
        env.events
            .computer_state(
                node_id,
                ComputerReport {
                    computer_id: computer,
                    state: ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".to_owned(),
                    },
                },
            )
            .await;
        let queued: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'computer_restart'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts restart jobs");
        assert_eq!(queued, 1);

        env.orchestrator = env.new_orchestrator();
        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let cycle = run_restart_cycle(&env, node_id, connection_id, &mut rx, None).await;
        assert_eq!(
            cycle.actions,
            vec!["start_computer", "set_secrets", "start_session"]
        );
        assert_eq!(cycle.session_starts.len(), 1);
        assert_eq!(cycle.session_starts[0].session_id, session);
        assert!(cycle.session_starts[0].resume);
        assert_eq!(cycle.session_starts[0].next_local_seq, 1);
        let remaining: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'computer_restart'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts restart jobs");
        assert_eq!(remaining, 0);
        cancel.cancel();
    }

    #[tokio::test]
    async fn restart_leaves_a_session_with_a_queued_start_to_its_start_job() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let (node_id, computer, session) = idle_session_on_node(&env, org, project, user).await;
        assert!(
            env.sessions
                .set_status(session, SessionStatus::Starting)
                .await
                .expect("marks session starting")
        );
        env.orchestrator
            .jobs
            .enqueue(
                SESSION_START_QUEUE,
                serde_json::json!({ "session_id": session }),
                Some(OffsetDateTime::now_utc() + time::Duration::hours(1)),
            )
            .await
            .expect("queues session start");
        env.events
            .computer_state(
                node_id,
                ComputerReport {
                    computer_id: computer,
                    state: ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".to_owned(),
                    },
                },
            )
            .await;

        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let orchestrator = Arc::clone(&env.orchestrator);
        let run = tokio::spawn(async move { orchestrator.run_once().await });
        let mut started_computer = false;
        while !run.is_finished() {
            let outgoing = match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                Ok(outgoing) => outgoing.expect("node connection open"),
                Err(_) => continue,
            };
            match outgoing {
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { .. },
                }) => {
                    started_computer = true;
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                }
                LinkOutgoing::Message(ControlMessage::Command { command, .. }) => {
                    panic!("unexpected command {command:?}")
                }
                _ => {}
            }
        }
        run.await
            .expect("restart run task")
            .expect("processes restart job");

        assert!(started_computer);
        assert_eq!(env.status(session).await, SessionStatus::Starting);
        assert!(env.events(session).await.is_empty());
        let start_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
             WHERE queue = 'session_start' AND payload->>'session_id' = $1",
        )
        .bind(session.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts session start jobs");
        assert_eq!(start_jobs, 1);
        cancel.cancel();
    }

    #[tokio::test]
    async fn restart_delivers_secrets_before_resuming_sessions() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let (node_id, computer, session) = idle_session_on_node(&env, org, project, user).await;
        env.secrets
            .create_audited(
                org,
                SecretOwner::Org(org),
                "API_TOKEN",
                vec!["api.example.com".to_owned()],
                SecretInjection::Header {
                    header: "authorization".to_owned(),
                    prefix: "Bearer ".to_owned(),
                },
                "restart-secret-value",
                AuditActor::User(user),
                &AuditContext::default(),
            )
            .await
            .expect("creates secret");
        env.events
            .computer_state(
                node_id,
                ComputerReport {
                    computer_id: computer,
                    state: ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".to_owned(),
                    },
                },
            )
            .await;

        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let cycle = run_restart_cycle(
            &env,
            node_id,
            connection_id,
            &mut rx,
            Some(("API_TOKEN", "restart-secret-value")),
        )
        .await;
        assert_eq!(
            cycle.actions,
            vec!["start_computer", "set_secrets", "start_session"]
        );
        assert_eq!(cycle.session_starts.len(), 1);
        assert_eq!(cycle.session_starts[0].session_id, session);
        cancel.cancel();
    }

    #[tokio::test]
    async fn failed_boot_retries_until_the_restart_limit_is_reached() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let (node_id, computer, session) = idle_session_on_node(&env, org, project, user).await;
        env.events
            .computer_state(
                node_id,
                ComputerReport {
                    computer_id: computer,
                    state: ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".to_owned(),
                    },
                },
            )
            .await;
        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        for attempt in 1..=3 {
            sqlx::query("UPDATE jobs SET run_at = now() WHERE queue = 'computer_restart'")
                .execute(env.db.pool())
                .await
                .expect("makes restart job due");
            let orchestrator = Arc::clone(&env.orchestrator);
            let run = tokio::spawn(async move { orchestrator.run_once().await });
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            match outgoing {
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { computer_id },
                }) => {
                    assert_eq!(computer_id, computer);
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Error {
                            code: sf_proto::node::ErrorCode::Internal,
                            message: "boot failed".to_owned(),
                        },
                    );
                }
                _ => panic!("unexpected outgoing message"),
            }
            let handled = run
                .await
                .expect("restart run task")
                .expect("processes restart job");
            assert!(handled >= 1, "attempt {attempt} did not process a job");
        }
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 3);

        sqlx::query("UPDATE jobs SET run_at = now() WHERE queue = 'computer_restart'")
            .execute(env.db.pool())
            .await
            .expect("makes restart job due");
        env.orchestrator
            .run_once()
            .await
            .expect("processes refused job");
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            row.state,
            ComputerState::Failed {
                reason: "crashed 3 times within an hour".to_owned()
            }
        );
        let session_row = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(session_row.status, SessionStatus::Failed);
        let events = env.events(session).await;
        assert!(matches!(
            events.last().expect("session ended").body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(ref reason),
            } if reason == "crashed 3 times within an hour"
        ));
        assert!(rx.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test]
    async fn resume_refused_by_guest_fails_session_without_new_agent() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let dir = TempDir::new("resume-refused");
        let conversations = dir.path.join("conversations.json");
        let pid_file = dir.path.join("agent.pid");
        let Some(host) = session_host_with_env(
            BTreeMap::from([
                (
                    "SF_FAKE_AGENT_SESSIONS_FILE".to_owned(),
                    conversations.to_string_lossy().into_owned(),
                ),
                ("SF_FAKE_AGENT_CAPABILITIES".to_owned(), "none".to_owned()),
            ]),
            &pid_file,
        ) else {
            return;
        };
        let (backend, crash) = crashable_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        env.wait_node_online().await;
        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session")
            .id;
        let computer = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .computer_id
            .expect("session computer");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        })
        .await;

        crash_computer(&backend, &crash, computer, &pid_file).await;
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Failed
                && env
                    .events(session)
                    .await
                    .last()
                    .is_some_and(|event| matches!(event.body, EventBody::SessionEnded { .. }))
        })
        .await;

        let events = env.events(session).await;
        assert_contiguous(&events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::SessionStarted { .. }))
                .count(),
            1,
            "a second agent started: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.body, EventBody::SessionResumed { .. })),
            "refused resume appended session.resumed: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event.body, EventBody::RunFailed { .. })),
            "idle crash produced a failed run: {events:?}"
        );
        assert_eq!(
            events.last().expect("session ended").body,
            EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(
                    "cannot resume session: agent advertises neither session/resume nor session/load"
                        .to_owned()
                ),
            }
        );
        assert_eq!(conversation_prompts(&conversations), Some(1));

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn prompt_on_suspended_computer_sets_secrets_then_starts_then_prompts_and_audits_once() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let (node_id, computer, session) = idle_session_on_node(&env, org, project, user).await;
        env.secrets
            .create_audited(
                org,
                SecretOwner::Org(org),
                "API_TOKEN",
                vec!["api.example.com".to_owned()],
                SecretInjection::Header {
                    header: "authorization".to_owned(),
                    prefix: "Bearer ".to_owned(),
                },
                "wake-secret-value",
                AuditActor::User(user),
                &AuditContext::default(),
            )
            .await
            .expect("creates secret");
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        env.orchestrator
            .prompt(session, "hello")
            .await
            .expect("enqueues prompt");

        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let orchestrator = Arc::clone(&env.orchestrator);
        let run = tokio::spawn(async move { orchestrator.run_once().await });
        let mut actions = Vec::new();
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            match outgoing {
                LinkOutgoing::Message(ControlMessage::SetComputerSecrets {
                    computer_id,
                    rules,
                }) => {
                    assert_eq!(computer_id, computer);
                    assert_eq!(rules.len(), 1);
                    assert_eq!(rules[0].name, "API_TOKEN");
                    assert_eq!(rules[0].value, "wake-secret-value");
                    actions.push("set_secrets");
                }
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { computer_id },
                }) => {
                    assert_eq!(computer_id, computer);
                    actions.push("start_computer");
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                    env.events
                        .computer_state(
                            node_id,
                            ComputerReport {
                                computer_id: computer,
                                state: ComputerState::Running,
                            },
                        )
                        .await;
                }
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command:
                        Command::Prompt {
                            session_id: prompted,
                            text,
                            ..
                        },
                }) => {
                    assert_eq!(prompted, session);
                    assert_eq!(text, "hello");
                    actions.push("prompt");
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                    break;
                }
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command:
                        Command::AttachSession {
                            session_id: attached,
                            ..
                        },
                }) => {
                    assert_eq!(attached, session);
                    actions.push("attach_session");
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                }
                LinkOutgoing::Message(ControlMessage::Command { command, .. }) => {
                    panic!("unexpected command {command:?}")
                }
                _ => panic!("unexpected outgoing message"),
            }
        }
        let handled = run
            .await
            .expect("prompt run task")
            .expect("processes prompt job");
        assert!(handled >= 1);
        assert_eq!(
            actions,
            vec!["set_secrets", "start_computer", "attach_session", "prompt"]
        );

        let resumed: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT target, detail FROM audit_events
             WHERE action = 'computer.resumed'
             ORDER BY id ASC",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads resumed audits");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, computer.to_string());
        assert_eq!(resumed[0].1["trigger"], "prompt");
        assert!(resumed[0].1["duration_ms"].is_u64());
        cancel.cancel();
    }

    #[tokio::test]
    async fn two_prompts_and_terminal_attach_on_suspended_computer_start_it_once() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let (node_id, computer, _session) = idle_session_on_node(&env, org, project, user).await;
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Running)
                .await
                .expect("sets running")
        );
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let first = {
            let orchestrator = Arc::clone(&env.orchestrator);
            tokio::spawn(async move {
                orchestrator
                    .ensure_running(computer, WakeTrigger::Prompt)
                    .await
            })
        };
        let second = {
            let orchestrator = Arc::clone(&env.orchestrator);
            tokio::spawn(async move {
                orchestrator
                    .ensure_running(computer, WakeTrigger::Prompt)
                    .await
            })
        };
        let third = {
            let orchestrator = Arc::clone(&env.orchestrator);
            tokio::spawn(async move {
                orchestrator
                    .ensure_running(computer, WakeTrigger::Tunnel)
                    .await
            })
        };
        let mut starts = 0;
        let mut secrets = 0;
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node command timeout")
                .expect("node connection open");
            match outgoing {
                LinkOutgoing::Message(ControlMessage::SetComputerSecrets { .. }) => {
                    secrets += 1;
                }
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { computer_id },
                }) => {
                    assert_eq!(computer_id, computer);
                    starts += 1;
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                    env.events
                        .computer_state(
                            node_id,
                            ComputerReport {
                                computer_id: computer,
                                state: ComputerState::Running,
                            },
                        )
                        .await;
                    break;
                }
                LinkOutgoing::Message(ControlMessage::Command { command, .. }) => {
                    panic!("unexpected command {command:?}")
                }
                _ => panic!("unexpected outgoing message"),
            }
        }
        let mut tasks = futures::future::join_all([first, second, third]);
        let results = loop {
            tokio::select! {
                results = &mut tasks => break results,
                Some(outgoing) = rx.recv() => {
                    if let LinkOutgoing::Message(ControlMessage::Command { command_id, command }) =
                        outgoing
                    {
                        if matches!(command, Command::StartComputer { .. }) {
                            starts += 1;
                        }
                        env.hub.complete_command(
                            node_id,
                            connection_id,
                            command_id,
                            CommandOutcome::Ok,
                        );
                    }
                }
            }
        };
        for result in results {
            result
                .expect("ensure task joins")
                .expect("computer is running");
        }
        assert_eq!(starts, 1);
        assert_eq!(secrets, 1);
        while let Ok(outgoing) = rx.try_recv() {
            if let LinkOutgoing::Message(ControlMessage::Command {
                command: Command::StartComputer { .. },
                ..
            }) = outgoing
            {
                starts += 1;
            }
        }
        assert_eq!(starts, 1);
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'computer.resumed'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);
        cancel.cancel();
    }

    #[tokio::test]
    async fn invalid_state_from_start_on_a_running_computer_counts_as_success() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, None).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node_id = insert_test_node(&env.db, pool).await;
        let computer = create_computer(&env.db, pool, org, project, user, test_spec()).await;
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
        assert!(
            env.computers
                .set_state(computer.id, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        let (connection_id, mut rx, cancel) = env.hub.connect(node_id);
        let orchestrator = Arc::clone(&env.orchestrator);
        let wake = tokio::spawn(async move {
            orchestrator
                .ensure_running(computer.id, WakeTrigger::Files)
                .await
        });
        loop {
            let outgoing = tokio::time::timeout(WAIT_TIMEOUT, rx.recv())
                .await
                .expect("node message timeout")
                .expect("node connection open");
            match outgoing {
                LinkOutgoing::Message(ControlMessage::SetComputerSecrets { .. }) => {}
                LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { computer_id },
                }) => {
                    assert_eq!(computer_id, computer.id);
                    env.hub.complete_command(
                        node_id,
                        connection_id,
                        command_id,
                        CommandOutcome::Error {
                            code: ErrorCode::InvalidState,
                            message: "already running".to_owned(),
                        },
                    );
                    break;
                }
                _ => panic!("unexpected outgoing message"),
            }
        }
        wake.await
            .expect("wake task joins")
            .expect("already running counts as success");
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'computer.resumed' AND detail->>'trigger' = 'files'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);
        cancel.cancel();
    }

    #[tokio::test]
    async fn prompt_on_suspended_computer_resumes_and_completes_run() {
        let Some(db) = test_db().await else { return };
        let Some(host) = session_host() else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let backend = real_guest_backend(host);
        let node = env.spawn_node(Arc::clone(&backend));
        let _node_id = env.wait_node_online().await;
        let session = ready_session(&env, org, project, user).await;
        let computer = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .computer_id
            .expect("session computer");
        backend
            .stop(computer, StopMode::Suspend)
            .await
            .expect("suspends backend");
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );

        env.orchestrator
            .prompt(session, "count")
            .await
            .expect("enqueues prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            channel: Channel::Text,
                            text,
                        } if text == "prompts: 1"
                    )
                })
        })
        .await;
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events
             WHERE action = 'computer.resumed' AND detail->>'trigger' = 'prompt'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn incompatible_snapshot_resumes_prompt_once_through_crash_restart() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let dir = TempDir::new("incompatible-resume");
        let conversations = dir.path.join("conversations.json");
        let pid_file = dir.path.join("agent.pid");
        let Some(host) = session_host_with_env(
            BTreeMap::from([
                (
                    "SF_FAKE_AGENT_SESSIONS_FILE".to_owned(),
                    conversations.to_string_lossy().into_owned(),
                ),
                (
                    "SF_FAKE_AGENT_CAPABILITIES".to_owned(),
                    "resume,load".to_owned(),
                ),
            ]),
            &pid_file,
        ) else {
            return;
        };
        let (inner, crash) = crashable_guest_backend(host);
        let backend = Arc::new(IncompatibleResumeBackend::new(Arc::clone(&inner)));
        let backend_dyn: Arc<dyn ComputeBackend> = backend;
        let node = spawn_node_with_backend(
            env.url.clone(),
            &env.identity,
            env.join_token.clone(),
            backend_dyn,
        );
        let _node_id = env.wait_node_online().await;
        let session = env
            .orchestrator
            .create(request(org, project, user, Some("hello")))
            .await
            .expect("creates session")
            .id;
        let computer = env
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .computer_id
            .expect("session computer");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env
                    .events(session)
                    .await
                    .iter()
                    .any(|event| matches!(event.body, EventBody::RunCompleted { .. }))
        })
        .await;

        inner
            .stop(computer, StopMode::Suspend)
            .await
            .expect("suspends backend computer");
        assert!(
            env.computers
                .set_state(computer, &ComputerState::Suspended)
                .await
                .expect("sets suspended")
        );
        crash.cancel_computer(computer);
        kill_agent_process(&pid_file).await;

        env.orchestrator
            .prompt(session, "count")
            .await
            .expect("enqueues prompt");
        env.drive_until(|| async {
            env.status(session).await == SessionStatus::Idle
                && env.events(session).await.iter().any(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::Assistant,
                            channel: Channel::Text,
                            text,
                        } if text == "prompts: 2"
                    )
                })
        })
        .await;

        let events = env.events(session).await;
        assert_contiguous(&events);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.body, EventBody::SessionResumed { .. }))
                .count(),
            1
        );
        let resumed_index = events
            .iter()
            .position(|event| matches!(event.body, EventBody::SessionResumed { .. }))
            .expect("session.resumed present");
        let count_index = events
            .iter()
            .position(|event| {
                matches!(
                    &event.body,
                    EventBody::MessageCompleted {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text,
                    } if text == "prompts: 2"
                )
            })
            .expect("prompt answer present");
        assert!(resumed_index < count_index);
        assert_eq!(conversation_prompts(&conversations), Some(2));
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(
                        &event.body,
                        EventBody::MessageCompleted {
                            role: Role::User,
                            channel: Channel::Text,
                            text,
                        } if text == "count"
                    )
                })
                .count(),
            1
        );
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 1);
        let resumed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'computer.resumed'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts resumed audits");
        assert_eq!(resumed, 1);

        node.stop().await.expect("node stops");
    }

    fn persistent_spec(idle_suspend_secs: u64) -> ComputerSpec {
        let mut spec = test_spec();
        spec.retention = Retention::Persistent { idle_suspend_secs };
        spec
    }

    async fn create_computer_on_node(
        env: &TestEnv,
        node_id: NodeId,
        pool: sf_core::ids::PoolId,
        org: OrgId,
        project: ProjectId,
        user: UserId,
        spec: ComputerSpec,
    ) -> ComputerId {
        let computer = create_computer(&env.db, pool, org, project, user, spec.clone()).await;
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
            .expect("create command succeeds");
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
        computer.id
    }

    #[tokio::test]
    async fn offline_node_spares_persistent_computers_and_restarts_reported_crashed_one() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start_with_grace(db, Some(org), Duration::from_millis(200)).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let pool = insert_test_pool(&env.db, Some(org)).await;

        let ephemeral =
            create_computer_on_node(&env, node_id, pool, org, project, user, test_spec()).await;
        let running =
            create_computer_on_node(&env, node_id, pool, org, project, user, persistent_spec(60))
                .await;
        let stopped =
            create_computer_on_node(&env, node_id, pool, org, project, user, persistent_spec(60))
                .await;
        let suspended =
            create_computer_on_node(&env, node_id, pool, org, project, user, persistent_spec(60))
                .await;
        for (computer_id, mode, expected) in [
            (stopped, StopMode::Shutdown, ComputerState::Stopped),
            (suspended, StopMode::Suspend, ComputerState::Suspended),
        ] {
            let outcome = env
                .hub
                .send_command(
                    node_id,
                    Command::StopComputer { computer_id, mode },
                    WAIT_TIMEOUT,
                )
                .await
                .expect("stop command succeeds");
            assert_eq!(outcome, CommandOutcome::Ok);
            wait_until(
                || {
                    let state = expected.clone();
                    let computers = Computers::new(env.db.clone());
                    async move {
                        computers
                            .get(computer_id)
                            .await
                            .expect("gets computer")
                            .is_some_and(|row| row.state == state)
                    }
                },
                WAIT_TIMEOUT,
            )
            .await;
        }
        let session = create_session(&env.db, org, project, user).await;
        assert!(
            env.sessions
                .attach_computer(session.id, running)
                .await
                .expect("attaches session")
        );
        env.sessions
            .set_status(session.id, SessionStatus::Running)
            .await
            .expect("sets session running");

        node.stop().await.expect("node stops");
        wait_until(
            || async {
                let ephemeral_failed = env
                    .computers
                    .get(ephemeral)
                    .await
                    .expect("gets ephemeral")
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
                ephemeral_failed && session_failed
            },
            WAIT_TIMEOUT,
        )
        .await;

        for (computer_id, expected) in [
            (running, ComputerState::Running),
            (stopped, ComputerState::Stopped),
            (suspended, ComputerState::Suspended),
        ] {
            let row = env
                .computers
                .get(computer_id)
                .await
                .expect("gets persistent computer")
                .expect("computer exists");
            assert_eq!(row.state, expected);
        }
        let ended = env.events(session.id).await;
        assert!(matches!(
            ended.last().map(|event| &event.body),
            Some(EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            }) if reason == "node lost"
        ));

        backend.crash(running, "firecracker exited unexpectedly");
        let node = env.spawn_node(Arc::clone(&backend));
        wait_until(|| async { env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        env.drive_until(|| async {
            env.computers
                .get(running)
                .await
                .expect("gets running computer")
                .is_some_and(|row| row.state == ComputerState::Running)
                && backend.state(running).await.expect("backend state") == ComputerState::Running
        })
        .await;

        for (computer_id, expected) in [
            (stopped, ComputerState::Stopped),
            (suspended, ComputerState::Suspended),
        ] {
            let row = env
                .computers
                .get(computer_id)
                .await
                .expect("gets persistent computer")
                .expect("computer exists");
            assert_eq!(row.state, expected);
            assert_eq!(
                backend
                    .state(computer_id)
                    .await
                    .expect("persistent backend computer survives"),
                expected
            );
        }
        assert!(backend.state(ephemeral).await.is_err());
        let ephemeral_row = env
            .computers
            .get(ephemeral)
            .await
            .expect("gets ephemeral")
            .expect("computer exists");
        assert_eq!(
            ephemeral_row.state,
            ComputerState::Failed {
                reason: "node lost".to_owned(),
            }
        );
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(running.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 1);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn offline_restart_waits_without_burning_limit_across_control_plane_restart() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let mut env = TestEnv::start_with_grace(db, Some(org), Duration::from_millis(200)).await;
        let backend = test_backend();
        let node = env.spawn_node(Arc::clone(&backend));
        let node_id = env.wait_node_online().await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let computer =
            create_computer_on_node(&env, node_id, pool, org, project, user, persistent_spec(60))
                .await;

        node.stop().await.expect("node stops");
        wait_until(|| async { !env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        let spared = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(spared.state, ComputerState::Running);

        backend.crash(computer, "firecracker exited unexpectedly");
        env.events
            .computer_state(
                node_id,
                ComputerReport {
                    computer_id: computer,
                    state: ComputerState::Crashed {
                        reason: "firecracker exited unexpectedly".to_owned(),
                    },
                },
            )
            .await;
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
             WHERE queue = 'computer_restart' AND payload->>'computer_id' = $1",
        )
        .bind(computer.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts restart jobs");
        assert_eq!(queued, 1);

        let handled = env.orchestrator.run_once().await.expect("runs once");
        assert!(handled >= 1);
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs
             WHERE queue = 'computer_restart' AND payload->>'computer_id' = $1",
        )
        .bind(computer.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts restart jobs");
        assert_eq!(remaining, 0);
        let row = env
            .computers
            .get(computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            row.state,
            ComputerState::Crashed {
                reason: "firecracker exited unexpectedly".to_owned(),
            }
        );
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 0);

        env.orchestrator = env.new_orchestrator();
        let node = env.spawn_node(Arc::clone(&backend));
        wait_until(|| async { env.hub.is_connected(node_id) }, WAIT_TIMEOUT).await;
        env.drive_until(|| async {
            env.computers
                .get(computer)
                .await
                .expect("gets computer")
                .is_some_and(|row| row.state == ComputerState::Running)
                && backend.state(computer).await.expect("backend state") == ComputerState::Running
        })
        .await;
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 1);

        node.stop().await.expect("node stops");
    }

    #[tokio::test]
    async fn offline_node_fails_queued_prompt_with_node_offline() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer =
            create_computer(&env.db, pool, org, project, user, persistent_spec(60)).await;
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
            .set_status(session.id, SessionStatus::Idle)
            .await
            .expect("marks idle");

        env.orchestrator
            .prompt(session.id, "hello")
            .await
            .expect("enqueues prompt");
        let handled = env.orchestrator.run_once().await.expect("runs once");
        assert!(handled >= 1);
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'session_prompt'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts prompt jobs");
        assert_eq!(pending, 0);
        let events = env.events(session.id).await;
        assert!(
            events.iter().any(|event| matches!(
                &event.body,
                EventBody::RunFailed { error } if error == crate::control::NODE_OFFLINE_REASON
            )),
            "events were {events:?}"
        );
        let row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(row.state, ComputerState::Running);
        let restarts: i32 = sqlx::query_scalar("SELECT restart_count FROM computers WHERE id = $1")
            .bind(computer.id.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads restart count");
        assert_eq!(restarts, 0);
    }

    #[tokio::test]
    async fn queued_prompt_waits_for_the_node_after_a_control_plane_start() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer =
            create_computer(&env.db, pool, org, project, user, persistent_spec(60)).await;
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
            .set_status(session.id, SessionStatus::Idle)
            .await
            .expect("marks idle");
        env.orchestrator
            .prompt(session.id, "hello")
            .await
            .expect("enqueues prompt");

        env.events
            .expect_nodes()
            .await
            .expect("starts the grace period of known nodes");
        env.orchestrator.run_once().await.expect("runs once");

        let attempts: Vec<i32> =
            sqlx::query_scalar("SELECT attempts FROM jobs WHERE queue = 'session_prompt'")
                .fetch_all(env.db.pool())
                .await
                .expect("reads prompt jobs");
        assert_eq!(attempts, vec![0]);
        let events = env.events(session.id).await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.body, EventBody::RunFailed { .. })),
            "events were {events:?}"
        );
    }

    #[tokio::test]
    async fn offline_node_fails_queued_session_start_with_node_offline() {
        let Some(db) = test_db().await else { return };
        let (org, project, user) = fixtures(&db).await;
        let env = TestEnv::start(db, Some(org)).await;
        let pool = insert_test_pool(&env.db, Some(org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer =
            create_computer(&env.db, pool, org, project, user, persistent_spec(60)).await;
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
        env.orchestrator
            .jobs
            .enqueue(
                SESSION_START_QUEUE,
                serde_json::json!({ "session_id": session.id }),
                None,
            )
            .await
            .expect("enqueues start job");
        let handled = env.orchestrator.run_once().await.expect("runs once");
        assert!(handled >= 1);
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = 'session_start'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts start jobs");
        assert_eq!(pending, 0);
        let row = env
            .sessions
            .get(session.id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(row.status, SessionStatus::Failed);
        let events = env.events(session.id).await;
        assert!(matches!(
            events.last().map(|event| &event.body),
            Some(EventBody::SessionEnded {
                status: SessionStatus::Failed,
                reason: Some(reason),
            }) if reason == crate::control::NODE_OFFLINE_REASON
        ));
        let computer_row = env
            .computers
            .get(computer.id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(computer_row.state, ComputerState::Running);
    }
}
