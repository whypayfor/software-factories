//! Shared goal agent start path used by the HTTP API and the tool endpoint.

use std::time::Duration;

use sf_core::{
    authz::Principal,
    compute::{BootSource, ComputerState, EgressPolicy, Resources},
    ids::{OrgId, RunId, SessionId, UserId},
    policy::Policy,
    store::JobQueue,
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, GoalError, GoalRecord, MinionRecord, PgJobQueue,
    Placement, StartGoalAgent, StartedAgent,
};
use sf_proto::node::{Command, CommandOutcome};

use super::models;
use crate::http::{AppState, error::ApiError};

const START_COMPUTER_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_IMAGE: &str = "sf/dev";

/// Standing instructions written by the server for every goal task agent.
pub(crate) const AGENT_BRIEF: &str = "You are a goal agent working on one task of a goal. When the work is done, call task_report with status in_review (or done if the prompt says so) and a result of a few sentences saying what was done and where it is. When you cannot proceed, call task_report with status blocked and why, or ask_orchestrator. Push your branch, then call pull_request_open, and put the link in your task_report result. Use issue_create and issue_comment to put something on GitHub that a person must see, such as a failure found by a scheduled run; do not use them for progress notes. Do not start other agents.";

/// Errors raised while starting a goal agent.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GoalStartError {
    /// The request is invalid.
    #[error("{0}")]
    BadRequest(String),
    /// The action is not allowed.
    #[error("{0}")]
    Forbidden(String),
    /// The action conflicts with current state or a limit.
    #[error("{0}")]
    Conflict(String),
    /// The goal, minion or task does not exist.
    #[error("not found")]
    NotFound,
    /// Storage failed.
    #[error(transparent)]
    Store(#[from] sf_core::store::StoreError),
}

impl From<GoalError> for GoalStartError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::NotFound,
            GoalError::Conflict(message) => Self::Conflict(message),
            GoalError::BadRequest(message) => Self::BadRequest(message),
            GoalError::Store(error) => Self::Store(error),
        }
    }
}

impl From<GoalStartError> for ApiError {
    fn from(error: GoalStartError) -> Self {
        match error {
            GoalStartError::BadRequest(message) => Self::BadRequest(message),
            GoalStartError::Forbidden(_) => Self::Forbidden,
            GoalStartError::Conflict(message) => Self::Conflict(message),
            GoalStartError::NotFound => Self::NotFound,
            GoalStartError::Store(error) => Self::from(error),
        }
    }
}

/// Caller-supplied fields for starting a goal agent.
#[derive(Debug, Clone, Default)]
pub(crate) struct GoalStartRequest {
    /// Task number to start on.
    pub task: Option<i32>,
    /// Optional first prompt.
    pub prompt: Option<String>,
    /// Session title.
    pub title: Option<String>,
    /// Model as `provider/model`.
    pub model: Option<String>,
    /// Model used when `model` is missing, after the minion's default.
    pub fallback_model: Option<String>,
    /// Placement override.
    pub placement: Option<Placement>,
    /// Extra standing instructions.
    pub instructions: Option<String>,
}

/// Principal a started goal agent runs as and requester recorded with it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GoalRunIdentity {
    /// Who creates the session and computer.
    pub created_by: Principal,
    /// Person who requested it, when acting as a minion.
    pub requested_by: Option<UserId>,
}

struct PreparedGoalSession {
    instructions: String,
    boot: BootSource,
    egress: EgressPolicy,
    agent: String,
    model: String,
    title: String,
    policy: Policy,
    resources: Resources,
    created_by: Principal,
    requested_by: Option<UserId>,
}

fn default_title(prompt: Option<&str>) -> String {
    prompt
        .map(|prompt| prompt.chars().take(80).collect::<String>())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled session".to_owned())
}

fn append_instructions(base: &str, extra: Option<&str>) -> String {
    match extra.filter(|value| !value.is_empty()) {
        None => base.to_owned(),
        Some(extra) if base.is_empty() => extra.to_owned(),
        Some(extra) => format!("{base}\n\n{extra}"),
    }
}

