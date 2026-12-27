//! MCP goal board tools and their dispatch.

use serde_json::{Map, Value, json};
use sf_core::{
    authz::Principal,
    ids::{ComputerId, GoalTaskId, OrgId, SessionId, UserId},
    session::SessionStatus,
};
use sf_db::{
    AuditActor, GithubEventKind, GithubTrigger, GoalError, GoalRecord, GoalRole,
    GoalScheduleRecord, GoalScheduleRunRecord, GoalScheduleStore, NewGoalSchedule, NewGoalTask,
    ScheduleCreatedVia, ScheduleId, TaskStatus, UpdateGoalSchedule, UpdateGoalTask, WakeupKind,
    github_trigger_json, validate_github_trigger,
};

use super::start::{GoalRunIdentity, GoalStartError, GoalStartRequest, start_goal_agent};
use crate::http::AppState;

/// Errors from a tool call.
#[derive(Debug)]
pub(crate) enum ToolError {
    /// The tool name is not known.
    Unknown(String),
    /// The tool ran and failed with a model-readable reason.
    Failed(String),
}

/// Session and goal facts needed to run tools.
#[derive(Debug, Clone)]
pub(crate) struct ToolCaller {
    /// Calling session.
    pub session_id: SessionId,
    /// Role on the goal.
    pub role: GoalRole,
    /// Goal org.
    pub org: OrgId,
    /// Goal record.
    pub goal: GoalRecord,
    /// Person who requested the calling session, when recorded.
    pub requested_by: Option<UserId>,
    /// Task number the calling agent works on.
    pub task_number: Option<i32>,
    /// Task the calling agent works on.
    pub task_id: Option<GoalTaskId>,
    /// Model of the calling session.
    pub model: String,
    /// Computer the calling session runs on.
    pub computer_id: Option<ComputerId>,
    /// Principal the calling session runs as.
    pub created_by: Principal,
}

fn board_read_tool() -> Value {
    json!({
        "name": "board_read",
        "description": "Read the goal board: goal status and limits, tasks and agents.",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
        },
    })
}

fn pull_request_open_tool() -> Value {
    json!({
        "name": "pull_request_open",
        "description": "Open a pull request on GitHub for a pushed branch on the goal board.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repository": {"type": "string"},
                "head": {"type": "string"},
                "base": {"type": "string"},
                "title": {"type": "string"},
                "body": {"type": "string"},
                "draft": {"type": "boolean"},
                "task": {"type": "integer"},
            },
            "required": ["repository", "head", "title"],
            "additionalProperties": false,
        },
    })
}

fn issue_create_tool() -> Value {
    json!({
        "name": "issue_create",
        "description": "Create a GitHub issue for something a person must see.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repository": {"type": "string"},
                "title": {"type": "string"},
                "body": {"type": "string"},
                "labels": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["repository", "title"],
            "additionalProperties": false,
        },
    })
}

fn issue_comment_tool() -> Value {
    json!({
        "name": "issue_comment",
        "description": "Comment on a GitHub issue or pull request for something a person must see.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "repository": {"type": "string"},
                "number": {"type": "integer"},
                "body": {"type": "string"},
            },
            "required": ["repository", "number", "body"],
            "additionalProperties": false,
        },
    })
}

fn run_finish_tool() -> Value {
    json!({
        "name": "run_finish",
        "description": "Finish the current scheduled run with a one-line summary and a Markdown report.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "summary": {"type": "string"},
                "report": {"type": "string"},
                "needs_person": {"type": "boolean"},
            },
            "required": ["summary", "report", "needs_person"],
            "additionalProperties": false,
        },
    })
}

