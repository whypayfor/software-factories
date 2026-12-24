//! Postgres-backed goals, members, tasks and goal agents.

pub use sf_core::ids::{GoalId, GoalTaskId, PullRequestId};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};
use sf_core::{
    authz::Principal,
    compute::{BootSource, ComputerSpec, EgressPolicy, IsolationLevel, Resources, Retention},
    ids::{ComputerId, JobId, OrgId, PoolId, ProjectId, RunId, SessionId, UserId},
    policy::Policy,
    session::{Session, SessionStatus},
    store::{StoreError, StoreResult},
};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    minions::MinionId,
    pool::{Db, store_error},
    state_periods::{GOAL_ACTIVE_COMPUTE_MS, GOAL_RUN_ACTIVE_COMPUTE_MS},
};

const MAX_NAME_CHARS: usize = 200;
const MAX_TASK_TITLE_CHARS: usize = 500;
const FRESH_TTL_SECS: u64 = 12 * 60 * 60;
const SHARED_IDLE_SUSPEND_SECS: u64 = 1800;
const MAX_WAKEUP_RESULT_CHARS: usize = 2000;
const MAX_WAKEUP_LAST_MESSAGE_CHARS: usize = 1000;
const MAX_GOAL_MESSAGE_BYTES: usize = 32 * 1024;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

/// Errors from goal operations.
#[derive(Debug, thiserror::Error)]
pub enum GoalError {
    /// The goal, task or member does not exist.
    #[error("not found")]
    NotFound,
    /// The action conflicts with current state or a limit.
    #[error("{0}")]
    Conflict(String),
    /// The request is invalid.
    #[error("{0}")]
    BadRequest(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for GoalError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Store(other),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown {kind}: {value}")]
struct UnknownGoalValue {
    kind: &'static str,
    value: String,
}

fn unknown(kind: &'static str, value: &str) -> GoalError {
    GoalError::Store(StoreError::Backend(Box::new(UnknownGoalValue {
        kind,
        value: value.to_owned(),
    })))
}

/// Who can see a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalVisibility {
    /// Only the creator and goal managers.
    Private,
    /// Goal members and viewers of all goals.
    Shared,
}

impl GoalVisibility {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Shared => "shared",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "private" => Ok(Self::Private),
            "shared" => Ok(Self::Shared),
            other => Err(unknown("goal visibility", other)),
        }
    }
}

/// Lifecycle state of a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalStatus {
    /// Accepting new agents.
    Active,
    /// No new agents start, running ones finish.
    Paused,
    /// Finished.
    Done,
    /// Archived for good.
    Archived,
}

impl GoalStatus {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Archived => "archived",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "done" => Ok(Self::Done),
            "archived" => Ok(Self::Archived),
            other => Err(unknown("goal status", other)),
        }
    }
}

/// Where a goal agent's computer comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placement {
    /// A new ephemeral computer per agent.
    Fresh,
    /// The goal's persistent shared computer.
    Shared,
}

impl Placement {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Shared => "shared",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "fresh" => Ok(Self::Fresh),
            "shared" => Ok(Self::Shared),
            other => Err(unknown("placement", other)),
        }
    }
}

/// Status of a goal task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    /// Not started.
    Todo,
    /// An agent is working on it.
    InProgress,
    /// Waiting on something.
    Blocked,
    /// An agent finished and a person should review.
    InReview,
    /// Finished.
    Done,
    /// Cancelled.
    Cancelled,
}

impl TaskStatus {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::InReview => "in_review",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "todo" => Ok(Self::Todo),
            "in_progress" => Ok(Self::InProgress),
            "blocked" => Ok(Self::Blocked),
            "in_review" => Ok(Self::InReview),
            "done" => Ok(Self::Done),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(unknown("task status", other)),
        }
    }
}

/// The role a session holds on a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalRole {
    /// The goal's orchestrator session.
    Orchestrator,
    /// An agent working on a task.
    Agent,
}

impl GoalRole {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Orchestrator => "orchestrator",
            Self::Agent => "agent",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "orchestrator" => Ok(Self::Orchestrator),
            "agent" => Ok(Self::Agent),
            other => Err(unknown("goal role", other)),
        }
    }
}

/// What queued a wake-up for a goal's orchestrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WakeupKind {
    /// A goal agent finished a turn and became idle.
    AgentIdle,
    /// A goal agent ended.
    AgentEnded,
    /// A goal agent reported the status of its task.
    TaskReport,
    /// A goal agent asked the orchestrator a question.
    Question,
    /// A person changed a task through the HTTP API.
    TaskChanged,
    /// A person changed the goal's status or limits through the HTTP API.
    GoalChanged,
    /// A person sent a message to the goal's thread.
    Message,
    /// A pull request tracked on the goal changed.
    PullRequestChanged,
    /// A goal schedule fired.
    Schedule,
}

impl WakeupKind {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgentIdle => "agent_idle",
            Self::AgentEnded => "agent_ended",
            Self::TaskReport => "task_report",
            Self::Question => "question",
            Self::TaskChanged => "task_changed",
            Self::GoalChanged => "goal_changed",
            Self::Message => "message",
            Self::PullRequestChanged => "pull_request_changed",
            Self::Schedule => "schedule",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "agent_idle" => Ok(Self::AgentIdle),
            "agent_ended" => Ok(Self::AgentEnded),
            "task_report" => Ok(Self::TaskReport),
            "question" => Ok(Self::Question),
            "task_changed" => Ok(Self::TaskChanged),
            "goal_changed" => Ok(Self::GoalChanged),
            "message" => Ok(Self::Message),
            "pull_request_changed" => Ok(Self::PullRequestChanged),
            "schedule" => Ok(Self::Schedule),
            other => Err(unknown("wake-up kind", other)),
        }
    }
}

/// Truncates a result for a wake-up, pointing the reader at `board_read`.
#[must_use]
pub fn truncate_wakeup_result(result: &str) -> String {
    if result.chars().count() <= MAX_WAKEUP_RESULT_CHARS {
        return result.to_owned();
    }
    let truncated: String = result.chars().take(MAX_WAKEUP_RESULT_CHARS).collect();
    format!("{truncated}… (truncated; call board_read for the full result)")
}

/// Task counts by status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskCounts {
    /// Tasks still to do.
    pub todo: i64,
    /// Tasks in progress.
    pub in_progress: i64,
    /// Blocked tasks.
    pub blocked: i64,
    /// Tasks waiting for review.
    pub in_review: i64,
    /// Done tasks.
    pub done: i64,
    /// Cancelled tasks.
    pub cancelled: i64,
}

impl TaskCounts {
    pub(crate) fn add(&mut self, status: TaskStatus, count: i64) {
        match status {
            TaskStatus::Todo => self.todo = count,
            TaskStatus::InProgress => self.in_progress = count,
            TaskStatus::Blocked => self.blocked = count,
            TaskStatus::InReview => self.in_review = count,
            TaskStatus::Done => self.done = count,
            TaskStatus::Cancelled => self.cancelled = count,
        }
    }
}

/// Summary counts for one goal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GoalCounts {
    /// Tasks grouped by status.
    pub tasks: TaskCounts,
    /// Sessions on the goal whose status is not terminal.
    pub agents_running: i64,
    /// Sum of session costs in micro-dollars.
    pub cost_micros: i64,
    /// Running time of the goal's computers in milliseconds, or `None` when
    /// a computer predates state period recording.
    pub active_compute_ms: Option<i64>,
}

/// One member of a goal with their display fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalMemberRecord {
    /// Member user.
    pub user: UserId,
    /// User display name.
    pub display_name: String,
    /// User email.
    pub email: String,
    /// User who added the member.
    pub added_by: Option<UserId>,
    /// Time the member was added.
    pub added_at: OffsetDateTime,
}

/// The open run of a goal with its current cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentGoalRun {
    /// Run number within the goal.
    pub number: i32,
    /// Run title.
    pub title: String,
    /// When the run opened.
    pub started_at: OffsetDateTime,
    /// Cost of the run so far in micro-dollars.
    pub cost_micros: i64,
    /// Running time of the goal's computers within the run in milliseconds,
    /// or `None` when a computer predates state period recording.
    pub active_compute_ms: Option<i64>,
}

/// A goal row with its members and counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalRecord {
    /// Goal id.
    pub id: GoalId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Display name.
    pub name: String,
    /// Visibility.
    pub visibility: GoalVisibility,
    /// Minion the goal runs as, required for shared goals.
    pub minion_id: Option<MinionId>,
    /// Lifecycle status.
    pub status: GoalStatus,
    /// Prebuilt image reference, or `None` for the default image.
    pub image: Option<String>,
    /// Model for the orchestrator, or `None` for the default.
    pub orchestrator_model: Option<String>,
    /// Default placement for agents.
    pub default_placement: Placement,
    /// Maximum live agents.
    pub max_agents: i32,
    /// Total spend cap in micro-dollars.
    pub max_cost_micros: Option<i64>,
    /// Spend cap per run in micro-dollars.
    pub max_run_cost_micros: Option<i64>,
    /// Persistent computer shared by shared-placement agents.
    pub shared_computer_id: Option<ComputerId>,
    /// Next task number to allocate.
    pub next_task_number: i32,
    /// User who created the goal.
    pub created_by: UserId,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last update time.
    pub updated_at: OffsetDateTime,
    /// When the goal was closed.
    pub closed_at: Option<OffsetDateTime>,
    /// Members of the goal.
    pub members: Vec<GoalMemberRecord>,
    /// Task and agent counts.
    pub counts: GoalCounts,
    /// Open run, when one exists.
    pub current_run: Option<CurrentGoalRun>,
    /// Total number of runs of the goal.
    pub run_count: i64,
    /// Earliest next firing among enabled schedules.
    pub next_run_at: Option<OffsetDateTime>,
}

/// Fields needed to create a goal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGoal {
    /// Owning project.
    pub project_id: ProjectId,
    /// Display name.
    pub name: String,
    /// Visibility.
    pub visibility: GoalVisibility,
    /// Minion id for a shared goal.
    pub minion_id: Option<MinionId>,
    /// Prebuilt image reference.
    pub image: Option<String>,
    /// Model for the orchestrator, or `None` for the default.
    pub orchestrator_model: Option<String>,
    /// Default placement for agents.
    pub default_placement: Placement,
    /// Maximum live agents.
    pub max_agents: i32,
    /// Total spend cap in micro-dollars.
    pub max_cost_micros: Option<i64>,
    /// Spend cap per run in micro-dollars.
    pub max_run_cost_micros: Option<i64>,
}

/// Fields to change on a goal. Omitted fields stay unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateGoal {
    /// New display name.
    pub name: Option<String>,
    /// New status.
    pub status: Option<GoalStatus>,
    /// New default placement.
    pub default_placement: Option<Placement>,
    /// New maximum live agents.
    pub max_agents: Option<i32>,
    /// New spend cap; `Some(None)` clears it.
    pub max_cost_micros: Option<Option<i64>>,
    /// New per-run spend cap; `Some(None)` clears it.
    pub max_run_cost_micros: Option<Option<i64>>,
    /// New image; `Some(None)` clears it.
    pub image: Option<Option<String>>,
    /// New orchestrator model; `Some(None)` clears it.
    pub orchestrator_model: Option<Option<String>>,
}

/// The agent working on a task, when one is assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskAgentRecord {
    /// Session id.
    pub session_id: SessionId,
    /// Session status.
    pub status: SessionStatus,
}

/// A task on a goal board.
#[derive(Debug, Clone, PartialEq)]
pub struct GoalTaskRecord {
    /// Task id.
    pub id: GoalTaskId,
    /// Owning goal.
    pub goal_id: GoalId,
    /// Number within the goal.
    pub number: i32,
    /// Title.
    pub title: String,
    /// Description.
    pub description: String,
    /// Current status.
    pub status: TaskStatus,
    /// Ordering position.
    pub position: f64,
    /// Result handed back by the agent.
    pub result: String,
    /// Session working on the task.
    pub session_id: Option<SessionId>,
    /// User who created the task.
    pub created_by_user_id: Option<UserId>,
    /// Session that created the task.
    pub created_by_session_id: Option<SessionId>,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// Last update time.
    pub updated_at: OffsetDateTime,
    /// Numbers of tasks this task depends on.
    pub depends_on: Vec<i32>,
    /// Live agent working on the task, when any.
    pub agent: Option<TaskAgentRecord>,
    /// Latest tracked pull request for the task, when any.
    pub pull_request: Option<crate::pull_requests::GoalTaskPullRequestRecord>,
    /// Run number the task was created in, when a run was open.
    pub run_number: Option<i32>,
}

