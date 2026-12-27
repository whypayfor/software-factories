//! Goal board HTTP handlers.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use sf_core::{
    authz::{Permission, Principal},
    ids::{ComputerId, GoalId, GoalTaskId, OrgId, ProjectId, PullRequestId, SessionId, UserId},
    protected_paths::FileChange,
    session::SessionStatus,
};
use sf_db::{
    AuditAction, AuditActor, GithubEventKind, GithubTrigger, GoalAgentRecord, GoalError,
    GoalPullRequestRecord, GoalPullRequestStore, GoalRecord, GoalRole, GoalRunId, GoalRunRecord,
    GoalScheduleRecord, GoalScheduleRunRecord, GoalScheduleStore, GoalStatus, GoalTaskRecord,
    GoalVisibility, MinionId, MinionRecord, NewGoal, NewGoalSchedule, NewGoalTask, Placement,
    ScheduleCreatedVia, ScheduleId, TaskStatus, UpdateGoal, UpdateGoalSchedule, UpdateGoalTask,
    WakeupKind, goal_schedules::DEFAULT_GOAL_RUN_PAGE, validate_github_trigger,
};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError, minions};
use crate::goals::{
    GoalRunIdentity, GoalStartRequest, ScheduleRunner, actor_display_name, cancel_turn, models,
    post_message, start_goal_agent,
};

impl From<GoalError> for ApiError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::NotFound,
            GoalError::Conflict(message) => Self::Conflict(message),
            GoalError::BadRequest(message) => Self::BadRequest(message),
            GoalError::Store(error) => Self::from(error),
        }
    }
}

#[derive(Serialize)]
pub(super) struct TaskCountsResponse {
    todo: i64,
    in_progress: i64,
    blocked: i64,
    in_review: i64,
    done: i64,
    cancelled: i64,
}