fn orchestrator_tools() -> Vec<Value> {
    vec![
        board_read_tool(),
        pull_request_open_tool(),
        issue_create_tool(),
        issue_comment_tool(),
        json!({
            "name": "task_create",
            "description": "Create a task on the goal board.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "depends_on": {"type": "array", "items": {"type": "integer"}},
                    "after": {"type": "integer"},
                },
                "required": ["title"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "task_update",
            "description": "Update or reorder a task on the goal board.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "integer"},
                    "title": {"type": "string"},
                    "description": {"type": "string"},
                    "status": {
                        "type": "string",
                        "enum": ["todo", "in_progress", "blocked", "in_review", "done", "cancelled"],
                    },
                    "result": {"type": "string"},
                    "depends_on": {"type": "array", "items": {"type": "integer"}},
                    "after": {"type": "integer"},
                },
                "required": ["task"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "agent_start",
            "description": "Start a new agent session on the goal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": {"type": "integer"},
                    "prompt": {"type": "string"},
                    "title": {"type": "string"},
                    "model": {"type": "string"},
                    "placement": {"type": "string", "enum": ["fresh", "shared"]},
                    "instructions": {"type": "string"},
                },
                "required": ["prompt"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "agent_message",
            "description": "Send a prompt to an idle goal agent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "text": {"type": "string"},
                },
                "required": ["agent", "text"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "agent_stop",
            "description": "Stop a goal agent and end its session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                },
                "required": ["agent"],
                "additionalProperties": false,
            },
        }),
        run_finish_tool(),
        json!({
            "name": "schedule_create",
            "description": "Create a saved schedule on the goal from a five-field UTC cron expression, a webhook, a GitHub repository event trigger, or any combination.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "cron": {"type": "string"},
                    "prompt": {"type": "string"},
                    "webhook": {"type": "boolean"},
                    "github": {
                        "type": ["object", "null"],
                        "properties": {
                            "repository": {"type": "string"},
                            "events": {
                                "type": "array",
                                "items": {
                                    "type": "string",
                                    "enum": ["issue_opened", "pull_request_opened", "ci_failed"],
                                },
                            },
                        },
                        "required": ["repository", "events"],
                        "additionalProperties": false,
                    },
                },
                "required": ["title", "prompt"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "schedule_list",
            "description": "List the goal's schedules with their last run.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "schedule_update",
            "description": "Update a schedule's title, cron, prompt, enabled state, webhook or GitHub trigger.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "title": {"type": "string"},
                    "cron": {"type": ["string", "null"]},
                    "prompt": {"type": "string"},
                    "enabled": {"type": "boolean"},
                    "webhook": {"type": "boolean"},
                    "github": {
                        "type": ["object", "null"],
                        "properties": {
                            "repository": {"type": "string"},
                            "events": {
                                "type": "array",
                                "items": {
                                    "type": "string",
                                    "enum": ["issue_opened", "pull_request_opened", "ci_failed"],
                                },
                            },
                        },
                        "required": ["repository", "events"],
                        "additionalProperties": false,
                    },
                },
                "required": ["id"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "schedule_delete",
            "description": "Delete a schedule from the goal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                },
                "required": ["id"],
                "additionalProperties": false,
            },
        }),
    ]
}

fn agent_tools() -> Vec<Value> {
    vec![
        board_read_tool(),
        pull_request_open_tool(),
        issue_create_tool(),
        issue_comment_tool(),
        json!({
            "name": "task_report",
            "description": "Report the status and result of your own task.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": ["in_review", "blocked", "done"],
                    },
                    "result": {"type": "string"},
                },
                "required": ["status", "result"],
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "ask_orchestrator",
            "description": "Ask the orchestrator a question about your work.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                },
                "required": ["text"],
                "additionalProperties": false,
            },
        }),
    ]
}

/// Returns the tool definitions visible to a goal role.
pub(crate) fn definitions(role: GoalRole) -> Vec<Value> {
    match role {
        GoalRole::Orchestrator => orchestrator_tools(),
        GoalRole::Agent => agent_tools(),
    }
}

fn ensure_role(caller: &ToolCaller, wanted: GoalRole, tool: &str) -> Result<(), ToolError> {
    if caller.role == wanted {
        return Ok(());
    }
    let message = match wanted {
        GoalRole::Orchestrator => format!("only the orchestrator can use {tool}"),
        GoalRole::Agent => format!("only a goal agent can use {tool}"),
    };
    Err(ToolError::Failed(message))
}

fn args_object(value: &Value) -> Result<Map<String, Value>, ToolError> {
    match value {
        Value::Object(object) => Ok(object.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err(ToolError::Failed(
            "arguments must be a JSON object".to_owned(),
        )),
    }
}

fn required_string(args: &Map<String, Value>, name: &str) -> Result<String, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Err(ToolError::Failed(format!("{name} is required"))),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ToolError::Failed(format!("{name} must be a string"))),
    }
}

fn optional_string(args: &Map<String, Value>, name: &str) -> Result<Option<String>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolError::Failed(format!("{name} must be a string"))),
    }
}

fn optional_nullable_string(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<Option<String>>, ToolError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(ToolError::Failed(format!("{name} must be a string"))),
    }
}

fn required_i32(args: &Map<String, Value>, name: &str) -> Result<i32, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Err(ToolError::Failed(format!("{name} is required"))),
        Some(Value::Number(number)) => number
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| ToolError::Failed(format!("{name} must be an integer"))),
        Some(_) => Err(ToolError::Failed(format!("{name} must be an integer"))),
    }
}

fn optional_i32(args: &Map<String, Value>, name: &str) -> Result<Option<i32>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| ToolError::Failed(format!("{name} must be an integer"))),
        Some(_) => Err(ToolError::Failed(format!("{name} must be an integer"))),
    }
}

fn optional_bool(args: &Map<String, Value>, name: &str) -> Result<Option<bool>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::Failed(format!("{name} must be a boolean"))),
    }
}