pub(crate) fn resolve_resources(
    minion: Option<&MinionRecord>,
    request: Option<Resources>,
) -> Result<Resources, GoalStartError> {
    let mut vcpus = 2_i64;
    let mut memory_mib = 2048_i64;
    let mut disk_gib = 10_i64;
    if let Some(defaults) = minion.and_then(|record| record.computer.resources.as_ref()) {
        if let Some(value) = defaults.vcpus {
            vcpus = value;
        }
        if let Some(value) = defaults.memory_mib {
            memory_mib = value;
        }
        if let Some(value) = defaults.disk_gib {
            disk_gib = value;
        }
    }
    if let Some(resources) = request {
        vcpus = i64::from(resources.vcpus);
        memory_mib = i64::from(resources.memory_mib);
        disk_gib = i64::from(resources.disk_gib);
    }
    if !(1..=64).contains(&vcpus) {
        return Err(GoalStartError::BadRequest(
            "vcpus must be between 1 and 64".to_owned(),
        ));
    }
    if !(128..=262_144).contains(&memory_mib) {
        return Err(GoalStartError::BadRequest(
            "memory_mib must be between 128 and 262144".to_owned(),
        ));
    }
    if !(1..=1024).contains(&disk_gib) {
        return Err(GoalStartError::BadRequest(
            "disk_gib must be between 1 and 1024".to_owned(),
        ));
    }
    let vcpus = u16::try_from(vcpus)
        .map_err(|_| GoalStartError::BadRequest("vcpus must be between 1 and 64".to_owned()))?;
    let memory_mib = u32::try_from(memory_mib)
        .map_err(|_| GoalStartError::BadRequest("memory_mib is out of range".to_owned()))?;
    let disk_gib = u32::try_from(disk_gib)
        .map_err(|_| GoalStartError::BadRequest("disk_gib is out of range".to_owned()))?;
    Ok(Resources {
        vcpus,
        memory_mib,
        disk_gib,
    })
}