#[derive(Serialize)]
pub(super) struct GoalCountsResponse {
    tasks: TaskCountsResponse,
    agents_running: i64,
    cost_micros: i64,
    active_compute_ms: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct MemberResponse {
    user: UserId,
    display_name: String,
    email: String,
    added_by: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    added_at: OffsetDateTime,
}

#[derive(Serialize)]
pub(super) struct CurrentRunResponse {
    number: i32,
    title: String,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    cost_micros: i64,
    active_compute_ms: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct GoalResponse {
    id: GoalId,
    org_id: OrgId,
    project_id: ProjectId,
    name: String,
    visibility: &'static str,
    minion_id: Option<String>,
    status: &'static str,
    image: Option<String>,
    orchestrator_model: Option<String>,
    default_placement: &'static str,
    max_agents: i32,
    max_cost_micros: Option<i64>,
    max_run_cost_micros: Option<i64>,
    shared_computer_id: Option<ComputerId>,
    next_task_number: i32,
    created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    closed_at: Option<OffsetDateTime>,
    members: Vec<MemberResponse>,
    counts: GoalCountsResponse,
    current_run: Option<CurrentRunResponse>,
    run_count: i64,
    #[serde(with = "time::serde::rfc3339::option")]
    next_run_at: Option<OffsetDateTime>,
}

impl GoalResponse {
    fn from_record(record: GoalRecord) -> Self {
        Self {
            id: record.id,
            org_id: record.org_id,
            project_id: record.project_id,
            name: record.name,
            visibility: record.visibility.as_str(),
            minion_id: record.minion_id.map(|id| id.to_string()),
            status: record.status.as_str(),
            image: record.image,
            orchestrator_model: record.orchestrator_model,
            default_placement: record.default_placement.as_str(),
            max_agents: record.max_agents,
            max_cost_micros: record.max_cost_micros,
            max_run_cost_micros: record.max_run_cost_micros,
            shared_computer_id: record.shared_computer_id,
            next_task_number: record.next_task_number,
            created_by: record.created_by,
            created_at: record.created_at,
            updated_at: record.updated_at,
            closed_at: record.closed_at,
            members: record
                .members
                .into_iter()
                .map(|member| MemberResponse {
                    user: member.user,
                    display_name: member.display_name,
                    email: member.email,
                    added_by: member.added_by,
                    added_at: member.added_at,
                })
                .collect(),
            counts: GoalCountsResponse {
                tasks: TaskCountsResponse {
                    todo: record.counts.tasks.todo,
                    in_progress: record.counts.tasks.in_progress,
                    blocked: record.counts.tasks.blocked,
                    in_review: record.counts.tasks.in_review,
                    done: record.counts.tasks.done,
                    cancelled: record.counts.tasks.cancelled,
                },
                agents_running: record.counts.agents_running,
                cost_micros: record.counts.cost_micros,
                active_compute_ms: record.counts.active_compute_ms,
            },
            current_run: record.current_run.map(|run| CurrentRunResponse {
                number: run.number,
                title: run.title,
                started_at: run.started_at,
                cost_micros: run.cost_micros,
                active_compute_ms: run.active_compute_ms,
            }),
            run_count: record.run_count,
            next_run_at: record.next_run_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct GoalsResponse {
    goals: Vec<GoalResponse>,
}

#[derive(Serialize)]
pub(super) struct MembersResponse {
    members: Vec<MemberResponse>,
}

#[derive(Serialize)]
pub(super) struct TaskAgentResponse {
    session_id: SessionId,
    status: SessionStatus,
}

#[derive(Serialize)]
pub(super) struct TaskPullRequestResponse {
    id: PullRequestId,
    repository: String,
    number: Option<i32>,
    title: String,
    state: &'static str,
    url: String,
}

#[derive(Serialize)]
pub(super) struct TaskResponse {
    id: GoalTaskId,
    goal_id: GoalId,
    number: i32,
    title: String,
    description: String,
    status: &'static str,
    position: f64,
    result: String,
    session_id: Option<SessionId>,
    created_by_user_id: Option<UserId>,
    created_by_session_id: Option<SessionId>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    depends_on: Vec<i32>,
    agent: Option<TaskAgentResponse>,
    pull_request: Option<TaskPullRequestResponse>,
    run_number: Option<i32>,
}

impl TaskResponse {
    fn from_record(record: GoalTaskRecord) -> Self {
        Self {
            id: record.id,
            goal_id: record.goal_id,
            number: record.number,
            title: record.title,
            description: record.description,
            status: record.status.as_str(),
            position: record.position,
            result: record.result,
            session_id: record.session_id,
            created_by_user_id: record.created_by_user_id,
            created_by_session_id: record.created_by_session_id,
            created_at: record.created_at,
            updated_at: record.updated_at,
            depends_on: record.depends_on,
            agent: record.agent.map(|agent| TaskAgentResponse {
                session_id: agent.session_id,
                status: agent.status,
            }),
            pull_request: record.pull_request.map(|pull| TaskPullRequestResponse {
                id: pull.id,
                repository: pull.repository,
                number: pull.number,
                title: pull.title,
                state: pull.state.as_str(),
                url: pull.url,
            }),
            run_number: record.run_number,
        }
    }
}

#[derive(Serialize)]
pub(super) struct TasksResponse {
    tasks: Vec<TaskResponse>,
}

#[derive(Serialize)]
pub(super) struct AgentResponse {
    id: SessionId,
    goal_id: GoalId,
    role: &'static str,
    title: String,
    status: SessionStatus,
    model: String,
    task_number: Option<i32>,
    computer_id: Option<ComputerId>,
    placement: &'static str,
    cost_micros: i64,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
}

impl AgentResponse {
    fn from_record(goal_id: GoalId, record: GoalAgentRecord) -> Self {
        Self {
            id: record.id,
            goal_id,
            role: record.role.as_str(),
            title: record.title,
            status: record.status,
            model: record.model,
            task_number: record.task_number,
            computer_id: record.computer_id,
            placement: record.placement.as_str(),
            cost_micros: record.cost_micros,
            created_at: record.created_at,
            ended_at: record.ended_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct AgentsResponse {
    agents: Vec<AgentResponse>,
}

#[derive(Deserialize)]
pub(super) struct CreateGoalRequest {
    name: String,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    minion: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    orchestrator_model: Option<String>,
    #[serde(default)]
    default_placement: Option<String>,
    #[serde(default)]
    max_agents: Option<i32>,
    #[serde(default)]
    max_cost_micros: Option<i64>,
    #[serde(default)]
    max_run_cost_micros: Option<i64>,
}

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Default)]
pub(super) struct UpdateGoalRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    default_placement: Option<String>,
    #[serde(default)]
    max_agents: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    max_cost_micros: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    max_run_cost_micros: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    image: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    orchestrator_model: Option<Option<String>>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    minion: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct AddMemberRequest {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CreateTaskRequest {
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    depends_on: Option<Vec<i32>>,
    #[serde(default)]
    after: Option<i32>,
}

#[derive(Deserialize)]
pub(super) struct UpdateTaskRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    depends_on: Option<Vec<i32>>,
    #[serde(default)]
    after: Option<i32>,
}

#[derive(Deserialize)]
pub(super) struct StartAgentRequest {
    #[serde(default)]
    task: Option<i32>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    placement: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct GoalMessageRequest {
    text: String,
}

#[derive(Serialize)]
pub(super) struct GoalMessageResponse {
    id: i64,
    kind: &'static str,
    author: Option<UserId>,
    author_name: String,
    text: String,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl GoalMessageResponse {
    fn from_record(record: sf_db::GoalMessageRecord) -> Self {
        let schedule_id = record.schedule_id.map(|id| id.to_string());
        let schedule_title = record.schedule_title;
        Self {
            id: record.id,
            kind: record.kind.as_str(),
            author: record.author,
            author_name: record.author_name,
            text: record.text,
            state: "pending",
            schedule_id,
            title: schedule_title.clone(),
            schedule_title,
            created_at: record.created_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct ThreadSessionResponse {
    id: SessionId,
    status: SessionStatus,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
}

#[derive(Serialize)]
pub(super) struct GoalThreadResponse {
    sessions: Vec<ThreadSessionResponse>,
    pending_messages: Vec<GoalMessageResponse>,
}

#[derive(Deserialize)]
pub(super) struct GithubTriggerRequest {
    repository: String,
    events: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct CreateScheduleRequest {
    title: String,
    #[serde(default)]
    cron: Option<String>,
    prompt: String,
    #[serde(default)]
    webhook: bool,
    #[serde(default)]
    github: Option<GithubTriggerRequest>,
}

#[derive(Deserialize, Default)]
pub(super) struct UpdateScheduleRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    cron: Option<Option<String>>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    webhook: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    github: Option<Option<GithubTriggerRequest>>,
}

#[derive(Serialize)]
pub(super) struct ScheduleRunResponse {
    id: i64,
    schedule_id: String,
    #[serde(with = "time::serde::rfc3339")]
    fired_at: OffsetDateTime,
    trigger: &'static str,
    outcome: &'static str,
    wakeup_id: Option<i64>,
    detail: Option<String>,
}

impl ScheduleRunResponse {
    fn from_record(record: GoalScheduleRunRecord) -> Self {
        Self {
            id: record.id,
            schedule_id: record.schedule_id.to_string(),
            fired_at: record.fired_at,
            trigger: record.trigger.as_str(),
            outcome: record.outcome.as_str(),
            wakeup_id: record.wakeup_id,
            detail: record.detail,
        }
    }
}

#[derive(Serialize)]
pub(super) struct GithubTriggerResponse {
    repository: String,
    events: Vec<&'static str>,
}

impl GithubTriggerResponse {
    fn from_trigger(trigger: &GithubTrigger) -> Self {
        Self {
            repository: trigger.repository.clone(),
            events: trigger.events.iter().map(|event| event.as_str()).collect(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct ScheduleResponse {
    id: String,
    goal_id: GoalId,
    title: String,
    prompt: String,
    cron: Option<String>,
    webhook_enabled: bool,
    github: Option<GithubTriggerResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    webhook_path: Option<String>,
    enabled: bool,
    disabled_reason: Option<&'static str>,
    created_by: UserId,
    created_via: &'static str,
    #[serde(with = "time::serde::rfc3339::option")]
    next_run_at: Option<OffsetDateTime>,
    consecutive_misses: i32,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    runs: Vec<ScheduleRunResponse>,
}

impl ScheduleResponse {
    fn from_record(record: GoalScheduleRecord, runs: Vec<GoalScheduleRunRecord>) -> Self {
        Self {
            id: record.id.to_string(),
            goal_id: record.goal_id,
            title: record.title,
            prompt: record.prompt,
            cron: record.cron,
            webhook_enabled: record.webhook_enabled,
            github: record
                .github
                .as_ref()
                .map(GithubTriggerResponse::from_trigger),
            webhook_path: None,
            enabled: record.enabled,
            disabled_reason: record.disabled_reason.map(|reason| reason.as_str()),
            created_by: record.created_by,
            created_via: record.created_via.as_str(),
            next_run_at: record.next_run_at,
            consecutive_misses: record.consecutive_misses,
            created_at: record.created_at,
            updated_at: record.updated_at,
            runs: runs
                .into_iter()
                .map(ScheduleRunResponse::from_record)
                .collect(),
        }
    }

    fn with_saved(
        saved: sf_db::goal_schedules::SavedGoalSchedule,
        runs: Vec<GoalScheduleRunRecord>,
    ) -> Self {
        let webhook_path = saved
            .webhook_token
            .map(|token| format!("/v1/hooks/{token}"));
        let mut response = Self::from_record(saved.schedule, runs);
        response.webhook_path = webhook_path;
        response
    }
}

#[derive(Serialize)]
pub(super) struct SchedulesResponse {
    schedules: Vec<ScheduleResponse>,
}

#[derive(Serialize)]
pub(super) struct GoalRunResponse {
    id: GoalRunId,
    number: i32,
    schedule_id: Option<String>,
    title: String,
    trigger: &'static str,
    status: &'static str,
    summary: String,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
    cost_micros: i64,
    active_compute_ms: Option<i64>,
    task_counts: TaskCountsResponse,
}

impl GoalRunResponse {
    fn from_record(record: &GoalRunRecord) -> Self {
        Self {
            id: record.id,
            number: record.number,
            schedule_id: record.schedule_id.map(|id| id.to_string()),
            title: record.title.clone(),
            trigger: record.trigger.as_str(),
            status: record.status.as_str(),
            summary: record.summary.clone(),
            started_at: record.started_at,
            ended_at: record.ended_at,
            cost_micros: record.cost_micros,
            active_compute_ms: record.active_compute_ms,
            task_counts: TaskCountsResponse {
                todo: record.task_counts.todo,
                in_progress: record.task_counts.in_progress,
                blocked: record.task_counts.blocked,
                in_review: record.task_counts.in_review,
                done: record.task_counts.done,
                cancelled: record.task_counts.cancelled,
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct GoalRunDetailResponse {
    #[serde(flatten)]
    run: GoalRunResponse,
    report: String,
    tasks: Vec<TaskResponse>,
}

#[derive(Serialize)]
pub(super) struct GoalRunsResponse {
    runs: Vec<GoalRunResponse>,
    next_before: Option<i32>,
}

#[derive(Deserialize, Default)]
pub(super) struct GoalRunsQuery {
    #[serde(default)]
    before: Option<i32>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Deserialize)]
pub(super) struct OpenPullRequestRequest {
    repository: String,
    head: String,
    #[serde(default)]
    base: Option<String>,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    task: Option<i32>,
}

#[derive(Serialize)]
pub(super) struct PullRequestResponse {
    id: PullRequestId,
    goal_id: GoalId,
    repository: String,
    number: Option<i32>,
    title: String,
    state: &'static str,
    draft: bool,
    checks: &'static str,
    review: &'static str,
    task: Option<i32>,
    task_id: Option<GoalTaskId>,
    session_id: Option<SessionId>,
    url: String,
    head: String,
    base: String,
    head_sha: String,
    protected_files: Vec<FileChange>,
    request_id: String,
    failure_reason: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    synced_at: OffsetDateTime,
}

impl PullRequestResponse {
    fn from_record(record: GoalPullRequestRecord) -> Self {
        Self {
            id: record.id,
            goal_id: record.goal_id,
            repository: record.repository,
            number: record.number,
            title: record.title,
            state: record.state.as_str(),
            draft: record.draft,
            checks: record.checks.as_str(),
            review: record.review.as_str(),
            task: record.task_number,
            task_id: record.task_id,
            session_id: record.session_id,
            url: record.url,
            head: record.head_ref,
            base: record.base_ref,
            head_sha: record.head_sha,
            protected_files: record.protected_files,
            request_id: record.request_id,
            failure_reason: record.failure_reason,
            created_at: record.created_at,
            synced_at: record.synced_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct PullRequestsResponse {
    pull_requests: Vec<PullRequestResponse>,
}

fn parse_visibility(raw: &str) -> Result<GoalVisibility, ApiError> {
    GoalVisibility::from_db(raw).map_err(|_| ApiError::BadRequest("invalid visibility".to_owned()))
}

fn parse_goal_status(raw: &str) -> Result<GoalStatus, ApiError> {
    GoalStatus::from_db(raw).map_err(|_| ApiError::BadRequest("invalid goal status".to_owned()))
}

fn parse_placement(raw: &str) -> Result<Placement, ApiError> {
    Placement::from_db(raw).map_err(|_| ApiError::BadRequest("invalid placement".to_owned()))
}

fn parse_task_status(raw: &str) -> Result<TaskStatus, ApiError> {
    TaskStatus::from_db(raw).map_err(|_| ApiError::BadRequest("invalid task status".to_owned()))
}

fn parse_github_trigger(request: GithubTriggerRequest) -> Result<GithubTrigger, ApiError> {
    let events = request
        .events
        .iter()
        .map(|raw| GithubEventKind::from_db(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            ApiError::BadRequest(
                "github events must be issue_opened, pull_request_opened or ci_failed".to_owned(),
            )
        })?;
    let trigger = GithubTrigger {
        repository: request.repository,
        events,
    };
    validate_github_trigger(&trigger).map_err(ApiError::from)
}

fn schedule_github_refusal(
    error: crate::github::events::ScheduleGithubError,
) -> Result<Response, ApiError> {
    match error {
        crate::github::events::ScheduleGithubError::Refused { reason, message } => Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": {"code": reason, "message": message}
            })),
        )
            .into_response()),
        crate::github::events::ScheduleGithubError::Github(message) => {
            Err(ApiError::Internal(Box::new(std::io::Error::other(message))))
        }
        crate::github::events::ScheduleGithubError::Store(error) => Err(ApiError::from(error)),
    }
}

fn canonical_image(image: String) -> Result<String, ApiError> {
    let (reference, digest) = super::computers::validate_image(Some(image))?;
    if digest.is_empty() {
        Ok(reference)
    } else {
        Ok(format!("{reference}@{digest}"))
    }
}

fn is_goal_member(goal: &GoalRecord, auth: &Auth) -> bool {
    matches!(auth.0.principal, Principal::User(user) if goal.members.iter().any(|member| member.user == user))
}

pub(super) fn can_view_goal(goal: &GoalRecord, auth: &Auth) -> bool {
    if auth
        .0
        .can(Permission::GoalsManageAll, Some(goal.project_id))
    {
        return true;
    }
    match goal.visibility {
        GoalVisibility::Private => {
            matches!(auth.0.principal, Principal::User(user) if user == goal.created_by)
        }
        GoalVisibility::Shared => {
            auth.0.can(Permission::GoalsViewAll, Some(goal.project_id))
                || is_goal_member(goal, auth)
        }
    }
}

pub(super) fn can_change_goal(goal: &GoalRecord, auth: &Auth) -> bool {
    auth.0
        .can(Permission::GoalsManageAll, Some(goal.project_id))
        || is_goal_member(goal, auth)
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

async fn load_goal(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(OrgId, GoalRecord), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let id = raw_id
        .parse::<GoalId>()
        .map_err(|_| ApiError::BadRequest("invalid goal id".to_owned()))?;
    let goal = state
        .goal_store()
        .get(org, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if !can_view_goal(&goal, auth) {
        return Err(ApiError::NotFound);
    }
    Ok((org, goal))
}

async fn resolve_minion_for_goal(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    raw: &str,
    target: &str,
) -> Result<MinionRecord, ApiError> {
    let id = match raw.parse::<MinionId>() {
        Ok(id) => id,
        Err(_) => state
            .minion_store()
            .list(org)
            .await?
            .into_iter()
            .find(|minion| minion.name.eq_ignore_ascii_case(raw.trim()))
            .map(|minion| minion.id)
            .ok_or(ApiError::NotFound)?,
    };
    minions::authorize_use(state, auth, org, id, AuditAction::GoalCreated, target).await
}

/// Lists goals the caller can see in the project, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
) -> Result<Json<GoalsResponse>, ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    let goals = state
        .goal_store()
        .list_for_project(project.id)
        .await?
        .into_iter()
        .filter(|goal| can_view_goal(goal, &auth))
        .map(GoalResponse::from_record)
        .collect();
    Ok(Json(GoalsResponse { goals }))
}

async fn validate_goal_orchestrator_model(
    state: &AppState,
    org: OrgId,
    model: String,
) -> Result<String, ApiError> {
    let available = models::available_models(state, org)
        .await
        .map_err(ApiError::from)?;
    models::validate_model(&model, &available).map_err(ApiError::BadRequest)
}

/// Creates a goal in the project.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
    payload: Result<Json<CreateGoalRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<GoalResponse>), ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    if project.archived_at.is_some() {
        return Err(ApiError::Conflict("project is archived".to_owned()));
    }
    auth.require_audited(
        &state,
        Permission::GoalsCreate,
        AuditAction::GoalCreated,
        &project.id.to_string(),
    )
    .await?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Principal::User(creator) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let visibility_raw = request
        .visibility
        .as_deref()
        .ok_or_else(|| ApiError::BadRequest("visibility is required".to_owned()))?;
    let visibility = parse_visibility(visibility_raw)?;
    let minion_id = match visibility {
        GoalVisibility::Private => {
            if request.minion.is_some() {
                return Err(ApiError::BadRequest(
                    "private goals must not name a minion".to_owned(),
                ));
            }
            None
        }
        GoalVisibility::Shared => {
            let raw = request
                .minion
                .as_deref()
                .ok_or_else(|| ApiError::BadRequest("shared goals require a minion".to_owned()))?;
            let minion =
                resolve_minion_for_goal(&state, &auth, org, raw, &project.id.to_string()).await?;
            Some(minion.id)
        }
    };
    let image = match request.image {
        Some(image) => Some(canonical_image(image)?),
        None => None,
    };
    let default_placement = match request.default_placement.as_deref() {
        Some(raw) => parse_placement(raw)?,
        None => Placement::Fresh,
    };
    let orchestrator_model = match request.orchestrator_model {
        Some(model) => Some(validate_goal_orchestrator_model(&state, org, model).await?),
        None => None,
    };
    let goal = state
        .goal_store()
        .create_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            creator,
            NewGoal {
                project_id: project.id,
                name: request.name,
                visibility,
                minion_id,
                image,
                orchestrator_model,
                default_placement,
                max_agents: request.max_agents.unwrap_or(5),
                max_cost_micros: request.max_cost_micros,
                max_run_cost_micros: request.max_run_cost_micros,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(GoalResponse::from_record(goal))))
}

/// Returns one goal with its members and counts.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<GoalResponse>, ApiError> {
    let (_org, goal) = load_goal(&state, &auth, &raw_id).await?;
    Ok(Json(GoalResponse::from_record(goal)))
}

/// Updates the given fields of one goal.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateGoalRequest>, JsonRejection>,
) -> Result<Json<GoalResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.visibility.is_some() {
        return Err(ApiError::BadRequest("visibility cannot change".to_owned()));
    }
    if request.minion.is_some() {
        return Err(ApiError::BadRequest("minion cannot change".to_owned()));
    }
    if request.name.is_none()
        && request.status.is_none()
        && request.default_placement.is_none()
        && request.max_agents.is_none()
        && request.max_cost_micros.is_none()
        && request.max_run_cost_micros.is_none()
        && request.image.is_none()
        && request.orchestrator_model.is_none()
    {
        return Err(ApiError::BadRequest(
            "at least one field is required".to_owned(),
        ));
    }
    let status = request
        .status
        .as_deref()
        .map(parse_goal_status)
        .transpose()?;
    let default_placement = request
        .default_placement
        .as_deref()
        .map(parse_placement)
        .transpose()?;
    let image = match request.image {
        Some(Some(image)) => Some(Some(canonical_image(image)?)),
        Some(None) => Some(None),
        None => None,
    };
    let orchestrator_model = match request.orchestrator_model {
        Some(Some(model)) => Some(Some(
            validate_goal_orchestrator_model(&state, org, model).await?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let actor = AuditActor::from_principal(auth.0.principal);
    let updated = state
        .goal_store()
        .update_audited(
            org,
            actor,
            goal.id,
            UpdateGoal {
                name: request.name,
                status,
                default_placement,
                max_agents: request.max_agents,
                max_cost_micros: request.max_cost_micros,
                max_run_cost_micros: request.max_run_cost_micros,
                image,
                orchestrator_model,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    let mut changes = Vec::new();
    if updated.status != goal.status {
        changes.push(format!(
            "changed the goal status to {}",
            updated.status.as_str()
        ));
    }
    if updated.max_agents != goal.max_agents {
        changes.push(format!(
            "changed max_agents from {} to {}",
            goal.max_agents, updated.max_agents
        ));
    }
    if updated.max_cost_micros != goal.max_cost_micros {
        changes.push(format!(
            "changed max_cost_micros from {:?} to {:?}",
            goal.max_cost_micros, updated.max_cost_micros
        ));
    }
    if updated.max_run_cost_micros != goal.max_run_cost_micros {
        changes.push(format!(
            "changed max_run_cost_micros from {:?} to {:?}",
            goal.max_run_cost_micros, updated.max_run_cost_micros
        ));
    }
    if !changes.is_empty() {
        let name = actor_display_name(&state, actor).await;
        let text = format!("{name} {}.", changes.join(" and "));
        state
            .goal_store()
            .enqueue_wakeup(goal.id, WakeupKind::GoalChanged, None, None, &text)
            .await?;
    }
    if matches!(updated.status, GoalStatus::Done | GoalStatus::Archived)
        && updated.status != goal.status
    {
        close_goal_sessions(
            &state,
            org,
            &updated,
            actor,
            &auth.audit_context(None, None),
        )
        .await?;
    }
    Ok(Json(GoalResponse::from_record(updated)))
}

async fn close_goal_sessions(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    actor: AuditActor,
    context: &sf_db::AuditContext,
) -> Result<(), ApiError> {
    let agents = state.goal_store().list_agents(org, goal.id).await?;
    for agent in agents
        .into_iter()
        .filter(|agent| !agent.status.is_terminal())
    {
        state
            .orchestrator
            .stop_goal_session_audited(agent.id, actor, context)
            .await
            .map_err(|error| match error {
                crate::control::OrchestratorError::Store(error) => ApiError::from(error),
                other => ApiError::Conflict(other.to_string()),
            })?;
    }
    state.goal_store().discard_goal_wakeups(goal.id).await?;
    Ok(())
}

/// Lists the members of a shared goal.
pub(super) async fn list_members(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<MembersResponse>, ApiError> {
    let (_org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if goal.visibility != GoalVisibility::Shared {
        return Err(ApiError::BadRequest(
            "members are only available on shared goals".to_owned(),
        ));
    }
    let members = goal
        .members
        .into_iter()
        .map(|member| MemberResponse {
            user: member.user,
            display_name: member.display_name,
            email: member.email,
            added_by: member.added_by,
            added_at: member.added_at,
        })
        .collect();
    Ok(Json(MembersResponse { members }))
}

/// Adds a member to a shared goal.
pub(super) async fn add_member(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<AddMemberRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MemberResponse>), ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    if goal.visibility != GoalVisibility::Shared {
        return Err(ApiError::BadRequest(
            "members are only available on shared goals".to_owned(),
        ));
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let user = if let Some(raw) = request.user.or(request.user_id) {
        match raw.parse::<UserId>() {
            Ok(user) => user,
            Err(_) if raw.contains('@') => state
                .tenancy
                .get_user_by_email(&raw)
                .await?
                .map(|user| user.id)
                .ok_or(ApiError::NotFound)?,
            Err(_) => {
                return Err(ApiError::BadRequest("invalid user id".to_owned()));
            }
        }
    } else if let Some(email) = request.email {
        state
            .tenancy
            .get_user_by_email(&email)
            .await?
            .map(|user| user.id)
            .ok_or(ApiError::NotFound)?
    } else {
        return Err(ApiError::BadRequest("user or email is required".to_owned()));
    };
    let added_by = match auth.0.principal {
        Principal::User(id) => Some(id),
        Principal::ServiceAccount(_) => None,
    };
    state
        .goal_store()
        .add_member_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            user,
            added_by,
            &auth.audit_context(None, None),
        )
        .await?;
    let updated = state
        .goal_store()
        .get(org, goal.id)
        .await?
        .ok_or(ApiError::NotFound)?;
    let member = updated
        .members
        .into_iter()
        .find(|member| member.user == user)
        .ok_or(ApiError::NotFound)?;
    Ok((
        StatusCode::CREATED,
        Json(MemberResponse {
            user: member.user,
            display_name: member.display_name,
            email: member.email,
            added_by: member.added_by,
            added_at: member.added_at,
        }),
    ))
}

/// Removes a member from a shared goal.
pub(super) async fn remove_member(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_user)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    if goal.visibility != GoalVisibility::Shared {
        return Err(ApiError::BadRequest(
            "members are only available on shared goals".to_owned(),
        ));
    }
    let user = raw_user
        .parse::<UserId>()
        .map_err(|_| ApiError::BadRequest("invalid user id".to_owned()))?;
    state
        .goal_store()
        .remove_member_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            user,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists the tasks of a goal ordered by position.
pub(super) async fn list_tasks(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<TasksResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let tasks = state
        .goal_store()
        .list_tasks(org, goal.id)
        .await?
        .into_iter()
        .map(TaskResponse::from_record)
        .collect();
    Ok(Json(TasksResponse { tasks }))
}

/// Creates a task on a goal board.
pub(super) async fn create_task(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<CreateTaskRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<TaskResponse>), ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let created_by_user_id = match auth.0.principal {
        Principal::User(id) => Some(id),
        Principal::ServiceAccount(_) => None,
    };
    let task = state
        .goal_store()
        .create_task_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            created_by_user_id,
            None,
            NewGoalTask {
                title: request.title,
                description: request.description.unwrap_or_default(),
                depends_on: request.depends_on.unwrap_or_default(),
                after: request.after,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(TaskResponse::from_record(task))))
}

/// Updates or reorders one task on a goal board.
pub(super) async fn update_task(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_number)): Path<(String, String)>,
    payload: Result<Json<UpdateTaskRequest>, JsonRejection>,
) -> Result<Json<TaskResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let number = raw_number
        .parse::<i32>()
        .map_err(|_| ApiError::BadRequest("invalid task number".to_owned()))?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let status = request
        .status
        .as_deref()
        .map(parse_task_status)
        .transpose()?;
    let status_requested = request.status.is_some();
    let mut changed_fields = Vec::new();
    if request.title.is_some() {
        changed_fields.push("title");
    }
    if request.description.is_some() {
        changed_fields.push("description");
    }
    if request.result.is_some() {
        changed_fields.push("result");
    }
    if request.depends_on.is_some() {
        changed_fields.push("depends_on");
    }
    if request.after.is_some() {
        changed_fields.push("position");
    }
    let actor = AuditActor::from_principal(auth.0.principal);
    let task = state
        .goal_store()
        .update_task_audited(
            org,
            actor,
            goal.id,
            number,
            UpdateGoalTask {
                title: request.title,
                description: request.description,
                status,
                result: request.result,
                depends_on: request.depends_on,
                after: request.after,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    if status_requested || !changed_fields.is_empty() {
        let name = actor_display_name(&state, actor).await;
        let text = if status_requested {
            format!(
                "{name} changed T-{} to {}.",
                task.number,
                task.status.as_str()
            )
        } else {
            format!(
                "{name} changed T-{} ({}).",
                task.number,
                changed_fields.join(", ")
            )
        };
        state
            .goal_store()
            .enqueue_wakeup(
                goal.id,
                WakeupKind::TaskChanged,
                task.session_id,
                Some(task.id),
                &text,
            )
            .await?;
    }
    Ok(Json(TaskResponse::from_record(task)))
}

/// Lists the sessions belonging to a goal.
pub(super) async fn list_agents(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<AgentsResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let agents = state
        .goal_store()
        .list_agents(org, goal.id)
        .await?
        .into_iter()
        .map(|record| AgentResponse::from_record(goal.id, record))
        .collect();
    Ok(Json(AgentsResponse { agents }))
}

/// Starts an agent session on a goal.
pub(super) async fn start_agent(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<StartAgentRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<AgentResponse>), ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let placement = request
        .placement
        .as_deref()
        .map(parse_placement)
        .transpose()?;
    let minion = match goal.minion_id {
        Some(id) => Some(
            state
                .minion_store()
                .get(org, id)
                .await?
                .ok_or(ApiError::NotFound)?,
        ),
        None => None,
    };
    let allow_model_override = match &minion {
        Some(record) => minions::can_edit_minion(&state, &auth, org, record).await?,
        None => true,
    };
    let identity = GoalRunIdentity {
        created_by: match &minion {
            Some(record) => Principal::ServiceAccount(record.service_account_id),
            None => auth.0.principal,
        },
        requested_by: match &minion {
            Some(_) => match auth.0.principal {
                Principal::User(id) => Some(id),
                Principal::ServiceAccount(_) => None,
            },
            None => None,
        },
    };
    let actor = AuditActor::from_principal(auth.0.principal);
    let fallback_model = match goal
        .orchestrator_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        Some(model) => Some(model.to_owned()),
        None => models::first_available_model(&state, org)
            .await
            .map_err(ApiError::from)?,
    };
    let started = start_goal_agent(
        &state,
        org,
        &goal,
        minion.as_ref(),
        GoalStartRequest {
            task: request.task,
            prompt: request.prompt,
            title: request.title,
            model: request.model,
            fallback_model,
            placement,
            instructions: request.instructions,
        },
        identity,
        allow_model_override,
        actor,
        &auth.audit_context(None, None),
    )
    .await
    .map_err(ApiError::from)?;
    let computer_id = Some(started.computer_id);
    let response = AgentResponse {
        id: started.session.id,
        goal_id: goal.id,
        role: GoalRole::Agent.as_str(),
        title: started.session.title,
        status: started.session.status,
        model: started.session.model,
        task_number: started.task_number,
        computer_id,
        placement: started.placement.as_str(),
        cost_micros: 0,
        created_at: started.session.created_at,
        ended_at: None,
    };
    Ok((StatusCode::CREATED, Json(response)))
}

/// Posts a message to the goal thread.
pub(super) async fn post_goal_message(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<GoalMessageRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<GoalMessageResponse>), ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let Principal::User(author) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let minion = match goal.minion_id {
        Some(id) => Some(
            state
                .minion_store()
                .get(org, id)
                .await?
                .ok_or(ApiError::NotFound)?,
        ),
        None => None,
    };
    let actor = AuditActor::from_principal(auth.0.principal);
    let posted = post_message(
        &state,
        org,
        &goal,
        minion.as_ref(),
        author,
        actor,
        &request.text,
        &auth.audit_context(None, None),
    )
    .await
    .map_err(ApiError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(GoalMessageResponse::from_record(posted.message)),
    ))
}

/// Returns the orchestrator sessions and pending messages of a goal thread.
pub(super) async fn get_thread(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<GoalThreadResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let sessions = state
        .goal_store()
        .list_thread_sessions(org, goal.id)
        .await?
        .into_iter()
        .map(|session| ThreadSessionResponse {
            id: session.id,
            status: session.status,
            started_at: session.started_at,
            ended_at: session.ended_at,
        })
        .collect();
    let pending_messages = state
        .goal_store()
        .list_pending_messages(org, goal.id)
        .await?
        .into_iter()
        .map(GoalMessageResponse::from_record)
        .collect();
    Ok(Json(GoalThreadResponse {
        sessions,
        pending_messages,
    }))
}

/// Cancels the orchestrator's current turn without ending its session.
pub(super) async fn cancel_thread(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let actor = AuditActor::from_principal(auth.0.principal);
    cancel_turn(&state, org, goal.id, actor, &auth.audit_context(None, None))
        .await
        .map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists schedules of a goal with their ten newest runs.
pub(super) async fn list_schedules(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<SchedulesResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let store = GoalScheduleStore::new(state.db.clone());
    let mut schedules = Vec::new();
    for schedule in store.list_for_goal(org, goal.id).await? {
        let runs = store.list_runs(schedule.id, 10).await?;
        schedules.push(ScheduleResponse::from_record(schedule, runs));
    }
    Ok(Json(SchedulesResponse { schedules }))
}

/// Creates a schedule on a goal.
pub(super) async fn create_schedule(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<CreateScheduleRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let Principal::User(created_by) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let github = match request.github {
        Some(github) => Some(parse_github_trigger(github)?),
        None => None,
    };
    if let Some(trigger) = &github
        && let Err(error) =
            crate::github::events::check_trigger_access(&state, org, &trigger.repository).await
    {
        return schedule_github_refusal(error);
    }
    let record = GoalScheduleStore::new(state.db.clone())
        .create_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            created_by,
            ScheduleCreatedVia::Person,
            NewGoalSchedule {
                title: request.title,
                cron: request.cron,
                prompt: request.prompt,
                webhook: request.webhook,
                github,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(ScheduleResponse::with_saved(record, Vec::new())),
    )
        .into_response())
}

/// Updates one schedule on a goal.
pub(super) async fn update_schedule(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_schedule)): Path<(String, String)>,
    payload: Result<Json<UpdateScheduleRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.title.is_none()
        && request.cron.is_none()
        && request.prompt.is_none()
        && request.enabled.is_none()
        && request.webhook.is_none()
        && request.github.is_none()
    {
        return Err(ApiError::BadRequest(
            "at least one field is required".to_owned(),
        ));
    }
    let schedule_id: ScheduleId = raw_schedule
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid schedule id".to_owned()))?;
    let github = match request.github {
        Some(Some(github)) => {
            let trigger = parse_github_trigger(github)?;
            if let Err(error) =
                crate::github::events::check_trigger_access(&state, org, &trigger.repository).await
            {
                return schedule_github_refusal(error);
            }
            Some(Some(trigger))
        }
        Some(None) => Some(None),
        None => None,
    };
    let store = GoalScheduleStore::new(state.db.clone());
    let saved = store
        .update_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            schedule_id,
            UpdateGoalSchedule {
                title: request.title,
                cron: request.cron,
                prompt: request.prompt,
                enabled: request.enabled,
                webhook: request.webhook,
                github,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    let runs = store.list_runs(saved.schedule.id, 10).await?;
    Ok(Json(ScheduleResponse::with_saved(saved, runs)).into_response())
}

/// Replaces a schedule's webhook token and returns the new URL path once.
pub(super) async fn rotate_schedule_webhook(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_schedule)): Path<(String, String)>,
) -> Result<Json<ScheduleResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let schedule_id: ScheduleId = raw_schedule
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid schedule id".to_owned()))?;
    let store = GoalScheduleStore::new(state.db.clone());
    let saved = store
        .rotate_webhook_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            schedule_id,
            &auth.audit_context(None, None),
        )
        .await?;
    let runs = store.list_runs(saved.schedule.id, 10).await?;
    Ok(Json(ScheduleResponse::with_saved(saved, runs)))
}

/// Deletes one schedule from a goal.
pub(super) async fn delete_schedule(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_schedule)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let schedule_id: ScheduleId = raw_schedule
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid schedule id".to_owned()))?;
    GoalScheduleStore::new(state.db.clone())
        .delete_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            goal.id,
            schedule_id,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Runs one schedule immediately and returns its recorded run.
pub(super) async fn run_schedule(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_schedule)): Path<(String, String)>,
) -> Result<(StatusCode, Json<ScheduleRunResponse>), ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let schedule_id: ScheduleId = raw_schedule
        .parse()
        .map_err(|_| ApiError::BadRequest("invalid schedule id".to_owned()))?;
    let run = ScheduleRunner::new(state.clone())
        .run_now(org, goal.id, schedule_id)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(ScheduleRunResponse::from_record(run)),
    ))
}