fn optional_i32_vec(args: &Map<String, Value>, name: &str) -> Result<Option<Vec<i32>>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let value = item
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        ToolError::Failed(format!("{name} must be an array of integers"))
                    })?;
                values.push(value);
            }
            Ok(Some(values))
        }
        Some(_) => Err(ToolError::Failed(format!(
            "{name} must be an array of integers"
        ))),
    }
}

fn optional_string_vec(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<Vec<String>>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let value = item.as_str().ok_or_else(|| {
                    ToolError::Failed(format!("{name} must be an array of strings"))
                })?;
                values.push(value.to_owned());
            }
            Ok(Some(values))
        }
        Some(_) => Err(ToolError::Failed(format!(
            "{name} must be an array of strings"
        ))),
    }
}

fn map_goal_error(error: GoalError) -> ToolError {
    ToolError::Failed(error.to_string())
}

fn parse_github_value(value: &Value) -> Result<GithubTrigger, ToolError> {
    let Some(object) = value.as_object() else {
        return Err(ToolError::Failed(
            "github must be an object or null".to_owned(),
        ));
    };
    let repository = match object.get("repository") {
        Some(Value::String(value)) => value.clone(),
        None | Some(Value::Null) => {
            return Err(ToolError::Failed(
                "github.repository is required".to_owned(),
            ));
        }
        Some(_) => {
            return Err(ToolError::Failed(
                "github.repository must be a string".to_owned(),
            ));
        }
    };
    let mut events = Vec::new();
    match object.get("events") {
        Some(Value::Array(items)) => {
            for item in items {
                let raw = item.as_str().ok_or_else(|| {
                    ToolError::Failed("github.events must be an array of strings".to_owned())
                })?;
                let event = GithubEventKind::from_db(raw).map_err(|_| {
                    ToolError::Failed(
                        "github.events must be issue_opened, pull_request_opened or ci_failed"
                            .to_owned(),
                    )
                })?;
                events.push(event);
            }
        }
        None | Some(Value::Null) => {
            return Err(ToolError::Failed("github.events is required".to_owned()));
        }
        Some(_) => {
            return Err(ToolError::Failed(
                "github.events must be an array of strings".to_owned(),
            ));
        }
    }
    let trigger = GithubTrigger { repository, events };
    validate_github_trigger(&trigger).map_err(map_goal_error)
}

fn optional_github(
    args: &Map<String, Value>,
    name: &str,
) -> Result<Option<Option<GithubTrigger>>, ToolError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value @ Value::Object(_)) => Ok(Some(Some(parse_github_value(value)?))),
        Some(_) => Err(ToolError::Failed(
            "github must be an object or null".to_owned(),
        )),
    }
}

async fn check_github_access(
    state: &AppState,
    caller: &ToolCaller,
    trigger: &GithubTrigger,
) -> Result<(), ToolError> {
    crate::github::events::check_trigger_access(state, caller.org, &trigger.repository)
        .await
        .map_err(|error| match error {
            crate::github::events::ScheduleGithubError::Refused { message, .. } => {
                ToolError::Failed(format!("cannot use GitHub trigger: {message}"))
            }
            crate::github::events::ScheduleGithubError::Github(message) => {
                ToolError::Failed(format!("could not reach GitHub: {message}"))
            }
            crate::github::events::ScheduleGithubError::Store(error) => {
                ToolError::Failed(error.to_string())
            }
        })
}

fn context_for(caller: &ToolCaller) -> sf_db::AuditContext {
    sf_db::AuditContext {
        session_id: Some(caller.session_id),
        computer_id: caller.computer_id,
        ..sf_db::AuditContext::default()
    }
}