pub(crate) fn goal_boot(goal: &GoalRecord) -> BootSource {
    match goal.image.as_deref() {
        Some(image) => match image.split_once('@') {
            Some((reference, digest)) => BootSource::Oci {
                reference: reference.to_owned(),
                digest: digest.to_owned(),
            },
            None => BootSource::Oci {
                reference: image.to_owned(),
                digest: String::new(),
            },
        },
        None => BootSource::Oci {
            reference: DEFAULT_IMAGE.to_owned(),
            digest: String::new(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_goal_session(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    minion: Option<&MinionRecord>,
    request: &GoalStartRequest,
    identity: GoalRunIdentity,
    allow_model_override: bool,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<PreparedGoalSession, GoalStartError> {
    let requested_model = match request.model.as_deref() {
        Some(model) if !model.trim().is_empty() => Some(model),
        Some(_) => {
            return Err(GoalStartError::BadRequest(
                "model must not be empty".to_owned(),
            ));
        }
        None => None,
    };
    if let Some(requested) = requested_model {
        let normalized = models::normalize_model(requested);
        if !allow_model_override
            && let Some(record) = minion
            && record
                .default_model
                .as_deref()
                .map(models::normalize_model)
                .as_deref()
                != Some(normalized.as_str())
        {
            crate::audit::record_denied(
                &state.audit,
                Some(org),
                actor,
                AuditAction::GoalAgentStarted,
                &goal.id.to_string(),
                context,
                "model_override",
            )
            .await?;
            return Err(GoalStartError::Forbidden("model_override".to_owned()));
        }
    }
    let raw_model = match requested_model {
        Some(model) => model.to_owned(),
        None => minion
            .and_then(|record| record.default_model.as_deref())
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                request
                    .fallback_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_owned)
            })
            .ok_or_else(|| GoalStartError::BadRequest("model is required".to_owned()))?,
    };
    let available = models::available_models(state, org).await?;
    let model =
        models::validate_model(&raw_model, &available).map_err(GoalStartError::BadRequest)?;
    let task_line = match request.task {
        Some(number) => state
            .goal_store()
            .list_tasks(org, goal.id)
            .await?
            .into_iter()
            .find(|task| task.number == number)
            .map(|task| format!("You are working on T-{} \"{}\".", task.number, task.title)),
        None => None,
    };
    let brief = match task_line {
        Some(line) => format!("{line}\n\n{AGENT_BRIEF}"),
        None => AGENT_BRIEF.to_owned(),
    };
    let resources = resolve_resources(minion, None)?;
    let boot = goal_boot(goal);
    let egress = minion
        .and_then(|record| record.computer.egress.clone())
        .unwrap_or_else(|| EgressPolicy {
            default: state.default_egress,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
        });
    let agent = "opencode".to_owned();
    let title = request
        .title
        .clone()
        .unwrap_or_else(|| default_title(request.prompt.as_deref()));
    let base_instructions = minion.map_or("", |record| record.instructions.as_str());
    let instructions = append_instructions(&brief, Some(base_instructions));
    let instructions = append_instructions(&instructions, request.instructions.as_deref());
    let instructions = append_instructions(&instructions, Some(super::GOAL_FILES_INSTRUCTIONS));
    let policy = Policy {
        min_isolation: Some(state.default_min_isolation),
        max_session_cost_micros: None,
        ..Policy::default()
    };
    if !policy.allows_model(&model) {
        crate::audit::record_denied(
            &state.audit,
            Some(org),
            actor,
            AuditAction::GoalAgentStarted,
            &goal.id.to_string(),
            context,
            "model_not_allowed",
        )
        .await?;
        return Err(GoalStartError::Forbidden("model_not_allowed".to_owned()));
    }
    Ok(PreparedGoalSession {
        instructions,
        boot,
        egress,
        agent,
        model,
        title,
        policy,
        resources,
        created_by: identity.created_by,
        requested_by: identity.requested_by,
    })
}

fn shared_cwd(session_id: SessionId) -> String {
    let simple = session_id.as_uuid().simple().to_string();
    let short: String = simple
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("/workspace/agents/{short}")
}

/// Starts or resumes the goal's shared computer when it is stopped or suspended.
pub(crate) async fn ensure_shared_computer_running(
    state: &AppState,
    org: OrgId,
    computer_id: sf_core::ids::ComputerId,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<(), GoalStartError> {
    let Some(computer) = state.computers.get(computer_id).await? else {
        return Ok(());
    };
    if computer.state == ComputerState::Suspended {
        state
            .orchestrator
            .ensure_running(computer_id, crate::control::WakeTrigger::GoalAgentStart)
            .await
            .map_err(|error| GoalStartError::Conflict(error.to_string()))?;
        return Ok(());
    }
    if computer.state == ComputerState::Stopped {
        let node = computer
            .node_id
            .ok_or_else(|| GoalStartError::Conflict("computer has no node".to_owned()))?;
        let outcome = state
            .hub
            .send_command(
                node,
                Command::StartComputer {
                    computer_id: computer.id,
                },
                START_COMPUTER_TIMEOUT,
            )
            .await
            .map_err(|error| GoalStartError::Conflict(error.to_string()))?;
        match outcome {
            CommandOutcome::Ok => {
                let mut run_context = context.clone();
                run_context.computer_id = Some(computer.id);
                crate::audit::record_now(
                    &state.audit,
                    Some(org),
                    actor,
                    AuditAction::ComputerStarted,
                    &computer.id.to_string(),
                    serde_json::json!({}),
                    &run_context,
                )
                .await?;
            }
            CommandOutcome::Error { message, .. } => {
                return Err(GoalStartError::Conflict(message));
            }
            CommandOutcome::Snapshot(_) => {
                return Err(GoalStartError::Conflict(
                    "unexpected snapshot outcome".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

/// Builds the standing start record for a goal's orchestrator.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_orchestrator_start(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    minion: Option<&MinionRecord>,
    model: String,
    author: UserId,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<StartGoalAgent, GoalStartError> {
    let mut policy = Policy {
        min_isolation: Some(state.default_min_isolation),
        max_session_cost_micros: None,
        ..Policy::default()
    };
    if !policy.allows_model(&model) {
        crate::audit::record_denied(
            &state.audit,
            Some(org),
            actor,
            AuditAction::GoalOrchestratorStarted,
            &goal.id.to_string(),
            context,
            "model_not_allowed",
        )
        .await?;
        return Err(GoalStartError::Conflict(
            "the orchestrator model is not allowed by policy; set another orchestrator model"
                .to_owned(),
        ));
    }
    let created_by = match minion {
        Some(record) => Principal::ServiceAccount(record.service_account_id),
        None => Principal::User(goal.created_by),
    };
    let requested_by = minion.map(|_| author);
    let resources = resolve_resources(minion, None)?;
    let boot = goal_boot(goal);
    let egress = minion
        .and_then(|record| record.computer.egress.clone())
        .unwrap_or_else(|| EgressPolicy {
            default: state.default_egress,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
        });
    let brief = super::orchestrator::ORCHESTRATOR_BRIEF;
    let instructions = match minion.map(|record| record.instructions.as_str()) {
        Some(extra) if !extra.is_empty() => format!("{brief}\n\n{extra}"),
        _ => brief.to_owned(),
    };
    policy.max_session_cost_micros = None;
    Ok(StartGoalAgent {
        placement: Placement::Shared,
        created_by,
        requested_by,
        instructions,
        agent: "opencode".to_owned(),
        model,
        title: "Orchestrator".to_owned(),
        policy,
        prompt: None,
        task_number: None,
        boot,
        resources,
        egress,
        min_isolation: state.default_min_isolation,
    })
}

/// Starts a goal agent through the shared HTTP and tool path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_goal_agent(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    minion: Option<&MinionRecord>,
    request: GoalStartRequest,
    identity: GoalRunIdentity,
    allow_model_override: bool,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<StartedAgent, GoalStartError> {
    let prepared = prepare_goal_session(
        state,
        org,
        goal,
        minion,
        &request,
        identity,
        allow_model_override,
        actor,
        context,
    )
    .await?;
    let placement = request.placement.unwrap_or(goal.default_placement);
    let start = StartGoalAgent {
        placement,
        created_by: prepared.created_by,
        requested_by: prepared.requested_by,
        instructions: prepared.instructions,
        agent: prepared.agent,
        model: prepared.model,
        title: prepared.title,
        policy: prepared.policy,
        prompt: request.prompt.clone(),
        task_number: request.task,
        boot: prepared.boot,
        resources: prepared.resources,
        egress: prepared.egress,
        min_isolation: state.default_min_isolation,
    };
    let started = match state
        .goal_store()
        .start_agent_audited(org, goal.id, actor, start, context)
        .await
    {
        Ok(started) => started,
        Err(GoalError::Conflict(reason)) => {
            crate::audit::record_denied(
                &state.audit,
                Some(org),
                actor,
                AuditAction::GoalAgentStarted,
                &goal.id.to_string(),
                context,
                &reason,
            )
            .await?;
            return Err(GoalStartError::Conflict(reason));
        }
        Err(error) => return Err(error.into()),
    };
    let cwd = match placement {
        Placement::Shared => Some(shared_cwd(started.session.id)),
        Placement::Fresh => None,
    };
    if placement == Placement::Shared {
        ensure_shared_computer_running(state, org, started.computer_id, actor, context).await?;
    }
    let jobs = PgJobQueue::new(state.db.clone());
    jobs.enqueue(
        "session_start",
        serde_json::json!({
            "session_id": started.session.id,
            "cwd": cwd,
        }),
        None,
    )
    .await?;
    if let Some(text) = request.prompt {
        let run_id = RunId::new();
        jobs.enqueue(
            "session_prompt",
            serde_json::json!({
                "session_id": started.session.id,
                "run_id": run_id,
                "text": text,
            }),
            None,
        )
        .await?;
    }
    Ok(started)
}

#[cfg(test)]
mod tests {
    use super::AGENT_BRIEF;

    #[test]
    fn agent_brief_pins_the_key_agent_rules() {
        for statement in [
            "You are a goal agent working on one task of a goal",
            "When the work is done, call task_report with status in_review (or done if the prompt says so)",
            "a result of a few sentences saying what was done and where it is",
            "When you cannot proceed, call task_report with status blocked and why, or ask_orchestrator",
            "Push your branch, then call pull_request_open, and put the link in your task_report result",
            "Use issue_create and issue_comment to put something on GitHub that a person must see, such as a failure found by a scheduled run; do not use them for progress notes",
            "Do not start other agents",
        ] {
            assert!(
                AGENT_BRIEF.contains(statement),
                "brief is missing: {statement}"
            );
        }
    }
}