/// Lists runs of a goal newest first.
pub(super) async fn list_goal_runs(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<GoalRunsQuery>, QueryRejection>,
) -> Result<Json<GoalRunsResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let limit = match query.limit {
        None => DEFAULT_GOAL_RUN_PAGE,
        Some(0) | Some(101..) => {
            return Err(ApiError::BadRequest(
                "limit must be between 1 and 100".to_owned(),
            ));
        }
        Some(limit) => i64::from(limit),
    };
    let page = GoalScheduleStore::new(state.db.clone())
        .list_goal_runs(org, goal.id, query.before, limit)
        .await?;
    Ok(Json(GoalRunsResponse {
        runs: page.runs.iter().map(GoalRunResponse::from_record).collect(),
        next_before: page.next_before,
    }))
}

/// Returns one run of a goal with its report and tasks.
pub(super) async fn get_goal_run(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_number)): Path<(String, String)>,
) -> Result<Json<GoalRunDetailResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let number = raw_number
        .parse::<i32>()
        .map_err(|_| ApiError::BadRequest("invalid run number".to_owned()))?;
    let run = GoalScheduleStore::new(state.db.clone())
        .get_goal_run(org, goal.id, number)
        .await?
        .ok_or(ApiError::NotFound)?;
    let tasks = state
        .goal_store()
        .list_tasks(org, goal.id)
        .await?
        .into_iter()
        .filter(|task| task.run_number == Some(run.number))
        .map(TaskResponse::from_record)
        .collect();
    Ok(Json(GoalRunDetailResponse {
        run: GoalRunResponse::from_record(&run),
        report: run.report.clone(),
        tasks,
    }))
}