/// Fields needed to create a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGoalTask {
    /// Title.
    pub title: String,
    /// Description.
    pub description: String,
    /// Task numbers this task depends on.
    pub depends_on: Vec<i32>,
    /// Task number to place this task after.
    pub after: Option<i32>,
}

/// Fields to change on a task.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateGoalTask {
    /// New title.
    pub title: Option<String>,
    /// New description.
    pub description: Option<String>,
    /// New status.
    pub status: Option<TaskStatus>,
    /// New result.
    pub result: Option<String>,
    /// Replacement dependency numbers.
    pub depends_on: Option<Vec<i32>>,
    /// Task number to reorder this task after.
    pub after: Option<i32>,
}

/// A goal session as shown in the agents list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalAgentRecord {
    /// Session id.
    pub id: SessionId,
    /// Role on the goal.
    pub role: GoalRole,
    /// Session title.
    pub title: String,
    /// Session status.
    pub status: SessionStatus,
    /// Model as `provider/model`.
    pub model: String,
    /// Task number the session is tied to.
    pub task_number: Option<i32>,
    /// Computer the session runs on.
    pub computer_id: Option<ComputerId>,
    /// Placement used for the computer.
    pub placement: Placement,
    /// Spend in micro-dollars.
    pub cost_micros: i64,
    /// Creation time.
    pub created_at: OffsetDateTime,
    /// End time, once terminal.
    pub ended_at: Option<OffsetDateTime>,
}

/// Everything needed to start an agent on a goal.
#[derive(Debug, Clone, PartialEq)]
pub struct StartGoalAgent {
    /// Placement to use.
    pub placement: Placement,
    /// Who creates the session and computer.
    pub created_by: Principal,
    /// Person who requested it, when acting as a minion.
    pub requested_by: Option<UserId>,
    /// Standing instructions stored with the session.
    pub instructions: String,
    /// ACP agent name.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Session title.
    pub title: String,
    /// Base policy before applying the remaining spend cap.
    pub policy: Policy,
    /// Optional first prompt.
    pub prompt: Option<String>,
    /// Task number to start on.
    pub task_number: Option<i32>,
    /// Boot source for a newly created computer.
    pub boot: BootSource,
    /// Resources for a newly created computer.
    pub resources: Resources,
    /// Egress policy for a newly created computer.
    pub egress: EgressPolicy,
    /// Minimum isolation for a newly created computer.
    pub min_isolation: IsolationLevel,
}

/// Result of starting a goal agent.
#[derive(Debug, Clone, PartialEq)]
pub struct StartedAgent {
    /// The created session.
    pub session: Session,
    /// The computer the session runs on.
    pub computer_id: ComputerId,
    /// Placement that was used.
    pub placement: Placement,
    /// Task number the session was tied to.
    pub task_number: Option<i32>,
}

/// One part of a combined goal prompt sent to the orchestrator.
pub use sf_core::session::UserMessagePart as GoalPromptPart;

/// An orchestrator session in a goal thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalThreadSession {
    /// Session id.
    pub id: SessionId,
    /// Current status.
    pub status: SessionStatus,
    /// When the session started.
    pub started_at: OffsetDateTime,
    /// When the session ended.
    pub ended_at: Option<OffsetDateTime>,
}

/// What kind of entry a goal thread row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoalMessageKind {
    /// A message written by a person.
    Message,
    /// A scheduled firing delivered to the thread.
    Schedule,
}

impl GoalMessageKind {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Schedule => "schedule",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, GoalError> {
        match value {
            "message" => Ok(Self::Message),
            "schedule" => Ok(Self::Schedule),
            other => Err(unknown("goal message kind", other)),
        }
    }
}

/// A message or scheduled firing in a goal thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalMessageRecord {
    /// Wake-up row id.
    pub id: i64,
    /// Entry kind.
    pub kind: GoalMessageKind,
    /// Author user id, when it came from a person.
    pub author: Option<UserId>,
    /// Author display name, or the schedule title for a scheduled firing.
    pub author_name: String,
    /// Message text.
    pub text: String,
    /// Schedule that fired this entry, when it came from a schedule.
    pub schedule_id: Option<crate::goal_schedules::ScheduleId>,
    /// Schedule title, when it came from a schedule.
    pub schedule_title: Option<String>,
    /// When the message was posted.
    pub created_at: OffsetDateTime,
}

/// An orchestrator session created with the first message.
#[derive(Debug, Clone, PartialEq)]
pub struct StartedOrchestrator {
    /// The created session.
    pub session: Session,
    /// The shared computer it runs on.
    pub computer_id: ComputerId,
    /// Whether the shared computer already existed.
    pub existing_computer: bool,
}

/// Result of posting a message to a goal thread.
#[derive(Debug, Clone, PartialEq)]
pub struct PostedGoalMessage {
    /// The stored message.
    pub message: GoalMessageRecord,
    /// The orchestrator started for it, when this message created one.
    pub orchestrator: Option<StartedOrchestrator>,
}

/// A Postgres-backed repository for goal boards.
#[derive(Clone)]
pub struct GoalStore {
    db: Db,
}

