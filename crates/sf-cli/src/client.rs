//! HTTP API client and Server-Sent Events stream parsing.

use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    path::Path,
    pin::Pin,
    time::Duration,
};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::Response;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sf_core::{
    authz::{BuiltinRole, Principal},
    compute::{EgressPolicy, Resources, StopMode},
    ids::{
        ApprovalId, ComputerId, GoalFileObjectId, GoalId, GoalTaskId, NodeId, OrgId, PoolId,
        ProjectId, PullRequestId, RunId, SecretId, ServiceAccountId, SessionId, TeamId, UserId,
    },
    session::{EventBody, SessionEvent, SessionStatus},
};
use sf_db::MinionId;
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;

/// Response from `GET /v1/whoami`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Whoami {
    /// Authenticated principal.
    pub principal: Principal,
    /// Org the principal is scoped to.
    pub org: Option<OrgId>,
    /// Whether the principal is an instance administrator.
    pub instance_admin: bool,
    /// Org-scoped permission strings.
    pub permissions: Vec<String>,
}

/// Response from `GET /v1/nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodesResponse {
    /// Version of the control plane.
    pub server_version: String,
    /// Pools the caller's org can use.
    pub pools: Vec<NodePoolResponse>,
}

/// One pool with its nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePoolResponse {
    /// Pool id.
    pub id: PoolId,
    /// Pool name.
    pub name: String,
    /// Owning org, or `None` for an instance-wide pool.
    pub org_id: Option<OrgId>,
    /// Whether the pool is instance-wide.
    pub instance: bool,
    /// Nodes in the pool.
    pub nodes: Vec<NodeResponse>,
}

/// One node returned by `GET /v1/nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeResponse {
    /// Node id.
    pub id: NodeId,
    /// Display name.
    pub name: String,
    /// Whether the node link is connected.
    pub online: bool,
    /// Node agent build version.
    pub agent_version: String,
    /// Last recorded heartbeat.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_heartbeat_at: Option<OffsetDateTime>,
    /// Backend name and architecture.
    pub capabilities: NodeCapabilitiesResponse,
    /// Current capacity.
    pub capacity: NodeCapacityResponse,
    /// Free-form labels.
    pub labels: BTreeMap<String, String>,
    /// Number of live computers on the node.
    pub live_computers: i64,
}

/// Capabilities summary returned for a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCapabilitiesResponse {
    /// Backend name.
    pub backend: String,
    /// Host architecture.
    pub arch: String,
}

/// Capacity returned for a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeCapacityResponse {
    /// Total vCPUs.
    pub vcpus_total: u32,
    /// Free vCPUs.
    pub vcpus_free: u32,
    /// Total memory in MiB.
    pub memory_mib_total: u64,
    /// Free memory in MiB.
    pub memory_mib_free: u64,
    /// Total disk in GiB.
    pub disk_gib_total: u64,
    /// Free disk in GiB.
    pub disk_gib_free: u64,
}

/// Response from `POST /v1/pools/{id}/join-tokens`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedJoinTokenResponse {
    /// Token id.
    pub id: String,
    /// One-time token string, returned only on creation.
    pub token: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Expiry time.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// Session JSON returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResponse {
    /// Session id.
    pub id: SessionId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Who created the session.
    pub created_by: Principal,
    /// Attached computer, once scheduled.
    pub computer_id: Option<ComputerId>,
    /// ACP agent name.
    pub agent: String,
    /// Model as `provider/model`.
    pub model: String,
    /// Session status.
    pub status: SessionStatus,
    /// Human-readable title.
    pub title: String,
    /// Person who requested it when it runs as a minion.
    #[serde(default)]
    pub requested_by_user_id: Option<UserId>,
    /// Standing instructions stored on the session.
    #[serde(default)]
    pub instructions: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Body for `POST /v1/projects/{project}/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateSessionRequest {
    /// Model as `provider/model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Minion to run as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minion: Option<String>,
    /// Initial prompt, when starting a run immediately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Optional title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whether to end the session once its runs complete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_when_idle: Option<bool>,
    /// Spend cap for the session, in micro-dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<u64>,
    /// Existing running computer to attach to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computer_id: Option<ComputerId>,
    /// Working directory for the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// How a secret is attached to matching outbound requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretInjection {
    /// Sets a request header to a prefix followed by the secret value.
    Header {
        /// Header name, lowercase.
        header: String,
        /// Text placed before the value.
        prefix: String,
    },
    /// Sets HTTP basic authentication with this user name and the value.
    BasicAuth {
        /// User name.
        username: String,
    },
}

/// A secret returned by the API, without its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretResponse {
    /// Secret id.
    pub id: SecretId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owner kind: `user`, `org` or `service_account`.
    pub owner_kind: String,
    /// Owner id.
    pub owner_id: String,
    /// Secret name.
    pub name: String,
    /// Hosts the secret may be sent to.
    pub hosts: Vec<String>,
    /// How the secret is attached to a request.
    pub injection: SecretInjection,
    /// Principal that created the secret.
    pub created_by: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last update time.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Last time the secret was reported used.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
}

/// Body for `POST /v1/secrets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateSecretRequest {
    /// Secret name.
    pub name: String,
    /// Secret value, read from an environment variable or stdin by the CLI.
    pub value: String,
    /// Hosts the secret may be sent to.
    pub hosts: Vec<String>,
    /// How the secret is attached to a request.
    pub injection: SecretInjection,
}

#[derive(Debug, Deserialize)]
struct SecretListResponse {
    secrets: Vec<SecretResponse>,
}

/// Response from `POST /v1/sessions/{id}/prompts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptResponse {
    /// Id of the started run.
    pub run_id: RunId,
}

/// Response from `GET /v1/sessions/{id}/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsResponse {
    /// Stored events after the requested sequence number.
    pub events: Vec<SessionEvent>,
    /// Last sequence number stored for the session.
    pub last_seq: u64,
}

/// Computer JSON returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerResponse {
    /// Computer id.
    pub id: ComputerId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Optional display name.
    pub name: Option<String>,
    /// Lifecycle state as a string, e.g. `running` or `failed`.
    pub state: String,
    /// Failure reason, when the state is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether the computer persists until explicitly destroyed.
    pub persistent: bool,
    /// CPU, memory and disk.
    pub resources: Resources,
    /// OCI image reference, or `None` when booting from a snapshot.
    pub image: Option<String>,
    /// Resolved image digest, when known.
    pub image_digest: Option<String>,
    /// Outbound network rules.
    #[serde(default)]
    pub egress: EgressPolicy,
    /// Lifetime in seconds for an ephemeral computer.
    pub ttl_secs: Option<u64>,
    /// Assigned node, once scheduled.
    pub node_id: Option<NodeId>,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Start time, if it has been started.
    #[serde(with = "time::serde::rfc3339::option")]
    pub started_at: Option<OffsetDateTime>,
}

/// Body for `POST /v1/projects/{project}/computers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateComputerRequest {
    /// Optional display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// CPU, memory and disk overrides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<CreateComputerResources>,
    /// Whether the computer is persistent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistent: Option<bool>,
    /// OCI image reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Outbound network rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egress: Option<EgressPolicy>,
    /// Environment variables visible to processes in the guest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    /// Lifetime in seconds for an ephemeral computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// Minion to run as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minion: Option<String>,
}

/// Resource overrides for a new computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateComputerResources {
    /// Virtual CPUs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u16>,
    /// Memory in MiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,
    /// Disk in GiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u32>,
}