async fn board_read(state: &AppState, caller: &ToolCaller) -> Result<String, ToolError> {
    let store = state.goal_store();
    let goal = store
        .get(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?
        .ok_or_else(|| ToolError::Failed("the goal no longer exists".to_owned()))?;
    let tasks = store
        .list_tasks(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?;
    let agents = store
        .list_agents(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?;
    let pull_requests = sf_db::GoalPullRequestStore::new(state.db.clone())
        .list_for_goal(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?;
    let schedules = GoalScheduleStore::new(state.db.clone())
        .list_for_goal(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?;
    let last_runs = GoalScheduleStore::new(state.db.clone())
        .list_finished_goal_runs(caller.org, caller.goal.id, 5)
        .await
        .map_err(map_goal_error)?;
    let tasks_json: Vec<Value> = tasks
        .into_iter()
        .map(|task| {
            json!({
                "number": task.number,
                "title": task.title,
                "status": task.status.as_str(),
                "depends_on": task.depends_on,
                "agent": task.agent.map(|agent| agent.session_id.to_string()),
                "result": task.result,
                "run": task.run_number,
            })
        })
        .collect();
    let agents_json: Vec<Value> = agents
        .into_iter()
        .map(|agent| {
            json!({
                "id": agent.id.to_string(),
                "title": agent.title,
                "status": agent.status,
                "task": agent.task_number,
                "placement": agent.placement.as_str(),
                "cost_micros": agent.cost_micros,
            })
        })
        .collect();
    let current_run = goal.current_run.as_ref().map_or(Value::Null, |run| {
        json!({
            "number": run.number,
            "title": run.title,
            "started_at": rfc3339(run.started_at),
            "cost_micros": run.cost_micros,
            "limit_micros": goal.max_run_cost_micros,
        })
    });
    let last_runs: Vec<Value> = last_runs
        .into_iter()
        .map(|run| {
            json!({
                "number": run.number,
                "date": rfc3339(run.ended_at.unwrap_or(run.started_at)),
                "status": run.status.as_str(),
                "summary": run.summary,
            })
        })
        .collect();
    let body = json!({
        "goal": {
            "name": goal.name,
            "status": goal.status.as_str(),
            "max_agents": goal.max_agents,
            "agents_live": goal.counts.agents_running,
            "max_cost_micros": goal.max_cost_micros,
            "max_run_cost_micros": goal.max_run_cost_micros,
            "cost_micros": goal.counts.cost_micros,
        },
        "run": current_run,
        "last_runs": last_runs,
        "tasks": tasks_json,
        "agents": agents_json,
        "pull_requests": pull_requests
            .into_iter()
            .map(|pull| {
                json!({
                    "repository": pull.repository,
                    "number": pull.number,
                    "title": pull.title,
                    "state": pull.state.as_str(),
                    "draft": pull.draft,
                    "checks": pull.checks.as_str(),
                    "review": pull.review.as_str(),
                    "task": pull.task_number,
                    "url": pull.url,
                    "protected_files": pull.protected_files,
                })
            })
            .collect::<Vec<_>>(),
        "schedules": schedules
            .into_iter()
            .map(|schedule| {
                let github = github_trigger_json(schedule.github.as_ref());
                json!({
                    "id": schedule.id.to_string(),
                    "title": schedule.title,
                    "cron": schedule.cron,
                    "webhook_enabled": schedule.webhook_enabled,
                    "github": github,
                    "enabled": schedule.enabled,
                    "next_run_at": schedule.next_run_at.and_then(rfc3339),
                })
            })
            .collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&body)
        .map_err(|error| ToolError::Failed(format!("could not encode the board: {error}")))
}

async fn task_create(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "task_create")?;
    let title = required_string(args, "title")?;
    let description = optional_string(args, "description")?.unwrap_or_default();
    let depends_on = optional_i32_vec(args, "depends_on")?.unwrap_or_default();
    let after = optional_i32(args, "after")?;
    let task = state
        .goal_store()
        .create_task_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            None,
            Some(caller.session_id),
            NewGoalTask {
                title,
                description,
                depends_on,
                after,
            },
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    Ok(format!("created T-{} \"{}\"", task.number, task.title))
}

async fn task_update(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "task_update")?;
    let number = required_i32(args, "task")?;
    let status = match optional_string(args, "status")? {
        Some(raw) => Some(TaskStatus::from_db(&raw).map_err(|_| {
            ToolError::Failed(format!(
                "status must be one of todo, in_progress, blocked, in_review, done or cancelled, got {raw:?}"
            ))
        })?),
        None => None,
    };
    let update = UpdateGoalTask {
        title: optional_string(args, "title")?,
        description: optional_string(args, "description")?,
        status,
        result: optional_string(args, "result")?,
        depends_on: optional_i32_vec(args, "depends_on")?,
        after: optional_i32(args, "after")?,
    };
    let task = state
        .goal_store()
        .update_task_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            number,
            update,
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    Ok(format!("updated T-{}", task.number))
}

async fn ensure_not_stopped_at_limit(
    state: &AppState,
    caller: &ToolCaller,
) -> Result<(), ToolError> {
    match GoalScheduleStore::new(state.db.clone())
        .stopped_at_limit(caller.goal.id)
        .await
        .map_err(map_goal_error)?
    {
        Some(number) => Err(ToolError::Failed(format!(
            "run {number} was stopped at its spend limit; start nothing more until the next run or until a person asks"
        ))),
        None => Ok(()),
    }
}

async fn agent_start(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "agent_start")?;
    ensure_not_stopped_at_limit(state, caller).await?;
    let prompt = required_string(args, "prompt")?;
    let placement_raw = optional_string(args, "placement")?;
    let placement = match placement_raw.as_deref() {
        Some(raw) => Some(
            sf_db::Placement::from_db(raw)
                .map_err(|_| ToolError::Failed("invalid placement".to_owned()))?,
        ),
        None => None,
    };
    let minion = match caller.goal.minion_id {
        Some(id) => Some(
            state
                .minion_store()
                .get(caller.org, id)
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
                .ok_or_else(|| {
                    ToolError::Failed("the goal's minion no longer exists".to_owned())
                })?,
        ),
        None => None,
    };
    let created_by = match &minion {
        Some(record) => Principal::ServiceAccount(record.service_account_id),
        None => Principal::User(caller.goal.created_by),
    };
    let identity = GoalRunIdentity {
        created_by,
        requested_by: caller.requested_by,
    };
    let started = start_goal_agent(
        state,
        caller.org,
        &caller.goal,
        minion.as_ref(),
        GoalStartRequest {
            task: optional_i32(args, "task")?,
            prompt: Some(prompt),
            title: optional_string(args, "title")?,
            model: optional_string(args, "model")?,
            fallback_model: Some(caller.model.clone()),
            placement,
            instructions: optional_string(args, "instructions")?,
        },
        identity,
        true,
        AuditActor::Agent(caller.session_id),
        &context_for(caller),
    )
    .await
    .map_err(|error| match error {
        GoalStartError::Forbidden(reason) if reason == "model_not_allowed" => {
            ToolError::Failed("model is not allowed by policy".to_owned())
        }
        GoalStartError::Forbidden(reason) => ToolError::Failed(reason),
        other => ToolError::Failed(other.to_string()),
    })?;
    Ok(started.session.id.to_string())
}

async fn agent_message(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "agent_message")?;
    ensure_not_stopped_at_limit(state, caller).await?;
    let raw_agent = required_string(args, "agent")?;
    let agent_id: SessionId = raw_agent
        .parse()
        .map_err(|_| ToolError::Failed("agent must be a session id".to_owned()))?;
    let text = required_string(args, "text")?;
    if text.is_empty() {
        return Err(ToolError::Failed("text must not be empty".to_owned()));
    }
    let session = state
        .sessions
        .get(agent_id)
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?
        .ok_or_else(|| ToolError::Failed(format!("agent {agent_id} was not found")))?;
    let extras = state
        .sessions
        .extras(agent_id)
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?
        .unwrap_or_default();
    if extras.goal_id != Some(caller.goal.id) || extras.goal_role != Some(GoalRole::Agent) {
        return Err(ToolError::Failed(format!(
            "agent {agent_id} is not a goal agent"
        )));
    }
    match session.status {
        SessionStatus::Completed | SessionStatus::Cancelled | SessionStatus::Failed => {
            Err(ToolError::Failed(format!("agent {agent_id} has ended")))
        }
        SessionStatus::Idle => {
            state
                .orchestrator
                .prompt(agent_id, text)
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?;
            Ok(format!("message queued for {agent_id}"))
        }
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::AwaitingApproval => {
            Err(ToolError::Failed(format!(
                "agent {agent_id} is running a turn; wait for it to finish"
            )))
        }
    }
}

async fn agent_stop(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "agent_stop")?;
    let raw_agent = required_string(args, "agent")?;
    let agent_id: SessionId = raw_agent
        .parse()
        .map_err(|_| ToolError::Failed("agent must be a session id".to_owned()))?;
    let session = state
        .sessions
        .get(agent_id)
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?
        .ok_or_else(|| ToolError::Failed(format!("agent {agent_id} was not found")))?;
    let extras = state
        .sessions
        .extras(agent_id)
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?
        .unwrap_or_default();
    if extras.goal_id != Some(caller.goal.id) || extras.goal_role != Some(GoalRole::Agent) {
        return Err(ToolError::Failed(format!(
            "agent {agent_id} is not a goal agent"
        )));
    }
    if session.status.is_terminal() {
        let suffix = agent_task_status(state, caller, &extras).await?;
        return Ok(format!("agent {agent_id} has already ended{suffix}"));
    }
    state
        .orchestrator
        .cancel_audited(
            agent_id,
            AuditActor::Agent(caller.session_id),
            &context_for(caller),
        )
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    let suffix = agent_task_status(state, caller, &extras).await?;
    Ok(format!("stopped agent {agent_id}{suffix}"))
}

async fn agent_task_status(
    state: &AppState,
    caller: &ToolCaller,
    extras: &sf_db::SessionExtras,
) -> Result<String, ToolError> {
    let Some(task_id) = extras.goal_task_id else {
        return Ok(String::new());
    };
    let task = state
        .goal_store()
        .list_tasks(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?
        .into_iter()
        .find(|task| task.id == task_id);
    Ok(match task {
        Some(task) => format!(" Task status: {}", task.status.as_str()),
        None => String::new(),
    })
}

async fn task_report(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Agent, "task_report")?;
    let status_raw = required_string(args, "status")?;
    let status = match status_raw.as_str() {
        "in_review" => TaskStatus::InReview,
        "blocked" => TaskStatus::Blocked,
        "done" => TaskStatus::Done,
        other => {
            return Err(ToolError::Failed(format!(
                "status must be in_review, blocked or done, got {other:?}"
            )));
        }
    };
    let result = required_string(args, "result")?;
    let Some(number) = caller.task_number else {
        return Err(ToolError::Failed(
            "this agent has no task to report on".to_owned(),
        ));
    };
    let task = state
        .goal_store()
        .update_task_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            number,
            UpdateGoalTask {
                status: Some(status),
                result: Some(result),
                ..UpdateGoalTask::default()
            },
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    let text = format!(
        "agent {} (T-{} \"{}\") reported {}.",
        caller.session_id,
        task.number,
        task.title,
        status.as_str()
    );
    state
        .goal_store()
        .enqueue_wakeup(
            caller.goal.id,
            WakeupKind::TaskReport,
            Some(caller.session_id),
            Some(task.id),
            &text,
        )
        .await
        .map_err(map_goal_error)?;
    Ok(format!(
        "task T-{} updated to {}",
        task.number,
        task.status.as_str()
    ))
}

async fn ask_orchestrator(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Agent, "ask_orchestrator")?;
    let text = required_string(args, "text")?;
    if text.is_empty() {
        return Err(ToolError::Failed("text must not be empty".to_owned()));
    }
    let mut line = format!("agent {}", caller.session_id);
    if let Some(number) = caller.task_number {
        line.push_str(&format!(" (T-{number})"));
    }
    line.push_str(" asks: ");
    line.push_str(&text);
    state
        .goal_store()
        .enqueue_wakeup(
            caller.goal.id,
            WakeupKind::Question,
            Some(caller.session_id),
            caller.task_id,
            &line,
        )
        .await
        .map_err(map_goal_error)?;
    Ok("question queued for the orchestrator".to_owned())
}