impl GoalStore {
    /// Creates a goal repository backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns one goal in `org`, including members and counts.
    pub async fn get(&self, org: OrgId, id: GoalId) -> Result<Option<GoalRecord>, GoalError> {
        let row = sqlx::query(
            "SELECT id, org_id, project_id, name, visibility, minion_id, status, image,
                    orchestrator_model, default_placement, max_agents, max_cost_micros,
                    max_run_cost_micros, shared_computer_id, next_task_number, created_by,
                    created_at, updated_at, closed_at
             FROM goals
             WHERE id = $1 AND org_id = $2",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut goal = goal_base_from_row(&row)?;
        self.fill_goal(&mut goal).await?;
        Ok(Some(goal))
    }

    /// Lists goals in `project`, newest first.
    pub async fn list_for_project(&self, project: ProjectId) -> Result<Vec<GoalRecord>, GoalError> {
        let rows = sqlx::query(
            "SELECT id, org_id, project_id, name, visibility, minion_id, status, image,
                    orchestrator_model, default_placement, max_agents, max_cost_micros,
                    max_run_cost_micros, shared_computer_id, next_task_number, created_by,
                    created_at, updated_at, closed_at
             FROM goals
             WHERE project_id = $1
             ORDER BY created_at DESC, id DESC",
        )
        .bind(project.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut goals = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut goal = goal_base_from_row(row)?;
            self.fill_goal(&mut goal).await?;
            goals.push(goal);
        }
        Ok(goals)
    }

    async fn fill_goal(&self, goal: &mut GoalRecord) -> Result<(), GoalError> {
        goal.members = self.members_for(goal.id).await?;
        goal.counts = self.counts_for(goal.id).await?;
        goal.run_count =
            sqlx::query_scalar("SELECT count(*)::bigint FROM goal_runs WHERE goal_id = $1")
                .bind(goal.id.as_uuid())
                .fetch_one(self.db.pool())
                .await
                .store()?;
        let current_run_sql = format!(
            "SELECT r.number, r.title, r.started_at,
                    CASE
                        WHEN r.cost_end_micros IS NOT NULL THEN
                            r.cost_end_micros - r.cost_start_micros
                        ELSE (SELECT COALESCE(sum(s.cost_micros), 0)::bigint
                              FROM sessions s WHERE s.goal_id = r.goal_id)
                             - r.cost_start_micros
                    END AS cost_micros,
                    {GOAL_RUN_ACTIVE_COMPUTE_MS} AS active_compute_ms
             FROM goal_runs r
             WHERE r.goal_id = $1 AND r.status = 'running'
             ORDER BY r.number DESC
             LIMIT 1"
        );
        let run = sqlx::query(sqlx::AssertSqlSafe(current_run_sql))
            .bind(goal.id.as_uuid())
            .fetch_optional(self.db.pool())
            .await
            .store()?;
        goal.current_run = match run {
            Some(row) => Some(CurrentGoalRun {
                number: row.try_get("number").store()?,
                title: row.try_get("title").store()?,
                started_at: row.try_get("started_at").store()?,
                cost_micros: row.try_get("cost_micros").store()?,
                active_compute_ms: row.try_get("active_compute_ms").store()?,
            }),
            None => None,
        };
        goal.next_run_at = sqlx::query_scalar(
            "SELECT min(next_run_at)
             FROM goal_schedules
             WHERE goal_id = $1 AND enabled AND next_run_at IS NOT NULL",
        )
        .bind(goal.id.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    async fn members_for(&self, goal_id: GoalId) -> Result<Vec<GoalMemberRecord>, GoalError> {
        let rows = sqlx::query(
            "SELECT m.user_id, u.display_name, u.email, m.added_by, m.added_at
             FROM goal_members m
             JOIN users u ON u.id = m.user_id
             WHERE m.goal_id = $1
             ORDER BY u.display_name, m.user_id",
        )
        .bind(goal_id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut members = Vec::with_capacity(rows.len());
        for row in &rows {
            members.push(GoalMemberRecord {
                user: UserId::from_uuid(row.try_get::<Uuid, _>("user_id").store()?),
                display_name: row.try_get("display_name").store()?,
                email: row.try_get("email").store()?,
                added_by: row
                    .try_get::<Option<Uuid>, _>("added_by")
                    .store()?
                    .map(UserId::from_uuid),
                added_at: row.try_get("added_at").store()?,
            });
        }
        Ok(members)
    }

    async fn counts_for(&self, goal_id: GoalId) -> Result<GoalCounts, GoalError> {
        let rows = sqlx::query(
            "SELECT status, count(*)::bigint AS count
             FROM goal_tasks
             WHERE goal_id = $1
             GROUP BY status",
        )
        .bind(goal_id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut tasks = TaskCounts::default();
        for row in &rows {
            let status_name: String = row.try_get("status").store()?;
            let status = TaskStatus::from_db(&status_name)?;
            let count: i64 = row.try_get("count").store()?;
            tasks.add(status, count);
        }
        let totals_sql = format!(
            "SELECT count(*) FILTER (
                        WHERE status NOT IN ('completed', 'cancelled', 'failed')
                          AND goal_role = 'agent'
                    )::bigint AS agents_running,
                    COALESCE(sum(cost_micros), 0)::bigint AS cost_micros,
                    {GOAL_ACTIVE_COMPUTE_MS} AS active_compute_ms
             FROM sessions
             WHERE goal_id = $1"
        );
        let totals = sqlx::query(sqlx::AssertSqlSafe(totals_sql))
            .bind(goal_id.as_uuid())
            .fetch_one(self.db.pool())
            .await
            .store()?;
        Ok(GoalCounts {
            tasks,
            agents_running: totals.try_get("agents_running").store()?,
            cost_micros: totals.try_get("cost_micros").store()?,
            active_compute_ms: totals.try_get("active_compute_ms").store()?,
        })
    }

    /// Creates a goal and its creator membership, recording the change.
    pub async fn create_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        created_by: UserId,
        new: NewGoal,
        context: &AuditContext,
    ) -> Result<GoalRecord, GoalError> {
        let name = validate_goal_name(&new.name)?;
        let orchestrator_model = new
            .orchestrator_model
            .as_deref()
            .map(validate_orchestrator_model)
            .transpose()?;
        validate_max_agents(new.max_agents)?;
        if let Some(cost) = new.max_cost_micros
            && cost < 0
        {
            return Err(GoalError::BadRequest(
                "max_cost_micros must not be negative".to_owned(),
            ));
        }
        if let Some(cost) = new.max_run_cost_micros
            && cost < 0
        {
            return Err(GoalError::BadRequest(
                "max_run_cost_micros must not be negative".to_owned(),
            ));
        }
        match (new.visibility, new.minion_id) {
            (GoalVisibility::Shared, None) => {
                return Err(GoalError::BadRequest(
                    "shared goals require a minion".to_owned(),
                ));
            }
            (GoalVisibility::Private, Some(_)) => {
                return Err(GoalError::BadRequest(
                    "private goals must not name a minion".to_owned(),
                ));
            }
            _ => {}
        }
        let id = GoalId::new();
        let mut tx = self.db.pool().begin().await.store()?;
        sqlx::query(
            "INSERT INTO goals
             (id, org_id, project_id, name, visibility, minion_id, status, image,
              orchestrator_model, default_placement, max_agents, max_cost_micros,
              max_run_cost_micros, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, 'active', $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(new.project_id.as_uuid())
        .bind(&name)
        .bind(new.visibility.as_str())
        .bind(new.minion_id.map(|value| value.as_uuid()))
        .bind(&new.image)
        .bind(&orchestrator_model)
        .bind(new.default_placement.as_str())
        .bind(new.max_agents)
        .bind(new.max_cost_micros)
        .bind(new.max_run_cost_micros)
        .bind(created_by.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "INSERT INTO goal_members (goal_id, user_id, added_by)
             VALUES ($1, $2, $2)",
        )
        .bind(id.as_uuid())
        .bind(created_by.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalCreated,
                &id.to_string(),
                json!({
                    "name": name,
                    "visibility": new.visibility.as_str(),
                    "minion_id": new.minion_id.map(|value| value.to_string()),
                    "image": new.image,
                    "orchestrator_model": orchestrator_model,
                    "default_placement": new.default_placement.as_str(),
                    "max_agents": new.max_agents,
                    "max_cost_micros": new.max_cost_micros,
                    "max_run_cost_micros": new.max_run_cost_micros,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.get(org, id).await?.ok_or(GoalError::NotFound)
    }

    /// Updates the given fields of a goal and records what changed.
    pub async fn update_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: GoalId,
        update: UpdateGoal,
        context: &AuditContext,
    ) -> Result<GoalRecord, GoalError> {
        if let Some(name) = &update.name {
            let _ = validate_goal_name(name)?;
        }
        if let Some(max_agents) = update.max_agents {
            validate_max_agents(max_agents)?;
        }
        if let Some(Some(cost)) = update.max_cost_micros
            && cost < 0
        {
            return Err(GoalError::BadRequest(
                "max_cost_micros must not be negative".to_owned(),
            ));
        }
        if let Some(Some(cost)) = update.max_run_cost_micros
            && cost < 0
        {
            return Err(GoalError::BadRequest(
                "max_run_cost_micros must not be negative".to_owned(),
            ));
        }
        let orchestrator_model_update = match &update.orchestrator_model {
            Some(Some(model)) => Some(Some(validate_orchestrator_model(model)?)),
            Some(None) => Some(None),
            None => None,
        };
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT id, org_id, project_id, name, visibility, minion_id, status, image,
                    orchestrator_model, default_placement, max_agents, max_cost_micros,
                    max_run_cost_micros, shared_computer_id, next_task_number, created_by,
                    created_at, updated_at, closed_at
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let existing = goal_base_from_row(&row)?;
        let new_name = match &update.name {
            Some(name) => validate_goal_name(name)?,
            None => existing.name.clone(),
        };
        let new_status = update.status.unwrap_or(existing.status);
        let new_placement = update
            .default_placement
            .unwrap_or(existing.default_placement);
        let new_max_agents = update.max_agents.unwrap_or(existing.max_agents);
        let new_max_cost = match update.max_cost_micros {
            Some(value) => value,
            None => existing.max_cost_micros,
        };
        let new_max_run_cost = match update.max_run_cost_micros {
            Some(value) => value,
            None => existing.max_run_cost_micros,
        };
        let new_image = match update.image {
            Some(value) => value,
            None => existing.image.clone(),
        };
        let new_orchestrator_model = match orchestrator_model_update {
            Some(value) => value,
            None => existing.orchestrator_model.clone(),
        };
        let mut changed = Vec::new();
        if new_name != existing.name {
            changed.push("name");
        }
        if new_status != existing.status {
            changed.push("status");
        }
        if new_placement != existing.default_placement {
            changed.push("default_placement");
        }
        if new_max_agents != existing.max_agents {
            changed.push("max_agents");
        }
        if new_max_cost != existing.max_cost_micros {
            changed.push("max_cost_micros");
        }
        if new_max_run_cost != existing.max_run_cost_micros {
            changed.push("max_run_cost_micros");
        }
        if new_image != existing.image {
            changed.push("image");
        }
        if new_orchestrator_model != existing.orchestrator_model {
            changed.push("orchestrator_model");
        }
        if changed.is_empty() {
            tx.commit().await.store()?;
            return self.get(org, id).await?.ok_or(GoalError::NotFound);
        }
        sqlx::query(
            "UPDATE goals
             SET name = $2,
                 status = $3,
                 default_placement = $4,
                 max_agents = $5,
                 max_cost_micros = $6,
                 image = $7,
                 orchestrator_model = $8,
                 max_run_cost_micros = $9,
                 updated_at = now(),
                 closed_at = CASE
                     WHEN $3 IN ('done', 'archived') THEN COALESCE(closed_at, now())
                     ELSE NULL
                 END
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .bind(&new_name)
        .bind(new_status.as_str())
        .bind(new_placement.as_str())
        .bind(new_max_agents)
        .bind(new_max_cost)
        .bind(&new_image)
        .bind(&new_orchestrator_model)
        .bind(new_max_run_cost)
        .execute(&mut *tx)
        .await
        .store()?;
        let mut before = serde_json::Map::new();
        let mut after = serde_json::Map::new();
        if new_name != existing.name {
            before.insert("name".to_owned(), json!(existing.name));
            after.insert("name".to_owned(), json!(new_name));
        }
        if new_status != existing.status {
            before.insert("status".to_owned(), json!(existing.status.as_str()));
            after.insert("status".to_owned(), json!(new_status.as_str()));
        }
        if new_placement != existing.default_placement {
            before.insert(
                "default_placement".to_owned(),
                json!(existing.default_placement.as_str()),
            );
            after.insert(
                "default_placement".to_owned(),
                json!(new_placement.as_str()),
            );
        }
        if new_max_agents != existing.max_agents {
            before.insert("max_agents".to_owned(), json!(existing.max_agents));
            after.insert("max_agents".to_owned(), json!(new_max_agents));
        }
        if new_max_cost != existing.max_cost_micros {
            before.insert(
                "max_cost_micros".to_owned(),
                json!(existing.max_cost_micros),
            );
            after.insert("max_cost_micros".to_owned(), json!(new_max_cost));
        }
        if new_max_run_cost != existing.max_run_cost_micros {
            before.insert(
                "max_run_cost_micros".to_owned(),
                json!(existing.max_run_cost_micros),
            );
            after.insert("max_run_cost_micros".to_owned(), json!(new_max_run_cost));
        }
        if new_image != existing.image {
            before.insert("image".to_owned(), json!(existing.image));
            after.insert("image".to_owned(), json!(new_image));
        }
        if new_orchestrator_model != existing.orchestrator_model {
            before.insert(
                "orchestrator_model".to_owned(),
                json!(existing.orchestrator_model),
            );
            after.insert(
                "orchestrator_model".to_owned(),
                json!(new_orchestrator_model),
            );
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalUpdated,
                &id.to_string(),
                json!({
                    "changed": changed,
                    "before": Value::Object(before),
                    "after": Value::Object(after),
                }),
                context,
            )
            .await?;
        if new_status == GoalStatus::Archived && existing.status != GoalStatus::Archived {
            crate::goal_schedules::disable_schedules_on_archive(
                &mut tx, &self.db, org, id, actor, context,
            )
            .await?;
        }
        if matches!(new_status, GoalStatus::Done | GoalStatus::Archived) {
            crate::goal_schedules::close_open_run_tx(
                &self.db,
                &mut tx,
                org,
                id,
                crate::goal_schedules::GoalRunStatus::Unfinished,
                "",
                "",
                OffsetDateTime::now_utc(),
                actor,
                context,
            )
            .await?;
        }
        tx.commit().await.store()?;
        self.get(org, id).await?.ok_or(GoalError::NotFound)
    }

    /// Adds an org member to a shared goal. Returns whether the membership was new.
    pub async fn add_member_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: GoalId,
        user: UserId,
        added_by: Option<UserId>,
        context: &AuditContext,
    ) -> Result<bool, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT visibility
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let visibility_name: String = row.try_get("visibility").store()?;
        if GoalVisibility::from_db(&visibility_name)? != GoalVisibility::Shared {
            return Err(GoalError::BadRequest(
                "members are only available on shared goals".to_owned(),
            ));
        }
        ensure_user_member(&mut tx, org, user).await?;
        let result = sqlx::query(
            "INSERT INTO goal_members (goal_id, user_id, added_by)
             VALUES ($1, $2, $3)
             ON CONFLICT (goal_id, user_id) DO NOTHING",
        )
        .bind(id.as_uuid())
        .bind(user.as_uuid())
        .bind(added_by.map(|value| value.as_uuid()))
        .execute(&mut *tx)
        .await
        .store()?;
        let inserted = result.rows_affected() > 0;
        if inserted {
            AuditLog::new(self.db.clone())
                .record(
                    &mut tx,
                    Some(org),
                    actor,
                    AuditAction::GoalMemberAdded,
                    &id.to_string(),
                    json!({"user": user.to_string()}),
                    context,
                )
                .await?;
        }
        tx.commit().await.store()?;
        Ok(inserted)
    }

    /// Removes a member from a shared goal.
    pub async fn remove_member_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        id: GoalId,
        user: UserId,
        context: &AuditContext,
    ) -> Result<(), GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT visibility, created_by
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let visibility_name: String = row.try_get("visibility").store()?;
        if GoalVisibility::from_db(&visibility_name)? != GoalVisibility::Shared {
            return Err(GoalError::BadRequest(
                "members are only available on shared goals".to_owned(),
            ));
        }
        let creator = UserId::from_uuid(row.try_get::<Uuid, _>("created_by").store()?);
        if creator == user {
            return Err(GoalError::Conflict(
                "goal creator cannot be removed".to_owned(),
            ));
        }
        let result = sqlx::query(
            "DELETE FROM goal_members
             WHERE goal_id = $1 AND user_id = $2",
        )
        .bind(id.as_uuid())
        .bind(user.as_uuid())
        .execute(&mut *tx)
        .await
        .store()?;
        if result.rows_affected() == 0 {
            return Err(GoalError::NotFound);
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalMemberRemoved,
                &id.to_string(),
                json!({"user": user.to_string()}),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Lists tasks of a goal ordered by position.
    pub async fn list_tasks(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Vec<GoalTaskRecord>, GoalError> {
        let rows = sqlx::query(
            "SELECT t.id, t.goal_id, t.number, t.title, t.description, t.status,
                    t.position, t.result, t.session_id, t.created_by_user_id,
                    t.created_by_session_id, t.created_at, t.updated_at,
                    s.status AS agent_status, r.number AS run_number
             FROM goal_tasks t
             JOIN goals g ON g.id = t.goal_id
             LEFT JOIN sessions s ON s.id = t.session_id
             LEFT JOIN goal_runs r ON r.id = t.run_id
             WHERE t.goal_id = $1 AND g.org_id = $2
             ORDER BY t.position ASC, t.id ASC",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut tasks = Vec::with_capacity(rows.len());
        for row in &rows {
            tasks.push(task_from_row(row)?);
        }
        let deps = sqlx::query(
            "SELECT d.task_id, t.number AS depends_number
             FROM goal_task_deps d
             JOIN goal_tasks t ON t.id = d.depends_on_task_id
             WHERE t.goal_id = $1
             ORDER BY t.number ASC",
        )
        .bind(goal_id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut by_task: HashMap<Uuid, Vec<i32>> = HashMap::new();
        for row in &deps {
            let task_id: Uuid = row.try_get("task_id").store()?;
            let number: i32 = row.try_get("depends_number").store()?;
            by_task.entry(task_id).or_default().push(number);
        }
        for task in &mut tasks {
            task.depends_on = by_task.remove(&task.id.as_uuid()).unwrap_or_default();
        }
        self.attach_task_pull_requests(&mut tasks).await?;
        Ok(tasks)
    }

    async fn attach_task_pull_requests(
        &self,
        tasks: &mut [GoalTaskRecord],
    ) -> Result<(), GoalError> {
        if tasks.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|task| task.id.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT DISTINCT ON (task_id)
                    task_id, id, repo_full_name, number, title, state, url
             FROM goal_pull_requests
             WHERE task_id = ANY($1) AND state <> 'failed'
             ORDER BY task_id, created_at DESC, id DESC",
        )
        .bind(&ids)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut by_task: HashMap<Uuid, crate::pull_requests::GoalTaskPullRequestRecord> =
            HashMap::new();
        for row in &rows {
            let task_id: Uuid = row.try_get("task_id").store()?;
            let state_name: String = row.try_get("state").store()?;
            by_task.insert(
                task_id,
                crate::pull_requests::GoalTaskPullRequestRecord {
                    id: PullRequestId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                    repository: row.try_get("repo_full_name").store()?,
                    number: row.try_get("number").store()?,
                    title: row.try_get("title").store()?,
                    state: crate::pull_requests::PullRequestState::from_db(&state_name)?,
                    url: row.try_get("url").store()?,
                },
            );
        }
        for task in tasks {
            task.pull_request = by_task.remove(&task.id.as_uuid());
        }
        Ok(())
    }

    /// Creates a task, allocating its number in the goal transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_task_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        goal_id: GoalId,
        created_by_user_id: Option<UserId>,
        created_by_session_id: Option<SessionId>,
        new: NewGoalTask,
        context: &AuditContext,
    ) -> Result<GoalTaskRecord, GoalError> {
        let title = validate_task_title(&new.title)?;
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT next_task_number
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let number: i32 = row.try_get("next_task_number").store()?;
        let existing = load_number_ids(&mut tx, goal_id).await?;
        let mut dep_ids = Vec::new();
        let mut seen = BTreeSet::new();
        for dep in &new.depends_on {
            let dep_id = existing
                .get(dep)
                .copied()
                .ok_or_else(|| GoalError::BadRequest("unknown dependency task".to_owned()))?;
            if seen.insert(*dep) {
                dep_ids.push(dep_id);
            }
        }
        let position = compute_position(&mut tx, goal_id, None, new.after).await?;
        let id = GoalTaskId::new();
        sqlx::query(
            "UPDATE goals
             SET next_task_number = $2, updated_at = now()
             WHERE id = $1",
        )
        .bind(goal_id.as_uuid())
        .bind(number + 1)
        .execute(&mut *tx)
        .await
        .store()?;
        let run_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM goal_runs
             WHERE goal_id = $1 AND status = 'running'
             LIMIT 1",
        )
        .bind(goal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        sqlx::query(
            "INSERT INTO goal_tasks
             (id, goal_id, number, title, description, status, position, result,
              created_by_user_id, created_by_session_id, run_id)
             VALUES ($1, $2, $3, $4, $5, 'todo', $6, '', $7, $8, $9)",
        )
        .bind(id.as_uuid())
        .bind(goal_id.as_uuid())
        .bind(number)
        .bind(&title)
        .bind(&new.description)
        .bind(position)
        .bind(created_by_user_id.map(|value| value.as_uuid()))
        .bind(created_by_session_id.map(|value| value.as_uuid()))
        .bind(run_id)
        .execute(&mut *tx)
        .await
        .store()?;
        for dep_id in &dep_ids {
            sqlx::query(
                "INSERT INTO goal_task_deps (task_id, depends_on_task_id)
                 VALUES ($1, $2)",
            )
            .bind(id.as_uuid())
            .bind(dep_id)
            .execute(&mut *tx)
            .await
            .store()?;
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalTaskCreated,
                &goal_id.to_string(),
                json!({
                    "task_id": id.to_string(),
                    "number": number,
                    "title": title,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.task_by_number(org, goal_id, number)
            .await?
            .ok_or(GoalError::NotFound)
    }

    /// Updates a task and records what changed.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_task_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        goal_id: GoalId,
        number: i32,
        update: UpdateGoalTask,
        context: &AuditContext,
    ) -> Result<GoalTaskRecord, GoalError> {
        if let Some(title) = &update.title {
            let _ = validate_task_title(title)?;
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let goal_row = sqlx::query(
            "SELECT id
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let _ = goal_row;
        let row = sqlx::query(
            "SELECT t.id, t.goal_id, t.number, t.title, t.description, t.status,
                    t.position, t.result, t.session_id, t.created_by_user_id,
                    t.created_by_session_id, t.created_at, t.updated_at,
                    s.status AS agent_status, r.number AS run_number
             FROM goal_tasks t
             LEFT JOIN sessions s ON s.id = t.session_id
             LEFT JOIN goal_runs r ON r.id = t.run_id
             WHERE t.goal_id = $1 AND t.number = $2
             FOR UPDATE OF t",
        )
        .bind(goal_id.as_uuid())
        .bind(number)
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let existing = task_from_row(&row)?;
        let existing_deps = load_task_dep_numbers(&mut tx, existing.id).await?;
        let new_title = match &update.title {
            Some(title) => validate_task_title(title)?,
            None => existing.title.clone(),
        };
        let new_description = update
            .description
            .clone()
            .unwrap_or_else(|| existing.description.clone());
        let new_status = update.status.unwrap_or(existing.status);
        let new_result = update
            .result
            .clone()
            .unwrap_or_else(|| existing.result.clone());
        let mut new_deps = existing_deps.clone();
        let mut deps_changed = false;
        if let Some(numbers) = &update.depends_on {
            let existing_ids = load_number_ids(&mut tx, goal_id).await?;
            let mut seen = BTreeSet::new();
            let mut sorted = numbers.clone();
            sorted.sort_unstable();
            for dep in &sorted {
                if *dep == number {
                    return Err(GoalError::BadRequest(
                        "a task cannot depend on itself".to_owned(),
                    ));
                }
                if !existing_ids.contains_key(dep) {
                    return Err(GoalError::BadRequest("unknown dependency task".to_owned()));
                }
                seen.insert(*dep);
            }
            let mut normalized: Vec<i32> = seen.into_iter().collect();
            normalized.sort_unstable();
            let mut old_sorted = existing_deps.clone();
            old_sorted.sort_unstable();
            deps_changed = normalized != old_sorted;
            new_deps = normalized;
            if deps_changed && dependency_cycle(&mut tx, goal_id, existing.id, &new_deps).await? {
                return Err(GoalError::BadRequest("dependency cycle".to_owned()));
            }
        }
        let new_position = match update.after {
            Some(after) => {
                if after == number {
                    return Err(GoalError::BadRequest(
                        "a task cannot be placed after itself".to_owned(),
                    ));
                }
                compute_position(&mut tx, goal_id, Some(number), Some(after)).await?
            }
            None => existing.position,
        };
        let mut changed = Vec::new();
        if new_title != existing.title {
            changed.push("title");
        }
        if new_description != existing.description {
            changed.push("description");
        }
        if new_status != existing.status {
            changed.push("status");
        }
        if new_result != existing.result {
            changed.push("result");
        }
        if deps_changed {
            changed.push("depends_on");
        }
        if new_position != existing.position {
            changed.push("position");
        }
        if changed.is_empty() {
            tx.commit().await.store()?;
            return self
                .task_by_number(org, goal_id, number)
                .await?
                .ok_or(GoalError::NotFound);
        }
        sqlx::query(
            "UPDATE goal_tasks
             SET title = $2,
                 description = $3,
                 status = $4,
                 result = $5,
                 position = $6,
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(existing.id.as_uuid())
        .bind(&new_title)
        .bind(&new_description)
        .bind(new_status.as_str())
        .bind(&new_result)
        .bind(new_position)
        .execute(&mut *tx)
        .await
        .store()?;
        if deps_changed {
            sqlx::query("DELETE FROM goal_task_deps WHERE task_id = $1")
                .bind(existing.id.as_uuid())
                .execute(&mut *tx)
                .await
                .store()?;
            let ids = load_number_ids(&mut tx, goal_id).await?;
            for dep in &new_deps {
                if let Some(dep_id) = ids.get(dep) {
                    sqlx::query(
                        "INSERT INTO goal_task_deps (task_id, depends_on_task_id)
                         VALUES ($1, $2)",
                    )
                    .bind(existing.id.as_uuid())
                    .bind(dep_id)
                    .execute(&mut *tx)
                    .await
                    .store()?;
                }
            }
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalTaskUpdated,
                &goal_id.to_string(),
                json!({
                    "task_id": existing.id.to_string(),
                    "number": number,
                    "changed": changed,
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        self.task_by_number(org, goal_id, number)
            .await?
            .ok_or(GoalError::NotFound)
    }

    async fn task_by_number(
        &self,
        org: OrgId,
        goal_id: GoalId,
        number: i32,
    ) -> Result<Option<GoalTaskRecord>, GoalError> {
        let row = sqlx::query(
            "SELECT t.id, t.goal_id, t.number, t.title, t.description, t.status,
                    t.position, t.result, t.session_id, t.created_by_user_id,
                    t.created_by_session_id, t.created_at, t.updated_at,
                    s.status AS agent_status, r.number AS run_number
             FROM goal_tasks t
             JOIN goals g ON g.id = t.goal_id
             LEFT JOIN sessions s ON s.id = t.session_id
             LEFT JOIN goal_runs r ON r.id = t.run_id
             WHERE t.goal_id = $1 AND g.org_id = $2 AND t.number = $3",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .bind(number)
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut task = task_from_row(&row)?;
        task.depends_on = self.dep_numbers(task.id).await?;
        self.attach_task_pull_requests(std::slice::from_mut(&mut task))
            .await?;
        Ok(Some(task))
    }

    async fn dep_numbers(&self, task_id: GoalTaskId) -> Result<Vec<i32>, GoalError> {
        let rows = sqlx::query(
            "SELECT t.number
             FROM goal_task_deps d
             JOIN goal_tasks t ON t.id = d.depends_on_task_id
             WHERE d.task_id = $1
             ORDER BY t.number ASC",
        )
        .bind(task_id.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut numbers = Vec::with_capacity(rows.len());
        for row in &rows {
            numbers.push(row.try_get("number").store()?);
        }
        Ok(numbers)
    }

    /// Lists the sessions of a goal.
    pub async fn list_agents(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Vec<GoalAgentRecord>, GoalError> {
        let rows = sqlx::query(
            "SELECT s.id, s.goal_role, s.title, s.status, s.model,
                    t.number AS task_number, s.computer_id,
                    CASE WHEN c.persistent THEN 'shared' ELSE 'fresh' END AS placement,
                    s.cost_micros, s.created_at, s.ended_at
             FROM sessions s
             JOIN goals g ON g.id = s.goal_id
             LEFT JOIN goal_tasks t ON t.id = s.goal_task_id
             LEFT JOIN computers c ON c.id = s.computer_id
             WHERE s.goal_id = $1 AND g.org_id = $2
             ORDER BY s.created_at ASC, s.id ASC",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut agents = Vec::with_capacity(rows.len());
        for row in &rows {
            let role_name: String = row.try_get("goal_role").store()?;
            let status_name: String = row.try_get("status").store()?;
            let placement_name: String = row.try_get("placement").store()?;
            agents.push(GoalAgentRecord {
                id: SessionId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                role: GoalRole::from_db(&role_name)?,
                title: row.try_get("title").store()?,
                status: session_status_from_db(&status_name)?,
                model: row.try_get("model").store()?,
                task_number: row.try_get("task_number").store()?,
                computer_id: row
                    .try_get::<Option<Uuid>, _>("computer_id")
                    .store()?
                    .map(ComputerId::from_uuid),
                placement: Placement::from_db(&placement_name)?,
                cost_micros: row.try_get("cost_micros").store()?,
                created_at: row.try_get("created_at").store()?,
                ended_at: row.try_get("ended_at").store()?,
            });
        }
        Ok(agents)
    }

    /// Starts a goal agent session, enforcing limits and updating its task in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_agent_audited(
        &self,
        org: OrgId,
        goal_id: GoalId,
        actor: AuditActor,
        request: StartGoalAgent,
        context: &AuditContext,
    ) -> Result<StartedAgent, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let goal_row = sqlx::query(
            "SELECT project_id, status, max_agents, max_cost_micros, max_run_cost_micros,
                    shared_computer_id
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let project_id = ProjectId::from_uuid(goal_row.try_get::<Uuid, _>("project_id").store()?);
        let status_name: String = goal_row.try_get("status").store()?;
        if GoalStatus::from_db(&status_name)? != GoalStatus::Active {
            return Err(GoalError::Conflict("goal is not active".to_owned()));
        }
        let max_agents: i32 = goal_row.try_get("max_agents").store()?;
        let max_cost_micros: Option<i64> = goal_row.try_get("max_cost_micros").store()?;
        let max_run_cost_micros: Option<i64> = goal_row.try_get("max_run_cost_micros").store()?;
        let shared_computer_id = goal_row
            .try_get::<Option<Uuid>, _>("shared_computer_id")
            .store()?
            .map(ComputerId::from_uuid);
        let live_agents: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM sessions
             WHERE goal_id = $1
               AND goal_role = 'agent'
               AND status NOT IN ('completed', 'cancelled', 'failed')",
        )
        .bind(goal_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if live_agents >= i64::from(max_agents) {
            return Err(GoalError::Conflict("max_agents limit reached".to_owned()));
        }
        let cost_micros: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(cost_micros), 0)::bigint
             FROM sessions
             WHERE goal_id = $1",
        )
        .bind(goal_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if let Some(limit) = max_run_cost_micros {
            let open_run_cost_start: Option<i64> = sqlx::query_scalar(
                "SELECT cost_start_micros
                 FROM goal_runs
                 WHERE goal_id = $1 AND status = 'running'
                 LIMIT 1",
            )
            .bind(goal_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?;
            if open_run_cost_start.is_some_and(|start| cost_micros.saturating_sub(start) >= limit) {
                return Err(GoalError::Conflict(
                    "max_run_cost_micros limit reached".to_owned(),
                ));
            }
        }
        let mut policy = request.policy.clone();
        if let Some(limit) = max_cost_micros {
            if cost_micros >= limit {
                return Err(GoalError::Conflict(
                    "max_cost_micros limit reached".to_owned(),
                ));
            }
            let remaining = limit - cost_micros;
            let remaining = u64::try_from(remaining).unwrap_or(0);
            policy.max_session_cost_micros = Some(match policy.max_session_cost_micros {
                Some(current) => current.min(remaining),
                None => remaining,
            });
        }
        let task_id = match request.task_number {
            Some(number) => Some(lock_available_task(&mut tx, goal_id, number).await?),
            None => None,
        };
        let (computer_id, existing_computer) = match request.placement {
            Placement::Fresh => {
                let computer_id = insert_goal_computer(
                    &mut tx, &self.db, org, project_id, goal_id, &request, true, false, context,
                )
                .await?;
                (computer_id, false)
            }
            Placement::Shared => {
                ensure_shared_computer(
                    &mut tx,
                    &self.db,
                    org,
                    project_id,
                    goal_id,
                    shared_computer_id,
                    &request,
                    context,
                )
                .await?
            }
        };
        let session_id = SessionId::new();
        let policy_value =
            serde_json::to_value(&policy).map_err(|error| StoreError::Backend(Box::new(error)))?;
        let (user_id, service_account_id) = principal_columns(request.created_by);
        let row = sqlx::query(
            "INSERT INTO sessions
             (id, org_id, project_id, computer_id, created_by_user_id,
              created_by_service_account_id, requested_by_user_id, instructions,
              agent, model, status, policy, title, end_when_idle,
              goal_id, goal_role, goal_task_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'starting', $11, $12,
                     false, $13, 'agent', $14)
             RETURNING created_at",
        )
        .bind(session_id.as_uuid())
        .bind(org.as_uuid())
        .bind(project_id.as_uuid())
        .bind(computer_id.as_uuid())
        .bind(user_id)
        .bind(service_account_id)
        .bind(request.requested_by.map(|value| value.as_uuid()))
        .bind(&request.instructions)
        .bind(&request.agent)
        .bind(&request.model)
        .bind(policy_value)
        .bind(&request.title)
        .bind(goal_id.as_uuid())
        .bind(task_id.map(|value| value.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        let spec_value: Value = sqlx::query_scalar("SELECT spec FROM computers WHERE id = $1")
            .bind(computer_id.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .store()?;
        let spec: ComputerSpec = serde_json::from_value(spec_value)
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let manifest_new = crate::sessions::NewSession {
            org_id: org,
            project_id,
            created_by: request.created_by,
            requested_by: request.requested_by,
            instructions: request.instructions.clone(),
            agent: request.agent.clone(),
            model: request.model.clone(),
            policy: policy.clone(),
            title: request.title.clone(),
        };
        let manifest_sha = crate::sessions::insert_requested_manifest_tx(
            &mut tx,
            session_id,
            &manifest_new,
            Some(&spec),
            Some(crate::sessions::ManifestGoalInfo {
                goal_id: Some(goal_id),
                goal_role: Some(GoalRole::Agent),
                goal_task_id: task_id,
                goal_task_number: request.task_number,
            }),
        )
        .await?;
        let mut session_context = context.clone();
        session_context.session_id = Some(session_id);
        session_context.computer_id = Some(computer_id);
        let mut session_detail = json!({
            "model": request.model,
            "computer_id": computer_id.to_string(),
            "spend_cap_micros": policy.max_session_cost_micros,
            "existing_computer": existing_computer,
            "manifest_requested_sha256": manifest_sha,
        });
        if let Some(user) = request.requested_by {
            session_detail["requested_by"] = json!(user.to_string());
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                AuditActor::from_principal(request.created_by),
                AuditAction::SessionCreated,
                &session_id.to_string(),
                session_detail,
                &session_context,
            )
            .await?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalAgentStarted,
                &goal_id.to_string(),
                json!({
                    "session_id": session_id.to_string(),
                    "model": request.model,
                    "placement": request.placement.as_str(),
                    "task_number": request.task_number,
                }),
                &session_context,
            )
            .await?;
        if let Some(task_id) = task_id {
            sqlx::query(
                "UPDATE goal_tasks
                 SET status = 'in_progress', session_id = $2, updated_at = now()
                 WHERE id = $1",
            )
            .bind(task_id.as_uuid())
            .bind(session_id.as_uuid())
            .execute(&mut *tx)
            .await
            .store()?;
        }
        tx.commit().await.store()?;
        Ok(StartedAgent {
            session: Session {
                id: session_id,
                org_id: org,
                project_id,
                created_by: request.created_by,
                computer_id: Some(computer_id),
                agent: request.agent,
                model: request.model,
                status: SessionStatus::Starting,
                policy,
                title: request.title,
                created_at,
            },
            computer_id,
            placement: request.placement,
            task_number: request.task_number,
        })
    }

    /// Posts a message to a goal thread and ensures an orchestrator exists.
    #[allow(clippy::too_many_arguments)]
    pub async fn post_message_audited(
        &self,
        org: OrgId,
        actor: AuditActor,
        goal_id: GoalId,
        author: Option<UserId>,
        text: &str,
        orchestrator: Option<StartGoalAgent>,
        context: &AuditContext,
    ) -> Result<PostedGoalMessage, GoalError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(GoalError::BadRequest("text must not be empty".to_owned()));
        }
        if text.len() > MAX_GOAL_MESSAGE_BYTES {
            return Err(GoalError::BadRequest(format!(
                "message must be at most {MAX_GOAL_MESSAGE_BYTES} bytes"
            )));
        }
        let mut tx = self.db.pool().begin().await.store()?;
        let goal_row = sqlx::query(
            "SELECT project_id, status, max_cost_micros, shared_computer_id
             FROM goals
             WHERE id = $1 AND org_id = $2
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?
        .ok_or(GoalError::NotFound)?;
        let project_id = ProjectId::from_uuid(goal_row.try_get::<Uuid, _>("project_id").store()?);
        let status_name: String = goal_row.try_get("status").store()?;
        if matches!(
            GoalStatus::from_db(&status_name)?,
            GoalStatus::Done | GoalStatus::Archived
        ) {
            return Err(GoalError::Conflict("goal is closed".to_owned()));
        }
        let max_cost_micros: Option<i64> = goal_row.try_get("max_cost_micros").store()?;
        let shared_computer_id = goal_row
            .try_get::<Option<Uuid>, _>("shared_computer_id")
            .store()?
            .map(ComputerId::from_uuid);
        let cost_micros: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(cost_micros), 0)::bigint
             FROM sessions
             WHERE goal_id = $1",
        )
        .bind(goal_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if let Some(limit) = max_cost_micros
            && cost_micros >= limit
        {
            return Err(GoalError::Conflict(
                "max_cost_micros limit reached".to_owned(),
            ));
        }
        let started = self
            .ensure_orchestrator_tx(
                &mut tx,
                org,
                goal_id,
                project_id,
                cost_micros,
                max_cost_micros,
                shared_computer_id,
                actor,
                orchestrator,
                context,
            )
            .await?;
        let row = sqlx::query(
            "INSERT INTO goal_wakeups (goal_id, kind, author_user_id, text)
             VALUES ($1, 'message', $2, $3)
             RETURNING id, created_at",
        )
        .bind(goal_id.as_uuid())
        .bind(author.map(|value| value.as_uuid()))
        .bind(text)
        .fetch_one(&mut *tx)
        .await
        .store()?;
        let id: i64 = row.try_get("id").store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        let author_name = match author {
            Some(user) => load_user_display_name(&mut tx, user).await?,
            None => "Someone".to_owned(),
        };
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::GoalMessagePosted,
                &goal_id.to_string(),
                json!({
                    "author": author.map(|value| value.to_string()),
                    "length": text.chars().count(),
                }),
                context,
            )
            .await?;
        tx.commit().await.store()?;
        Ok(PostedGoalMessage {
            message: GoalMessageRecord {
                id,
                kind: GoalMessageKind::Message,
                author,
                author_name,
                text: text.to_owned(),
                schedule_id: None,
                schedule_title: None,
                created_at,
            },
            orchestrator: started,
        })
    }

    /// Creates a goal orchestrator session inside `tx` when none is live.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ensure_orchestrator_tx(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        org: OrgId,
        goal_id: GoalId,
        project_id: ProjectId,
        cost_micros: i64,
        max_cost_micros: Option<i64>,
        shared_computer_id: Option<ComputerId>,
        actor: AuditActor,
        orchestrator: Option<StartGoalAgent>,
        context: &AuditContext,
    ) -> Result<Option<StartedOrchestrator>, GoalError> {
        let live_orchestrator: Option<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM sessions
             WHERE goal_id = $1
               AND goal_role = 'orchestrator'
               AND status NOT IN ('completed', 'cancelled', 'failed')
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )
        .bind(goal_id.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .store()?;
        if live_orchestrator.is_some() {
            return Ok(None);
        }
        let request = orchestrator.ok_or_else(|| {
            GoalError::Conflict(
                "no model could be resolved for the orchestrator; set one on the goal".to_owned(),
            )
        })?;
        let mut policy = request.policy.clone();
        if let Some(limit) = max_cost_micros {
            let remaining = limit - cost_micros;
            let remaining = u64::try_from(remaining).unwrap_or(0);
            policy.max_session_cost_micros = Some(match policy.max_session_cost_micros {
                Some(current) => current.min(remaining),
                None => remaining,
            });
        }
        let (computer_id, existing_computer) = ensure_shared_computer(
            tx,
            &self.db,
            org,
            project_id,
            goal_id,
            shared_computer_id,
            &request,
            context,
        )
        .await?;
        let session_id = SessionId::new();
        let policy_value =
            serde_json::to_value(&policy).map_err(|error| StoreError::Backend(Box::new(error)))?;
        let (user_id, service_account_id) = principal_columns(request.created_by);
        let row = sqlx::query(
            "INSERT INTO sessions
             (id, org_id, project_id, computer_id, created_by_user_id,
              created_by_service_account_id, requested_by_user_id, instructions,
              agent, model, status, policy, title, end_when_idle,
              goal_id, goal_role, goal_task_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'starting', $11, $12,
                     false, $13, 'orchestrator', NULL)
             RETURNING created_at",
        )
        .bind(session_id.as_uuid())
        .bind(org.as_uuid())
        .bind(project_id.as_uuid())
        .bind(computer_id.as_uuid())
        .bind(user_id)
        .bind(service_account_id)
        .bind(request.requested_by.map(|value| value.as_uuid()))
        .bind(&request.instructions)
        .bind(&request.agent)
        .bind(&request.model)
        .bind(policy_value)
        .bind(&request.title)
        .bind(goal_id.as_uuid())
        .fetch_one(&mut **tx)
        .await
        .store()?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        let spec_value: Value = sqlx::query_scalar("SELECT spec FROM computers WHERE id = $1")
            .bind(computer_id.as_uuid())
            .fetch_one(&mut **tx)
            .await
            .store()?;
        let spec: ComputerSpec = serde_json::from_value(spec_value)
            .map_err(|error| StoreError::Backend(Box::new(error)))?;
        let manifest_new = crate::sessions::NewSession {
            org_id: org,
            project_id,
            created_by: request.created_by,
            requested_by: request.requested_by,
            instructions: request.instructions.clone(),
            agent: request.agent.clone(),
            model: request.model.clone(),
            policy: policy.clone(),
            title: request.title.clone(),
        };
        let manifest_sha = crate::sessions::insert_requested_manifest_tx(
            tx,
            session_id,
            &manifest_new,
            Some(&spec),
            Some(crate::sessions::ManifestGoalInfo {
                goal_id: Some(goal_id),
                goal_role: Some(GoalRole::Orchestrator),
                goal_task_id: None,
                goal_task_number: None,
            }),
        )
        .await?;
        let mut start_context = context.clone();
        start_context.session_id = Some(session_id);
        start_context.computer_id = Some(computer_id);
        let mut session_detail = json!({
            "model": request.model,
            "computer_id": computer_id.to_string(),
            "spend_cap_micros": policy.max_session_cost_micros,
            "existing_computer": existing_computer,
            "manifest_requested_sha256": manifest_sha,
        });
        if let Some(user) = request.requested_by {
            session_detail["requested_by"] = json!(user.to_string());
        }
        AuditLog::new(self.db.clone())
            .record(
                tx,
                Some(org),
                AuditActor::from_principal(request.created_by),
                AuditAction::SessionCreated,
                &session_id.to_string(),
                session_detail,
                &start_context,
            )
            .await?;
        AuditLog::new(self.db.clone())
            .record(
                tx,
                Some(org),
                actor,
                AuditAction::GoalOrchestratorStarted,
                &goal_id.to_string(),
                json!({
                    "session_id": session_id.to_string(),
                    "model": request.model,
                }),
                &start_context,
            )
            .await?;
        Ok(Some(StartedOrchestrator {
            session: Session {
                id: session_id,
                org_id: org,
                project_id,
                created_by: request.created_by,
                computer_id: Some(computer_id),
                agent: request.agent,
                model: request.model,
                status: SessionStatus::Starting,
                policy,
                title: request.title,
                created_at,
            },
            computer_id,
            existing_computer,
        }))
    }

    /// Returns the id of the goal's live orchestrator, when one exists.
    pub async fn live_orchestrator_id(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Option<SessionId>, GoalError> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT s.id
             FROM sessions s
             JOIN goals g ON g.id = s.goal_id
             WHERE s.goal_id = $1 AND g.org_id = $2
               AND s.goal_role = 'orchestrator'
               AND s.status NOT IN ('completed', 'cancelled', 'failed')
             ORDER BY s.created_at DESC, s.id DESC
             LIMIT 1",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .store()?;
        Ok(id.map(SessionId::from_uuid))
    }

    /// Lists orchestrator sessions of a goal, oldest first.
    pub async fn list_thread_sessions(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Vec<GoalThreadSession>, GoalError> {
        let rows = sqlx::query(
            "SELECT s.id, s.status, s.created_at, s.ended_at
             FROM sessions s
             JOIN goals g ON g.id = s.goal_id
             WHERE s.goal_id = $1 AND g.org_id = $2
               AND s.goal_role = 'orchestrator'
             ORDER BY s.created_at ASC, s.id ASC",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut sessions = Vec::with_capacity(rows.len());
        for row in &rows {
            let status_name: String = row.try_get("status").store()?;
            sessions.push(GoalThreadSession {
                id: SessionId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
                status: session_status_from_db(&status_name)?,
                started_at: row.try_get("created_at").store()?,
                ended_at: row.try_get("ended_at").store()?,
            });
        }
        Ok(sessions)
    }

    /// Lists undelivered messages and scheduled entries of a goal thread, oldest first.
    pub async fn list_pending_messages(
        &self,
        org: OrgId,
        goal_id: GoalId,
    ) -> Result<Vec<GoalMessageRecord>, GoalError> {
        let rows = sqlx::query(
            "SELECT w.id, w.kind, w.author_user_id, w.text, w.created_at,
                    w.schedule_id, s.title AS schedule_title,
                    CASE WHEN w.kind = 'schedule'
                         THEN COALESCE(s.title, 'Schedule')
                         ELSE COALESCE(NULLIF(u.display_name, ''), NULLIF(u.email, ''),
                                       u.id::text, 'Someone')
                    END AS author_name
             FROM goal_wakeups w
             JOIN goals g ON g.id = w.goal_id
             LEFT JOIN users u ON u.id = w.author_user_id
             LEFT JOIN goal_schedules s ON s.id = w.schedule_id
             WHERE w.goal_id = $1 AND g.org_id = $2
               AND w.kind IN ('message', 'schedule') AND w.delivered_at IS NULL
             ORDER BY w.created_at ASC, w.id ASC",
        )
        .bind(goal_id.as_uuid())
        .bind(org.as_uuid())
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in &rows {
            let kind_name: String = row.try_get("kind").store()?;
            messages.push(GoalMessageRecord {
                id: row.try_get("id").store()?,
                kind: GoalMessageKind::from_db(&kind_name)?,
                author: row
                    .try_get::<Option<Uuid>, _>("author_user_id")
                    .store()?
                    .map(UserId::from_uuid),
                author_name: row.try_get("author_name").store()?,
                text: row.try_get("text").store()?,
                schedule_id: row
                    .try_get::<Option<Uuid>, _>("schedule_id")
                    .store()?
                    .map(crate::goal_schedules::ScheduleId::from_uuid),
                schedule_title: row.try_get("schedule_title").store()?,
                created_at: row.try_get("created_at").store()?,
            });
        }
        Ok(messages)
    }

    /// Deletes undelivered wake-ups of a closed goal.
    pub async fn discard_goal_wakeups(&self, goal_id: GoalId) -> Result<(), GoalError> {
        sqlx::query(
            "DELETE FROM goal_wakeups
             WHERE goal_id = $1 AND delivered_at IS NULL",
        )
        .bind(goal_id.as_uuid())
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Stores the author metadata for a goal prompt about to be sent.
    pub async fn store_prompt_parts(
        &self,
        session_id: SessionId,
        run_id: RunId,
        parts: &[GoalPromptPart],
    ) -> Result<(), GoalError> {
        let value = serde_json::to_value(parts)
            .map_err(|error| GoalError::Store(StoreError::Backend(Box::new(error))))?;
        sqlx::query(
            "INSERT INTO session_prompt_meta (session_id, run_id, parts)
             VALUES ($1, $2, $3)
             ON CONFLICT (session_id, run_id) DO UPDATE SET parts = EXCLUDED.parts",
        )
        .bind(session_id.as_uuid())
        .bind(run_id.as_uuid())
        .bind(value)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Returns author metadata stored for runs of `session`.
    pub async fn prompt_parts_for(
        &self,
        session_id: SessionId,
        run_ids: &[RunId],
    ) -> Result<HashMap<RunId, Vec<GoalPromptPart>>, GoalError> {
        if run_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<Uuid> = run_ids.iter().map(|id| id.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT run_id, parts
             FROM session_prompt_meta
             WHERE session_id = $1 AND run_id = ANY($2)",
        )
        .bind(session_id.as_uuid())
        .bind(&ids)
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut parts = HashMap::with_capacity(rows.len());
        for row in &rows {
            let run_id = RunId::from_uuid(row.try_get::<Uuid, _>("run_id").store()?);
            let value: Value = row.try_get("parts").store()?;
            let parsed: Vec<GoalPromptPart> = serde_json::from_value(value)
                .map_err(|error| GoalError::Store(StoreError::Backend(Box::new(error))))?;
            parts.insert(run_id, parsed);
        }
        Ok(parts)
    }

    /// Deletes author metadata stored for runs of `session`.
    pub async fn delete_prompt_parts(
        &self,
        session_id: SessionId,
        run_ids: &[RunId],
    ) -> Result<(), GoalError> {
        if run_ids.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = run_ids.iter().map(|id| id.as_uuid()).collect();
        sqlx::query(
            "DELETE FROM session_prompt_meta
             WHERE session_id = $1 AND run_id = ANY($2)",
        )
        .bind(session_id.as_uuid())
        .bind(&ids)
        .execute(self.db.pool())
        .await
        .store()?;
        Ok(())
    }

    /// Queues one wake-up line for a goal's orchestrator.
    pub async fn enqueue_wakeup(
        &self,
        goal_id: GoalId,
        kind: WakeupKind,
        agent_id: Option<SessionId>,
        task_id: Option<GoalTaskId>,
        text: &str,
    ) -> Result<(), GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        insert_wakeup_tx(&mut tx, goal_id, kind, agent_id, task_id, text).await?;
        tx.commit().await.store()?;
        Ok(())
    }

    /// Queues a wake-up for a goal agent that has finished a turn and is idle.
    ///
    /// Returns `false` when the session is not an idle goal agent.
    pub async fn queue_agent_idle_wakeup(&self, session_id: SessionId) -> Result<bool, GoalError> {
        self.queue_agent_idle_wakeup_after_turn(session_id, None)
            .await
    }

    /// Queues a wake-up for an idle goal agent, recording a turn failure reason.
    ///
    /// Returns `false` when the session is not an idle goal agent.
    pub async fn queue_agent_idle_wakeup_after_turn(
        &self,
        session_id: SessionId,
        failure: Option<&str>,
    ) -> Result<bool, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let row = sqlx::query(
            "SELECT goal_id, goal_task_id
             FROM sessions
             WHERE id = $1 AND goal_role = 'agent' AND status = 'idle'",
        )
        .bind(session_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(row) = row else {
            return Ok(false);
        };
        let goal_id = row
            .try_get::<Option<Uuid>, _>("goal_id")
            .store()?
            .map(GoalId::from_uuid);
        let task_id = row
            .try_get::<Option<Uuid>, _>("goal_task_id")
            .store()?
            .map(GoalTaskId::from_uuid);
        let Some(goal_id) = goal_id else {
            return Ok(false);
        };
        let task = match task_id {
            Some(task_id) => load_wakeup_task(&mut tx, task_id).await?,
            None => None,
        };
        let mut text = format!("agent {session_id}");
        append_task_part(&mut text, task.as_ref());
        if let Some(reason) = failure {
            text.push_str(&format!(" turn failed: {reason}."));
        } else {
            text.push_str(" finished a turn and is idle.");
            let last_message: Option<String> = sqlx::query_scalar(
                "SELECT body->'payload'->>'text'
                 FROM session_events
                 WHERE session_id = $1
                   AND body->>'type' = 'message.completed'
                   AND body->'payload'->>'role' = 'assistant'
                   AND body->'payload'->>'channel' = 'text'
                 ORDER BY seq DESC
                 LIMIT 1",
            )
            .bind(session_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?
            .flatten();
            if let Some(message) = last_message {
                text.push_str(&format!(
                    " Last message: {}",
                    truncate_last_message(&message)
                ));
            }
        }
        insert_wakeup_tx(
            &mut tx,
            goal_id,
            WakeupKind::AgentIdle,
            Some(session_id),
            task_id,
            &text,
        )
        .await?;
        tx.commit().await.store()?;
        Ok(true)
    }

    /// Returns goals that have undelivered wake-ups, oldest first.
    pub async fn goals_with_undelivered_wakeups(&self) -> Result<Vec<GoalId>, GoalError> {
        let rows = sqlx::query(
            "SELECT goal_id, min(created_at) AS first_created
             FROM goal_wakeups
             WHERE delivered_at IS NULL
             GROUP BY goal_id
             ORDER BY first_created ASC, goal_id ASC",
        )
        .fetch_all(self.db.pool())
        .await
        .store()?;
        let mut goals = Vec::with_capacity(rows.len());
        for row in &rows {
            goals.push(GoalId::from_uuid(
                row.try_get::<Uuid, _>("goal_id").store()?,
            ));
        }
        Ok(goals)
    }

    /// Delivers a goal's undelivered wake-ups as one prompt when allowed.
    ///
    /// Returns `true` when a prompt job was written and the wake-ups marked delivered.
    pub async fn deliver_goal_wakeups(&self, goal_id: GoalId) -> Result<bool, GoalError> {
        let mut tx = self.db.pool().begin().await.store()?;
        let goal_row = sqlx::query("SELECT status FROM goals WHERE id = $1 FOR UPDATE")
            .bind(goal_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await
            .store()?;
        let Some(goal_row) = goal_row else {
            return Ok(false);
        };
        let goal_status_name: String = goal_row.try_get("status").store()?;
        let goal_status = GoalStatus::from_db(&goal_status_name)?;
        if !matches!(goal_status, GoalStatus::Active | GoalStatus::Paused) {
            return Ok(false);
        }
        let orchestrator_row = sqlx::query(
            "SELECT id, status
             FROM sessions
             WHERE goal_id = $1
               AND goal_role = 'orchestrator'
               AND status NOT IN ('completed', 'cancelled', 'failed')
             ORDER BY created_at DESC, id DESC
             LIMIT 1
             FOR UPDATE",
        )
        .bind(goal_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .store()?;
        let Some(orchestrator_row) = orchestrator_row else {
            return Ok(false);
        };
        let orchestrator_status: String = orchestrator_row.try_get("status").store()?;
        if orchestrator_status != "idle" {
            return Ok(false);
        }
        let orchestrator_id =
            SessionId::from_uuid(orchestrator_row.try_get::<Uuid, _>("id").store()?);
        let prompt_pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM jobs
                 WHERE queue = 'session_prompt' AND payload->>'session_id' = $1
             )",
        )
        .bind(orchestrator_id.to_string())
        .fetch_one(&mut *tx)
        .await
        .store()?;
        if prompt_pending {
            return Ok(false);
        }
        let only_messages = goal_status == GoalStatus::Paused;
        let wakeups = sqlx::query(
            "SELECT w.id, w.kind, w.text, w.author_user_id, w.task_id,
                    COALESCE(NULLIF(u.display_name, ''), NULLIF(u.email, ''),
                             u.id::text, 'Someone') AS author_name
             FROM goal_wakeups w
             LEFT JOIN users u ON u.id = w.author_user_id
             WHERE w.goal_id = $1
               AND w.delivered_at IS NULL
               AND (NOT $2 OR w.kind = 'message')
             ORDER BY w.created_at ASC, w.id ASC
             FOR UPDATE OF w",
        )
        .bind(goal_id.as_uuid())
        .bind(only_messages)
        .fetch_all(&mut *tx)
        .await
        .store()?;
        if wakeups.is_empty() {
            return Ok(false);
        }
        let mut message_lines = Vec::new();
        let mut board_lines = Vec::new();
        let mut parts = Vec::new();
        let mut ids = Vec::with_capacity(wakeups.len());
        for row in &wakeups {
            let kind: String = row.try_get("kind").store()?;
            let mut text: String = row.try_get("text").store()?;
            let task_id = row
                .try_get::<Option<Uuid>, _>("task_id")
                .store()?
                .map(GoalTaskId::from_uuid);
            ids.push(row.try_get::<i64, _>("id").store()?);
            if kind == WakeupKind::Message.as_str() {
                let author_name: String = row.try_get("author_name").store()?;
                message_lines.push(format!("{author_name}: {text}"));
                parts.push(GoalPromptPart {
                    author: Some(author_name),
                    text,
                });
            } else if kind == WakeupKind::Schedule.as_str() {
                message_lines.push(text.clone());
                parts.push(GoalPromptPart { author: None, text });
            } else {
                if matches!(kind.as_str(), "agent_idle" | "agent_ended" | "task_report")
                    && let Some(task_id) = task_id
                    && let Some(task) = load_wakeup_task(&mut tx, task_id).await?
                {
                    append_delivered_task_state(&mut text, &task);
                }
                board_lines.push(format!("- {text}"));
            }
        }
        if !board_lines.is_empty() {
            let board_text = format!("[board update]\n{}", board_lines.join("\n"));
            parts.push(GoalPromptPart {
                author: None,
                text: board_text,
            });
        }
        let mut prompt = message_lines.join("\n");
        if !board_lines.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str("[board update]");
            for line in &board_lines {
                prompt.push('\n');
                prompt.push_str(line);
            }
        }
        let job_id = JobId::new();
        let run_id = RunId::new();
        let payload = json!({
            "session_id": orchestrator_id,
            "run_id": run_id,
            "text": prompt,
            "parts": parts,
        });
        sqlx::query(
            "INSERT INTO jobs (id, queue, payload, run_at)
             VALUES ($1, 'session_prompt', $2, now())",
        )
        .bind(job_id.as_uuid())
        .bind(payload)
        .execute(&mut *tx)
        .await
        .store()?;
        for id in ids {
            sqlx::query(
                "UPDATE goal_wakeups
                 SET delivered_at = now()
                 WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .store()?;
        }
        tx.commit().await.store()?;
        Ok(true)
    }
}

struct WakeupTask {
    number: i32,
    title: String,
    status: String,
    result: String,
}

async fn load_wakeup_task(
    tx: &mut Transaction<'_, Postgres>,
    task_id: GoalTaskId,
) -> StoreResult<Option<WakeupTask>> {
    let row = sqlx::query(
        "SELECT number, title, status, result
         FROM goal_tasks
         WHERE id = $1",
    )
    .bind(task_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(WakeupTask {
        number: row.try_get("number").store()?,
        title: row.try_get("title").store()?,
        status: row.try_get("status").store()?,
        result: row.try_get("result").store()?,
    }))
}

fn append_task_part(text: &mut String, task: Option<&WakeupTask>) {
    if let Some(task) = task {
        text.push_str(&format!(" (T-{} \"{}\")", task.number, task.title));
    }
}

fn append_delivered_task_state(text: &mut String, task: &WakeupTask) {
    text.push_str(&format!(
        " Task status: {}. Result: {}",
        task.status,
        truncate_wakeup_result(&task.result)
    ));
}

fn truncate_last_message(message: &str) -> String {
    if message.chars().count() <= MAX_WAKEUP_LAST_MESSAGE_CHARS {
        return message.to_owned();
    }
    let mut truncated: String = message
        .chars()
        .take(MAX_WAKEUP_LAST_MESSAGE_CHARS - 1)
        .collect();
    truncated.push('…');
    truncated
}

pub(crate) async fn insert_wakeup_tx(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    kind: WakeupKind,
    agent_id: Option<SessionId>,
    task_id: Option<GoalTaskId>,
    text: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO goal_wakeups (goal_id, kind, agent_id, task_id, text)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(goal_id.as_uuid())
    .bind(kind.as_str())
    .bind(agent_id.map(|id| id.as_uuid()))
    .bind(task_id.map(|id| id.as_uuid()))
    .bind(text)
    .execute(&mut **tx)
    .await
    .store()?;
    Ok(())
}

pub(crate) async fn queue_agent_ended_wakeup(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    agent_id: SessionId,
    task_id: Option<GoalTaskId>,
    status: SessionStatus,
    reason: Option<&str>,
) -> StoreResult<()> {
    if status == SessionStatus::Cancelled {
        return Ok(());
    }
    let task = match task_id {
        Some(task_id) => load_wakeup_task(tx, task_id).await?,
        None => None,
    };
    let mut text = format!("agent {agent_id}");
    append_task_part(&mut text, task.as_ref());
    text.push_str(" ended: ");
    text.push_str(session_status_as_db(status));
    if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
        text.push_str(&format!(" ({reason})"));
    }
    text.push('.');
    insert_wakeup_tx(
        tx,
        goal_id,
        WakeupKind::AgentEnded,
        Some(agent_id),
        task_id,
        &text,
    )
    .await
}

fn session_status_as_db(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Starting => "starting",
        SessionStatus::Running => "running",
        SessionStatus::Idle => "idle",
        SessionStatus::AwaitingApproval => "awaiting_approval",
        SessionStatus::Completed => "completed",
        SessionStatus::Cancelled => "cancelled",
        SessionStatus::Failed => "failed",
    }
}

fn goal_base_from_row(row: &PgRow) -> Result<GoalRecord, GoalError> {
    let visibility_name: String = row.try_get("visibility").store()?;
    let status_name: String = row.try_get("status").store()?;
    let placement_name: String = row.try_get("default_placement").store()?;
    Ok(GoalRecord {
        id: GoalId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").store()?),
        project_id: ProjectId::from_uuid(row.try_get::<Uuid, _>("project_id").store()?),
        name: row.try_get("name").store()?,
        visibility: GoalVisibility::from_db(&visibility_name)?,
        minion_id: row
            .try_get::<Option<Uuid>, _>("minion_id")
            .store()?
            .map(MinionId::from_uuid),
        status: GoalStatus::from_db(&status_name)?,
        image: row.try_get("image").store()?,
        orchestrator_model: row.try_get("orchestrator_model").store()?,
        default_placement: Placement::from_db(&placement_name)?,
        max_agents: row.try_get("max_agents").store()?,
        max_cost_micros: row.try_get("max_cost_micros").store()?,
        max_run_cost_micros: row.try_get("max_run_cost_micros").store()?,
        shared_computer_id: row
            .try_get::<Option<Uuid>, _>("shared_computer_id")
            .store()?
            .map(ComputerId::from_uuid),
        next_task_number: row.try_get("next_task_number").store()?,
        created_by: UserId::from_uuid(row.try_get::<Uuid, _>("created_by").store()?),
        created_at: row.try_get("created_at").store()?,
        updated_at: row.try_get("updated_at").store()?,
        closed_at: row.try_get("closed_at").store()?,
        members: Vec::new(),
        counts: GoalCounts::default(),
        current_run: None,
        run_count: 0,
        next_run_at: None,
    })
}

fn task_from_row(row: &PgRow) -> Result<GoalTaskRecord, GoalError> {
    let status_name: String = row.try_get("status").store()?;
    let session_id = row
        .try_get::<Option<Uuid>, _>("session_id")
        .store()?
        .map(SessionId::from_uuid);
    let agent = match (
        session_id,
        row.try_get::<Option<String>, _>("agent_status").store()?,
    ) {
        (Some(session_id), Some(status_name)) => Some(TaskAgentRecord {
            session_id,
            status: session_status_from_db(&status_name)?,
        }),
        _ => None,
    };
    Ok(GoalTaskRecord {
        id: GoalTaskId::from_uuid(row.try_get::<Uuid, _>("id").store()?),
        goal_id: GoalId::from_uuid(row.try_get::<Uuid, _>("goal_id").store()?),
        number: row.try_get("number").store()?,
        title: row.try_get("title").store()?,
        description: row.try_get("description").store()?,
        status: TaskStatus::from_db(&status_name)?,
        position: row.try_get("position").store()?,
        result: row.try_get("result").store()?,
        session_id,
        created_by_user_id: row
            .try_get::<Option<Uuid>, _>("created_by_user_id")
            .store()?
            .map(UserId::from_uuid),
        created_by_session_id: row
            .try_get::<Option<Uuid>, _>("created_by_session_id")
            .store()?
            .map(SessionId::from_uuid),
        created_at: row.try_get("created_at").store()?,
        updated_at: row.try_get("updated_at").store()?,
        depends_on: Vec::new(),
        agent,
        pull_request: None,
        run_number: row.try_get("run_number").store()?,
    })
}

fn session_status_from_db(value: &str) -> Result<SessionStatus, GoalError> {
    match value {
        "starting" => Ok(SessionStatus::Starting),
        "running" => Ok(SessionStatus::Running),
        "idle" => Ok(SessionStatus::Idle),
        "awaiting_approval" => Ok(SessionStatus::AwaitingApproval),
        "completed" => Ok(SessionStatus::Completed),
        "cancelled" => Ok(SessionStatus::Cancelled),
        "failed" => Ok(SessionStatus::Failed),
        other => Err(unknown("session status", other)),
    }
}

fn principal_columns(principal: Principal) -> (Option<Uuid>, Option<Uuid>) {
    match principal {
        Principal::User(id) => (Some(id.as_uuid()), None),
        Principal::ServiceAccount(id) => (None, Some(id.as_uuid())),
    }
}

fn validate_orchestrator_model(model: &str) -> Result<String, GoalError> {
    let trimmed = model.trim();
    let Some((provider, name)) = trimmed.split_once('/') else {
        return Err(GoalError::BadRequest(
            "orchestrator_model must be provider/model".to_owned(),
        ));
    };
    if provider.is_empty() || name.is_empty() {
        return Err(GoalError::BadRequest(
            "orchestrator_model must be provider/model".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_goal_name(name: &str) -> Result<String, GoalError> {
    let trimmed = name.trim();
    let chars = trimmed.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS {
        return Err(GoalError::BadRequest(format!(
            "name must be between 1 and {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_max_agents(max_agents: i32) -> Result<(), GoalError> {
    if !(1..=50).contains(&max_agents) {
        return Err(GoalError::BadRequest(
            "max_agents must be between 1 and 50".to_owned(),
        ));
    }
    Ok(())
}

fn validate_task_title(title: &str) -> Result<String, GoalError> {
    let trimmed = title.trim();
    let chars = trimmed.chars().count();
    if chars == 0 || chars > MAX_TASK_TITLE_CHARS {
        return Err(GoalError::BadRequest(format!(
            "title must be between 1 and {MAX_TASK_TITLE_CHARS} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

async fn ensure_user_member(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    user: UserId,
) -> Result<(), GoalError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM role_bindings rb
             WHERE rb.org_id = $1
               AND (rb.user_id = $2
                    OR rb.team_id IN (
                        SELECT tm.team_id
                        FROM team_members tm
                        WHERE tm.user_id = $2
                    ))
         )
         OR EXISTS (
             SELECT 1
             FROM team_members tm
             JOIN teams t ON t.id = tm.team_id
             WHERE t.org_id = $1 AND tm.user_id = $2
         )",
    )
    .bind(org.as_uuid())
    .bind(user.as_uuid())
    .fetch_one(&mut **tx)
    .await
    .store()?;
    if !exists {
        return Err(GoalError::NotFound);
    }
    Ok(())
}

async fn load_number_ids(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
) -> Result<HashMap<i32, Uuid>, GoalError> {
    let rows = sqlx::query(
        "SELECT id, number
         FROM goal_tasks
         WHERE goal_id = $1",
    )
    .bind(goal_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in &rows {
        map.insert(
            row.try_get("number").store()?,
            row.try_get::<Uuid, _>("id").store()?,
        );
    }
    Ok(map)
}

async fn load_task_dep_numbers(
    tx: &mut Transaction<'_, Postgres>,
    task_id: GoalTaskId,
) -> Result<Vec<i32>, GoalError> {
    let rows = sqlx::query(
        "SELECT t.number
         FROM goal_task_deps d
         JOIN goal_tasks t ON t.id = d.depends_on_task_id
         WHERE d.task_id = $1
         ORDER BY t.number ASC",
    )
    .bind(task_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut numbers = Vec::with_capacity(rows.len());
    for row in &rows {
        numbers.push(row.try_get("number").store()?);
    }
    Ok(numbers)
}

async fn compute_position(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    exclude_number: Option<i32>,
    after: Option<i32>,
) -> Result<f64, GoalError> {
    let rows = sqlx::query(
        "SELECT number, position
         FROM goal_tasks
         WHERE goal_id = $1 AND ($2::int IS NULL OR number <> $2)
         ORDER BY position ASC, id ASC",
    )
    .bind(goal_id.as_uuid())
    .bind(exclude_number)
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let Some(after) = after else {
        let last = rows
            .last()
            .map(|row| row.try_get::<f64, _>("position").store())
            .transpose()?
            .unwrap_or(0.0);
        return Ok(last + 1.0);
    };
    let Some(index) = rows
        .iter()
        .position(|row| row.try_get::<i32, _>("number").ok() == Some(after))
    else {
        return Err(GoalError::BadRequest("unknown after task".to_owned()));
    };
    let target_position: f64 = rows[index].try_get("position").store()?;
    if let Some(next) = rows.get(index + 1) {
        let next_position: f64 = next.try_get("position").store()?;
        Ok((target_position + next_position) / 2.0)
    } else {
        Ok(target_position + 1.0)
    }
}

async fn dependency_cycle(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    current: GoalTaskId,
    new_dep_numbers: &[i32],
) -> Result<bool, GoalError> {
    let ids = load_number_ids(tx, goal_id).await?;
    let rows = sqlx::query(
        "SELECT d.task_id, d.depends_on_task_id
         FROM goal_task_deps d
         JOIN goal_tasks t ON t.id = d.task_id
         WHERE t.goal_id = $1",
    )
    .bind(goal_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .store()?;
    let mut graph: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for row in &rows {
        let task_id: Uuid = row.try_get("task_id").store()?;
        let dep_id: Uuid = row.try_get("depends_on_task_id").store()?;
        graph.entry(task_id).or_default().push(dep_id);
    }
    let mut new_edges = Vec::new();
    for number in new_dep_numbers {
        if let Some(id) = ids.get(number) {
            new_edges.push(*id);
        }
    }
    graph.insert(current.as_uuid(), new_edges);
    let start = current.as_uuid();
    let mut stack = vec![start];
    let mut visited = HashSet::new();
    while let Some(node) = stack.pop() {
        let Some(edges) = graph.get(&node) else {
            continue;
        };
        for edge in edges {
            if *edge == start {
                return Ok(true);
            }
            if visited.insert(*edge) {
                stack.push(*edge);
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_shared_computer(
    tx: &mut Transaction<'_, Postgres>,
    db: &Db,
    org: OrgId,
    project_id: ProjectId,
    goal_id: GoalId,
    shared_computer_id: Option<ComputerId>,
    request: &StartGoalAgent,
    context: &AuditContext,
) -> Result<(ComputerId, bool), GoalError> {
    let existing = match shared_computer_id {
        Some(id) => reusable_shared_computer(tx, org, project_id, id).await?,
        None => None,
    };
    if let Some(id) = existing {
        return Ok((id, true));
    }
    let computer_id = insert_goal_computer(
        tx, db, org, project_id, goal_id, request, false, true, context,
    )
    .await?;
    sqlx::query(
        "UPDATE goals
         SET shared_computer_id = $2, updated_at = now()
         WHERE id = $1",
    )
    .bind(goal_id.as_uuid())
    .bind(computer_id.as_uuid())
    .execute(&mut **tx)
    .await
    .store()?;
    Ok((computer_id, false))
}

async fn load_user_display_name(
    tx: &mut Transaction<'_, Postgres>,
    user: UserId,
) -> Result<String, GoalError> {
    let row = sqlx::query(
        "SELECT display_name, email
         FROM users
         WHERE id = $1",
    )
    .bind(user.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    let Some(row) = row else {
        return Ok(user.to_string());
    };
    let name: String = row.try_get("display_name").store()?;
    if !name.is_empty() {
        return Ok(name);
    }
    let email: String = row.try_get("email").store()?;
    if !email.is_empty() {
        return Ok(email);
    }
    Ok(user.to_string())
}

async fn reusable_shared_computer(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
    project_id: ProjectId,
    id: ComputerId,
) -> Result<Option<ComputerId>, GoalError> {
    let row = sqlx::query(
        "SELECT id, state
         FROM computers
         WHERE id = $1 AND org_id = $2 AND project_id = $3
         FOR UPDATE",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(project_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let state: String = row.try_get("state").store()?;
    if matches!(state.as_str(), "destroyed" | "failed") {
        Ok(None)
    } else {
        Ok(Some(id))
    }
}

async fn lock_available_task(
    tx: &mut Transaction<'_, Postgres>,
    goal_id: GoalId,
    number: i32,
) -> Result<GoalTaskId, GoalError> {
    let row = sqlx::query(
        "SELECT id, status, session_id
         FROM goal_tasks
         WHERE goal_id = $1 AND number = $2
         FOR UPDATE",
    )
    .bind(goal_id.as_uuid())
    .bind(number)
    .fetch_optional(&mut **tx)
    .await
    .store()?
    .ok_or(GoalError::NotFound)?;
    let status_name: String = row.try_get("status").store()?;
    let status = TaskStatus::from_db(&status_name)?;
    if !matches!(status, TaskStatus::Todo | TaskStatus::Blocked) {
        return Err(GoalError::Conflict(
            "task is not todo or blocked".to_owned(),
        ));
    }
    if let Some(session_id) = row.try_get::<Option<Uuid>, _>("session_id").store()? {
        let live: Option<bool> = sqlx::query_scalar(
            "SELECT status NOT IN ('completed', 'cancelled', 'failed') FROM sessions WHERE id = $1",
        )
        .bind(session_id)
        .fetch_optional(&mut **tx)
        .await
        .store()?;
        if live == Some(true) {
            return Err(GoalError::Conflict(
                "task already has a live agent".to_owned(),
            ));
        }
    }
    Ok(GoalTaskId::from_uuid(row.try_get::<Uuid, _>("id").store()?))
}

async fn default_pool_for_org(
    tx: &mut Transaction<'_, Postgres>,
    org: OrgId,
) -> Result<PoolId, GoalError> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM pools
         WHERE owner_user_id IS NULL
           AND (org_id = $1 OR org_id IS NULL)
         ORDER BY CASE WHEN org_id = $1 THEN 0 ELSE 1 END, created_at ASC, id ASC
         LIMIT 1",
    )
    .bind(org.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .store()?;
    id.map(PoolId::from_uuid)
        .ok_or_else(|| GoalError::Conflict("no pool available for org".to_owned()))
}

#[allow(clippy::too_many_arguments)]
async fn insert_goal_computer(
    tx: &mut Transaction<'_, Postgres>,
    db: &Db,
    org: OrgId,
    project_id: ProjectId,
    goal_id: GoalId,
    request: &StartGoalAgent,
    session_owned: bool,
    persistent: bool,
    context: &AuditContext,
) -> Result<ComputerId, GoalError> {
    let pool_id = default_pool_for_org(tx, org).await?;
    let id = ComputerId::new();
    let retention = if persistent {
        Retention::Persistent {
            idle_suspend_secs: SHARED_IDLE_SUSPEND_SECS,
        }
    } else {
        Retention::Ephemeral {
            ttl_secs: FRESH_TTL_SECS,
        }
    };
    let spec = ComputerSpec {
        boot: request.boot.clone(),
        resources: request.resources,
        retention,
        egress: request.egress.clone(),
        env: BTreeMap::new(),
        min_isolation: request.min_isolation,
        arch: None,
        node_selector: BTreeMap::new(),
    };
    let detail = computer_created_detail(&spec, request.requested_by);
    let mut spec_value =
        serde_json::to_value(&spec).map_err(|error| StoreError::Backend(Box::new(error)))?;
    if session_owned && let Some(object) = spec_value.as_object_mut() {
        object.insert("session_owned".to_owned(), Value::Bool(true));
    }
    let (user_id, service_account_id) = principal_columns(request.created_by);
    sqlx::query(
        "INSERT INTO computers
         (id, org_id, project_id, pool_id, name, spec, persistent, state,
          created_by_user_id, created_by_service_account_id, requested_by_user_id, goal_id)
         VALUES ($1, $2, $3, $4, NULL, $5, $6, 'pending', $7, $8, $9, $10)",
    )
    .bind(id.as_uuid())
    .bind(org.as_uuid())
    .bind(project_id.as_uuid())
    .bind(pool_id.as_uuid())
    .bind(spec_value)
    .bind(persistent)
    .bind(user_id)
    .bind(service_account_id)
    .bind(request.requested_by.map(|value| value.as_uuid()))
    .bind(goal_id.as_uuid())
    .execute(&mut **tx)
    .await
    .store()?;
    let mut audit_context = context.clone();
    audit_context.computer_id = Some(id);
    AuditLog::new(db.clone())
        .record(
            tx,
            Some(org),
            AuditActor::from_principal(request.created_by),
            AuditAction::ComputerCreated,
            &id.to_string(),
            detail,
            &audit_context,
        )
        .await?;
    Ok(id)
}

fn computer_created_detail(spec: &ComputerSpec, requested_by: Option<UserId>) -> Value {
    let image = match &spec.boot {
        BootSource::Oci { reference, digest } => {
            if digest.is_empty() {
                reference.clone()
            } else {
                format!("{reference}@{digest}")
            }
        }
        BootSource::Snapshot { id } => id.to_string(),
    };
    let lifetime = match spec.retention {
        Retention::Ephemeral { ttl_secs } => {
            json!({"persistent": false, "ttl_secs": ttl_secs})
        }
        Retention::Persistent { idle_suspend_secs } => {
            json!({"persistent": true, "idle_suspend_secs": idle_suspend_secs})
        }
    };
    let egress_default = match spec.egress.default {
        sf_core::compute::EgressDefault::Allow => "allow",
        sf_core::compute::EgressDefault::Deny => "deny",
    };
    let env_names: Vec<&str> = spec.env.keys().map(String::as_str).collect();
    let mut detail = json!({
        "image": image,
        "resources": {
            "vcpus": spec.resources.vcpus,
            "memory_mib": spec.resources.memory_mib,
            "disk_gib": spec.resources.disk_gib,
        },
        "lifetime": lifetime,
        "egress_default": egress_default,
        "allow_hosts_count": spec.egress.allow_hosts.len(),
        "deny_hosts_count": spec.egress.deny_hosts.len(),
        "env_names": env_names,
    });
    if let Some(user) = requested_by {
        detail["requested_by"] = json!(user.to_string());
    }
    detail
}