/// A minion as returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinionResponse {
    /// Minion id.
    pub id: String,
    /// Owning org.
    pub org_id: OrgId,
    /// Backing service account id.
    pub service_account_id: ServiceAccountId,
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Default model as `provider/model`.
    pub default_model: Option<String>,
    /// Standing instructions.
    pub instructions: String,
    /// Computer defaults.
    pub computer: serde_json::Value,
    /// Whether only editors and owners may change it.
    pub locked: bool,
    /// Whether this is the org's default minion.
    pub is_default: bool,
    /// Creator, when known.
    pub created_by: Option<UserId>,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last update time.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Access grants.
    pub access: Vec<MinionAccessResponse>,
    /// Editors.
    pub editors: Vec<MinionEditorResponse>,
    /// Whether the caller may edit it.
    pub can_edit: bool,
}

/// One access grant on a minion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinionAccessResponse {
    /// Subject kind: `user` or `team`.
    pub subject_kind: String,
    /// Subject id.
    pub subject_id: String,
    /// Display name.
    pub display_name: String,
}

/// One editor on a minion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinionEditorResponse {
    /// Editor user id.
    pub user: UserId,
    /// Display name.
    pub display_name: String,
}

/// Body for `POST /v1/minions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateMinionRequest {
    /// Name.
    pub name: String,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Default model as `provider/model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Standing instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Whether only editors and owners may change it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
}

/// Body for `PATCH /v1/minions/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct UpdateMinionRequest {
    /// New name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New default model, or `Some(None)` to clear it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<Option<String>>,
    /// New instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// New locked flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
}

impl UpdateMinionRequest {
    /// Whether no fields are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.default_model.is_none()
            && self.instructions.is_none()
            && self.locked.is_none()
    }
}

/// Task counts returned with a goal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTaskCountsResponse {
    /// Tasks to do.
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

/// Counts returned with a goal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalCountsResponse {
    /// Task counts by status.
    pub tasks: GoalTaskCountsResponse,
    /// Live sessions on the goal.
    pub agents_running: i64,
    /// Total spend in micro-dollars.
    pub cost_micros: i64,
}

/// One member of a goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalMemberResponse {
    /// User id.
    pub user: UserId,
    /// Display name.
    pub display_name: String,
    /// Email address.
    pub email: String,
    /// User who added the member.
    pub added_by: Option<UserId>,
    /// Time the member was added.
    #[serde(with = "time::serde::rfc3339")]
    pub added_at: OffsetDateTime,
}

/// A goal's open run as returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentGoalRunResponse {
    /// Run number within the goal.
    pub number: i32,
    /// Run title.
    pub title: String,
    /// When the run started.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    /// Cost of the run so far in micro-dollars.
    pub cost_micros: i64,
}

/// A goal as returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalResponse {
    /// Goal id.
    pub id: GoalId,
    /// Owning org.
    pub org_id: OrgId,
    /// Owning project.
    pub project_id: ProjectId,
    /// Name.
    pub name: String,
    /// Visibility: `private` or `shared`.
    pub visibility: String,
    /// Minion id for a shared goal.
    pub minion_id: Option<String>,
    /// Status.
    pub status: String,
    /// Prebuilt image reference.
    pub image: Option<String>,
    /// Orchestrator model override.
    #[serde(default)]
    pub orchestrator_model: Option<String>,
    /// Default placement.
    pub default_placement: String,
    /// Maximum live agents.
    pub max_agents: i32,
    /// Spend cap in micro-dollars.
    pub max_cost_micros: Option<i64>,
    /// Per-run spend cap in micro-dollars.
    #[serde(default)]
    pub max_run_cost_micros: Option<i64>,
    /// Shared persistent computer id.
    pub shared_computer_id: Option<ComputerId>,
    /// Next task number.
    pub next_task_number: i32,
    /// Creator.
    pub created_by: UserId,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Update time.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Close time.
    #[serde(with = "time::serde::rfc3339::option")]
    pub closed_at: Option<OffsetDateTime>,
    /// Members.
    pub members: Vec<GoalMemberResponse>,
    /// Counts.
    pub counts: GoalCountsResponse,
    /// Open run, when one exists.
    #[serde(default)]
    pub current_run: Option<CurrentGoalRunResponse>,
    /// Total number of runs.
    #[serde(default)]
    pub run_count: i64,
    /// Earliest next firing among enabled schedules.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub next_run_at: Option<OffsetDateTime>,
}

/// Body for `POST /v1/projects/{project}/goals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateGoalRequest {
    /// Goal name.
    pub name: String,
    /// Visibility: `private` or `shared`.
    pub visibility: String,
    /// Minion id or name for a shared goal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minion: Option<String>,
    /// Prebuilt image reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Default placement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_placement: Option<String>,
    /// Maximum live agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agents: Option<i32>,
    /// Spend cap in micro-dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<i64>,
    /// Per-run spend cap in micro-dollars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_run_cost_micros: Option<i64>,
}

/// Body for `PATCH /v1/goals/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateGoalRequest {
    /// New goal name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// New default placement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_placement: Option<String>,
    /// New maximum live agents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agents: Option<i32>,
    /// New spend cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_micros: Option<Option<i64>>,
    /// New per-run spend cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_run_cost_micros: Option<Option<i64>>,
    /// New image; `Some(None)` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Option<String>>,
    /// New orchestrator model; `Some(None)` clears it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchestrator_model: Option<Option<String>>,
}

/// Agent assigned to a goal task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTaskAgentResponse {
    /// Session id.
    pub session_id: SessionId,
    /// Session status.
    pub status: SessionStatus,
}

/// A task on a goal board.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalTaskResponse {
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
    /// Status.
    pub status: String,
    /// Ordering position.
    pub position: f64,
    /// Result.
    pub result: String,
    /// Assigned session id.
    pub session_id: Option<SessionId>,
    /// Creating user id.
    pub created_by_user_id: Option<UserId>,
    /// Creating session id.
    pub created_by_session_id: Option<SessionId>,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Update time.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Dependency task numbers.
    pub depends_on: Vec<i32>,
    /// Assigned agent.
    pub agent: Option<GoalTaskAgentResponse>,
    /// Run number the task was created in.
    #[serde(default)]
    pub run_number: Option<i32>,
}

/// A pull request tracked on a goal board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPullRequestResponse {
    /// Pull request id.
    pub id: PullRequestId,
    /// Owning goal.
    pub goal_id: GoalId,
    /// Repository full name.
    pub repository: String,
    /// GitHub pull request number, when known.
    pub number: Option<i32>,
    /// Title.
    pub title: String,
    /// Lifecycle state.
    pub state: String,
    /// Draft flag.
    pub draft: bool,
    /// Checks state.
    pub checks: String,
    /// Review decision.
    pub review: String,
    /// Task number, when tied to one.
    pub task: Option<i32>,
    /// Task id, when tied to one.
    pub task_id: Option<GoalTaskId>,
    /// Session that opened it, when opened by a goal session.
    pub session_id: Option<SessionId>,
    /// Web URL.
    pub url: String,
    /// Head branch.
    pub head: String,
    /// Base branch.
    pub base: String,
    /// Head commit sha.
    pub head_sha: String,
    /// Request id receipt.
    pub request_id: String,
    /// Failure reason, when failed.
    pub failure_reason: Option<String>,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last sync time.
    #[serde(with = "time::serde::rfc3339")]
    pub synced_at: OffsetDateTime,
}

/// Envelope for goal pull request lists.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct GoalPullRequestsEnvelope {
    pull_requests: Vec<GoalPullRequestResponse>,
}