async fn pull_request_open(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    let repository = required_string(args, "repository")?;
    let head = required_string(args, "head")?;
    let base = optional_string(args, "base")?;
    let title = required_string(args, "title")?;
    let body = optional_string(args, "body")?;
    let draft = optional_bool(args, "draft")?.unwrap_or(false);
    let task = match optional_i32(args, "task")? {
        Some(number) => Some(number),
        None if caller.role == GoalRole::Agent => caller.task_number,
        None => None,
    };
    let result = crate::github::pull_requests::open_pull_request(
        state,
        caller.org,
        &caller.goal,
        crate::github::pull_requests::OpenPullRequestInput {
            repository,
            head,
            base,
            title,
            body,
            draft,
            task,
        },
        caller.created_by,
        Some(caller.session_id),
        AuditActor::Agent(caller.session_id),
        &context_for(caller),
        true,
    )
    .await
    .map_err(|error| match error {
        crate::github::pull_requests::OpenPullRequestError::Refused { message, .. } => {
            ToolError::Failed(format!("cannot open pull request: {message}"))
        }
        crate::github::pull_requests::OpenPullRequestError::GithubRefused { message, .. } => {
            ToolError::Failed(format!(
                "GitHub refused to open the pull request: {message}"
            ))
        }
        crate::github::pull_requests::OpenPullRequestError::BadRequest(message)
        | crate::github::pull_requests::OpenPullRequestError::Conflict(message) => {
            ToolError::Failed(message)
        }
        crate::github::pull_requests::OpenPullRequestError::Github(message) => {
            ToolError::Failed(format!("could not reach GitHub: {message}"))
        }
        crate::github::pull_requests::OpenPullRequestError::ProtectedPaths(message) => {
            ToolError::Failed(message)
        }
        crate::github::pull_requests::OpenPullRequestError::Store(error) => {
            ToolError::Failed(error.to_string())
        }
    })?;
    if result.outcome == crate::github::pull_requests::OpenPullRequestOutcome::Unknown
        || result.record.state == sf_db::PullRequestState::Unknown
    {
        return Err(ToolError::Failed(
            crate::github::pull_requests::unknown_outcome_sentence(&result.record),
        ));
    }
    let number = result.record.number.unwrap_or_default();
    let mut text = match result.outcome {
        crate::github::pull_requests::OpenPullRequestOutcome::Opened => format!(
            "opened pull request {}#{}: {}",
            result.record.repository, number, result.record.url
        ),
        crate::github::pull_requests::OpenPullRequestOutcome::AlreadyTracked => format!(
            "pull request {}#{} is already tracked ({}): {}",
            result.record.repository,
            number,
            result.record.state.as_str(),
            result.record.url
        ),
        crate::github::pull_requests::OpenPullRequestOutcome::Unknown => unreachable!(),
    };
    if !result.record.protected_files.is_empty() {
        text.push_str("; it is a draft because it changes protected files: ");
        text.push_str(&crate::github::pull_requests::protected_file_summary(
            &result.record.protected_files,
        ));
    }
    Ok(text)
}

