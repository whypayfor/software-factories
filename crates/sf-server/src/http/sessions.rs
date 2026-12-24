//! Session and session event HTTP handlers.

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    compute::{BootSource, EgressPolicy, Resources},
    ids::{ApprovalId, ComputerId, GoalId, OrgId, ProjectId, RunId, SessionId, UserId},
    policy::Policy,
    session::{Session, SessionStatus},
};
use time::OffsetDateTime;

use sf_db::{AuditAction, AuditActor, MinionComputer, MinionRecord, SessionExtras, SessionUsage};

use super::{AppState, auth::Auth, error::ApiError, minions, sse};
use crate::{
    control::{NewSessionRequest, OrchestratorError},
    goals::models,
};

const LIST_LIMIT: u32 = 100;
const DEFAULT_EVENT_LIMIT: u32 = 200;
const MAX_EVENT_LIMIT: u32 = 1000;

#[derive(Serialize)]
pub(super) struct SessionResponse {
    id: SessionId,
    org_id: sf_core::ids::OrgId,
    project_id: ProjectId,
    created_by: Principal,
    computer_id: Option<ComputerId>,
    agent: String,
    model: String,
    status: SessionStatus,
    title: String,
    requested_by_user_id: Option<UserId>,
    instructions: String,
    goal_id: Option<GoalId>,
    goal_role: Option<&'static str>,
    goal_task_number: Option<i32>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    resuming_computer: bool,
    cost_micros: i64,
    active_compute_ms: Option<i64>,
}

impl SessionResponse {
    fn from_parts(
        session: Session,
        extras: SessionExtras,
        usage: SessionUsage,
        resuming_computer: bool,
    ) -> Self {
        Self {
            id: session.id,
            org_id: session.org_id,
            project_id: session.project_id,
            created_by: session.created_by,
            computer_id: session.computer_id,
            agent: session.agent,
            model: session.model,
            status: session.status,
            title: session.title,
            requested_by_user_id: extras.requested_by,
            instructions: extras.instructions,
            goal_id: extras.goal_id,
            goal_role: extras.goal_role.map(|role| role.as_str()),
            goal_task_number: extras.goal_task_number,
            created_at: session.created_at,
            resuming_computer,
            cost_micros: usage.cost_micros,
            active_compute_ms: usage.active_compute_ms,
        }
    }
}

#[derive(Serialize)]
pub(super) struct SessionManifestResponse {
    session_id: SessionId,
    requested: serde_json::Value,
    #[serde(with = "time::serde::rfc3339")]
    requested_at: OffsetDateTime,
    resolved: Option<serde_json::Value>,
    #[serde(with = "time::serde::rfc3339::option")]
    resolved_at: Option<OffsetDateTime>,
    sha256: Option<String>,
}

#[derive(Deserialize, Default)]
pub(super) struct EventsQuery {
    after_seq: Option<u64>,
    limit: Option<u32>,
}

#[derive(Deserialize, Default)]
pub(super) struct StreamQuery {
    after_seq: Option<u64>,
}

#[derive(Deserialize, Default)]
pub(super) struct SessionListQuery {
    include_goals: Option<bool>,
}

#[derive(Serialize)]
pub(super) struct EventsResponse {
    events: Vec<sf_core::session::SessionEvent>,
    last_seq: u64,
}

#[derive(Deserialize)]
pub(super) struct CreateSessionRequest {
    model: Option<String>,
    minion: Option<String>,
    prompt: Option<String>,
    title: Option<String>,
    agent: Option<String>,
    resources: Option<SessionResourcesRequest>,
    #[serde(default)]
    end_when_idle: bool,
    max_cost_micros: Option<u64>,
    computer_id: Option<ComputerId>,
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionResourcesRequest {
    vcpus: Option<i64>,
    memory_mib: Option<i64>,
    disk_gib: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct PromptRequest {
    text: String,
}

#[derive(Serialize)]
pub(super) struct PromptResponse {
    run_id: RunId,
}

#[derive(Deserialize)]
pub(super) struct ApprovalRequest {
    allowed: bool,
}

#[derive(Serialize)]
pub(super) struct ApprovalResponse {
    id: ApprovalId,
    summary: String,
}

async fn resolve_project(
    state: &AppState,
    auth: &Auth,
    slug: &str,
) -> Result<sf_db::Project, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    state
        .tenancy
        .get_project_by_slug(org, slug)
        .await?
        .ok_or(ApiError::NotFound)
}

fn session_owned_by(session: &Session, extras: &SessionExtras, auth: &Auth) -> bool {
    if session.created_by == auth.0.principal {
        return true;
    }
    match auth.0.principal {
        Principal::User(user) => extras.requested_by == Some(user),
        Principal::ServiceAccount(_) => false,
    }
}

async fn load_goal_for_session(
    state: &AppState,
    session: &Session,
    extras: &SessionExtras,
) -> Result<Option<sf_db::GoalRecord>, ApiError> {
    let Some(goal_id) = extras.goal_id else {
        return Ok(None);
    };
    let goal = state
        .goal_store()
        .get(session.org_id, goal_id)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Some(goal))
}

async fn session_manageable(
    state: &AppState,
    auth: &Auth,
    session: &Session,
    extras: &SessionExtras,
) -> Result<bool, ApiError> {
    if let Some(goal) = load_goal_for_session(state, session, extras).await? {
        return Ok(super::goals::can_change_goal(&goal, auth));
    }
    Ok(session_owned_by(session, extras, auth))
}