/// Body for `POST /v1/goals/{id}/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreateGoalTaskRequest {
    /// Title.
    pub title: String,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Dependency task numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<i32>>,
    /// Task number to place this task after.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<i32>,
}

/// Body for `PATCH /v1/goals/{id}/tasks/{number}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateGoalTaskRequest {
    /// New title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// New description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// New result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Replacement dependency numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<i32>>,
    /// Task number to reorder after.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<i32>,
}

impl UpdateGoalTaskRequest {
    /// Whether no fields are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.description.is_none()
            && self.status.is_none()
            && self.result.is_none()
            && self.depends_on.is_none()
            && self.after.is_none()
    }
}

/// A goal session as returned by the agents endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalAgentResponse {
    /// Session id.
    pub id: SessionId,
    /// Goal id.
    pub goal_id: GoalId,
    /// Role on the goal.
    pub role: String,
    /// Title.
    pub title: String,
    /// Session status.
    pub status: SessionStatus,
    /// Model.
    pub model: String,
    /// Task number.
    pub task_number: Option<i32>,
    /// Computer id.
    pub computer_id: Option<ComputerId>,
    /// Placement.
    pub placement: String,
    /// Spend in micro-dollars.
    pub cost_micros: i64,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// End time.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
}

/// A message posted to a goal thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalMessageResponse {
    /// Message id.
    pub id: i64,
    /// Author user id.
    pub author: Option<UserId>,
    /// Author display name.
    pub author_name: String,
    /// Message text.
    pub text: String,
    /// Delivery state.
    pub state: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// An orchestrator session in a goal thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalThreadSessionResponse {
    /// Session id.
    pub id: SessionId,
    /// Session status.
    pub status: SessionStatus,
    /// Start time.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    /// End time.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ended_at: Option<OffsetDateTime>,
}

/// Response from `GET /v1/goals/{id}/thread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalThreadResponse {
    /// Orchestrator sessions, oldest first.
    pub sessions: Vec<GoalThreadSessionResponse>,
    /// Messages not yet delivered.
    pub pending_messages: Vec<GoalMessageResponse>,
}

/// Body for `POST /v1/goals/{id}/agents`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StartGoalAgentRequest {
    /// Task number to work on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<i32>,
    /// Initial prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Session title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Model as `provider/model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Placement: `fresh` or `shared`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
    /// Extra instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Who last changed a goal file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFileModifiedByResponse {
    /// `user`, `agent` or `computer`.
    pub kind: String,
    /// User id when a person changed it.
    #[serde(default)]
    pub user_id: Option<UserId>,
    /// Session id when an agent changed it.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Task number when an agent worked on a task.
    #[serde(default)]
    pub task_number: Option<i32>,
    /// Computer id when a computer changed it without a live session.
    #[serde(default)]
    pub computer_id: Option<ComputerId>,
}

/// One entry in a goal's file store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFileEntryResponse {
    /// Absolute path within the goal.
    pub path: String,
    /// Entry name.
    pub name: String,
    /// `file` or `dir`.
    pub kind: String,
    /// Object id for a file.
    pub object_id: Option<GoalFileObjectId>,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 in lowercase hex, when known.
    pub sha256: Option<String>,
    /// Permission bits.
    pub mode: u32,
    /// Version within the goal.
    pub version: u64,
    /// Last change time.
    #[serde(with = "time::serde::rfc3339")]
    pub modified_at: OffsetDateTime,
    /// Last writer.
    pub modified_by: Option<GoalFileModifiedByResponse>,
}

/// Storage use against a goal's quotas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFileUsageResponse {
    /// Bytes used.
    pub used_bytes: u64,
    /// Entries used.
    pub used_entries: u64,
    /// Maximum bytes allowed.
    pub quota_bytes: u64,
    /// Maximum entries allowed.
    pub quota_entries: u64,
}

/// Response from `GET /v1/goals/{id}/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFileListResponse {
    /// Entries in the directory.
    pub entries: Vec<GoalFileEntryResponse>,
    /// Cursor when more entries follow.
    pub next_cursor: Option<String>,
    /// Usage against both quotas.
    pub usage: GoalFileUsageResponse,
}

/// Body for `POST /v1/goals/{id}/files/rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenameGoalFileRequest {
    /// Source path.
    pub from: String,
    /// Destination path.
    pub to: String,
    /// Whether to replace an existing destination.
    pub replace: bool,
}

/// One entry returned by a computer directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntryResponse {
    /// Entry name inside the directory.
    pub name: String,
    /// Entry kind: `file`, `dir`, `symlink` or `other`.
    pub kind: String,
    /// Size in bytes.
    pub size: u64,
    /// Unix permission bits.
    pub mode: u32,
    /// Modification time as an RFC 3339 timestamp.
    pub modified: String,
    /// Symlink target, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Response from `GET /v1/computers/{id}/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileListResponse {
    /// Normalised directory path.
    pub path: String,
    /// Entries sorted directories first, then by name.
    pub entries: Vec<FileEntryResponse>,
    /// Whether more entries existed than were returned.
    pub truncated: bool,
}

/// Response from `PUT /v1/computers/{id}/files/content`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadResponse {
    /// Number of bytes written.
    pub size: u64,
    /// SHA-256 digest of the uploaded bytes, in lowercase hex.
    pub sha256: String,
}

/// Actor in an audit log item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditActor {
    /// Actor kind: `user`, `service_account`, `agent`, `system` or `cli`.
    pub kind: String,
    /// Actor id, for users, service accounts and sessions.
    pub id: Option<String>,
    /// Display name.
    pub display: String,
}

/// Credential used for an audited action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditCredential {
    /// Credential kind: `api_key`, `login_token` or `cli`.
    pub kind: String,
    /// API key id, when an API key was used.
    pub id: Option<String>,
}

/// One audit log item returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditItem {
    /// Event id.
    pub id: i64,
    /// When the event was recorded.
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Owning org, when the event belongs to one.
    #[serde(default)]
    pub org_id: Option<OrgId>,
    /// Who performed the action.
    pub actor: AuditActor,
    /// Principal an agent acted on behalf of.
    pub on_behalf_of: Option<Principal>,
    /// Credential used, when one was presented.
    pub credential: Option<AuditCredential>,
    /// Action name.
    pub action: String,
    /// Target identifier.
    pub target: String,
    /// Non-secret detail.
    pub detail: serde_json::Value,
    /// Client IP.
    pub ip: Option<String>,
    /// Client user agent.
    pub user_agent: Option<String>,
    /// Related session, when there is one.
    #[serde(default)]
    pub session_id: Option<SessionId>,
    /// Related computer, when there is one.
    #[serde(default)]
    pub computer_id: Option<ComputerId>,
    /// Position in the organisation's hash chain, once sealed.
    #[serde(default)]
    pub chain_seq: Option<i64>,
    /// Previous hash in lowercase hex, once sealed.
    #[serde(default)]
    pub prev_hash: Option<String>,
    /// This event's hash in lowercase hex, once sealed.
    #[serde(default)]
    pub hash: Option<String>,
}

/// Result of `GET /v1/audit/verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditVerifyResponse {
    /// Events in the organisation's audit log.
    pub events: i64,
    /// Events sealed into the hash chain.
    pub sealed: i64,
    /// Events not yet sealed.
    pub unsealed: i64,
    /// First broken event, when the chain does not verify.
    pub first_break: Option<AuditChainBreak>,
}

/// The first event that breaks an organisation's audit hash chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditChainBreak {
    /// Event id.
    pub id: i64,
    /// Chain position stored on the event.
    pub chain_seq: i64,
}