/// Lists the pull requests tracked on a goal board.
pub(super) async fn list_pull_requests(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<PullRequestsResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    let pull_requests = GoalPullRequestStore::new(state.db.clone())
        .list_for_goal(org, goal.id)
        .await?
        .into_iter()
        .map(PullRequestResponse::from_record)
        .collect();
    Ok(Json(PullRequestsResponse { pull_requests }))
}

fn pull_request_refusal(reason: &str, message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": {"code": reason, "message": message}
        })),
    )
        .into_response()
}

/// Opens a pull request for a goal as a person.
pub(super) async fn open_pull_request(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<OpenPullRequestRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let result = crate::github::pull_requests::open_pull_request(
        &state,
        org,
        &goal,
        crate::github::pull_requests::OpenPullRequestInput {
            repository: request.repository,
            head: request.head,
            base: request.base,
            title: request.title,
            body: request.body,
            draft: request.draft.unwrap_or(false),
            task: request.task,
        },
        auth.0.principal,
        None,
        AuditActor::from_principal(auth.0.principal),
        &auth.audit_context(None, None),
        false,
    )
    .await;
    match result {
        Ok(result) => Ok((
            StatusCode::CREATED,
            Json(PullRequestResponse::from_record(result.record)),
        )
            .into_response()),
        Err(crate::github::pull_requests::OpenPullRequestError::Refused { reason, message }) => {
            Ok(pull_request_refusal(reason, &message))
        }
        Err(crate::github::pull_requests::OpenPullRequestError::GithubRefused {
            message, ..
        }) => Ok(pull_request_refusal("github_refused", &message)),
        Err(crate::github::pull_requests::OpenPullRequestError::BadRequest(message)) => {
            Err(ApiError::BadRequest(message))
        }
        Err(crate::github::pull_requests::OpenPullRequestError::Conflict(message)) => {
            Err(ApiError::Conflict(message))
        }
        Err(crate::github::pull_requests::OpenPullRequestError::Github(message)) => {
            Err(ApiError::Internal(Box::new(std::io::Error::other(message))))
        }
        Err(crate::github::pull_requests::OpenPullRequestError::ProtectedPaths(message)) => {
            Err(ApiError::Conflict(message))
        }
        Err(crate::github::pull_requests::OpenPullRequestError::Store(error)) => {
            Err(ApiError::from(error))
        }
    }
}