async fn issue_create(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    let repository = required_string(args, "repository")?;
    let title = required_string(args, "title")?;
    let body = optional_string(args, "body")?;
    let labels = optional_string_vec(args, "labels")?.unwrap_or_default();
    let record = crate::github::issues::create_issue(
        state,
        caller.org,
        caller.goal.id,
        crate::github::issues::CreateIssueInput {
            repository,
            title,
            body,
            labels,
        },
        caller.session_id,
        caller.task_id,
        AuditActor::Agent(caller.session_id),
        &context_for(caller),
    )
    .await
    .map_err(|error| match error {
        crate::github::issues::IssueError::Refused { message, .. } => {
            ToolError::Failed(format!("cannot create issue: {message}"))
        }
        crate::github::issues::IssueError::GithubRefused { message } => {
            ToolError::Failed(format!("GitHub refused to create the issue: {message}"))
        }
        crate::github::issues::IssueError::UnknownOutcome => {
            ToolError::Failed(crate::github::issues::unknown_outcome_message().to_owned())
        }
        crate::github::issues::IssueError::BadRequest(message)
        | crate::github::issues::IssueError::Conflict(message) => ToolError::Failed(message),
        crate::github::issues::IssueError::Github(message) => {
            ToolError::Failed(format!("could not reach GitHub: {message}"))
        }
        crate::github::issues::IssueError::Store(error) => ToolError::Failed(error.to_string()),
    })?;
    Ok(format!(
        "created issue {}#{}: {}",
        record.repository, record.number, record.url
    ))
}