/// Manifest returned by `GET /v1/sessions/{id}/manifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionManifestResponse {
    /// The session.
    pub session_id: SessionId,
    /// What was requested when the session was created.
    pub requested: serde_json::Value,
    /// When the requested half was written.
    #[serde(with = "time::serde::rfc3339")]
    pub requested_at: OffsetDateTime,
    /// What the node and guest resolved when the agent first started.
    pub resolved: Option<serde_json::Value>,
    /// When the resolved half was written.
    #[serde(with = "time::serde::rfc3339::option")]
    pub resolved_at: Option<OffsetDateTime>,
    /// SHA-256 of the canonical JSON of both halves, once resolved.
    pub sha256: Option<String>,
}

/// Response from `GET /v1/audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditListResponse {
    /// Events, newest first.
    pub events: Vec<AuditItem>,
    /// Cursor for the next page.
    pub next_cursor: Option<String>,
}

/// Filters for audit log reads and exports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditFilters {
    /// Actor id or kind.
    pub actor: Option<String>,
    /// Actor kind.
    pub actor_kind: Option<String>,
    /// Principal an agent acted on behalf of.
    pub on_behalf_of: Option<String>,
    /// Whether to include agent events in list results.
    pub include_agents: Option<bool>,
    /// Exact action or `area.*`.
    pub action: Option<String>,
    /// Exact target.
    pub target: Option<String>,
    /// Session id.
    pub session: Option<String>,
    /// Computer id.
    pub computer: Option<String>,
    /// Entity for scoped activity reads, as `kind:id`.
    pub entity: Option<String>,
    /// Earliest timestamp.
    pub since: Option<String>,
    /// Latest timestamp.
    pub until: Option<String>,
    /// Page size.
    pub limit: Option<u32>,
    /// Pagination cursor.
    pub cursor: Option<String>,
}

/// A team reference returned by member and invite endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamRefResponse {
    /// Team id.
    pub id: TeamId,
    /// Team name.
    pub name: String,
}

/// Member JSON returned by `GET /v1/members`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberResponse {
    /// User id.
    pub user: UserId,
    /// Email address.
    pub email: String,
    /// Display name.
    pub display_name: String,
    /// Organisation role, if any.
    pub org_role: Option<BuiltinRole>,
    /// Teams in this org.
    pub teams: Vec<TeamRefResponse>,
    /// Last active time.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_active: Option<OffsetDateTime>,
    /// Membership status.
    pub status: String,
}

/// Invite JSON returned by `POST /v1/invites`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteResponse {
    /// Invite id.
    pub id: String,
    /// Invited email.
    pub email: String,
    /// Role applied on acceptance.
    pub role: BuiltinRole,
    /// Teams joined on acceptance.
    pub teams: Vec<TeamRefResponse>,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Expiry time.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// Single-use token, returned only on creation.
    #[serde(default)]
    pub token: Option<String>,
    /// Accept URL, returned only on creation.
    #[serde(default)]
    pub accept_url: Option<String>,
}

/// Team JSON returned by team endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamResponse {
    /// Team id.
    pub id: TeamId,
    /// Team name.
    pub name: String,
    /// Creation time.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Member user ids.
    pub members: Vec<UserId>,
}

/// Project JSON returned by project management endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectResponse {
    /// Project id.
    pub id: ProjectId,
    /// Project slug.
    pub slug: String,
    /// Project name.
    pub name: String,
    /// Archive time, when archived.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub archived_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct MembersEnvelope {
    members: Vec<MemberResponse>,
}

#[derive(Deserialize)]
struct TeamsEnvelope {
    teams: Vec<TeamResponse>,
}

/// One item yielded by [`Client::stream_events`].
#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// A session event parsed from an SSE `data:` field.
    Event(SessionEvent),
}

/// Errors from API calls and event streams.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The server returned a non-2xx response with the standard error body.
    #[error("api error {status} {code}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// The HTTP request failed before a response was received.
    #[error("request failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// The response body was not the expected JSON.
    #[error("invalid response: {0}")]
    Decode(String),
    /// Reading or writing a local file failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The event stream failed repeatedly before the session ended.
    #[error("event stream failed: {0}")]
    Stream(String),
}

/// Typed HTTP client for the Software Factories API.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

#[derive(Deserialize)]
struct MinionsEnvelope {
    minions: Vec<MinionResponse>,
}

#[derive(Deserialize)]
struct GoalsEnvelope {
    goals: Vec<GoalResponse>,
}

#[derive(Deserialize)]
struct GoalTasksEnvelope {
    tasks: Vec<GoalTaskResponse>,
}

