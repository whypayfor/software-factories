//! Session orchestration: creation, prompts, cancellation, approvals and jobs.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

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
    ProviderKind as DbProviderKind, Providers, Sessions,
};
use sf_gateway::token::{SESSION_TOKEN_TTL, TokenSigner};
use sf_proto::{
    GatewayApi,
    node::{Command, CommandOutcome},
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    nodes::{HubError, NodeHub},
    pg::PgNodeRegistry,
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
}

#[derive(Debug, Deserialize)]
struct SessionStartPayload {
    session_id: SessionId,
    #[serde(default)]
    cwd: Option<String>,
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
            config,
        }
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
            .map_err(map_hub_error)?;
        command_outcome(outcome)?;
        let mut audit_context = context.clone();
        audit_context.session_id = Some(session);
        audit_context.computer_id = stored.computer_id;
        if !self
            .sessions
            .decide_approval_audited(approval, allowed, decided_by, &audit_context)
            .await?
        {
            return Err(OrchestratorError::NotFound);
        }
        let event = NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::now_utc(),
            body: EventBody::ApprovalResolved {
                approval_id: approval,
                allowed,
                decided_by: Principal::User(decided_by),
            },
        };
        let stored_events = self.event_store.append(session, vec![event]).await?;
        if let Some(last) = stored_events.last() {
            self.event_bus
                .publish(session, BusMessage::Appended { last_seq: last.seq })
                .await?;
        }
        self.sessions
            .set_status(session, SessionStatus::Running)
            .await?;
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
            ComputerState::Crashed { reason } => {
                let reason = if reason.is_empty() {
                    "computer failed".to_owned()
                } else {
                    reason
                };
                self.end_session_failed(session.id, &reason).await?;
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
        let gateway_api = self.gateway_api_for(&session).await?;
        let extras = self.sessions.extras(session.id).await?.unwrap_or_default();
        let mut instructions = extras.instructions;
        let goal_tools = extras.goal_id.is_some();
        if goal_tools && !instructions.contains(crate::goals::GOAL_FILES_INSTRUCTIONS) {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(crate::goals::GOAL_FILES_INSTRUCTIONS);
        }
        let token = self
            .signer
            .mint(session.id, OffsetDateTime::now_utc() + SESSION_TOKEN_TTL);
        let cwd = payload
            .cwd
            .filter(|cwd| !cwd.is_empty())
            .unwrap_or_else(|| self.config.workspace_dir.clone());
        let command = Command::StartSession {
            computer_id,
            session_id: session.id,
            agent: session.agent.clone(),
            model: session.model.clone(),
            gateway_url: self.config.gateway_url.clone(),
            gateway_token: token,
            gateway_api,
            cwd,
            instructions,
            goal_tools,
            resume: false,
            next_local_seq: 0,
        };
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
        if !self
            .sessions
            .set_status(session.id, SessionStatus::Running)
            .await?
        {
            return self.jobs.complete(job.id).await;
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
                let not_connected = matches!(error, HubError::NotConnected);
                self.sessions
                    .set_status(session.id, SessionStatus::Idle)
                    .await?;
                self.retry_or_fail_prompt(
                    &job,
                    &payload,
                    &error.to_string(),
                    Some(node_id),
                    not_connected,
                )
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
        if job.attempts >= MAX_ATTEMPTS {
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
        collections::BTreeMap,
        future::Future,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use axum::serve;
    use sf_compute::{ComputeBackend, fake::FakeBackend};
    use sf_core::{
        authz::Principal,
        compute::{ComputerState, EgressDefault, IsolationLevel, Resources, Retention},
        ids::{ApprovalId, ComputerId, NodeId, OrgId, ProjectId, SessionId, UserId},
        memory::MemoryEventBus,
        policy::Policy,
        session::{Channel, EventBody, Role, SessionEvent, SessionStatus, StopReason},
        store::{EventBus, EventStore, JobQueue},
    };
    use sf_db::{
        Computers, Db, PgEventStore, PgJobQueue, ProviderKind as DbProviderKind, Providers,
        SecretKey, Sessions, Tenancy, insert_test_pool, test_db,
    };
    use sf_gateway::token::TokenSigner;
    use sf_guest::SessionHost;
    use sf_proto::{
        GatewayApi, PROTOCOL_VERSION,
        codec::{GuestSide, Incoming},
        guest::{GuestRequest, GuestResponse},
    };
    use time::OffsetDateTime;
    use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

    use super::{
        NewSessionRequest, OrchestratorConfig, OrchestratorError, SESSION_START_QUEUE,
        SessionOrchestrator,
    };
    use crate::{
        control::{
            Reaper,
            ingest::ControlEvents,
            scheduler::Scheduler,
            test_support::{
                IdentityFile, RunningNode, create_computer, create_session, fixtures, spawn_node,
                test_backend, test_spec, wait_until,
            },
        },
        nodes::{HubConfig, NodeHub, NodeRegistry, router},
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
        registry: Arc<dyn NodeRegistry>,
        hub: NodeHub,
        scheduler: Scheduler,
        orchestrator: SessionOrchestrator,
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
            let jobs_dyn: Arc<dyn JobQueue> = jobs.clone();
            let orchestrator = SessionOrchestrator::new(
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
            );
            let scheduler =
                Scheduler::new(Computers::new(db.clone()), registry.clone(), hub.clone());
            Self {
                db,
                sessions,
                computers,
                providers,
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
        assert_eq!(agent, "opencode");
        assert_eq!(model, "test/model");
        assert_eq!(instructions, "");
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
        let GuestRequest::SessionStart { instructions, .. } = &first else {
            panic!("expected a session start request");
        };
        assert_eq!(instructions, marker);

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
        assert_eq!(instructions, marker);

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
            env.status(session.id).await == SessionStatus::Completed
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
}