async fn issue_comment(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    let repository = required_string(args, "repository")?;
    let number = required_i32(args, "number")?;
    let body = required_string(args, "body")?;
    let record = crate::github::issues::comment_on_issue(
        state,
        caller.org,
        caller.goal.id,
        crate::github::issues::CommentIssueInput {
            repository,
            number,
            body,
        },
        caller.session_id,
        caller.task_id,
        AuditActor::Agent(caller.session_id),
        &context_for(caller),
    )
    .await
    .map_err(|error| match error {
        crate::github::issues::IssueError::Refused { message, .. } => {
            ToolError::Failed(format!("cannot comment on issue: {message}"))
        }
        crate::github::issues::IssueError::GithubRefused { message } => {
            ToolError::Failed(format!("GitHub refused to comment on the issue: {message}"))
        }
        crate::github::issues::IssueError::UnknownOutcome => {
            ToolError::Failed(crate::github::issues::unknown_outcome_message().to_owned())
        }
        crate::github::issues::IssueError::BadRequest(message)
        | crate::github::issues::IssueError::Conflict(message) => ToolError::Failed(message),
        crate::github::issues::IssueError::Github(message) => {
            ToolError::Failed(format!("could not reach GitHub: {message}"))
        }
        crate::github::issues::IssueError::Store(error) => ToolError::Failed(error.to_string()),
    })?;
    Ok(record.url)
}

fn rfc3339(at: time::OffsetDateTime) -> Option<String> {
    at.format(&time::format_description::well_known::Rfc3339)
        .ok()
}

fn schedule_json(record: &GoalScheduleRecord, last_run: Option<&GoalScheduleRunRecord>) -> Value {
    let github = github_trigger_json(record.github.as_ref());
    json!({
        "id": record.id.to_string(),
        "goal_id": record.goal_id.to_string(),
        "title": record.title,
        "prompt": record.prompt,
        "cron": record.cron,
        "webhook_enabled": record.webhook_enabled,
        "github": github,
        "enabled": record.enabled,
        "disabled_reason": record.disabled_reason.map(|reason| reason.as_str()),
        "created_by": record.created_by.to_string(),
        "created_via": record.created_via.as_str(),
        "next_run_at": record.next_run_at.and_then(rfc3339),
        "consecutive_misses": record.consecutive_misses,
        "created_at": rfc3339(record.created_at),
        "updated_at": rfc3339(record.updated_at),
        "last_run": last_run.map(run_json),
    })
}

fn schedule_result_text(
    record: &GoalScheduleRecord,
    last_run: Option<&GoalScheduleRunRecord>,
) -> Result<String, ToolError> {
    let mut text = serde_json::to_string_pretty(&schedule_json(record, last_run))
        .map_err(|error| ToolError::Failed(format!("could not encode the schedule: {error}")))?;
    if record.webhook_enabled {
        text.push_str(
            "\n\nwebhook enabled; a person can get the URL with \"New URL\" on the Schedules tab",
        );
    }
    Ok(text)
}

fn run_json(run: &GoalScheduleRunRecord) -> Value {
    json!({
        "id": run.id,
        "schedule_id": run.schedule_id.to_string(),
        "fired_at": rfc3339(run.fired_at),
        "trigger": run.trigger.as_str(),
        "outcome": run.outcome.as_str(),
        "wakeup_id": run.wakeup_id,
        "detail": run.detail,
    })
}

async fn run_finish(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "run_finish")?;
    let summary = required_string(args, "summary")?;
    let report = required_string(args, "report")?;
    let needs_person = optional_bool(args, "needs_person")?
        .ok_or_else(|| ToolError::Failed("needs_person is required".to_owned()))?;
    let run = GoalScheduleStore::new(state.db.clone())
        .finish_open_run_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            &summary,
            &report,
            needs_person,
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    Ok(format!(
        "finished run {} as {}",
        run.number,
        run.status.as_str()
    ))
}