/// Polls one tracked pull request against GitHub now.
pub(super) async fn refresh_pull_request(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_id, raw_pr)): Path<(String, String)>,
) -> Result<Json<PullRequestResponse>, ApiError> {
    let (org, goal) = load_goal(&state, &auth, &raw_id).await?;
    if !can_change_goal(&goal, &auth) {
        return Err(ApiError::Forbidden);
    }
    let id = raw_pr
        .parse::<PullRequestId>()
        .map_err(|_| ApiError::BadRequest("invalid pull request id".to_owned()))?;
    let poller = crate::github::pull_requests::PullRequestPoller::new(
        state.github_store(),
        GoalPullRequestStore::new(state.db.clone()),
        state.audit.clone(),
    );
    let record = poller
        .refresh_one(org, goal.id, id)
        .await
        .map_err(|error| match error {
            crate::github::pull_requests::PullRequestSyncError::NotFound => ApiError::NotFound,
            crate::github::pull_requests::PullRequestSyncError::Conflict(message) => {
                ApiError::Conflict(message)
            }
            crate::github::pull_requests::PullRequestSyncError::Github(message) => {
                ApiError::Conflict(message)
            }
            crate::github::pull_requests::PullRequestSyncError::Store(error) => {
                ApiError::from(error)
            }
        })?;
    Ok(Json(PullRequestResponse::from_record(record)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::{
        compute::ComputerState,
        ids::{ComputerId, GoalId, SessionId},
        session::SessionStatus,
    };
    use sf_db::{
        Computers, GoalRunId, MinionId, ModelPriceRow, ProviderKind, Sessions, insert_test_pool,
    };
    use time::OffsetDateTime;

    use crate::{
        control::test_support::{create_computer as insert_computer, test_spec},
        http::test_support::{RouteEnv, request, send_json, test_env},
    };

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

    async fn create_goal(env: &RouteEnv, token: &str, body: Value) -> GoalId {
        seed_test_models(env).await;
        let (status, goal) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(token),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {goal}");
        goal["id"]
            .as_str()
            .expect("goal id")
            .parse()
            .expect("goal id parses")
    }

    async fn create_task(env: &RouteEnv, token: &str, goal: GoalId, body: Value) -> Value {
        let (status, task) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/tasks"),
            Some(token),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {task}");
        task
    }

    async fn default_minion(env: &RouteEnv) -> MinionId {
        let (status, listed) =
            send_json(&env.state, "GET", "/v1/minions", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        listed["minions"]
            .as_array()
            .expect("minions array")
            .iter()
            .find(|minion| minion["is_default"] == true)
            .expect("default minion")["id"]
            .as_str()
            .expect("minion id")
            .parse()
            .expect("minion id parses")
    }

    async fn create_minion(
        env: &RouteEnv,
        body: Value,
    ) -> (MinionId, sf_core::ids::ServiceAccountId) {
        seed_test_models(env).await;
        let (status, minion) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {minion}");
        (
            minion["id"]
                .as_str()
                .expect("minion id")
                .parse()
                .expect("minion id parses"),
            minion["service_account_id"]
                .as_str()
                .expect("service account id")
                .parse()
                .expect("service account id parses"),
        )
    }

    async fn add_member(env: &RouteEnv, goal: GoalId, user: sf_core::ids::UserId) -> StatusCode {
        send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/members"),
            Some(&env.owner_key),
            Some(&json!({"user": user.to_string()})),
        )
        .await
        .0
    }

    #[tokio::test]
    async fn private_goal_is_invisible_to_other_members_and_viewers() {
        let Some(env) = test_env().await else { return };
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Secret", "visibility": "private"}),
        )
        .await;
        for token in [&env.member_key, &env.viewer_key] {
            let (status, _) = send_json(
                &env.state,
                "GET",
                &format!("/v1/goals/{goal}"),
                Some(token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            let (status, _) = send_json(
                &env.state,
                "PATCH",
                &format!("/v1/goals/{goal}"),
                Some(token),
                Some(&json!({"name": "Hacked"})),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/goals",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed["goals"].as_array().expect("array").is_empty());
        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {fetched}");
        assert_eq!(fetched["visibility"], "private");
        assert_eq!(fetched["members"].as_array().expect("members").len(), 1);
        assert_eq!(fetched["members"][0]["user"], env.owner_user.to_string());
        assert_eq!(fetched["counts"]["agents_running"], 0);
        assert_eq!(fetched["counts"]["cost_micros"], 0);
        assert_eq!(fetched["counts"]["active_compute_ms"], 0);
    }

    #[tokio::test]
    async fn shared_goal_requires_minion_the_caller_may_use() {
        let Some(env) = test_env().await else { return };
        let (minion, _) = create_minion(&env, json!({"name": "private-minion"})).await;
        let (status, body) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.member_key),
            Some(&json!({
                "name": "Shared",
                "visibility": "shared",
                "minion": minion.to_string(),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");
        let denied: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'goal.created' AND detail->>'outcome' = 'denied'
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denial");
        assert_eq!(denied["reason"], "minion.access");

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.member_key),
            Some(&json!({
                "name": "Private with minion",
                "visibility": "private",
                "minion": minion.to_string(),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.member_key),
            Some(&json!({"name": "Shared without minion", "visibility": "shared"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let default = default_minion(&env).await;
        let goal = create_goal(
            &env,
            &env.member_key,
            json!({
                "name": "Shared default",
                "visibility": "shared",
                "minion": default.to_string(),
            }),
        )
        .await;
        let (status, shown) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {shown}");
        assert_eq!(shown["minion_id"], default.to_string());
    }

    #[tokio::test]
    async fn task_numbers_are_gapless_under_concurrent_creation_and_cycles_are_refused() {
        let Some(env) = test_env().await else { return };
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Tasks", "visibility": "private"}),
        )
        .await;
        let mut handles = Vec::new();
        for index in 0..10 {
            let state = env.state.clone();
            let token = env.owner_key.clone();
            let path = format!("/v1/goals/{goal}/tasks");
            let body = json!({"title": format!("Task {index}")});
            handles.push(tokio::spawn(async move {
                send_json(&state, "POST", &path, Some(&token), Some(&body)).await
            }));
        }
        let mut numbers = Vec::new();
        for handle in handles {
            let (status, task) = handle.await.expect("task joins");
            assert_eq!(status, StatusCode::CREATED, "response was {task}");
            numbers.push(task["number"].as_i64().expect("number") as i32);
        }
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=10).collect::<Vec<_>>());
        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/tasks"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let positions: Vec<f64> = listed["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .map(|task| task["position"].as_f64().expect("position"))
            .collect();
        let mut sorted = positions.clone();
        sorted.sort_by(f64::total_cmp);
        assert_eq!(positions, sorted);

        let cycle_goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Cycle", "visibility": "private"}),
        )
        .await;
        create_task(&env, &env.owner_key, cycle_goal, json!({"title": "One"})).await;
        create_task(
            &env,
            &env.owner_key,
            cycle_goal,
            json!({"title": "Two", "depends_on": [1]}),
        )
        .await;
        let (status, body) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{cycle_goal}/tasks/1"),
            Some(&env.owner_key),
            Some(&json!({"depends_on": [2]})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("cycle")
        );
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{cycle_goal}/tasks/2"),
            Some(&env.owner_key),
            Some(&json!({"depends_on": [2]})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, task) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{cycle_goal}/tasks"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(task["tasks"][1]["depends_on"], json!([1]));
    }

    #[tokio::test]
    async fn starting_agent_on_task_moves_it_to_in_progress_and_refuses_a_second_agent() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Agents", "visibility": "private"}),
        )
        .await;
        create_task(&env, &env.owner_key, goal, json!({"title": "Do it"})).await;
        let (status, agent) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "task": 1, "prompt": "do it"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {agent}");
        let session_id: SessionId = agent["id"]
            .as_str()
            .expect("agent id")
            .parse()
            .expect("agent id parses");
        assert_eq!(agent["task_number"], 1);
        assert_eq!(agent["role"], "agent");
        assert_eq!(agent["placement"], "fresh");
        let (status, tasks) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/tasks"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let task = &tasks["tasks"][0];
        assert_eq!(task["status"], "in_progress");
        assert_eq!(task["session_id"], session_id.to_string());
        assert_eq!(task["agent"]["session_id"], session_id.to_string());
        assert_eq!(task["agent"]["status"], "starting");
        let instructions: String =
            sqlx::query_scalar("SELECT instructions FROM sessions WHERE id = $1")
                .bind(session_id.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads instructions");
        assert!(
            instructions.contains("T-1 \"Do it\""),
            "instructions were {instructions}"
        );
        assert!(instructions.contains(crate::goals::start::AGENT_BRIEF));

        let (status, body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model", "task": 1})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {body}");

        let (status, session) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {session}");
        assert_eq!(session["goal_id"], goal.to_string());
        assert_eq!(session["goal_role"], "agent");
        assert_eq!(session["goal_task_number"], 1);

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !listed
                .as_array()
                .expect("sessions")
                .iter()
                .any(|entry| entry["id"] == session_id.to_string())
        );
        let (status, with_goals) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions?include_goals=true",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            with_goals
                .as_array()
                .expect("sessions")
                .iter()
                .any(|entry| entry["id"] == session_id.to_string())
        );
    }

    #[tokio::test]
    async fn agent_limits_refuse_with_reason_and_record_denial() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Limited", "visibility": "private", "max_agents": 1}),
        )
        .await;
        let (status, first) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {first}");
        let (status, refused) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {refused}");
        let message = refused["error"]["message"].as_str().expect("message");
        assert!(message.contains("max_agents"), "message was {message}");
        let denied: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = 'goal.agent_started' AND target = $1
               AND detail->>'outcome' = 'denied'
             ORDER BY id DESC LIMIT 1",
        )
        .bind(goal.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads denial");
        assert_eq!(denied["reason"], "max_agents limit reached");

        let cost_goal = create_goal(
            &env,
            &env.owner_key,
            json!({
                "name": "Costly",
                "visibility": "private",
                "max_cost_micros": 1000,
            }),
        )
        .await;
        let (status, cost_first) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{cost_goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {cost_first}");
        let first_id: SessionId = cost_first["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("parses");
        let first_row: (Option<i64>,) = sqlx::query_as(
            "SELECT (policy->>'max_session_cost_micros')::bigint
             FROM sessions WHERE id = $1",
        )
        .bind(first_id.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads policy");
        assert_eq!(first_row.0, Some(1000));
        sqlx::query("UPDATE sessions SET cost_micros = 400 WHERE id = $1")
            .bind(first_id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("sets cost");
        let (status, cost_second) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{cost_goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {cost_second}");
        let second_id: SessionId = cost_second["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("parses");
        let second_row: (Option<i64>,) = sqlx::query_as(
            "SELECT (policy->>'max_session_cost_micros')::bigint
             FROM sessions WHERE id = $1",
        )
        .bind(second_id.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads policy");
        assert_eq!(second_row.0, Some(600));
        sqlx::query("UPDATE sessions SET cost_micros = 600 WHERE id = $1")
            .bind(second_id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("sets cost");
        let (status, cost_refused) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{cost_goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {cost_refused}");
        let message = cost_refused["error"]["message"].as_str().expect("message");
        assert!(message.contains("max_cost_micros"), "message was {message}");

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{cost_goal}"),
            Some(&env.owner_key),
            Some(&json!({"status": "paused"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, paused) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{cost_goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {paused}");
        assert!(
            paused["error"]["message"]
                .as_str()
                .expect("message")
                .contains("not active")
        );
    }

    #[tokio::test]
    async fn concurrent_shared_starts_use_one_computer_and_shared_cwd() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let minion = default_minion(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({
                "name": "Shared agents",
                "visibility": "shared",
                "minion": minion.to_string(),
            }),
        )
        .await;
        let mut handles = Vec::new();
        for _ in 0..2 {
            let state = env.state.clone();
            let token = env.owner_key.clone();
            let path = format!("/v1/goals/{goal}/agents");
            let body = json!({
                "model": "test/model",
                "placement": "shared",
            });
            handles.push(tokio::spawn(async move {
                send_json(&state, "POST", &path, Some(&token), Some(&body)).await
            }));
        }
        let mut computer_ids = Vec::new();
        let mut session_ids = Vec::new();
        for handle in handles {
            let (status, agent) = handle.await.expect("joins");
            assert_eq!(status, StatusCode::CREATED, "response was {agent}");
            computer_ids.push(
                agent["computer_id"]
                    .as_str()
                    .expect("computer")
                    .parse::<ComputerId>()
                    .expect("computer id parses"),
            );
            let session_id: SessionId = agent["id"].as_str().expect("id").parse().expect("parses");
            session_ids.push(session_id);
        }
        assert_eq!(computer_ids[0], computer_ids[1]);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM computers WHERE goal_id = $1")
            .bind(goal.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("counts computers");
        assert_eq!(count, 1);
        let (persistent, computer_goal): (bool, Option<uuid::Uuid>) =
            sqlx::query_as("SELECT persistent, goal_id FROM computers WHERE goal_id = $1")
                .bind(goal.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads computer");
        assert!(persistent);
        assert_eq!(computer_goal, Some(goal.as_uuid()));
        let (shared_id,): (Option<uuid::Uuid>,) =
            sqlx::query_as("SELECT shared_computer_id FROM goals WHERE id = $1")
                .bind(goal.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads goal");
        assert_eq!(shared_id, Some(computer_ids[0].as_uuid()));
        let mut cwds = Vec::new();
        for session_id in session_ids {
            let payload: Value = sqlx::query_scalar(
                "SELECT payload FROM jobs
                 WHERE queue = 'session_start' AND payload->>'session_id' = $1",
            )
            .bind(session_id.to_string())
            .fetch_one(env.db.pool())
            .await
            .expect("reads start job");
            let cwd = payload["cwd"].as_str().expect("cwd").to_owned();
            assert!(cwd.starts_with("/workspace/agents/"), "cwd was {cwd}");
            cwds.push(cwd);
        }
        assert_ne!(cwds[0], cwds[1]);
    }

    #[tokio::test]
    async fn shared_goal_agent_runs_as_minion_with_caller_as_requester() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let (minion, service_account) = create_minion(
            &env,
            json!({
                "name": "goal-runner",
                "default_model": "test/model",
                "instructions": "MINION-INSTR",
            }),
        )
        .await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({
                "name": "Shared identity",
                "visibility": "shared",
                "minion": minion.to_string(),
            }),
        )
        .await;
        let (status, agent) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"instructions": "EXTRA-INSTR", "prompt": "work"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {agent}");
        let session_id: SessionId = agent["id"].as_str().expect("id").parse().expect("parses");
        let row: (
            Option<uuid::Uuid>,
            Option<uuid::Uuid>,
            Option<uuid::Uuid>,
            String,
            String,
            String,
        ) = sqlx::query_as(
            "SELECT created_by_user_id, created_by_service_account_id,
                        requested_by_user_id, model, instructions, goal_role
                 FROM sessions WHERE id = $1",
        )
        .bind(session_id.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads session");
        assert_eq!(row.0, None);
        assert_eq!(row.1, Some(service_account.as_uuid()));
        assert_eq!(row.2, Some(env.owner_user.as_uuid()));
        assert_eq!(row.3, "test/model");
        let brief = crate::goals::start::AGENT_BRIEF;
        assert!(row.4.contains(brief), "instructions were {}", row.4);
        let brief_at = row.4.find(brief).expect("brief present");
        let minion_at = row
            .4
            .find("MINION-INSTR")
            .expect("minion instructions present");
        let extra_at = row
            .4
            .find("EXTRA-INSTR")
            .expect("caller instructions present");
        assert!(brief_at < minion_at && minion_at < extra_at);
        assert!(row.4.contains("git checkout must not live in `/goal`"));
        assert_eq!(row.5, "agent");
        let (status, session) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {session}");
        assert_eq!(
            session["created_by"],
            json!({"kind": "service_account", "id": service_account.to_string()})
        );
        assert_eq!(session["requested_by_user_id"], env.owner_user.to_string());
        assert_eq!(session["goal_id"], goal.to_string());
        let (status, agents) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {agents}");
        assert_eq!(agents["agents"][0]["id"], session_id.to_string());
        assert_eq!(agents["agents"][0]["placement"], "fresh");
        let session_path = format!("/v1/sessions/{session_id}");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &session_path,
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            add_member(&env, goal, env.member_user).await,
            StatusCode::CREATED
        );
        let (status, seen) = send_json(
            &env.state,
            "GET",
            &session_path,
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {seen}");
    }

    #[tokio::test]
    async fn ended_agent_updates_its_in_progress_task_only() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Endings", "visibility": "private"}),
        )
        .await;
        for index in 1..=3 {
            create_task(
                &env,
                &env.owner_key,
                goal,
                json!({"title": format!("Task {index}")}),
            )
            .await;
        }
        let mut sessions = Vec::new();
        for task in 1..=3 {
            let (status, agent) = send_json(
                &env.state,
                "POST",
                &format!("/v1/goals/{goal}/agents"),
                Some(&env.owner_key),
                Some(&json!({"model": "test/model", "task": task})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {agent}");
            sessions.push(
                agent["id"]
                    .as_str()
                    .expect("id")
                    .parse::<SessionId>()
                    .expect("parses"),
            );
        }
        env.state
            .sessions
            .set_status(sessions[0], SessionStatus::Completed)
            .await
            .expect("completes");
        env.state
            .sessions
            .set_status(sessions[1], SessionStatus::Failed)
            .await
            .expect("fails");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/goals/{goal}/tasks/3"),
            Some(&env.owner_key),
            Some(&json!({"status": "done"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        env.state
            .sessions
            .set_status(sessions[2], SessionStatus::Cancelled)
            .await
            .expect("cancels");
        let (status, tasks) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/tasks"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {tasks}");
        let tasks = tasks["tasks"].as_array().expect("tasks");
        assert_eq!(tasks[0]["status"], "in_review");
        assert_eq!(tasks[0]["session_id"], sessions[0].to_string());
        assert_eq!(tasks[1]["status"], "blocked");
        assert_eq!(tasks[2]["status"], "done");
    }

    #[tokio::test]
    async fn fresh_computer_is_ephemeral_and_reaped_when_session_ends() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Fresh", "visibility": "private"}),
        )
        .await;
        let (status, agent) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/agents"),
            Some(&env.owner_key),
            Some(&json!({"model": "test/model"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {agent}");
        let session_id: SessionId = agent["id"].as_str().expect("id").parse().expect("parses");
        let computer_id: ComputerId = agent["computer_id"]
            .as_str()
            .expect("computer")
            .parse()
            .expect("parses");
        let computer = env
            .state
            .computers
            .get(computer_id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert!(!computer.persistent);
        assert_eq!(computer.goal_id, Some(goal));
        assert!(
            env.state
                .computers
                .is_session_owned(computer_id)
                .await
                .expect("owned")
        );
        assert!(
            !env.state
                .sessions
                .end_when_idle(session_id)
                .await
                .expect("reads end_when_idle")
        );
        env.state
            .sessions
            .set_status(session_id, SessionStatus::Completed)
            .await
            .expect("completes session");
        let reaper = crate::control::Reaper::new(
            Computers::new(env.db.clone()),
            Sessions::new(env.db.clone()),
            Arc::clone(&env.state.events),
            Arc::clone(&env.state.bus),
            env.state.hub.clone(),
        );
        let reaped = reaper.run_once().await.expect("reaps");
        assert_eq!(reaped, 1);
        let computer = env
            .state
            .computers
            .get(computer_id)
            .await
            .expect("gets reaped computer")
            .expect("reaped computer exists");
        assert_eq!(computer.state, ComputerState::Destroyed);
    }

    #[tokio::test]
    async fn goal_members_and_activity_follow_visibility_rules() {
        let Some(env) = test_env().await else { return };
        let minion = default_minion(&env).await;
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({
                "name": "Shared activity",
                "visibility": "shared",
                "minion": minion.to_string(),
            }),
        )
        .await;
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/goals/{goal}/members/{}", env.owner_user),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=goal:{goal}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            add_member(&env, goal, env.member_user).await,
            StatusCode::CREATED
        );
        let (status, activity) = send_json(
            &env.state,
            "GET",
            &format!("/v1/activity?entity=goal:{goal}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {activity}");
        let actions: Vec<&str> = activity["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter_map(|event| event["action"].as_str())
            .collect();
        assert!(actions.contains(&"goal.created"));
        assert!(actions.contains(&"goal.member_added"));
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/members"),
            Some(&env.owner_key),
            Some(&json!({"email": "member@example.com"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/goals/{goal}/members/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn goal_and_run_responses_include_active_compute_time() {
        let Some(env) = test_env().await else { return };
        let goal = create_goal(
            &env,
            &env.owner_key,
            json!({"name": "Compute", "visibility": "private"}),
        )
        .await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        let pool = insert_test_pool(&env.db, Some(env.org)).await;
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
        sqlx::query("UPDATE computers SET goal_id = $2, created_at = $3 WHERE id = $1")
            .bind(computer.as_uuid())
            .bind(goal.as_uuid())
            .bind(base)
            .execute(env.db.pool())
            .await
            .expect("links computer to goal");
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
        .bind(base + time::Duration::seconds(10))
        .bind(base + time::Duration::seconds(20))
        .bind(computer.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("sets period window");
        for (number, status, started, ended) in [
            (
                1,
                "done",
                base + time::Duration::seconds(15),
                Some(base + time::Duration::seconds(40)),
            ),
            (2, "running", base + time::Duration::seconds(5), None),
        ] {
            let cost_end = ended.map(|_| 0_i64);
            sqlx::query(
                "INSERT INTO goal_runs
                 (id, goal_id, number, title, trigger, status,
                  cost_start_micros, cost_end_micros, started_at, ended_at)
                 VALUES ($1, $2, $3, $4, 'manual', $5, 0, $6, $7, $8)",
            )
            .bind(GoalRunId::new().as_uuid())
            .bind(goal.as_uuid())
            .bind(number)
            .bind(format!("Run {number}"))
            .bind(status)
            .bind(cost_end)
            .bind(started)
            .bind(ended)
            .execute(env.db.pool())
            .await
            .expect("inserts goal run");
        }

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["counts"]["active_compute_ms"], 10_000);
        assert_eq!(fetched["current_run"]["number"], 2);
        assert_eq!(fetched["current_run"]["active_compute_ms"], 10_000);

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/goals",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let item = listed["goals"]
            .as_array()
            .expect("goals array")
            .iter()
            .find(|item| item["id"] == goal.to_string())
            .expect("goal is listed");
        assert_eq!(item["counts"]["active_compute_ms"], 10_000);
        assert_eq!(item["current_run"]["active_compute_ms"], 10_000);

        let (status, runs) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/runs"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let runs = runs["runs"].as_array().expect("runs array");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["number"], 2);
        assert_eq!(runs[0]["active_compute_ms"], 10_000);
        assert_eq!(runs[1]["number"], 1);
        assert_eq!(runs[1]["active_compute_ms"], 5_000);
        let (status, detail) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/runs/1"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail["number"], 1);
        assert_eq!(detail["active_compute_ms"], 5_000);

        for uri in [
            format!("/v1/goals/{goal}"),
            format!("/v1/goals/{goal}/runs"),
            format!("/v1/goals/{goal}/runs/1"),
        ] {
            let (status, _) =
                send_json(&env.state, "GET", &uri, Some(&env.other_org_key), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "uri {uri}");
        }
    }
}