async fn load_session(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(Session, SessionExtras), ApiError> {
    let id = raw_id
        .parse::<SessionId>()
        .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?;
    let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(session.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    let extras = state.sessions.extras(id).await?.unwrap_or_default();
    let goal = load_goal_for_session(state, &session, &extras).await?;
    if goal
        .as_ref()
        .is_some_and(|goal| !super::goals::can_view_goal(goal, auth))
    {
        return Err(ApiError::NotFound);
    }
    if auth
        .0
        .can(Permission::SessionsViewAll, Some(session.project_id))
    {
        return Ok((session, extras));
    }
    auth.require(Permission::SessionsViewOwn, Some(session.project_id))?;
    let owned = match &goal {
        Some(goal) => super::goals::can_change_goal(goal, auth),
        None => session_owned_by(&session, &extras, auth),
    };
    if owned {
        return Ok((session, extras));
    }
    Err(ApiError::NotFound)
}

/// Lists up to 100 sessions in the project, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
    query: Result<Query<SessionListQuery>, QueryRejection>,
) -> Result<Json<Vec<SessionResponse>>, ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let include_goals = query.include_goals.unwrap_or(false);
    let view_all = auth.0.can(Permission::SessionsViewAll, Some(project.id));
    if !view_all {
        auth.require(Permission::SessionsViewOwn, Some(project.id))?;
    }
    let sessions = state
        .sessions
        .list_for_project(project.id, LIST_LIMIT)
        .await?;
    let mut visible = Vec::new();
    for session in sessions {
        let extras = state.sessions.extras(session.id).await?.unwrap_or_default();
        if let Some(goal_id) = extras.goal_id {
            let Some(goal) = state.goal_store().get(session.org_id, goal_id).await? else {
                continue;
            };
            if !super::goals::can_view_goal(&goal, &auth) {
                continue;
            }
        }
        if !include_goals && extras.goal_id.is_some() {
            continue;
        }
        if !view_all && !session_owned_by(&session, &extras, &auth) {
            continue;
        }
        let resuming_computer = state.sessions.resuming_computer(session.id).await?;
        visible.push((session, extras, resuming_computer));
    }
    let ids: Vec<SessionId> = visible.iter().map(|(session, _, _)| session.id).collect();
    let usages = state.sessions.usage_for_sessions(&ids).await?;
    let responses = visible
        .into_iter()
        .map(|(session, extras, resuming_computer)| {
            let usage = usages.get(&session.id).copied().unwrap_or_default();
            SessionResponse::from_parts(session, extras, usage, resuming_computer)
        })
        .collect();
    Ok(Json(responses))
}

/// Returns one session visible to the caller.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<SessionResponse>, ApiError> {
    let (session, extras) = load_session(&state, &auth, &raw_id).await?;
    let resuming_computer = state.sessions.resuming_computer(session.id).await?;
    let usage = state.sessions.usage(session.id).await?.unwrap_or_default();
    Ok(Json(SessionResponse::from_parts(
        session,
        extras,
        usage,
        resuming_computer,
    )))
}