async fn schedule_create(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "schedule_create")?;
    let title = required_string(args, "title")?;
    let cron = optional_string(args, "cron")?;
    let prompt = required_string(args, "prompt")?;
    let webhook = optional_bool(args, "webhook")?.unwrap_or(false);
    let github = optional_github(args, "github")?.unwrap_or(None);
    if let Some(trigger) = &github {
        check_github_access(state, caller, trigger).await?;
    }
    let created_by = caller.requested_by.unwrap_or(caller.goal.created_by);
    let saved = GoalScheduleStore::new(state.db.clone())
        .create_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            created_by,
            ScheduleCreatedVia::Orchestrator,
            NewGoalSchedule {
                title,
                cron,
                prompt,
                webhook,
                github,
            },
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    schedule_result_text(&saved.schedule, None)
}

async fn schedule_list(state: &AppState, caller: &ToolCaller) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "schedule_list")?;
    let store = GoalScheduleStore::new(state.db.clone());
    let schedules = store
        .list_for_goal(caller.org, caller.goal.id)
        .await
        .map_err(map_goal_error)?;
    let mut items = Vec::with_capacity(schedules.len());
    for schedule in schedules {
        let last_run = store
            .list_runs(schedule.id, 1)
            .await
            .map_err(map_goal_error)?
            .into_iter()
            .next();
        items.push(schedule_json(&schedule, last_run.as_ref()));
    }
    serde_json::to_string_pretty(&json!({"schedules": items}))
        .map_err(|error| ToolError::Failed(format!("could not encode the schedules: {error}")))
}

async fn schedule_update(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "schedule_update")?;
    let raw_id = required_string(args, "id")?;
    let schedule_id: ScheduleId = raw_id
        .parse()
        .map_err(|_| ToolError::Failed("id must be a schedule id".to_owned()))?;
    let github = optional_github(args, "github")?;
    if let Some(Some(trigger)) = &github {
        check_github_access(state, caller, trigger).await?;
    }
    let saved = GoalScheduleStore::new(state.db.clone())
        .update_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            schedule_id,
            UpdateGoalSchedule {
                title: optional_string(args, "title")?,
                cron: optional_nullable_string(args, "cron")?,
                prompt: optional_string(args, "prompt")?,
                enabled: optional_bool(args, "enabled")?,
                webhook: optional_bool(args, "webhook")?,
                github,
            },
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    let last_run = GoalScheduleStore::new(state.db.clone())
        .list_runs(saved.schedule.id, 1)
        .await
        .map_err(map_goal_error)?
        .into_iter()
        .next();
    schedule_result_text(&saved.schedule, last_run.as_ref())
}

async fn schedule_delete(
    state: &AppState,
    caller: &ToolCaller,
    args: &Map<String, Value>,
) -> Result<String, ToolError> {
    ensure_role(caller, GoalRole::Orchestrator, "schedule_delete")?;
    let raw_id = required_string(args, "id")?;
    let schedule_id: ScheduleId = raw_id
        .parse()
        .map_err(|_| ToolError::Failed("id must be a schedule id".to_owned()))?;
    GoalScheduleStore::new(state.db.clone())
        .delete_audited(
            caller.org,
            AuditActor::Agent(caller.session_id),
            caller.goal.id,
            schedule_id,
            &context_for(caller),
        )
        .await
        .map_err(map_goal_error)?;
    Ok(format!("deleted schedule {schedule_id}"))
}

/// Runs one goal board tool and returns its text result.
pub(crate) async fn call(
    state: &AppState,
    caller: &ToolCaller,
    name: &str,
    arguments: Value,
) -> Result<String, ToolError> {
    let args = args_object(&arguments)?;
    match name {
        "board_read" => board_read(state, caller).await,
        "pull_request_open" => pull_request_open(state, caller, &args).await,
        "issue_create" => issue_create(state, caller, &args).await,
        "issue_comment" => issue_comment(state, caller, &args).await,
        "task_create" => task_create(state, caller, &args).await,
        "task_update" => task_update(state, caller, &args).await,
        "agent_start" => agent_start(state, caller, &args).await,
        "agent_message" => agent_message(state, caller, &args).await,
        "agent_stop" => agent_stop(state, caller, &args).await,
        "run_finish" => run_finish(state, caller, &args).await,
        "schedule_create" => schedule_create(state, caller, &args).await,
        "schedule_list" => schedule_list(state, caller).await,
        "schedule_update" => schedule_update(state, caller, &args).await,
        "schedule_delete" => schedule_delete(state, caller, &args).await,
        "task_report" => task_report(state, caller, &args).await,
        "ask_orchestrator" => ask_orchestrator(state, caller, &args).await,
        other => Err(ToolError::Unknown(other.to_owned())),
    }
}