impl Client {
    /// Creates a client for `base_url` authenticated with `api_key`.
    #[must_use]
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        let base_url = base_url.into();
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
        }
    }

    /// Returns the API base URL without a trailing slash.
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the API key used for authentication.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn encoded_query_value(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                encoded.push(char::from(byte));
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        encoded
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.get(self.url(path)).bearer_auth(&self.api_key)
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.post(self.url(path)).bearer_auth(&self.api_key)
    }

    fn put(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.put(self.url(path)).bearer_auth(&self.api_key)
    }

    fn patch(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.patch(self.url(path)).bearer_auth(&self.api_key)
    }

    fn delete(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.delete(self.url(path)).bearer_auth(&self.api_key)
    }

    async fn decode<T: DeserializeOwned>(response: Response) -> Result<T, ClientError> {
        let response = check_status(response).await?;
        response
            .json::<T>()
            .await
            .map_err(|error| ClientError::Decode(error.to_string()))
    }

    /// Fetches the authenticated principal and permissions.
    pub async fn whoami(&self) -> Result<Whoami, ClientError> {
        let response = self.get("/v1/whoami").send().await?;
        Self::decode(response).await
    }

    /// Lists the pools the caller's org can use and their nodes.
    pub async fn list_nodes(&self) -> Result<NodesResponse, ClientError> {
        let response = self.get("/v1/nodes").send().await?;
        Self::decode(response).await
    }

    /// Issues a one-time join token for a pool.
    pub async fn create_node_join_token(
        &self,
        pool: PoolId,
        ttl_minutes: Option<u32>,
    ) -> Result<CreatedJoinTokenResponse, ClientError> {
        #[derive(Serialize)]
        struct Body {
            #[serde(skip_serializing_if = "Option::is_none")]
            ttl_minutes: Option<u32>,
        }
        let response = self
            .post(&format!("/v1/pools/{pool}/join-tokens"))
            .json(&Body { ttl_minutes })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Creates a session, optionally starting a run with an initial prompt.
    pub async fn create_session(
        &self,
        project: &str,
        request: &CreateSessionRequest,
    ) -> Result<SessionResponse, ClientError> {
        let response = self
            .post(&format!("/v1/projects/{project}/sessions"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Lists sessions in a project.
    pub async fn list_sessions(&self, project: &str) -> Result<Vec<SessionResponse>, ClientError> {
        let response = self
            .get(&format!("/v1/projects/{project}/sessions"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Fetches one session.
    pub async fn get_session(&self, session: SessionId) -> Result<SessionResponse, ClientError> {
        let response = self.get(&format!("/v1/sessions/{session}")).send().await?;
        Self::decode(response).await
    }

    /// Returns the immutable manifest for a session.
    pub async fn get_session_manifest(
        &self,
        session: SessionId,
    ) -> Result<SessionManifestResponse, ClientError> {
        let response = self
            .get(&format!("/v1/sessions/{session}/manifest"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Verifies the caller's organisation audit hash chain.
    pub async fn verify_audit(&self) -> Result<AuditVerifyResponse, ClientError> {
        let response = self.get("/v1/audit/verify").send().await?;
        Self::decode(response).await
    }

    /// Sends a prompt to an existing session.
    pub async fn send_prompt(
        &self,
        session: SessionId,
        text: &str,
    ) -> Result<PromptResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            text: &'a str,
        }
        let response = self
            .post(&format!("/v1/sessions/{session}/prompts"))
            .json(&Body { text })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Cancels the current run of a session.
    pub async fn cancel_session(&self, session: SessionId) -> Result<(), ClientError> {
        let response = self
            .post(&format!("/v1/sessions/{session}/cancel"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Answers an approval request for a session.
    pub async fn answer_approval(
        &self,
        session: SessionId,
        approval_id: ApprovalId,
        allowed: bool,
    ) -> Result<(), ClientError> {
        #[derive(Serialize)]
        struct Body {
            allowed: bool,
        }
        let response = self
            .post(&format!("/v1/sessions/{session}/approvals/{approval_id}"))
            .json(&Body { allowed })
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Fetches stored session events after `after_seq`.
    pub async fn events(
        &self,
        session: SessionId,
        after_seq: u64,
        limit: Option<u32>,
    ) -> Result<EventsResponse, ClientError> {
        let mut path = format!("/v1/sessions/{session}/events?after_seq={after_seq}");
        if let Some(limit) = limit {
            path.push_str(&format!("&limit={limit}"));
        }
        let response = self.get(&path).send().await?;
        Self::decode(response).await
    }

    /// Lists computers in a project.
    pub async fn list_computers(
        &self,
        project: &str,
    ) -> Result<Vec<ComputerResponse>, ClientError> {
        let response = self
            .get(&format!("/v1/projects/{project}/computers"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Creates a computer in a project.
    pub async fn create_computer(
        &self,
        project: &str,
        request: &CreateComputerRequest,
    ) -> Result<ComputerResponse, ClientError> {
        let response = self
            .post(&format!("/v1/projects/{project}/computers"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Fetches one computer.
    pub async fn get_computer(
        &self,
        computer: ComputerId,
    ) -> Result<ComputerResponse, ClientError> {
        let response = self
            .get(&format!("/v1/computers/{computer}"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Stops a computer with the given stop mode.
    pub async fn stop_computer(
        &self,
        computer: ComputerId,
        mode: StopMode,
    ) -> Result<ComputerResponse, ClientError> {
        #[derive(Serialize)]
        struct Body {
            mode: StopMode,
        }
        let response = self
            .post(&format!("/v1/computers/{computer}/stop"))
            .json(&Body { mode })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Starts a stopped or suspended computer.
    pub async fn start_computer(
        &self,
        computer: ComputerId,
    ) -> Result<ComputerResponse, ClientError> {
        let response = self
            .post(&format!("/v1/computers/{computer}/start"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Destroys a computer.
    pub async fn delete_computer(&self, computer: ComputerId) -> Result<(), ClientError> {
        let response = self
            .delete(&format!("/v1/computers/{computer}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Lists one directory in a computer.
    pub async fn list_files(
        &self,
        computer: ComputerId,
        path: &str,
    ) -> Result<FileListResponse, ClientError> {
        let encoded = Self::encoded_query_value(path);
        let response = self
            .get(&format!("/v1/computers/{computer}/files?path={encoded}"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Uploads a file stream to a computer.
    pub async fn put_file<S>(
        &self,
        computer: ComputerId,
        path: &str,
        mode: u32,
        stream: S,
        content_length: Option<u64>,
    ) -> Result<UploadResponse, ClientError>
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        let mode_text = format!("{mode:04o}");
        let encoded_path = Self::encoded_query_value(path);
        let mut request = self
            .http
            .put(self.url(&format!(
                "/v1/computers/{computer}/files/content?path={encoded_path}&mode={mode_text}"
            )))
            .bearer_auth(&self.api_key);
        if let Some(length) = content_length {
            request = request.header(reqwest::header::CONTENT_LENGTH, length);
        }
        let response = request
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Downloads a computer file to a local path.
    pub async fn download_file_to(
        &self,
        computer: ComputerId,
        path: &str,
        destination: &Path,
    ) -> Result<(), ClientError> {
        let encoded = Self::encoded_query_value(path);
        let response = self
            .get(&format!(
                "/v1/computers/{computer}/files/content?path={encoded}"
            ))
            .send()
            .await?;
        let response = check_status(response).await?;
        let mut file = tokio::fs::File::create(destination).await?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(())
    }

    fn audit_query(filters: &AuditFilters) -> String {
        let mut pairs: Vec<(&str, String)> = Vec::new();
        for (key, value) in [
            ("actor", filters.actor.as_ref()),
            ("actor_kind", filters.actor_kind.as_ref()),
            ("on_behalf_of", filters.on_behalf_of.as_ref()),
            ("action", filters.action.as_ref()),
            ("target", filters.target.as_ref()),
            ("session", filters.session.as_ref()),
            ("computer", filters.computer.as_ref()),
            ("since", filters.since.as_ref()),
            ("until", filters.until.as_ref()),
            ("cursor", filters.cursor.as_ref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                pairs.push((key, value.clone()));
            }
        }
        if let Some(include_agents) = filters.include_agents {
            pairs.push(("include_agents", include_agents.to_string()));
        }
        if let Some(limit) = filters.limit {
            pairs.push(("limit", limit.to_string()));
        }
        if pairs.is_empty() {
            return String::new();
        }
        let query = pairs
            .into_iter()
            .map(|(key, value)| format!("{key}={}", Self::encoded_query_value(&value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("?{query}")
    }

    fn activity_query(entity: &str, filters: &AuditFilters, limit: Option<u32>) -> String {
        let mut pairs: Vec<(&str, String)> = vec![("entity", entity.to_owned())];
        if let Some(include_agents) = filters.include_agents {
            pairs.push(("include_agents", include_agents.to_string()));
        }
        if let Some(cursor) = filters.cursor.as_ref().filter(|value| !value.is_empty()) {
            pairs.push(("cursor", cursor.clone()));
        }
        if let Some(limit) = limit.or(filters.limit) {
            pairs.push(("limit", limit.to_string()));
        }
        let query = pairs
            .into_iter()
            .map(|(key, value)| format!("{key}={}", Self::encoded_query_value(&value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("?{query}")
    }

    async fn list_activity_page(
        &self,
        entity: &str,
        filters: &AuditFilters,
        limit: u32,
    ) -> Result<AuditListResponse, ClientError> {
        let query = Self::activity_query(entity, filters, Some(limit));
        let response = self.get(&format!("/v1/activity{query}")).send().await?;
        Self::decode(response).await
    }

    /// Lists activity events for one entity in the caller's org.
    pub async fn list_activity(
        &self,
        entity: &str,
        filters: &AuditFilters,
    ) -> Result<AuditListResponse, ClientError> {
        let query = Self::activity_query(entity, filters, None);
        let response = self.get(&format!("/v1/activity{query}")).send().await?;
        Self::decode(response).await
    }

    /// Lists audit events for the caller's org.
    pub async fn list_audit(
        &self,
        filters: &AuditFilters,
    ) -> Result<AuditListResponse, ClientError> {
        if let Some(entity) = filters.entity.as_deref().filter(|value| !value.is_empty()) {
            return self.list_activity(entity, filters).await;
        }
        let query = Self::audit_query(filters);
        let response = self.get(&format!("/v1/audit{query}")).send().await?;
        Self::decode(response).await
    }

    /// Lists the caller's secrets for `owner` without values.
    pub async fn list_secrets(&self, owner: &str) -> Result<Vec<SecretResponse>, ClientError> {
        let response = self
            .get(&format!(
                "/v1/secrets?owner={}",
                Self::encoded_query_value(owner)
            ))
            .send()
            .await?;
        let list: SecretListResponse = Self::decode(response).await?;
        Ok(list.secrets)
    }

    /// Creates a secret for `owner`.
    pub async fn create_secret(
        &self,
        owner: &str,
        request: &CreateSecretRequest,
    ) -> Result<SecretResponse, ClientError> {
        let response = self
            .post(&format!(
                "/v1/secrets?owner={}",
                Self::encoded_query_value(owner)
            ))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Deletes a secret.
    pub async fn delete_secret(&self, id: SecretId) -> Result<(), ClientError> {
        let response = self.delete(&format!("/v1/secrets/{id}")).send().await?;
        check_status(response).await?;
        Ok(())
    }

    /// Streams audit events as JSON Lines into `out`.
    pub async fn export_audit(
        &self,
        filters: &AuditFilters,
        out: &mut impl Write,
    ) -> Result<(), ClientError> {
        if let Some(entity) = filters.entity.as_deref().filter(|value| !value.is_empty()) {
            let mut cursor = filters.cursor.clone();
            loop {
                let mut page_filters = filters.clone();
                page_filters.cursor = cursor;
                let page = self.list_activity_page(entity, &page_filters, 500).await?;
                for item in page.events {
                    let line = serde_json::to_string(&item)
                        .map_err(|error| ClientError::Decode(error.to_string()))?;
                    writeln!(out, "{line}")?;
                }
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            out.flush()?;
            return Ok(());
        }
        let query = Self::audit_query(filters);
        let response = self.get(&format!("/v1/audit/export{query}")).send().await?;
        let response = check_status(response).await?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            out.write_all(&chunk?)?;
        }
        out.flush()?;
        Ok(())
    }

    /// Lists members of the caller's org.
    pub async fn list_members(&self) -> Result<Vec<MemberResponse>, ClientError> {
        let response = self.get("/v1/members").send().await?;
        let envelope: MembersEnvelope = Self::decode(response).await?;
        Ok(envelope.members)
    }

    /// Invites an email address to the caller's org.
    pub async fn invite_member(
        &self,
        email: &str,
        role: BuiltinRole,
        teams: &[TeamId],
    ) -> Result<InviteResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            email: &'a str,
            role: BuiltinRole,
            teams: &'a [TeamId],
        }
        let response = self
            .post("/v1/invites")
            .json(&Body { email, role, teams })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Removes a member from the caller's org.
    pub async fn remove_member(&self, user: UserId) -> Result<(), ClientError> {
        let response = self.delete(&format!("/v1/members/{user}")).send().await?;
        check_status(response).await?;
        Ok(())
    }

    /// Changes a member's organisation role.
    pub async fn set_member_role(
        &self,
        user: UserId,
        role: BuiltinRole,
    ) -> Result<MemberResponse, ClientError> {
        #[derive(Serialize)]
        struct Body {
            role: BuiltinRole,
        }
        let response = self
            .patch(&format!("/v1/members/{user}"))
            .json(&Body { role })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Lists teams in the caller's org.
    pub async fn list_teams(&self) -> Result<Vec<TeamResponse>, ClientError> {
        let response = self.get("/v1/teams").send().await?;
        let envelope: TeamsEnvelope = Self::decode(response).await?;
        Ok(envelope.teams)
    }

    /// Creates a team in the caller's org.
    pub async fn create_team(&self, name: &str) -> Result<TeamResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            name: &'a str,
        }
        let response = self.post("/v1/teams").json(&Body { name }).send().await?;
        Self::decode(response).await
    }

    /// Renames a team in the caller's org.
    pub async fn rename_team(&self, team: TeamId, name: &str) -> Result<TeamResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            name: &'a str,
        }
        let response = self
            .patch(&format!("/v1/teams/{team}"))
            .json(&Body { name })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Deletes a team in the caller's org.
    pub async fn delete_team(&self, team: TeamId) -> Result<(), ClientError> {
        let response = self.delete(&format!("/v1/teams/{team}")).send().await?;
        check_status(response).await?;
        Ok(())
    }

    /// Adds a user to a team.
    pub async fn add_team_member(&self, team: TeamId, user: UserId) -> Result<(), ClientError> {
        let response = self
            .put(&format!("/v1/teams/{team}/members/{user}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Removes a user from a team.
    pub async fn remove_team_member(&self, team: TeamId, user: UserId) -> Result<(), ClientError> {
        let response = self
            .delete(&format!("/v1/teams/{team}/members/{user}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Creates a project in the caller's org.
    pub async fn create_project(
        &self,
        slug: &str,
        name: &str,
    ) -> Result<ProjectResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            slug: &'a str,
            name: &'a str,
        }
        let response = self
            .post("/v1/projects")
            .json(&Body { slug, name })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Archives a project in the caller's org.
    pub async fn archive_project(&self, slug: &str) -> Result<ProjectResponse, ClientError> {
        let response = self
            .post(&format!("/v1/projects/{slug}/archive"))
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Lists minions visible to the caller.
    pub async fn list_minions(&self) -> Result<Vec<MinionResponse>, ClientError> {
        let response = self.get("/v1/minions").send().await?;
        let envelope: MinionsEnvelope = Self::decode(response).await?;
        Ok(envelope.minions)
    }

    /// Fetches one minion.
    pub async fn get_minion(&self, id: MinionId) -> Result<MinionResponse, ClientError> {
        let response = self.get(&format!("/v1/minions/{id}")).send().await?;
        Self::decode(response).await
    }

    /// Creates a minion.
    pub async fn create_minion(
        &self,
        request: &CreateMinionRequest,
    ) -> Result<MinionResponse, ClientError> {
        let response = self.post("/v1/minions").json(request).send().await?;
        Self::decode(response).await
    }

    /// Updates a minion.
    pub async fn update_minion(
        &self,
        id: MinionId,
        request: &UpdateMinionRequest,
    ) -> Result<MinionResponse, ClientError> {
        let response = self
            .patch(&format!("/v1/minions/{id}"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Deletes a minion.
    pub async fn delete_minion(&self, id: MinionId) -> Result<(), ClientError> {
        let response = self.delete(&format!("/v1/minions/{id}")).send().await?;
        check_status(response).await?;
        Ok(())
    }

    /// Grants a user or team access to a minion.
    pub async fn grant_minion_access(
        &self,
        id: MinionId,
        kind: &str,
        subject: &str,
    ) -> Result<(), ClientError> {
        let response = self
            .put(&format!("/v1/minions/{id}/access/{kind}/{subject}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Revokes a user or team's access to a minion.
    pub async fn revoke_minion_access(
        &self,
        id: MinionId,
        kind: &str,
        subject: &str,
    ) -> Result<(), ClientError> {
        let response = self
            .delete(&format!("/v1/minions/{id}/access/{kind}/{subject}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Lists goals the caller can see in a project.
    pub async fn list_goals(&self, project: &str) -> Result<Vec<GoalResponse>, ClientError> {
        let response = self
            .get(&format!("/v1/projects/{project}/goals"))
            .send()
            .await?;
        let envelope: GoalsEnvelope = Self::decode(response).await?;
        Ok(envelope.goals)
    }

    /// Creates a goal in a project.
    pub async fn create_goal(
        &self,
        project: &str,
        request: &CreateGoalRequest,
    ) -> Result<GoalResponse, ClientError> {
        let response = self
            .post(&format!("/v1/projects/{project}/goals"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Fetches one goal.
    pub async fn get_goal(&self, id: GoalId) -> Result<GoalResponse, ClientError> {
        let response = self.get(&format!("/v1/goals/{id}")).send().await?;
        Self::decode(response).await
    }

    /// Updates one goal.
    pub async fn update_goal(
        &self,
        id: GoalId,
        request: &UpdateGoalRequest,
    ) -> Result<GoalResponse, ClientError> {
        let response = self
            .patch(&format!("/v1/goals/{id}"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Lists tasks on a goal board.
    pub async fn list_goal_tasks(
        &self,
        goal: GoalId,
    ) -> Result<Vec<GoalTaskResponse>, ClientError> {
        let response = self.get(&format!("/v1/goals/{goal}/tasks")).send().await?;
        let envelope: GoalTasksEnvelope = Self::decode(response).await?;
        Ok(envelope.tasks)
    }

    /// Lists pull requests tracked on a goal board.
    pub async fn list_goal_pull_requests(
        &self,
        goal: GoalId,
    ) -> Result<Vec<GoalPullRequestResponse>, ClientError> {
        let response = self
            .get(&format!("/v1/goals/{goal}/pull-requests"))
            .send()
            .await?;
        let envelope: GoalPullRequestsEnvelope = Self::decode(response).await?;
        Ok(envelope.pull_requests)
    }

    /// Creates a task on a goal board.
    pub async fn create_goal_task(
        &self,
        goal: GoalId,
        request: &CreateGoalTaskRequest,
    ) -> Result<GoalTaskResponse, ClientError> {
        let response = self
            .post(&format!("/v1/goals/{goal}/tasks"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Updates one task on a goal board.
    pub async fn update_goal_task(
        &self,
        goal: GoalId,
        number: i32,
        request: &UpdateGoalTaskRequest,
    ) -> Result<GoalTaskResponse, ClientError> {
        let response = self
            .patch(&format!("/v1/goals/{goal}/tasks/{number}"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Starts an agent on a goal.
    pub async fn start_goal_agent(
        &self,
        goal: GoalId,
        request: &StartGoalAgentRequest,
    ) -> Result<GoalAgentResponse, ClientError> {
        let response = self
            .post(&format!("/v1/goals/{goal}/agents"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Lists one directory in a goal's file store.
    pub async fn list_goal_files(
        &self,
        goal: GoalId,
        dir: &str,
        cursor: Option<&str>,
    ) -> Result<GoalFileListResponse, ClientError> {
        let mut uri = format!(
            "/v1/goals/{goal}/files?dir={}",
            Self::encoded_query_value(dir)
        );
        if let Some(cursor) = cursor {
            uri.push_str("&cursor=");
            uri.push_str(&Self::encoded_query_value(cursor));
        }
        let response = self.get(&uri).send().await?;
        Self::decode(response).await
    }

    /// Downloads a goal file response stream for reading.
    pub async fn download_goal_file(
        &self,
        goal: GoalId,
        path: &str,
    ) -> Result<Response, ClientError> {
        let response = self
            .get(&format!(
                "/v1/goals/{goal}/files/content?path={}",
                Self::encoded_query_value(path)
            ))
            .send()
            .await?;
        check_status(response).await
    }

    /// Uploads a goal file, replacing its contents.
    pub async fn put_goal_file(
        &self,
        goal: GoalId,
        path: &str,
        body: Vec<u8>,
    ) -> Result<GoalFileEntryResponse, ClientError> {
        let response = self
            .put(&format!(
                "/v1/goals/{goal}/files/content?path={}",
                Self::encoded_query_value(path)
            ))
            .body(body)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Deletes a goal file or empty directory.
    pub async fn delete_goal_file(&self, goal: GoalId, path: &str) -> Result<(), ClientError> {
        let response = self
            .delete(&format!(
                "/v1/goals/{goal}/files?path={}",
                Self::encoded_query_value(path)
            ))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Renames a goal file or directory.
    pub async fn rename_goal_file(
        &self,
        goal: GoalId,
        request: &RenameGoalFileRequest,
    ) -> Result<GoalFileEntryResponse, ClientError> {
        let response = self
            .post(&format!("/v1/goals/{goal}/files/rename"))
            .json(request)
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Posts a message to a goal thread.
    pub async fn post_goal_message(
        &self,
        goal: GoalId,
        text: &str,
    ) -> Result<GoalMessageResponse, ClientError> {
        #[derive(Serialize)]
        struct Body<'a> {
            text: &'a str,
        }
        let response = self
            .post(&format!("/v1/goals/{goal}/messages"))
            .json(&Body { text })
            .send()
            .await?;
        Self::decode(response).await
    }

    /// Fetches a goal thread.
    pub async fn get_goal_thread(&self, goal: GoalId) -> Result<GoalThreadResponse, ClientError> {
        let response = self.get(&format!("/v1/goals/{goal}/thread")).send().await?;
        Self::decode(response).await
    }

    /// Adds a minion editor.
    pub async fn add_minion_editor(&self, id: MinionId, user: UserId) -> Result<(), ClientError> {
        let response = self
            .put(&format!("/v1/minions/{id}/editors/{user}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Removes a minion editor.
    pub async fn remove_minion_editor(
        &self,
        id: MinionId,
        user: UserId,
    ) -> Result<(), ClientError> {
        let response = self
            .delete(&format!("/v1/minions/{id}/editors/{user}"))
            .send()
            .await?;
        check_status(response).await?;
        Ok(())
    }

    /// Streams session events, reconnecting on drops until `session.ended`.
    pub fn stream_events(
        &self,
        session: SessionId,
        after_seq: u64,
    ) -> impl Stream<Item = Result<StreamItem, ClientError>> + Send + 'static {
        let state = StreamState {
            client: self.clone(),
            session,
            after_seq,
            last_event_id: None,
            last_seq_id: None,
            stream: None,
            parser: SseParser::default(),
            pending: VecDeque::new(),
            failures: 0,
            done: false,
        };
        futures::stream::unfold(state, |mut state| async move {
            loop {
                if state.done {
                    return None;
                }
                if let Some(parsed) = state.pending.pop_front() {
                    if let Some(id) = parsed.id {
                        let duplicate = match (id.parse::<u64>(), state.last_seq_id) {
                            (Ok(seq), Some(last)) => seq <= last,
                            _ => state.last_event_id.as_deref() == Some(id.as_str()),
                        };
                        if duplicate {
                            continue;
                        }
                        if let Ok(seq) = id.parse::<u64>() {
                            state.last_seq_id = Some(seq);
                        }
                        state.last_event_id = Some(id);
                    }
                    let ended = matches!(parsed.event.body, EventBody::SessionEnded { .. });
                    state.failures = 0;
                    if ended {
                        state.done = true;
                    }
                    return Some((Ok(StreamItem::Event(parsed.event)), state));
                }
                if state.stream.is_none() {
                    if state.failures > 0 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    match state.connect().await {
                        Ok(()) => {
                            state.parser = SseParser::default();
                        }
                        Err(ConnectError::Api(error)) => {
                            state.done = true;
                            return Some((Err(error), state));
                        }
                        Err(ConnectError::Retry(error)) => {
                            state.failures += 1;
                            if state.failures >= 10 {
                                state.done = true;
                                return Some((Err(error), state));
                            }
                            continue;
                        }
                    }
                }
                let next = match state.stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => continue,
                };
                match next {
                    Some(Ok(bytes)) => match state.parser.feed(&bytes) {
                        Ok(events) => state.pending.extend(events),
                        Err(error) => {
                            state.done = true;
                            return Some((Err(error), state));
                        }
                    },
                    Some(Err(error)) => {
                        state.stream = None;
                        state.parser = SseParser::default();
                        state.failures += 1;
                        if state.failures >= 10 {
                            state.done = true;
                            return Some((Err(ClientError::Stream(error.to_string())), state));
                        }
                    }
                    None => {
                        state.stream = None;
                        state.parser = SseParser::default();
                        state.failures += 1;
                        if state.failures >= 10 {
                            state.done = true;
                            return Some((
                                Err(ClientError::Stream(
                                    "connection closed before session ended".to_owned(),
                                )),
                                state,
                            ));
                        }
                    }
                }
            }
        })
    }
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

enum ConnectError {
    Api(ClientError),
    Retry(ClientError),
}

struct StreamState {
    client: Client,
    session: SessionId,
    after_seq: u64,
    last_event_id: Option<String>,
    last_seq_id: Option<u64>,
    stream: Option<ByteStream>,
    parser: SseParser,
    pending: VecDeque<ParsedEvent>,
    failures: u32,
    done: bool,
}

impl StreamState {
    async fn connect(&mut self) -> Result<(), ConnectError> {
        let after_seq = self
            .last_event_id
            .as_deref()
            .and_then(|id| id.parse::<u64>().ok())
            .unwrap_or(self.after_seq);
        let path = format!(
            "/v1/sessions/{}/events/stream?after_seq={after_seq}",
            self.session
        );
        let mut request = self.client.get(&path);
        if let Some(last_event_id) = &self.last_event_id {
            request = request.header("last-event-id", last_event_id);
        }
        let response = request
            .send()
            .await
            .map_err(|error| ConnectError::Retry(ClientError::Transport(error)))?;
        if !response.status().is_success() {
            let error = api_error(response).await;
            return Err(ConnectError::Api(error));
        }
        self.stream = Some(Box::pin(response.bytes_stream()));
        Ok(())
    }
}

async fn check_status(response: Response) -> Result<Response, ClientError> {
    if response.status().is_success() {
        return Ok(response);
    }
    Err(api_error(response).await)
}

async fn api_error(response: Response) -> ClientError {
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let (code, message) = parse_error_body(&text, status);
    ClientError::Api {
        status,
        code,
        message,
    }
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    code: String,
    message: String,
}

fn parse_error_body(text: &str, status: u16) -> (String, String) {
    if let Ok(envelope) = serde_json::from_str::<ErrorEnvelope>(text) {
        return (envelope.error.code, envelope.error.message);
    }
    let message = if text.trim().is_empty() {
        format!("request failed with status {status}")
    } else {
        text.trim().to_owned()
    };
    ("error".to_owned(), message)
}

#[derive(Debug, Default)]
struct SseParser {
    buffer: Vec<u8>,
    data: Option<String>,
    block_id: Option<String>,
}

#[derive(Debug)]
struct ParsedEvent {
    id: Option<String>,
    event: SessionEvent,
}

impl SseParser {
    fn feed(&mut self, bytes: &[u8]) -> Result<Vec<ParsedEvent>, ClientError> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(line) = self.take_line() {
            let line = String::from_utf8_lossy(&line).into_owned();
            self.process_line(&line, &mut events)?;
        }
        Ok(events)
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let mut index = 0;
        while index < self.buffer.len() {
            match self.buffer[index] {
                b'\n' => {
                    let line = self.buffer[..index].to_vec();
                    self.buffer.drain(..=index);
                    return Some(line);
                }
                b'\r' => {
                    if index + 1 < self.buffer.len() {
                        let skip = if self.buffer[index + 1] == b'\n' {
                            index + 2
                        } else {
                            index + 1
                        };
                        let line = self.buffer[..index].to_vec();
                        self.buffer.drain(..skip);
                        return Some(line);
                    }
                    return None;
                }
                _ => index += 1,
            }
        }
        None
    }

    fn process_line(
        &mut self,
        line: &str,
        events: &mut Vec<ParsedEvent>,
    ) -> Result<(), ClientError> {
        if line.is_empty() {
            let id = self.block_id.take();
            if let Some(data) = self.data.take() {
                let event = serde_json::from_str::<SessionEvent>(&data).map_err(|error| {
                    ClientError::Decode(format!("invalid session event: {error}"))
                })?;
                events.push(ParsedEvent { id, event });
            }
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "id" => {
                if !value.contains('\0') {
                    self.block_id = Some(value.to_owned());
                }
            }
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sf_core::session::{Channel, Role};

    use super::*;

    fn event(seq: u64, text: &str) -> SessionEvent {
        SessionEvent {
            session_id: SessionId::new(),
            seq,
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body: EventBody::MessageCompleted {
                role: Role::Assistant,
                channel: Channel::Text,
                text: text.to_owned(),
            },
        }
    }

    #[test]
    fn sse_parser_handles_events_split_at_every_byte_boundary() {
        let first = event(1, "line one\nhéllo");
        let second = event(2, "two");
        let first_data = serde_json::to_string(&first).expect("serializes");
        let second_data = serde_json::to_string(&second).expect("serializes");
        assert!(first_data.contains("\\n"));
        let stream = format!(
            ": keepalive\nid: 1\nevent: message.completed\ndata: {first_data}\n\nid: 2\nevent: message.completed\ndata: {second_data}\n\n"
        );
        let bytes = stream.as_bytes();
        for split in 0..=bytes.len() {
            let mut parser = SseParser::default();
            let mut parsed = parser.feed(&bytes[..split]).expect("first half");
            parsed.extend(parser.feed(&bytes[split..]).expect("second half"));
            assert_eq!(parsed.len(), 2, "split at {split}");
            assert_eq!(parsed[0].id.as_deref(), Some("1"));
            assert_eq!(parsed[0].event, first);
            assert_eq!(parsed[1].id.as_deref(), Some("2"));
            assert_eq!(parsed[1].event, second);
        }
    }

    #[test]
    fn sse_parser_handles_one_byte_at_a_time_and_crlf() {
        let first = event(1, "a\nb");
        let data = serde_json::to_string(&first).expect("serializes");
        let stream = format!(":comment\r\nid: 1\r\ndata: {data}\r\n\r\n");
        let mut parser = SseParser::default();
        let mut parsed = Vec::new();
        for byte in stream.as_bytes() {
            parsed.extend(parser.feed(&[*byte]).expect("feed byte"));
        }
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id.as_deref(), Some("1"));
        assert_eq!(parsed[0].event, first);
    }

    #[test]
    fn sse_parser_joins_multiple_data_lines() {
        let event = event(1, "joined");
        let data = serde_json::to_string(&event).expect("serializes");
        let (before, after) = data.split_once(",\"run_id\"").expect("field boundary");
        let left = format!("{before},");
        let right = format!("\"run_id\"{after}");
        let stream = format!("id: 1\ndata: {left}\ndata: {right}\n\n");
        let mut parser = SseParser::default();
        let parsed = parser.feed(stream.as_bytes()).expect("parses");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].event, event);
    }

    #[test]
    fn error_body_is_parsed_into_code_and_message() {
        let (code, message) = parse_error_body(
            r#"{"error":{"code":"not_found","message":"no such session"}}"#,
            404,
        );
        assert_eq!(code, "not_found");
        assert_eq!(message, "no such session");
    }
}