/// Returns the immutable manifest stored for a session.
pub(super) async fn manifest(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<SessionManifestResponse>, ApiError> {
    let (session, _extras) = load_session(&state, &auth, &raw_id).await?;
    let manifest = state
        .sessions
        .manifest(session.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(SessionManifestResponse {
        session_id: manifest.session_id,
        requested: manifest.requested,
        requested_at: manifest.requested_at,
        resolved: manifest.resolved,
        resolved_at: manifest.resolved_at,
        sha256: manifest.sha256.map(hex::encode),
    }))
}

/// Returns stored events for a session after `after_seq`.
pub(super) async fn events(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsResponse>, ApiError> {
    let (session, _extras) = load_session(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let after_seq = query.after_seq.unwrap_or(0);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EVENT_LIMIT)
        .min(MAX_EVENT_LIMIT);
    let events = state.events.read(session.id, after_seq, limit).await?;
    let last_seq = state.events.last_seq(session.id).await?;
    Ok(Json(EventsResponse { events, last_seq }))
}

/// Streams session events over Server-Sent Events.
pub(super) async fn events_stream(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<StreamQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let (session, _extras) = load_session(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let header_after_seq = match headers.get("last-event-id") {
        Some(value) => {
            let text = value
                .to_str()
                .map_err(|_| ApiError::BadRequest("invalid last-event-id".to_owned()))?;
            Some(
                text.parse::<u64>()
                    .map_err(|_| ApiError::BadRequest("invalid last-event-id".to_owned()))?,
            )
        }
        None => None,
    };
    let after_seq = header_after_seq.or(query.after_seq).unwrap_or(0);
    sse::stream_response(&state, session.id, after_seq).await
}

fn map_orchestrator_error(error: OrchestratorError) -> ApiError {
    match error {
        OrchestratorError::ModelNotAllowed => ApiError::Forbidden,
        OrchestratorError::NoPool => ApiError::Conflict("no pool available for org".to_owned()),
        OrchestratorError::NotFound => ApiError::NotFound,
        OrchestratorError::SessionEnded => ApiError::Conflict("session has ended".to_owned()),
        OrchestratorError::NotRunning => ApiError::Conflict("session is not running".to_owned()),
        OrchestratorError::Store(error) => ApiError::from(error),
        OrchestratorError::Hub(error) => ApiError::Conflict(error.to_string()),
        OrchestratorError::Command(message) => ApiError::Conflict(message),
        OrchestratorError::ComputerNotRunning => {
            ApiError::Conflict("computer is not running".to_owned())
        }
        OrchestratorError::NodeOffline => ApiError::Conflict("node_offline".to_owned()),
        OrchestratorError::ComputerBusy => ApiError::Conflict("computer_busy".to_owned()),
        OrchestratorError::ResumeTimeout => {
            ApiError::Conflict("timed out waiting for computer to resume".to_owned())
        }
    }
}

fn resolve_resources(
    resources: Option<SessionResourcesRequest>,
    minion: Option<&MinionComputer>,
) -> Result<Resources, ApiError> {
    let mut vcpus = 2_i64;
    let mut memory_mib = 2048_i64;
    let mut disk_gib = 10_i64;
    if let Some(defaults) = minion.and_then(|computer| computer.resources.as_ref()) {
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
    if let Some(resources) = resources {
        if let Some(value) = resources.vcpus {
            vcpus = value;
        }
        if let Some(value) = resources.memory_mib {
            memory_mib = value;
        }
        if let Some(value) = resources.disk_gib {
            disk_gib = value;
        }
    }
    if !(1..=64).contains(&vcpus) {
        return Err(ApiError::BadRequest(
            "vcpus must be between 1 and 64".to_owned(),
        ));
    }
    if !(128..=262_144).contains(&memory_mib) {
        return Err(ApiError::BadRequest(
            "memory_mib must be between 128 and 262144".to_owned(),
        ));
    }
    if !(1..=1024).contains(&disk_gib) {
        return Err(ApiError::BadRequest(
            "disk_gib must be between 1 and 1024".to_owned(),
        ));
    }
    let vcpus = u16::try_from(vcpus)
        .map_err(|_| ApiError::BadRequest("vcpus must be between 1 and 64".to_owned()))?;
    let memory_mib = u32::try_from(memory_mib)
        .map_err(|_| ApiError::BadRequest("memory_mib is out of range".to_owned()))?;
    let disk_gib = u32::try_from(disk_gib)
        .map_err(|_| ApiError::BadRequest("disk_gib is out of range".to_owned()))?;
    Ok(Resources {
        vcpus,
        memory_mib,
        disk_gib,
    })
}

fn default_title(prompt: Option<&str>) -> String {
    prompt
        .map(|prompt| prompt.chars().take(80).collect::<String>())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled session".to_owned())
}

/// Resolved session fields shared by normal and goal session creation.
#[derive(Debug, Clone)]
pub(super) struct PreparedSession {
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Who creates the session.
    pub created_by: Principal,
    /// Person who requested it when acting as a minion.
    pub requested_by: Option<UserId>,
    /// Standing instructions stored on the session.
    pub instructions: String,
    /// Boot source override for a new computer.
    pub boot: Option<BootSource>,
    /// Egress override for a new computer.
    pub egress: Option<EgressPolicy>,
    /// ACP agent to launch.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Human-readable title.
    pub title: String,
    /// Policy before any remaining goal spend cap.
    pub policy: Policy,
    /// Resources for the session's computer.
    pub resources: Resources,
}

/// Inputs for resolving session fields.
#[derive(Debug, Default)]
pub(super) struct PrepareSessionRequest {
    /// Requested model.
    pub model: Option<String>,
    /// Optional first prompt, used for the default title.
    pub prompt: Option<String>,
    /// Requested title.
    pub title: Option<String>,
    /// Requested ACP agent.
    pub agent: Option<String>,
    /// Requested computer resources.
    pub resources: Option<SessionResourcesRequest>,
    /// Extra instructions appended after the minion's.
    pub extra_instructions: Option<String>,
    /// Per-session spend cap.
    pub max_cost_micros: Option<u64>,
    /// Explicit boot source override.
    pub boot: Option<BootSource>,
}

fn append_instructions(base: &str, extra: Option<&str>) -> String {
    match extra.filter(|value| !value.is_empty()) {
        None => base.to_owned(),
        Some(extra) if base.is_empty() => extra.to_owned(),
        Some(extra) => format!("{base}\n\n{extra}"),
    }
}

/// Resolves the shared fields of a new session.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_session(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    project_id: ProjectId,
    minion: Option<&MinionRecord>,
    request: PrepareSessionRequest,
    denial_action: AuditAction,
    denial_target: &str,
) -> Result<PreparedSession, ApiError> {
    let can_edit_minion = match minion {
        Some(record) => Some(minions::can_edit_minion(state, auth, org, record).await?),
        None => None,
    };
    let raw_model = match request.model {
        Some(model) if !model.trim().is_empty() => {
            let normalized = models::normalize_model(&model);
            if let (Some(record), Some(can_edit)) = (minion, can_edit_minion)
                && record
                    .default_model
                    .as_deref()
                    .map(models::normalize_model)
                    .as_deref()
                    != Some(normalized.as_str())
                && !can_edit
            {
                minions::deny(state, auth, denial_action, denial_target, "model_override").await?;
                return Err(ApiError::Forbidden);
            }
            normalized
        }
        Some(_) => {
            return Err(ApiError::BadRequest("model must not be empty".to_owned()));
        }
        None => match minion.and_then(|record| record.default_model.clone()) {
            Some(model) => model,
            None if minion.is_some() => {
                return Err(ApiError::BadRequest("model is required".to_owned()));
            }
            None => {
                return Err(ApiError::BadRequest("model must not be empty".to_owned()));
            }
        },
    };
    let available = models::available_models(state, org)
        .await
        .map_err(ApiError::from)?;
    let model = models::validate_model(&raw_model, &available).map_err(ApiError::BadRequest)?;
    let minion_computer = minion.map(|record| &record.computer);
    let resources = resolve_resources(request.resources, minion_computer)?;
    let boot = match request.boot {
        Some(boot) => Some(boot),
        None => minion_computer
            .and_then(|computer| computer.image.clone())
            .map(|image| super::computers::validate_image(Some(image)))
            .transpose()?
            .map(|(reference, digest)| BootSource::Oci { reference, digest }),
    };
    let egress: Option<EgressPolicy> = minion_computer.and_then(|computer| computer.egress.clone());
    let agent = request.agent.unwrap_or_else(|| "opencode".to_owned());
    let title = request
        .title
        .unwrap_or_else(|| default_title(request.prompt.as_deref()));
    let base_instructions = minion.map_or("", |record| record.instructions.as_str());
    let instructions =
        append_instructions(base_instructions, request.extra_instructions.as_deref());
    let policy = Policy {
        min_isolation: Some(state.default_min_isolation),
        max_session_cost_micros: request.max_cost_micros,
        ..Policy::default()
    };
    if !policy.allows_model(&model) {
        crate::audit::record_denied(
            &state.audit,
            Some(org),
            AuditActor::from_principal(auth.0.principal),
            denial_action,
            denial_target,
            &auth.audit_context(None, None),
            "model_not_allowed",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    let (created_by, requested_by) = match minion {
        Some(record) => (
            Principal::ServiceAccount(record.service_account_id),
            match auth.0.principal {
                Principal::User(id) => Some(id),
                Principal::ServiceAccount(_) => None,
            },
        ),
        None => (auth.0.principal, None),
    };
    Ok(PreparedSession {
        org_id: org,
        project_id,
        created_by,
        requested_by,
        instructions,
        boot,
        egress,
        agent,
        model,
        title,
        policy,
        resources,
    })
}

async fn load_managed_session(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
    audited_action: Option<AuditAction>,
) -> Result<Session, ApiError> {
    let id = raw_id
        .parse::<SessionId>()
        .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?;
    let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(session.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    if !auth
        .0
        .can(Permission::SessionsCreate, Some(session.project_id))
    {
        if let Some(action) = audited_action {
            crate::audit::record_denied(
                &state.audit,
                Some(session.org_id),
                AuditActor::from_principal(auth.0.principal),
                action,
                &session.id.to_string(),
                &auth.audit_context(Some(session.id), session.computer_id),
                "sessions.create",
            )
            .await?;
        }
        return Err(ApiError::Forbidden);
    }
    let extras = state.sessions.extras(session.id).await?.unwrap_or_default();
    if !session_manageable(state, auth, &session, &extras).await?
        && !auth
            .0
            .can(Permission::SessionsManageAll, Some(session.project_id))
    {
        if let Some(action) = audited_action {
            crate::audit::record_denied(
                &state.audit,
                Some(session.org_id),
                AuditActor::from_principal(auth.0.principal),
                action,
                &session.id.to_string(),
                &auth.audit_context(Some(session.id), session.computer_id),
                "sessions.manage_all",
            )
            .await?;
        }
        return Err(ApiError::Forbidden);
    }
    Ok(session)
}

/// Creates a session in the project.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
    payload: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionResponse>), ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    if project.archived_at.is_some() {
        return Err(ApiError::Conflict("project is archived".to_owned()));
    }
    if !auth.0.can(Permission::SessionsCreate, Some(project.id)) {
        crate::audit::record_denied(
            &state.audit,
            auth.0.org,
            AuditActor::from_principal(auth.0.principal),
            AuditAction::SessionCreated,
            &project.id.to_string(),
            &auth.audit_context(None, None),
            "sessions.create",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let CreateSessionRequest {
        model,
        minion,
        prompt,
        title,
        agent,
        resources,
        end_when_idle,
        max_cost_micros,
        computer_id,
        cwd,
    } = request;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let minion_id = match minion.as_deref() {
        Some(raw) => Some(minions::parse_minion_id(raw)?),
        None => None,
    };
    let minion = match minion_id {
        Some(id) => Some(
            minions::authorize_use(
                &state,
                &auth,
                org,
                id,
                AuditAction::SessionCreated,
                &project.id.to_string(),
            )
            .await?,
        ),
        None => None,
    };
    let prepared = prepare_session(
        &state,
        &auth,
        org,
        project.id,
        minion.as_ref(),
        PrepareSessionRequest {
            model,
            prompt: prompt.clone(),
            title,
            agent,
            resources,
            extra_instructions: None,
            max_cost_micros,
            boot: None,
        },
        AuditAction::SessionCreated,
        &project.id.to_string(),
    )
    .await?;
    if let Some(computer_id) = computer_id {
        let computer = state
            .computers
            .get(computer_id)
            .await?
            .ok_or(ApiError::NotFound)?;
        if computer.org_id != org || computer.project_id != project.id {
            return Err(ApiError::NotFound);
        }
        if !auth.0.can(Permission::ComputersAttach, Some(project.id)) {
            crate::audit::record_denied(
                &state.audit,
                auth.0.org,
                AuditActor::from_principal(auth.0.principal),
                AuditAction::SessionCreated,
                &project.id.to_string(),
                &auth.audit_context(None, Some(computer_id)),
                "computers.attach",
            )
            .await?;
            return Err(ApiError::Forbidden);
        }
    }
    let session = state
        .orchestrator
        .create_audited(
            NewSessionRequest {
                org_id: prepared.org_id,
                project_id: prepared.project_id,
                created_by: prepared.created_by,
                requested_by: prepared.requested_by,
                instructions: prepared.instructions,
                boot: prepared.boot,
                egress: prepared.egress,
                agent: prepared.agent,
                model: prepared.model,
                title: prepared.title,
                policy: prepared.policy,
                resources: prepared.resources,
                prompt,
                end_when_idle,
                computer_id,
                cwd,
            },
            &auth.audit_context(None, None),
        )
        .await
        .map_err(map_orchestrator_error)?;
    let extras = state.sessions.extras(session.id).await?.unwrap_or_default();
    let resuming_computer = state.sessions.resuming_computer(session.id).await?;
    let usage = state.sessions.usage(session.id).await?.unwrap_or_default();
    Ok((
        StatusCode::CREATED,
        Json(SessionResponse::from_parts(
            session,
            extras,
            usage,
            resuming_computer,
        )),
    ))
}

/// Enqueues a prompt for a session.
pub(super) async fn prompt(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<PromptRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<PromptResponse>), ApiError> {
    let session = load_managed_session(&state, &auth, &raw_id, None).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.text.is_empty() {
        return Err(ApiError::BadRequest("text must not be empty".to_owned()));
    }
    let run_id = state
        .orchestrator
        .prompt(session.id, request.text)
        .await
        .map_err(map_orchestrator_error)?;
    Ok((StatusCode::ACCEPTED, Json(PromptResponse { run_id })))
}

/// Cancels the current run of a session.
pub(super) async fn cancel(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let session =
        load_managed_session(&state, &auth, &raw_id, Some(AuditAction::SessionCancelled)).await?;
    state
        .orchestrator
        .cancel_audited(
            session.id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(Some(session.id), session.computer_id),
        )
        .await
        .map_err(map_orchestrator_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists pending approvals for a session, oldest first.
pub(super) async fn list_approvals(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<Vec<ApprovalResponse>>, ApiError> {
    let (session, _extras) = load_session(&state, &auth, &raw_id).await?;
    let approvals = state
        .sessions
        .pending_approvals(session.id)
        .await?
        .into_iter()
        .map(|(id, summary)| ApprovalResponse { id, summary })
        .collect();
    Ok(Json(approvals))
}

/// Records an approval decision for a session.
pub(super) async fn decide_approval(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_approval_id)): Path<(String, String)>,
    payload: Result<Json<ApprovalRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let id = raw_id
        .parse::<SessionId>()
        .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?;
    let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(session.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    let approval_target = raw_approval_id.clone();
    let Principal::User(user_id) = auth.0.principal else {
        crate::audit::record_denied(
            &state.audit,
            Some(session.org_id),
            AuditActor::from_principal(auth.0.principal),
            AuditAction::ApprovalDecided,
            &approval_target,
            &auth.audit_context(Some(session.id), session.computer_id),
            "approvals.decide",
        )
        .await?;
        return Err(ApiError::Forbidden);
    };
    let extras = state.sessions.extras(session.id).await?.unwrap_or_default();
    if !auth
        .0
        .can(Permission::ApprovalsDecide, Some(session.project_id))
        && !session_manageable(&state, &auth, &session, &extras).await?
    {
        crate::audit::record_denied(
            &state.audit,
            Some(session.org_id),
            AuditActor::User(user_id),
            AuditAction::ApprovalDecided,
            &approval_target,
            &auth.audit_context(Some(session.id), session.computer_id),
            "approvals.decide",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    let approval_id = raw_approval_id
        .parse::<ApprovalId>()
        .map_err(|_| ApiError::BadRequest("invalid approval id".to_owned()))?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    state
        .orchestrator
        .respond_approval_audited(
            session.id,
            approval_id,
            request.allowed,
            user_id,
            &auth.audit_context(Some(session.id), session.computer_id),
        )
        .await
        .map_err(map_orchestrator_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use serde_json::json;
    use sf_core::{
        authz::{Permission, Principal},
        compute::{ComputerState, Resources},
        ids::{ApprovalId, ComputerId, ProjectId, ServiceAccountId, SessionId},
        session::{EventBody, NewSessionEvent, SessionStatus},
    };
    use sf_db::{
        ApiKeys, Computers, ModelPriceRow, ProviderKind, insert_test_node, insert_test_pool,
    };
    use sf_proto::node::{Command, CommandOutcome, ControlMessage};
    use time::OffsetDateTime;

    use crate::{
        control::test_support::{create_computer as insert_computer, test_spec},
        http::test_support::{RouteEnv, send_json, test_env},
    };

    fn event(body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    async fn append_events(env: &RouteEnv, session: SessionId, count: usize) {
        let events = (0..count)
            .map(|index| {
                event(EventBody::MessageCompleted {
                    role: sf_core::session::Role::Assistant,
                    channel: sf_core::session::Channel::Text,
                    text: format!("message {index}"),
                })
            })
            .collect();
        env.state
            .events
            .append(session, events)
            .await
            .expect("appends events");
    }

    async fn set_created_at(env: &RouteEnv, id: SessionId, at: OffsetDateTime) {
        sqlx::query("UPDATE sessions SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
    }

    #[tokio::test]
    async fn list_and_get_sessions_omit_policy_and_are_newest_first() {
        let Some(env) = test_env().await else { return };
        let first = env
            .create_session(env.org, env.project, env.owner_user, "First")
            .await;
        let second = env
            .create_session(env.org, env.project, env.owner_user, "Second")
            .await;
        let _other_project = env
            .create_session(
                env.other_org,
                env.other_project,
                env.other_user,
                "Elsewhere",
            )
            .await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&env, first.id, base).await;
        set_created_at(&env, second.id, base + time::Duration::seconds(10)).await;
        let computer = computer_in_project(&env, env.project).await;
        sqlx::query("UPDATE computers SET created_at = $2 WHERE id = $1")
            .bind(computer.as_uuid())
            .bind(base)
            .execute(env.db.pool())
            .await
            .expect("sets computer created_at");
        env.state
            .computers
            .set_state(computer, &ComputerState::Running)
            .await
            .expect("sets computer running");
        sqlx::query(
            "UPDATE computer_state_periods
             SET started_at = $1, ended_at = $2
             WHERE computer_id = $3",
        )
        .bind(base)
        .bind(base + time::Duration::seconds(10))
        .bind(computer.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("sets period window");
        assert!(
            env.state
                .sessions
                .attach_computer(first.id, computer)
                .await
                .expect("attaches computer")
        );
        sqlx::query("UPDATE sessions SET cost_micros = 4321 WHERE id = $1")
            .bind(first.id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("sets cost");

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["id"], second.id.to_string());
        assert_eq!(listed[1]["id"], first.id.to_string());
        assert!(listed[0].get("policy").is_none());
        assert_eq!(listed[0]["title"], "Second");
        assert_eq!(listed[0]["agent"], "opencode");
        assert_eq!(listed[0]["model"], "anthropic/claude");
        assert_eq!(listed[0]["status"], "starting");
        assert_eq!(listed[0]["org_id"], env.org.to_string());
        assert_eq!(listed[0]["project_id"], env.project.to_string());
        assert_eq!(listed[0]["cost_micros"], 0);
        assert!(listed[0]["active_compute_ms"].is_null());
        assert_eq!(
            listed[0]["created_by"],
            json!({"kind": "user", "id": env.owner_user.to_string()})
        );
        assert!(listed[0]["computer_id"].is_null());
        assert!(listed[0]["created_at"].is_string());
        assert_eq!(listed[1]["cost_micros"], 4321);
        assert_eq!(listed[1]["active_compute_ms"], 10_000);

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", first.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], first.id.to_string());
        assert_eq!(fetched["title"], "First");
        assert_eq!(fetched["cost_micros"], 4321);
        assert_eq!(fetched["active_compute_ms"], 10_000);
        assert!(fetched.get("policy").is_none());
    }

    #[tokio::test]
    async fn member_without_view_all_sees_only_own_sessions() {
        let Some(env) = test_env().await else { return };
        let own = env
            .create_session(env.org, env.project, env.member_user, "Mine")
            .await;
        let other = env
            .create_session(env.org, env.project, env.owner_user, "Theirs")
            .await;

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], own.id.to_string());

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", other.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", other.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", own.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], own.id.to_string());

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().expect("array").len(), 2);
    }

    #[tokio::test]
    async fn key_from_another_org_gets_not_found_for_session_and_project() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Private")
            .await;

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events/stream", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn events_endpoint_pages_with_after_seq_limit_and_last_seq() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Events")
            .await;
        append_events(&env, session.id, 5).await;

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events is array");
        assert_eq!(events.len(), 5);
        assert_eq!(events[0]["seq"], 1);
        assert_eq!(events[4]["seq"], 5);
        assert_eq!(events[0]["type"], "message.completed");
        assert_eq!(body["last_seq"], 5);

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=2&limit=2", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events is array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"], 3);
        assert_eq!(events[1]["seq"], 4);
        assert_eq!(body["last_seq"], 5);

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=0&limit=1001", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["events"].as_array().expect("array").len(), 5);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=abc", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    async fn create_pool(env: &RouteEnv) {
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
    }

    async fn seed_test_models(env: &RouteEnv) {
        if env
            .state
            .providers
            .list(env.org)
            .await
            .expect("lists providers")
            .iter()
            .any(|provider| provider.name == "test")
        {
            return;
        }
        let id = env
            .state
            .providers
            .create(
                Some(env.org),
                "test",
                ProviderKind::OpenAiCompatible,
                Some("http://example.test/v1"),
                "secret",
            )
            .await
            .expect("creates test provider");
        let price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        };
        env.state
            .providers
            .replace_provider_prices(
                id,
                ProviderKind::OpenAiCompatible,
                &[("model".to_owned(), price), ("other".to_owned(), price)],
            )
            .await
            .expect("stores test prices");
    }

    #[tokio::test]
    async fn create_session_applies_defaults_and_policy() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "prompt": "hello"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id: SessionId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        let computer_id: ComputerId = created["computer_id"]
            .as_str()
            .expect("computer id is string")
            .parse()
            .expect("computer id parses");
        assert_eq!(created["title"], "hello");
        assert_eq!(created["agent"], "opencode");
        assert_eq!(created["model"], "test/model");
        assert_eq!(created["status"], "starting");
        assert_eq!(created["cost_micros"], 0);
        assert_eq!(created["active_compute_ms"], 0);
        assert_eq!(created["project_id"], json!(env.project.to_string()));
        assert_eq!(
            created["created_by"],
            json!({"kind": "user", "id": env.owner_user.to_string()})
        );

        let session = env
            .state
            .sessions
            .get(id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(
            session.policy.min_isolation,
            Some(sf_core::compute::IsolationLevel::MicroVm)
        );
        assert_eq!(
            session.policy.min_isolation,
            Some(env.state.default_min_isolation)
        );
        assert_eq!(session.policy.max_session_cost_micros, None);

        let (status, capped) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "max_cost_micros": 250_000})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {capped}");
        let capped_id: SessionId = capped["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        let capped_session = env
            .state
            .sessions
            .get(capped_id)
            .await
            .expect("gets session")
            .expect("session exists");
        assert_eq!(capped_session.policy.max_session_cost_micros, Some(250_000));
        let computer = env
            .state
            .computers
            .get(computer_id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            computer.spec.resources,
            Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 10,
            }
        );
        assert_eq!(computer.spec.min_isolation, env.state.default_min_isolation);

        let (status, untitled) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {untitled}");
        assert_eq!(untitled["title"], "Untitled session");

        let long_prompt = "a".repeat(100);
        let (status, long_title) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "prompt": long_prompt})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {long_title}");
        assert_eq!(long_title["title"], "a".repeat(80));

        let (status, custom) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({
                "model": "test/model",
                "title": "Custom",
                "agent": "custom-agent",
                "resources": {"vcpus": 4, "memory_mib": 1024, "disk_gib": 5},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {custom}");
        assert_eq!(custom["title"], "Custom");
        assert_eq!(custom["agent"], "custom-agent");
        let custom_computer: ComputerId = custom["computer_id"]
            .as_str()
            .expect("computer id is string")
            .parse()
            .expect("computer id parses");
        let computer = env
            .state
            .computers
            .get(custom_computer)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            computer.spec.resources,
            Resources {
                vcpus: 4,
                memory_mib: 1024,
                disk_gib: 5,
            }
        );
    }

    async fn computer_in_project(env: &RouteEnv, project: ProjectId) -> ComputerId {
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        insert_computer(&env.db, pool, env.org, project, env.owner_user, test_spec())
            .await
            .id
    }

    #[tokio::test]
    async fn create_session_on_existing_computer_returns_refusal_codes() {
        let Some(env) = test_env().await else { return };
        seed_test_models(&env).await;
        let unknown = ComputerId::new();
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": unknown.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let other_project = env
            .state
            .tenancy
            .create_project(env.org, "other", "Other")
            .await
            .expect("creates other project")
            .id;
        let other_computer = computer_in_project(&env, other_project).await;
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({
                "model": "test/model",
                "computer_id": other_computer.to_string(),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let computer = computer_in_project(&env, env.project).await;
        let keys = ApiKeys::new(env.db.clone());
        let (_, create_only_key) = keys
            .create(
                env.org,
                Principal::User(env.member_user),
                "create-only",
                Some(vec![Permission::SessionsCreate]),
                None,
            )
            .await
            .expect("creates scoped key");
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&create_only_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        let node = insert_test_node(&env.db, pool).await;
        assert!(
            env.state
                .computers
                .assign_node(computer, node)
                .await
                .expect("assigns node")
        );
        env.state
            .computers
            .set_state(computer, &ComputerState::Running)
            .await
            .expect("sets running");
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body was {body}");
        assert_eq!(body["error"]["message"], "node_offline");

        let (_connection_id, _rx, _cancel) = env.state.hub.connect(node);
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert_eq!(created["computer_id"], computer.to_string());
        let first: SessionId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("id parses");

        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body was {body}");
        assert_eq!(body["error"]["message"], "computer_busy");

        env.state
            .sessions
            .set_status(first, SessionStatus::Completed)
            .await
            .expect("completes first session");
        let (status, second) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "computer_id": computer.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {second}");
        let count = Computers::new(env.db.clone())
            .list_for_project(env.project, 10)
            .await
            .expect("lists computers")
            .len();
        assert_eq!(count, 1, "no computer is created for an attached session");
    }

    #[tokio::test]
    async fn create_session_passes_end_when_idle_through() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "end_when_idle": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id: SessionId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        assert!(
            env.state
                .sessions
                .end_when_idle(id)
                .await
                .expect("reads end_when_idle")
        );

        let (status, defaulted) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {defaulted}");
        let defaulted_id: SessionId = defaulted["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        assert!(
            !env.state
                .sessions
                .end_when_idle(defaulted_id)
                .await
                .expect("reads end_when_idle")
        );
    }

    #[tokio::test]
    async fn session_routes_enforce_permissions_and_org_scope() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.viewer_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.other_org_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");

        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.member_key),
            Some(&json!({"text": "hi"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/cancel"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.other_org_key),
            Some(&json!({"text": "hi"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/cancel"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.owner_key),
            Some(&json!({"text": "hi"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            body["run_id"]
                .as_str()
                .expect("run id is string")
                .starts_with("run_")
        );
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/cancel"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, member_created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {member_created}");
        let member_session: SessionId = member_created["id"]
            .as_str()
            .expect("id is string")
            .parse()
            .expect("session id parses");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{member_session}/prompts"),
            Some(&env.member_key),
            Some(&json!({"text": "hello"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{member_session}/prompts"),
            Some(&env.owner_key),
            Some(&json!({"text": "hello"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.owner_key),
            Some(&json!({"text": ""})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        env.state
            .sessions
            .set_status(session_id, SessionStatus::Completed)
            .await
            .expect("completes session");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.owner_key),
            Some(&json!({"text": "hello"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn approval_route_rejects_service_accounts_and_unknown_approvals() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Approval")
            .await;
        let approval = ApprovalId::new();
        env.state
            .sessions
            .record_approval(session.id, approval, "push to main")
            .await
            .expect("records approval");

        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");
        let keys = ApiKeys::new(env.db.clone());
        let (_, bot_key) = keys
            .create(
                env.org,
                Principal::ServiceAccount(service_account),
                "bot",
                None,
                None,
            )
            .await
            .expect("creates bot key");

        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{}/approvals/{approval}", session.id),
            Some(&bot_key),
            Some(&json!({"allowed": true})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{}/approvals/{approval}", session.id),
            Some(&env.member_key),
            Some(&json!({"allowed": true})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{}/approvals/{approval}", session.id),
            Some(&env.other_org_key),
            Some(&json!({"allowed": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let unknown = ApprovalId::new();
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{}/approvals/{unknown}", session.id),
            Some(&env.owner_key),
            Some(&json!({"allowed": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        assert!(
            env.state
                .sessions
                .decide_approval(approval, true, env.owner_user)
                .await
                .expect("decides approval")
        );
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{}/approvals/{approval}", session.id),
            Some(&env.owner_key),
            Some(&json!({"allowed": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn session_api_reports_resuming_computer_while_prompt_waits_then_clears() {
        let Some(env) = test_env().await else { return };
        seed_test_models(&env).await;
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
        let node = insert_test_node(&env.db, pool).await;
        let computer = insert_computer(
            &env.db,
            pool,
            env.org,
            env.project,
            env.owner_user,
            test_spec(),
        )
        .await
        .id;
        assert!(
            env.state
                .computers
                .assign_node(computer, node)
                .await
                .expect("assigns node")
        );
        env.state
            .computers
            .set_state(computer, &ComputerState::Running)
            .await
            .expect("sets running");
        env.state
            .computers
            .set_state(computer, &ComputerState::Suspended)
            .await
            .expect("sets suspended");
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Waiting")
            .await;
        assert!(
            env.state
                .sessions
                .attach_computer(session.id, computer)
                .await
                .expect("attaches computer")
        );
        env.state
            .sessions
            .set_status(session.id, SessionStatus::Idle)
            .await
            .expect("sets idle");
        env.state
            .orchestrator
            .prompt(session.id, "hello")
            .await
            .expect("enqueues prompt");

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["resuming_computer"], true);

        let (connection_id, mut rx, cancel) = env.state.hub.connect(node);
        let orchestrator = Arc::clone(&env.state.orchestrator);
        let run = tokio::spawn(async move { orchestrator.run_once().await });
        loop {
            let outgoing = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("node message timeout")
                .expect("node connection open");
            match outgoing {
                crate::nodes::hub::LinkOutgoing::Message(ControlMessage::SetComputerSecrets {
                    ..
                }) => {}
                crate::nodes::hub::LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::StartComputer { .. },
                }) => {
                    env.state.hub.complete_command(
                        node,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                    env.state
                        .computers
                        .set_state(computer, &ComputerState::Running)
                        .await
                        .expect("sets running");
                }
                crate::nodes::hub::LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::AttachSession { .. },
                }) => {
                    env.state.hub.complete_command(
                        node,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                }
                crate::nodes::hub::LinkOutgoing::Message(ControlMessage::Command {
                    command_id,
                    command: Command::Prompt { .. },
                }) => {
                    env.state.hub.complete_command(
                        node,
                        connection_id,
                        command_id,
                        CommandOutcome::Ok,
                    );
                    break;
                }
                crate::nodes::hub::LinkOutgoing::Message(ControlMessage::Command {
                    command,
                    ..
                }) => panic!("unexpected command {command:?}"),
                _ => panic!("unexpected outgoing message"),
            }
        }
        run.await
            .expect("prompt run joins")
            .expect("processes prompt job");
        cancel.cancel();

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["resuming_computer"], false);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed[0]["resuming_computer"], false);
    }

    #[tokio::test]
    async fn manifest_route_returns_both_halves_with_session_authorization() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Manifest")
            .await;
        env.state
            .sessions
            .resolve_manifest(
                session.id,
                json!({
                    "node_id": "nod_manifest",
                    "kernel_sha256": "abc",
                }),
            )
            .await
            .expect("resolves manifest");
        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/manifest", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
        assert_eq!(body["session_id"], session.id.to_string());
        assert_eq!(body["requested"]["model"], "anthropic/claude");
        assert_eq!(body["resolved"]["node_id"], "nod_manifest");
        assert!(body["resolved_at"].is_string());
        assert!(
            body["sha256"]
                .as_str()
                .is_some_and(|value| value.len() == 64)
        );
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/manifest", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/manifest", session.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_approvals_returns_only_pending_and_enforces_permissions() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Approvals")
            .await;
        let first = ApprovalId::new();
        let second = ApprovalId::new();
        env.state
            .sessions
            .record_approval(session.id, first, "push to main")
            .await
            .expect("records first approval");
        env.state
            .sessions
            .record_approval(session.id, second, "write to production")
            .await
            .expect("records second approval");
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        sqlx::query("UPDATE approvals SET created_at = $2 WHERE id = $1")
            .bind(first.as_uuid())
            .bind(base)
            .execute(env.db.pool())
            .await
            .expect("sets first created_at");
        sqlx::query("UPDATE approvals SET created_at = $2 WHERE id = $1")
            .bind(second.as_uuid())
            .bind(base + time::Duration::seconds(10))
            .execute(env.db.pool())
            .await
            .expect("sets second created_at");
        assert!(
            env.state
                .sessions
                .decide_approval(first, true, env.owner_user)
                .await
                .expect("decides first approval")
        );

        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/approvals", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed,
            json!([{"id": second.to_string(), "summary": "write to production"}])
        );

        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/approvals", session.id),
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed,
            json!([{"id": second.to_string(), "summary": "write to production"}])
        );

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/approvals", session.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/approvals", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        assert!(
            env.state
                .sessions
                .decide_approval(second, false, env.owner_user)
                .await
                .expect("decides second approval")
        );
        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/approvals", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, json!([]));
    }
}
