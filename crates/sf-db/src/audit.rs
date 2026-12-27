//! Append-only audit log for security-relevant actions.

use std::collections::HashMap;

use serde_json::{Value, json};
use sf_core::{
    authz::Principal,
    ids::{ApiKeyId, ComputerId, OrgId, ServiceAccountId, SessionId, UserId},
    store::{StoreError, StoreResult},
};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, QueryBuilder, Row, Transaction, postgres::PgRow};
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::{goals::GoalId, minions::MinionId, pool::Db};

const CHAIN_ENCODING_VERSION: u32 = 1;
const CHAIN_BATCH_SIZE: i64 = 500;
const SEALER_LOCK_KEY: i64 = 0x5346_4155_4449_5401;
const GENESIS_PREV_HASH: [u8; 32] = [0_u8; 32];
const EVENT_COLUMNS: &str = "id, org_id, ts, actor_kind, actor_user_id, actor_service_account_id, actor_session_id, actor_display, on_behalf_of_kind, on_behalf_of_id, credential_kind, credential_id, action, target, detail, client_ip, user_agent, session_id, computer_id, chain_seq, prev_hash, hash";

/// Canonical JSON: no insignificant whitespace and object keys sorted
/// recursively in byte order.
#[must_use]
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => {
            serde_json::to_string(text).expect("serializing a JSON string cannot fail")
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_unstable();
            let mut out = String::from("{");
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(
                    &serde_json::to_string(key).expect("serializing a JSON key cannot fail"),
                );
                out.push(':');
                out.push_str(&canonical_json(
                    object.get(key).expect("key came from the object"),
                ));
            }
            out.push('}');
            out
        }
    }
}

/// Lowercase hexadecimal SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Raw SHA-256 of `bytes`.
#[must_use]
pub fn sha256_bytes(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

/// Every audited action, named `area.verb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuditAction {
    /// A successful email and password sign-in.
    AuthLogin,
    /// A failed email and password sign-in.
    AuthLoginFailed,
    /// A sign-out.
    AuthLogout,
    /// A password was set for a user.
    AuthPasswordSet,
    /// An API key was created.
    ApiKeyCreated,
    /// An API key was revoked.
    ApiKeyRevoked,
    /// A model provider was created.
    ProviderCreated,
    /// A model provider was updated.
    ProviderUpdated,
    /// A model provider was deleted.
    ProviderDeleted,
    /// A model provider connection was tested.
    ProviderTested,
    /// A model provider's organisation access was replaced.
    ProviderAccessUpdated,
    /// A model price was set.
    PriceSet,
    /// A secret was created.
    SecretCreated,
    /// A secret was updated.
    SecretUpdated,
    /// A secret was deleted.
    SecretDeleted,
    /// A computer's secrets were delivered to its node.
    SecretDelivered,
    /// A node reported that a secret was attached to an outbound request.
    SecretUsed,
    /// An agent memory was created.
    MemoryCreated,
    /// An agent memory was updated.
    MemoryUpdated,
    /// An agent memory was deleted.
    MemoryDeleted,
    /// Memories were exported.
    MemoriesExported,
    /// All memories in a scope were deleted.
    MemoriesDeletedAll,
    /// An organisation's memories setting was updated.
    MemoriesOrganisationSettingUpdated,
    /// An organisation's memory digest setting was updated.
    MemoriesDigestSettingUpdated,
    /// An organisation memory digest run was started.
    MemoriesDigestRunStarted,
    /// An organisation memory digest was published.
    MemoriesDigestPublished,
    /// Credit was added to or removed from an org.
    CreditGranted,
    /// A session was created.
    SessionCreated,
    /// A session's run was cancelled.
    SessionCancelled,
    /// A session ended.
    SessionEnded,
    /// A session's resolved environment differed from its manifest on a later start.
    SessionEnvironmentChanged,
    /// An approval was decided.
    ApprovalDecided,
    /// An agent run started.
    AgentRunStarted,
    /// An agent run ended.
    AgentRunEnded,
    /// An agent completed or failed a tool call.
    AgentToolCall,
    /// A computer was created.
    ComputerCreated,
    /// A computer was started.
    ComputerStarted,
    /// A suspended computer was resumed.
    ComputerResumed,
    /// An idle persistent computer was suspended to a memory snapshot.
    ComputerSuspended,
    /// A computer was stopped.
    ComputerStopped,
    /// A computer was deleted.
    ComputerDeleted,
    /// A computer failed.
    ComputerFailed,
    /// An exec tunnel was opened into a computer.
    ComputerExecOpened,
    /// A terminal tunnel was opened into a computer.
    ComputerTerminalOpened,
    /// A file was read from a computer.
    ComputerFileRead,
    /// A file was written to a computer.
    ComputerFileWritten,
    /// A file was deleted from a computer.
    ComputerFileDeleted,
    /// A directory was listed in a computer.
    ComputerFilesListed,
    /// A node join token was created.
    NodeJoinTokenCreated,
    /// A node registered with a join token.
    NodeRegistered,
    /// A node connected to the control plane.
    NodeConnected,
    /// A node disconnected from the control plane.
    NodeDisconnected,
    /// A node's computers were reconciled on reconnect.
    NodeComputersReconciled,
    /// A personal node join token was created.
    PersonalNodeJoinTokenCreated,
    /// A personal node preference was updated.
    PersonalNodePreferenceUpdated,
    /// A personal node and its pool were removed.
    PersonalNodeRemoved,
    /// The instance was bootstrapped.
    InstanceBootstrapped,
    /// The instance's voice dictation setting was updated.
    InstanceVoiceUpdated,
    /// The instance's memories setting was updated.
    InstanceMemoriesUpdated,
    /// The instance's personal nodes setting was updated.
    InstancePersonalNodesUpdated,
    /// The audit log was read.
    AuditRead,
    /// The audit log was exported.
    AuditExported,
    /// An email address was invited to the organisation.
    MemberInvited,
    /// A pending invite was revoked.
    MemberInviteRevoked,
    /// An invite was accepted and a user joined the organisation.
    MemberJoined,
    /// A member's organisation role was changed.
    MemberRoleChanged,
    /// A member was removed from the organisation.
    MemberRemoved,
    /// A team was created.
    TeamCreated,
    /// A team was renamed.
    TeamRenamed,
    /// A team was deleted.
    TeamDeleted,
    /// A user was added to a team.
    TeamMemberAdded,
    /// A user was removed from a team.
    TeamMemberRemoved,
    /// A role binding was set.
    RoleBindingSet,
    /// A role binding was removed.
    RoleBindingRemoved,
    /// A service account was created.
    ServiceAccountCreated,
    /// A service account was updated.
    ServiceAccountUpdated,
    /// A service account was deleted.
    ServiceAccountDeleted,
    /// A project was created.
    ProjectCreated,
    /// A project was renamed.
    ProjectRenamed,
    /// A project was archived.
    ProjectArchived,
    /// A minion was created.
    MinionCreated,
    /// A minion was updated.
    MinionUpdated,
    /// A minion was deleted.
    MinionDeleted,
    /// A minion access grant was added.
    MinionAccessGranted,
    /// A minion access grant was removed.
    MinionAccessRevoked,
    /// A minion editor was added.
    MinionEditorAdded,
    /// A minion editor was removed.
    MinionEditorRemoved,
    /// A goal was created.
    GoalCreated,
    /// A goal was updated.
    GoalUpdated,
    /// A member was added to a goal.
    GoalMemberAdded,
    /// A member was removed from a goal.
    GoalMemberRemoved,
    /// A goal task was created.
    GoalTaskCreated,
    /// A goal task was updated.
    GoalTaskUpdated,
    /// An agent was started on a goal.
    GoalAgentStarted,
    /// A goal file or directory was written.
    GoalFileWritten,
    /// A goal file or empty directory was deleted.
    GoalFileDeleted,
    /// A goal file or directory was renamed.
    GoalFileRenamed,
    /// A goal file was downloaded by a person through the web API.
    GoalFileDownloaded,
    /// The instance's GitHub App was created.
    GithubAppCreated,
    /// The instance's GitHub App was removed.
    GithubAppRemoved,
    /// A GitHub App installation was linked to an organisation.
    GithubInstallationLinked,
    /// A GitHub App installation was unlinked from an organisation.
    GithubInstallationUnlinked,
    /// A GitHub App installation link attempt was refused.
    GithubLinkRefused,
    /// An organisation's protected paths setting was changed.
    GithubProtectedPathsUpdated,
    /// A message was posted to a goal thread.
    GoalMessagePosted,
    /// A goal's orchestrator session was started.
    GoalOrchestratorStarted,
    /// A schedule was created on a goal.
    GoalScheduleCreated,
    /// A schedule on a goal was updated.
    GoalScheduleUpdated,
    /// A schedule on a goal was deleted.
    GoalScheduleDeleted,
    /// A schedule on a goal was disabled.
    GoalScheduleDisabled,
    /// A schedule's webhook token was replaced.
    GoalScheduleWebhookRotated,
    /// A goal run was opened by a schedule firing.
    GoalRunStarted,
    /// A goal run ended.
    GoalRunEnded,
    /// An installation access token was minted for goal computers.
    GithubTokenIssued,
    /// The server opened a pull request on a goal's board.
    PullRequestOpened,
    /// A request to open a pull request was refused.
    PullRequestOpenRefused,
    /// A pull request changed protected files.
    PullRequestProtectedPathsHit,
    /// A request to open a pull request had an unknown outcome.
    PullRequestOutcomeUnknown,
    /// An unknown pull request outcome was reconciled against GitHub.
    PullRequestReconciled,
    /// A goal created a GitHub issue.
    GithubIssueCreated,
    /// A goal commented on a GitHub issue or pull request.
    GithubIssueCommented,
    /// A request to create or comment on a GitHub issue was refused.
    GithubIssueRefused,
}

impl AuditAction {
    /// Every action, in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::AuthLogin,
        Self::AuthLoginFailed,
        Self::AuthLogout,
        Self::AuthPasswordSet,
        Self::ApiKeyCreated,
        Self::ApiKeyRevoked,
        Self::ProviderCreated,
        Self::ProviderUpdated,
        Self::ProviderDeleted,
        Self::ProviderTested,
        Self::ProviderAccessUpdated,
        Self::PriceSet,
        Self::SecretCreated,
        Self::SecretUpdated,
        Self::SecretDeleted,
        Self::SecretDelivered,
        Self::SecretUsed,
        Self::MemoryCreated,
        Self::MemoryUpdated,
        Self::MemoryDeleted,
        Self::MemoriesExported,
        Self::MemoriesDeletedAll,
        Self::MemoriesOrganisationSettingUpdated,
        Self::MemoriesDigestSettingUpdated,
        Self::MemoriesDigestRunStarted,
        Self::MemoriesDigestPublished,
        Self::CreditGranted,
        Self::SessionCreated,
        Self::SessionCancelled,
        Self::SessionEnded,
        Self::SessionEnvironmentChanged,
        Self::ApprovalDecided,
        Self::AgentRunStarted,
        Self::AgentRunEnded,
        Self::AgentToolCall,
        Self::ComputerCreated,
        Self::ComputerStarted,
        Self::ComputerResumed,
        Self::ComputerSuspended,
        Self::ComputerStopped,
        Self::ComputerDeleted,
        Self::ComputerFailed,
        Self::ComputerExecOpened,
        Self::ComputerTerminalOpened,
        Self::ComputerFileRead,
        Self::ComputerFileWritten,
        Self::ComputerFileDeleted,
        Self::ComputerFilesListed,
        Self::NodeJoinTokenCreated,
        Self::NodeRegistered,
        Self::NodeConnected,
        Self::NodeDisconnected,
        Self::NodeComputersReconciled,
        Self::PersonalNodeJoinTokenCreated,
        Self::PersonalNodePreferenceUpdated,
        Self::PersonalNodeRemoved,
        Self::InstanceBootstrapped,
        Self::InstanceVoiceUpdated,
        Self::InstanceMemoriesUpdated,
        Self::InstancePersonalNodesUpdated,
        Self::AuditRead,
        Self::AuditExported,
        Self::MemberInvited,
        Self::MemberInviteRevoked,
        Self::MemberJoined,
        Self::MemberRoleChanged,
        Self::MemberRemoved,
        Self::TeamCreated,
        Self::TeamRenamed,
        Self::TeamDeleted,
        Self::TeamMemberAdded,
        Self::TeamMemberRemoved,
        Self::RoleBindingSet,
        Self::RoleBindingRemoved,
        Self::ServiceAccountCreated,
        Self::ServiceAccountUpdated,
        Self::ServiceAccountDeleted,
        Self::ProjectCreated,
        Self::ProjectRenamed,
        Self::ProjectArchived,
        Self::MinionCreated,
        Self::MinionUpdated,
        Self::MinionDeleted,
        Self::MinionAccessGranted,
        Self::MinionAccessRevoked,
        Self::MinionEditorAdded,
        Self::MinionEditorRemoved,
        Self::GoalCreated,
        Self::GoalUpdated,
        Self::GoalMemberAdded,
        Self::GoalMemberRemoved,
        Self::GoalTaskCreated,
        Self::GoalTaskUpdated,
        Self::GoalAgentStarted,
        Self::GoalFileWritten,
        Self::GoalFileDeleted,
        Self::GoalFileRenamed,
        Self::GoalFileDownloaded,
        Self::GithubAppCreated,
        Self::GithubAppRemoved,
        Self::GithubInstallationLinked,
        Self::GithubInstallationUnlinked,
        Self::GithubLinkRefused,
        Self::GithubProtectedPathsUpdated,
        Self::GoalMessagePosted,
        Self::GoalOrchestratorStarted,
        Self::GoalScheduleCreated,
        Self::GoalScheduleUpdated,
        Self::GoalScheduleDeleted,
        Self::GoalScheduleDisabled,
        Self::GoalScheduleWebhookRotated,
        Self::GoalRunStarted,
        Self::GoalRunEnded,
        Self::GithubTokenIssued,
        Self::PullRequestOpened,
        Self::PullRequestOpenRefused,
        Self::PullRequestProtectedPathsHit,
        Self::PullRequestOutcomeUnknown,
        Self::PullRequestReconciled,
        Self::GithubIssueCreated,
        Self::GithubIssueCommented,
        Self::GithubIssueRefused,
    ];

    /// The stored `area.verb` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthLogin => "auth.login",
            Self::AuthLoginFailed => "auth.login_failed",
            Self::AuthLogout => "auth.logout",
            Self::AuthPasswordSet => "auth.password_set",
            Self::ApiKeyCreated => "api_key.created",
            Self::ApiKeyRevoked => "api_key.revoked",
            Self::ProviderCreated => "provider.created",
            Self::ProviderUpdated => "provider.updated",
            Self::ProviderDeleted => "provider.deleted",
            Self::ProviderTested => "provider.tested",
            Self::ProviderAccessUpdated => "provider.access_updated",
            Self::PriceSet => "price.set",
            Self::SecretCreated => "secret.created",
            Self::SecretUpdated => "secret.updated",
            Self::SecretDeleted => "secret.deleted",
            Self::SecretDelivered => "secret.delivered",
            Self::SecretUsed => "secret.used",
            Self::MemoryCreated => "memory.created",
            Self::MemoryUpdated => "memory.updated",
            Self::MemoryDeleted => "memory.deleted",
            Self::MemoriesExported => "memories.exported",
            Self::MemoriesDeletedAll => "memories.deleted_all",
            Self::MemoriesOrganisationSettingUpdated => "memories.organisation_setting_updated",
            Self::MemoriesDigestSettingUpdated => "memories.digest_setting_updated",
            Self::MemoriesDigestRunStarted => "memories.digest_run_started",
            Self::MemoriesDigestPublished => "memories.digest_published",
            Self::CreditGranted => "credit.granted",
            Self::SessionCreated => "session.created",
            Self::SessionCancelled => "session.cancelled",
            Self::SessionEnded => "session.ended",
            Self::SessionEnvironmentChanged => "session.environment_changed",
            Self::ApprovalDecided => "approval.decided",
            Self::AgentRunStarted => "agent.run_started",
            Self::AgentRunEnded => "agent.run_ended",
            Self::AgentToolCall => "agent.tool_call",
            Self::ComputerCreated => "computer.created",
            Self::ComputerStarted => "computer.started",
            Self::ComputerResumed => "computer.resumed",
            Self::ComputerSuspended => "computer.suspended",
            Self::ComputerStopped => "computer.stopped",
            Self::ComputerDeleted => "computer.deleted",
            Self::ComputerFailed => "computer.failed",
            Self::ComputerExecOpened => "computer.exec_opened",
            Self::ComputerTerminalOpened => "computer.terminal_opened",
            Self::ComputerFileRead => "computer.file_read",
            Self::ComputerFileWritten => "computer.file_written",
            Self::ComputerFileDeleted => "computer.file_deleted",
            Self::ComputerFilesListed => "computer.files_listed",
            Self::NodeJoinTokenCreated => "node.join_token_created",
            Self::NodeRegistered => "node.registered",
            Self::NodeConnected => "node.connected",
            Self::NodeDisconnected => "node.disconnected",
            Self::NodeComputersReconciled => "node.computers_reconciled",
            Self::PersonalNodeJoinTokenCreated => "personal_node.join_token_created",
            Self::PersonalNodePreferenceUpdated => "personal_node.preference_updated",
            Self::PersonalNodeRemoved => "personal_node.removed",
            Self::InstanceBootstrapped => "instance.bootstrapped",
            Self::InstanceVoiceUpdated => "instance.voice_updated",
            Self::InstanceMemoriesUpdated => "instance.memories_updated",
            Self::InstancePersonalNodesUpdated => "instance.personal_nodes_updated",
            Self::AuditRead => "audit.read",
            Self::AuditExported => "audit.exported",
            Self::MemberInvited => "member.invited",
            Self::MemberInviteRevoked => "member.invite_revoked",
            Self::MemberJoined => "member.joined",
            Self::MemberRoleChanged => "member.role_changed",
            Self::MemberRemoved => "member.removed",
            Self::TeamCreated => "team.created",
            Self::TeamRenamed => "team.renamed",
            Self::TeamDeleted => "team.deleted",
            Self::TeamMemberAdded => "team.member_added",
            Self::TeamMemberRemoved => "team.member_removed",
            Self::RoleBindingSet => "role_binding.set",
            Self::RoleBindingRemoved => "role_binding.removed",
            Self::ServiceAccountCreated => "service_account.created",
            Self::ServiceAccountUpdated => "service_account.updated",
            Self::ServiceAccountDeleted => "service_account.deleted",
            Self::ProjectCreated => "project.created",
            Self::ProjectRenamed => "project.renamed",
            Self::ProjectArchived => "project.archived",
            Self::MinionCreated => "minion.created",
            Self::MinionUpdated => "minion.updated",
            Self::MinionDeleted => "minion.deleted",
            Self::MinionAccessGranted => "minion.access_granted",
            Self::MinionAccessRevoked => "minion.access_revoked",
            Self::MinionEditorAdded => "minion.editor_added",
            Self::MinionEditorRemoved => "minion.editor_removed",
            Self::GoalCreated => "goal.created",
            Self::GoalUpdated => "goal.updated",
            Self::GoalMemberAdded => "goal.member_added",
            Self::GoalMemberRemoved => "goal.member_removed",
            Self::GoalTaskCreated => "goal.task_created",
            Self::GoalTaskUpdated => "goal.task_updated",
            Self::GoalAgentStarted => "goal.agent_started",
            Self::GoalFileWritten => "goal_file.written",
            Self::GoalFileDeleted => "goal_file.deleted",
            Self::GoalFileRenamed => "goal_file.renamed",
            Self::GoalFileDownloaded => "goal_file.downloaded",
            Self::GithubAppCreated => "github.app_created",
            Self::GithubAppRemoved => "github.app_removed",
            Self::GithubInstallationLinked => "github.installation_linked",
            Self::GithubInstallationUnlinked => "github.installation_unlinked",
            Self::GithubLinkRefused => "github.link_refused",
            Self::GithubProtectedPathsUpdated => "github.protected_paths_updated",
            Self::GoalMessagePosted => "goal.message_posted",
            Self::GoalOrchestratorStarted => "goal.orchestrator_started",
            Self::GoalScheduleCreated => "goal.schedule_created",
            Self::GoalScheduleUpdated => "goal.schedule_updated",
            Self::GoalScheduleDeleted => "goal.schedule_deleted",
            Self::GoalScheduleDisabled => "goal.schedule_disabled",
            Self::GoalScheduleWebhookRotated => "goal.schedule_webhook_rotated",
            Self::GoalRunStarted => "goal.run_started",
            Self::GoalRunEnded => "goal.run_ended",
            Self::GithubTokenIssued => "github.token_issued",
            Self::PullRequestOpened => "pull_request.opened",
            Self::PullRequestOpenRefused => "pull_request.open_refused",
            Self::PullRequestProtectedPathsHit => "pull_request.protected_paths_hit",
            Self::PullRequestOutcomeUnknown => "pull_request.outcome_unknown",
            Self::PullRequestReconciled => "pull_request.reconciled",
            Self::GithubIssueCreated => "github.issue_created",
            Self::GithubIssueCommented => "github.issue_commented",
            Self::GithubIssueRefused => "github.issue_refused",
        }
    }
}

impl std::fmt::Display for AuditAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AuditAction {
    type Err = UnknownAuditAction;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.as_str() == value)
            .ok_or_else(|| UnknownAuditAction(value.to_owned()))
    }
}

/// Error for an audit action string that this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown audit action: {0}")]
pub struct UnknownAuditAction(pub String);

/// Who performed an audited action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditActor {
    /// A human account.
    User(UserId),
    /// A service account.
    ServiceAccount(ServiceAccountId),
    /// An agent working in a session.
    Agent(SessionId),
    /// The control plane itself.
    System,
    /// A `sf server` administrative command.
    Cli,
}

impl AuditActor {
    /// Converts a principal into an audit actor.
    #[must_use]
    pub fn from_principal(principal: Principal) -> Self {
        match principal {
            Principal::User(id) => Self::User(id),
            Principal::ServiceAccount(id) => Self::ServiceAccount(id),
        }
    }

    /// The stored actor kind.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::ServiceAccount(_) => "service_account",
            Self::Agent(_) => "agent",
            Self::System => "system",
            Self::Cli => "cli",
        }
    }
}

/// The credential used to authenticate an audited action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditCredential {
    /// An API key, with its id.
    ApiKey {
        /// The API key id.
        id: ApiKeyId,
    },
    /// A login token.
    LoginToken,
    /// A CLI administrative command.
    Cli,
}

impl AuditCredential {
    /// The stored credential kind.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::ApiKey { .. } => "api_key",
            Self::LoginToken => "login_token",
            Self::Cli => "cli",
        }
    }

    /// The API key id, when an API key was used.
    #[must_use]
    pub const fn api_key_id(self) -> Option<ApiKeyId> {
        match self {
            Self::ApiKey { id } => Some(id),
            Self::LoginToken | Self::Cli => None,
        }
    }
}

/// Request metadata recorded alongside an action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditContext {
    /// Credential used, when one was presented.
    pub credential: Option<AuditCredential>,
    /// Client IP address, when the action came over HTTP.
    pub client_ip: Option<String>,
    /// Client user agent, when the action came over HTTP.
    pub user_agent: Option<String>,
    /// Related session, when there is one.
    pub session_id: Option<SessionId>,
    /// Related computer, when there is one.
    pub computer_id: Option<ComputerId>,
}

/// Cursor for stable newest-first pagination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditCursor {
    /// Timestamp in Unix microseconds.
    pub ts_micros: i64,
    /// Row id.
    pub id: i64,
}

impl AuditCursor {
    /// Encodes the cursor as an opaque string.
    #[must_use]
    pub fn encode(self) -> String {
        format!("{}:{}", self.ts_micros, self.id)
    }

    /// Parses a cursor string produced by [`Self::encode`].
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let (ts, id) = value.split_once(':')?;
        Some(Self {
            ts_micros: ts.parse().ok()?,
            id: id.parse().ok()?,
        })
    }

    fn timestamp(self) -> StoreResult<OffsetDateTime> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(self.ts_micros) * 1_000)
            .map_err(|err| StoreError::Backend(Box::new(err)))
    }
}

/// Filters for reading the audit log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditFilter {
    /// Actor id, or an actor kind such as `system` or `cli`.
    pub actor: Option<String>,
    /// Actor kind such as `user`, `agent` or `system`.
    pub actor_kind: Option<String>,
    /// Principal the actor acted on behalf of.
    pub on_behalf_of: Option<String>,
    /// Whether agent events are included.
    pub include_agents: bool,
    /// Exact action or `area.*`.
    pub action: Option<String>,
    /// Exact target string.
    pub target: Option<String>,
    /// Events linked to a session.
    pub session: Option<SessionId>,
    /// Events linked to a computer.
    pub computer: Option<ComputerId>,
    /// Earliest timestamp, inclusive.
    pub since: Option<OffsetDateTime>,
    /// Latest timestamp, inclusive.
    pub until: Option<OffsetDateTime>,
    /// Pagination cursor.
    pub cursor: Option<AuditCursor>,
}

/// One audit event as read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEventRow {
    /// Event id.
    pub id: i64,
    /// Owning org, when the event belongs to one.
    pub org_id: Option<OrgId>,
    /// When the event was recorded.
    pub ts: OffsetDateTime,
    /// Actor kind.
    pub actor_kind: String,
    /// Actor id string, for users and service accounts.
    pub actor_id: Option<String>,
    /// Actor display name.
    pub actor_display: String,
    /// Principal the actor acted on behalf of.
    pub on_behalf_of: Option<Principal>,
    /// Credential used.
    pub credential: Option<AuditCredential>,
    /// Action.
    pub action: AuditAction,
    /// Target string.
    pub target: String,
    /// Non-secret detail.
    pub detail: Value,
    /// Client IP.
    pub ip: Option<String>,
    /// Client user agent.
    pub user_agent: Option<String>,
    /// Related session.
    pub session_id: Option<SessionId>,
    /// Related computer.
    pub computer_id: Option<ComputerId>,
    /// Position in the organisation's hash chain, once sealed.
    pub chain_seq: Option<i64>,
    /// Hash of the preceding event in the chain, once sealed.
    pub prev_hash: Option<Vec<u8>>,
    /// Hash of this event, once sealed.
    pub hash: Option<Vec<u8>>,
}

/// The latest sealed event in an organisation's chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditHead {
    /// Latest chain position, or `None` when nothing is sealed.
    pub chain_seq: Option<i64>,
    /// Latest hash in lowercase hex, or `None` when nothing is sealed.
    pub hash: Option<String>,
}

/// The first event that breaks an organisation's chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditChainBreak {
    /// Event id.
    pub id: i64,
    /// Chain position stored on the event.
    pub chain_seq: i64,
}

/// Result of walking an organisation's audit hash chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditVerify {
    /// Events in the organisation's audit log.
    pub events: i64,
    /// Events that have been sealed into the chain.
    pub sealed: i64,
    /// Events not yet sealed.
    pub unsealed: i64,
    /// First broken event, when the chain does not verify.
    pub first_break: Option<AuditChainBreak>,
}

/// One page of audit events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditPage {
    /// Events, newest first.
    pub events: Vec<AuditEventRow>,
    /// Cursor for the next page, when more events exist.
    pub next_cursor: Option<String>,
}

/// The entity whose scoped activity is being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityEntity {
    /// A user, matched as actor or target.
    User(UserId),
    /// A minion, matched by target or its service account as actor.
    Minion {
        /// The minion id.
        id: MinionId,
        /// The minion's backing service account.
        service_account: ServiceAccountId,
    },
    /// A computer, matched by target or context computer.
    Computer(ComputerId),
    /// A session, matched by target or context session.
    Session(SessionId),
    /// A goal, matched by target.
    Goal(GoalId),
}

/// Append-only repository for audit events.
#[derive(Clone)]
pub struct AuditLog {
    db: Db,
}

impl AuditLog {
    /// Creates an audit log backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Returns the database handle used by this audit log.
    #[must_use]
    pub fn db(&self) -> Db {
        self.db.clone()
    }

    /// Inserts one audit event inside `tx`.
    ///
    /// This is the only write path into `audit_events`.
    #[allow(clippy::too_many_arguments)]
    pub async fn record(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        org: Option<OrgId>,
        actor: AuditActor,
        action: AuditAction,
        target: &str,
        detail: Value,
        context: &AuditContext,
    ) -> StoreResult<i64> {
        let (actor_user_id, actor_service_account_id, actor_session_id, display, on_behalf_of) =
            match actor {
                AuditActor::User(id) => {
                    let display: Option<String> =
                        sqlx::query_scalar("SELECT display_name FROM users WHERE id = $1")
                            .bind(id.as_uuid())
                            .fetch_optional(&mut **tx)
                            .await
                            .map_err(store_err)?;
                    (
                        Some(id.as_uuid()),
                        None,
                        None,
                        display.unwrap_or_else(|| id.to_string()),
                        None,
                    )
                }
                AuditActor::ServiceAccount(id) => {
                    let display: Option<String> =
                        sqlx::query_scalar("SELECT name FROM service_accounts WHERE id = $1")
                            .bind(id.as_uuid())
                            .fetch_optional(&mut **tx)
                            .await
                            .map_err(store_err)?;
                    (
                        None,
                        Some(id.as_uuid()),
                        None,
                        display.unwrap_or_else(|| id.to_string()),
                        None,
                    )
                }
                AuditActor::Agent(id) => {
                    let row = sqlx::query(
                        "SELECT created_by_user_id, created_by_service_account_id
                         FROM sessions
                         WHERE id = $1",
                    )
                    .bind(id.as_uuid())
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(store_err)?
                    .ok_or(StoreError::NotFound)?;
                    let user_id: Option<Uuid> =
                        row.try_get("created_by_user_id").map_err(store_err)?;
                    let service_account_id: Option<Uuid> = row
                        .try_get("created_by_service_account_id")
                        .map_err(store_err)?;
                    let on_behalf_of = match (user_id, service_account_id) {
                        (Some(user_id), None) => Some(Principal::User(UserId::from_uuid(user_id))),
                        (None, Some(service_account_id)) => Some(Principal::ServiceAccount(
                            ServiceAccountId::from_uuid(service_account_id),
                        )),
                        _ => {
                            return Err(StoreError::Backend(Box::new(InvalidPrincipal)));
                        }
                    };
                    (
                        None,
                        None,
                        Some(id.as_uuid()),
                        "agent".to_owned(),
                        on_behalf_of,
                    )
                }
                AuditActor::System => (None, None, None, "system".to_owned(), None),
                AuditActor::Cli => (None, None, None, "cli".to_owned(), None),
            };
        let (on_behalf_of_kind, on_behalf_of_id) = match on_behalf_of {
            Some(Principal::User(id)) => (Some("user"), Some(id.as_uuid())),
            Some(Principal::ServiceAccount(id)) => (Some("service_account"), Some(id.as_uuid())),
            None => (None, None),
        };
        let (credential_kind, credential_id) = match context.credential {
            Some(credential) => (
                Some(credential.kind()),
                credential.api_key_id().map(|id| id.as_uuid()),
            ),
            None => (None, None),
        };
        let row = sqlx::query(
            "INSERT INTO audit_events
             (org_id, actor_kind, actor_user_id, actor_service_account_id, actor_session_id,
              actor_display, on_behalf_of_kind, on_behalf_of_id, credential_kind, credential_id,
              action, target, detail, client_ip, user_agent, session_id, computer_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
             RETURNING id",
        )
        .bind(org.map(|id| id.as_uuid()))
        .bind(actor.kind())
        .bind(actor_user_id)
        .bind(actor_service_account_id)
        .bind(actor_session_id)
        .bind(display)
        .bind(on_behalf_of_kind)
        .bind(on_behalf_of_id)
        .bind(credential_kind)
        .bind(credential_id)
        .bind(action.as_str())
        .bind(target)
        .bind(detail)
        .bind(context.client_ip.as_deref())
        .bind(context.user_agent.as_deref())
        .bind(context.session_id.map(|id| id.as_uuid()))
        .bind(context.computer_id.map(|id| id.as_uuid()))
        .fetch_one(&mut **tx)
        .await
        .map_err(store_err)?;
        row.try_get("id").map_err(store_err)
    }

    /// Reads one page of events for `org`, newest first.
    pub async fn list(
        &self,
        org: OrgId,
        filter: &AuditFilter,
        limit: u32,
    ) -> StoreResult<AuditPage> {
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT {EVENT_COLUMNS} FROM audit_events WHERE org_id = "
        ));
        query.push_bind(org.as_uuid());
        if !filter.include_agents {
            query.push(" AND actor_kind <> 'agent'");
        }
        if let Some(actor_kind) = filter.actor_kind.as_deref() {
            query
                .push(" AND actor_kind = ")
                .push_bind(actor_kind.to_owned());
        }
        if let Some(on_behalf_of) = filter.on_behalf_of.as_deref() {
            let id = on_behalf_of
                .parse::<UserId>()
                .ok()
                .map(|id| id.as_uuid())
                .or_else(|| {
                    on_behalf_of
                        .parse::<ServiceAccountId>()
                        .ok()
                        .map(|id| id.as_uuid())
                });
            if let Some(id) = id {
                query.push(" AND on_behalf_of_id = ").push_bind(id);
            } else {
                query
                    .push(" AND on_behalf_of_kind = ")
                    .push_bind(on_behalf_of.to_owned());
            }
        }
        if let Some(actor) = filter.actor.as_deref() {
            if let Ok(user_id) = actor.parse::<UserId>() {
                query
                    .push(" AND (actor_user_id = ")
                    .push_bind(user_id.as_uuid())
                    .push(" OR actor_service_account_id = ")
                    .push_bind(user_id.as_uuid())
                    .push(")");
            } else if let Ok(service_id) = actor.parse::<ServiceAccountId>() {
                query
                    .push(" AND (actor_user_id = ")
                    .push_bind(service_id.as_uuid())
                    .push(" OR actor_service_account_id = ")
                    .push_bind(service_id.as_uuid())
                    .push(")");
            } else {
                query.push(" AND actor_kind = ").push_bind(actor.to_owned());
            }
        }
        if let Some(action) = filter.action.as_deref() {
            if let Some(area) = action.strip_suffix(".*") {
                query
                    .push(" AND action LIKE ")
                    .push_bind(format!("{area}.%"));
            } else {
                query.push(" AND action = ").push_bind(action.to_owned());
            }
        }
        if let Some(target) = filter.target.as_deref() {
            query.push(" AND target = ").push_bind(target.to_owned());
        }
        if let Some(session) = filter.session {
            query
                .push(" AND (session_id = ")
                .push_bind(session.as_uuid())
                .push(" OR target = ")
                .push_bind(session.to_string())
                .push(")");
        }
        if let Some(computer) = filter.computer {
            query
                .push(" AND (computer_id = ")
                .push_bind(computer.as_uuid())
                .push(" OR target = ")
                .push_bind(computer.to_string())
                .push(")");
        }
        if let Some(since) = filter.since {
            query.push(" AND ts >= ").push_bind(since);
        }
        if let Some(until) = filter.until {
            query.push(" AND ts <= ").push_bind(until);
        }
        if let Some(cursor) = filter.cursor {
            query
                .push(" AND (ts, id) < (")
                .push_bind(cursor.timestamp()?)
                .push(", ")
                .push_bind(cursor.id)
                .push(")");
        }
        query.push(" ORDER BY ts DESC, id DESC LIMIT ");
        query.push_bind(i64::from(limit) + 1);
        let rows = query
            .build()
            .fetch_all(self.db.pool())
            .await
            .map_err(store_err)?;
        page_from_rows(rows, limit)
    }

    /// Reads one page of events scoped to one entity in `org`, newest first.
    pub async fn list_activity(
        &self,
        org: OrgId,
        entity: ActivityEntity,
        include_agents: bool,
        cursor: Option<AuditCursor>,
        limit: u32,
    ) -> StoreResult<AuditPage> {
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT {EVENT_COLUMNS} FROM audit_events WHERE org_id = "
        ));
        query.push_bind(org.as_uuid());
        if !include_agents {
            query.push(" AND actor_kind <> 'agent'");
        }
        match entity {
            ActivityEntity::User(user) => {
                query
                    .push(" AND (actor_user_id = ")
                    .push_bind(user.as_uuid())
                    .push(" OR target = ")
                    .push_bind(user.to_string())
                    .push(")");
            }
            ActivityEntity::Minion {
                id,
                service_account,
            } => {
                query
                    .push(" AND (target = ")
                    .push_bind(id.to_string())
                    .push(" OR actor_service_account_id = ")
                    .push_bind(service_account.as_uuid())
                    .push(")");
            }
            ActivityEntity::Computer(computer) => {
                query
                    .push(" AND (target = ")
                    .push_bind(computer.to_string())
                    .push(" OR computer_id = ")
                    .push_bind(computer.as_uuid())
                    .push(")");
            }
            ActivityEntity::Session(session) => {
                query
                    .push(" AND (target = ")
                    .push_bind(session.to_string())
                    .push(" OR session_id = ")
                    .push_bind(session.as_uuid())
                    .push(")");
            }
            ActivityEntity::Goal(goal) => {
                query.push(" AND target = ").push_bind(goal.to_string());
            }
        }
        if let Some(cursor) = cursor {
            query
                .push(" AND (ts, id) < (")
                .push_bind(cursor.timestamp()?)
                .push(", ")
                .push_bind(cursor.id)
                .push(")");
        }
        query.push(" ORDER BY ts DESC, id DESC LIMIT ");
        query.push_bind(i64::from(limit) + 1);
        let rows = query
            .build()
            .fetch_all(self.db.pool())
            .await
            .map_err(store_err)?;
        page_from_rows(rows, limit)
    }

    /// Whether `actor` recorded an activity read for `entity` in the last minute.
    pub async fn has_recent_activity_read(
        &self,
        org: OrgId,
        actor: AuditActor,
        entity: &str,
    ) -> StoreResult<bool> {
        let actor_id = match actor {
            AuditActor::User(id) => id.as_uuid().to_string(),
            AuditActor::ServiceAccount(id) => id.as_uuid().to_string(),
            AuditActor::Agent(id) => id.as_uuid().to_string(),
            AuditActor::System | AuditActor::Cli => String::new(),
        };
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM audit_events
                 WHERE org_id = $1
                   AND action = 'audit.read'
                   AND detail->>'entity' = $2
                   AND actor_kind = $3
                   AND COALESCE(actor_user_id::text, actor_service_account_id::text,
                                actor_session_id::text, '') = $4
                   AND ts > now() - interval '1 minute'
             )",
        )
        .bind(org.as_uuid())
        .bind(entity)
        .bind(actor.kind())
        .bind(actor_id)
        .fetch_one(self.db.pool())
        .await
        .map_err(store_err)?;
        Ok(exists)
    }

    /// Returns the latest sealed event in `org`'s chain.
    pub async fn head(&self, org: OrgId) -> StoreResult<AuditHead> {
        let row = sqlx::query(
            "SELECT chain_seq, hash
             FROM audit_events
             WHERE org_id = $1 AND chain_seq IS NOT NULL
             ORDER BY chain_seq DESC
             LIMIT 1",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(store_err)?;
        match row {
            Some(row) => {
                let chain_seq: i64 = row.try_get("chain_seq").map_err(store_err)?;
                let hash: Vec<u8> = row.try_get("hash").map_err(store_err)?;
                Ok(AuditHead {
                    chain_seq: Some(chain_seq),
                    hash: Some(hex::encode(hash)),
                })
            }
            None => Ok(AuditHead {
                chain_seq: None,
                hash: None,
            }),
        }
    }

    /// Seals every pending event whose inserting transaction has finished.
    ///
    /// Returns how many events were sealed.
    pub async fn seal_pending(&self) -> StoreResult<usize> {
        let mut total = 0;
        loop {
            let sealed = self.seal_batch().await?;
            total += sealed;
            if sealed < usize::try_from(CHAIN_BATCH_SIZE).unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok(total)
    }

    async fn seal_batch(&self) -> StoreResult<usize> {
        let mut tx = self.db.pool().begin().await.map_err(store_err)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SEALER_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(EVENT_COLUMNS);
        query.push(
            " FROM audit_events
              WHERE chain_seq IS NULL
                AND xmin::text::xid8 < pg_snapshot_xmin(pg_current_snapshot())
              ORDER BY id ASC
              LIMIT ",
        );
        query.push_bind(CHAIN_BATCH_SIZE);
        let rows = query.build().fetch_all(&mut *tx).await.map_err(store_err)?;
        if rows.is_empty() {
            tx.commit().await.map_err(store_err)?;
            return Ok(0);
        }
        let mut events = Vec::with_capacity(rows.len());
        for row in &rows {
            events.push(event_from_row(row)?);
        }
        let mut heads: HashMap<Option<Uuid>, (i64, Vec<u8>)> = HashMap::new();
        for event in &events {
            let key = event.org_id.map(|id| id.as_uuid());
            if let std::collections::hash_map::Entry::Vacant(entry) = heads.entry(key) {
                let head = chain_head_tx(&mut tx, key).await?;
                entry.insert(head);
            }
        }
        for event in &events {
            let key = event.org_id.map(|id| id.as_uuid());
            let (last_seq, last_hash) = heads
                .get(&key)
                .cloned()
                .unwrap_or_else(|| (0, GENESIS_PREV_HASH.to_vec()));
            let chain_seq = last_seq + 1;
            let prev_hash = if last_seq == 0 {
                GENESIS_PREV_HASH.to_vec()
            } else {
                last_hash
            };
            let canonical = canonical_event_bytes(event)?;
            let hash = chain_hash(&prev_hash, &canonical);
            sqlx::query(
                "UPDATE audit_events
                 SET chain_seq = $2, prev_hash = $3, hash = $4
                 WHERE id = $1 AND chain_seq IS NULL",
            )
            .bind(event.id)
            .bind(chain_seq)
            .bind(&prev_hash)
            .bind(&hash)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
            heads.insert(key, (chain_seq, hash.to_vec()));
        }
        tx.commit().await.map_err(store_err)?;
        Ok(events.len())
    }

    /// Walks `org`'s sealed chain in pages and reports the first break.
    pub async fn verify(&self, org: OrgId) -> StoreResult<AuditVerify> {
        let (sealed, unsealed): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE chain_seq IS NOT NULL)::bigint,
                    count(*) FILTER (WHERE chain_seq IS NULL)::bigint
             FROM audit_events
             WHERE org_id = $1",
        )
        .bind(org.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .map_err(store_err)?;
        let mut first_break = None;
        let mut cursor = 0_i64;
        let mut expected_seq = 1_i64;
        let mut expected_prev = GENESIS_PREV_HASH.to_vec();
        'pages: loop {
            let mut query = QueryBuilder::<Postgres>::new("SELECT ");
            query.push(EVENT_COLUMNS);
            query.push(
                " FROM audit_events
                  WHERE org_id = ",
            );
            query.push_bind(org.as_uuid());
            query.push(" AND chain_seq IS NOT NULL AND chain_seq > ");
            query.push_bind(cursor);
            query.push(" ORDER BY chain_seq ASC, id ASC LIMIT ");
            query.push_bind(CHAIN_BATCH_SIZE);
            let rows = query
                .build()
                .fetch_all(self.db.pool())
                .await
                .map_err(store_err)?;
            if rows.is_empty() {
                break;
            }
            let page_len = rows.len();
            for row in &rows {
                let event = event_from_row(row)?;
                let chain_seq = event.chain_seq.unwrap_or(0);
                cursor = chain_seq;
                let stored_prev = event.prev_hash.clone().unwrap_or_default();
                let stored_hash = event.hash.clone().unwrap_or_default();
                let canonical = canonical_event_bytes(&event)?;
                let computed = chain_hash(&expected_prev, &canonical);
                if chain_seq != expected_seq
                    || stored_prev != expected_prev
                    || stored_hash != computed
                {
                    first_break = Some(AuditChainBreak {
                        id: event.id,
                        chain_seq,
                    });
                    break 'pages;
                }
                expected_prev = computed;
                expected_seq += 1;
            }
            if page_len < usize::try_from(CHAIN_BATCH_SIZE).unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok(AuditVerify {
            events: sealed + unsealed,
            sealed,
            unsealed,
            first_break,
        })
    }
}

async fn chain_head_tx(
    tx: &mut Transaction<'_, Postgres>,
    org: Option<Uuid>,
) -> StoreResult<(i64, Vec<u8>)> {
    let row = sqlx::query(
        "SELECT chain_seq, hash
         FROM audit_events
         WHERE org_id IS NOT DISTINCT FROM $1 AND chain_seq IS NOT NULL
         ORDER BY chain_seq DESC
         LIMIT 1",
    )
    .bind(org)
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_err)?;
    match row {
        Some(row) => Ok((
            row.try_get("chain_seq").map_err(store_err)?,
            row.try_get("hash").map_err(store_err)?,
        )),
        None => Ok((0, GENESIS_PREV_HASH.to_vec())),
    }
}

fn chain_hash(prev_hash: &[u8], canonical: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash);
    hasher.update(canonical);
    hasher.finalize().to_vec()
}

fn canonical_timestamp(ts: OffsetDateTime) -> String {
    let ts = ts.to_offset(UtcOffset::UTC);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        ts.year(),
        u8::from(ts.month()),
        ts.day(),
        ts.hour(),
        ts.minute(),
        ts.second(),
        ts.microsecond()
    )
}

fn canonical_credential(credential: Option<AuditCredential>) -> Value {
    match credential {
        Some(AuditCredential::ApiKey { id }) => json!({
            "kind": "api_key",
            "id": id.to_string(),
        }),
        Some(AuditCredential::LoginToken) => json!({
            "kind": "login_token",
            "id": null,
        }),
        Some(AuditCredential::Cli) => json!({
            "kind": "cli",
            "id": null,
        }),
        None => Value::Null,
    }
}

fn canonical_event_value(event: &AuditEventRow) -> Value {
    json!({
        "v": CHAIN_ENCODING_VERSION,
        "id": event.id,
        "ts": canonical_timestamp(event.ts),
        "org_id": event.org_id.map(|id| id.to_string()),
        "actor": {
            "kind": event.actor_kind,
            "id": event.actor_id,
            "display": event.actor_display,
        },
        "on_behalf_of": event.on_behalf_of,
        "credential": canonical_credential(event.credential),
        "action": event.action.as_str(),
        "target": event.target,
        "detail": event.detail,
        "ip": event.ip,
        "user_agent": event.user_agent,
        "session_id": event.session_id.map(|id| id.to_string()),
        "computer_id": event.computer_id.map(|id| id.to_string()),
    })
}

fn canonical_event_bytes(event: &AuditEventRow) -> StoreResult<Vec<u8>> {
    Ok(canonical_json(&canonical_event_value(event)).into_bytes())
}

fn page_from_rows(rows: Vec<PgRow>, limit: u32) -> StoreResult<AuditPage> {
    let mut events = Vec::with_capacity(rows.len().min(limit as usize));
    for row in &rows {
        events.push(event_from_row(row)?);
    }
    let has_more = events.len() > limit as usize;
    if has_more {
        events.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        events.last().map(|event| {
            AuditCursor {
                ts_micros: unix_micros(event.ts),
                id: event.id,
            }
            .encode()
        })
    } else {
        None
    };
    Ok(AuditPage {
        events,
        next_cursor,
    })
}

fn store_err(error: sqlx::Error) -> StoreError {
    if matches!(&error, sqlx::Error::RowNotFound) {
        return StoreError::NotFound;
    }
    StoreError::Backend(Box::new(error))
}

fn unix_micros(ts: OffsetDateTime) -> i64 {
    ts.unix_timestamp()
        .saturating_mul(1_000_000)
        .saturating_add(i64::from(ts.microsecond()))
}

fn event_from_row(row: &PgRow) -> StoreResult<AuditEventRow> {
    let action_name: String = row.try_get("action").map_err(store_err)?;
    let action = action_name
        .parse::<AuditAction>()
        .map_err(|err| StoreError::Backend(Box::new(err)))?;
    let actor_kind: String = row.try_get("actor_kind").map_err(store_err)?;
    let actor_user_id: Option<Uuid> = row.try_get("actor_user_id").map_err(store_err)?;
    let actor_service_account_id: Option<Uuid> =
        row.try_get("actor_service_account_id").map_err(store_err)?;
    let actor_session_id: Option<Uuid> = row.try_get("actor_session_id").map_err(store_err)?;
    let actor_id = match actor_kind.as_str() {
        "user" => actor_user_id.map(|id| UserId::from_uuid(id).to_string()),
        "service_account" => {
            actor_service_account_id.map(|id| ServiceAccountId::from_uuid(id).to_string())
        }
        "agent" => actor_session_id.map(|id| SessionId::from_uuid(id).to_string()),
        _ => None,
    };
    let on_behalf_of_kind: Option<String> = row.try_get("on_behalf_of_kind").map_err(store_err)?;
    let on_behalf_of_id: Option<Uuid> = row.try_get("on_behalf_of_id").map_err(store_err)?;
    let on_behalf_of = match (on_behalf_of_kind.as_deref(), on_behalf_of_id) {
        (Some("user"), Some(id)) => Some(Principal::User(UserId::from_uuid(id))),
        (Some("service_account"), Some(id)) => {
            Some(Principal::ServiceAccount(ServiceAccountId::from_uuid(id)))
        }
        (Some(other), _) => {
            return Err(StoreError::Backend(Box::new(UnknownOnBehalfOfKind(
                other.to_owned(),
            ))));
        }
        (None, _) => None,
    };
    let credential_kind: Option<String> = row.try_get("credential_kind").map_err(store_err)?;
    let credential_id: Option<Uuid> = row.try_get("credential_id").map_err(store_err)?;
    let credential = match (credential_kind.as_deref(), credential_id) {
        (Some("api_key"), Some(id)) => Some(AuditCredential::ApiKey {
            id: ApiKeyId::from_uuid(id),
        }),
        (Some("api_key"), None) => None,
        (Some("login_token"), _) => Some(AuditCredential::LoginToken),
        (Some("cli"), _) => Some(AuditCredential::Cli),
        (Some(other), _) => {
            return Err(StoreError::Backend(Box::new(UnknownAuditCredential(
                other.to_owned(),
            ))));
        }
        (None, _) => None,
    };
    Ok(AuditEventRow {
        id: row.try_get("id").map_err(store_err)?,
        org_id: row
            .try_get::<Option<Uuid>, _>("org_id")
            .map_err(store_err)?
            .map(OrgId::from_uuid),
        ts: row.try_get("ts").map_err(store_err)?,
        actor_kind,
        actor_id,
        actor_display: row.try_get("actor_display").map_err(store_err)?,
        on_behalf_of,
        credential,
        action,
        target: row.try_get("target").map_err(store_err)?,
        detail: row.try_get("detail").map_err(store_err)?,
        ip: row.try_get("client_ip").map_err(store_err)?,
        user_agent: row.try_get("user_agent").map_err(store_err)?,
        session_id: row
            .try_get::<Option<Uuid>, _>("session_id")
            .map_err(store_err)?
            .map(SessionId::from_uuid),
        computer_id: row
            .try_get::<Option<Uuid>, _>("computer_id")
            .map_err(store_err)?
            .map(ComputerId::from_uuid),
        chain_seq: row.try_get("chain_seq").map_err(store_err)?,
        prev_hash: row.try_get("prev_hash").map_err(store_err)?,
        hash: row.try_get("hash").map_err(store_err)?,
    })
}

#[derive(Debug, thiserror::Error)]
#[error("unknown audit credential kind: {0}")]
struct UnknownAuditCredential(String);

#[derive(Debug, thiserror::Error)]
#[error("row has an invalid principal")]
struct InvalidPrincipal;

#[derive(Debug, thiserror::Error)]
#[error("unknown on_behalf_of kind: {0}")]
struct UnknownOnBehalfOfKind(String);

/// Builds a detail object with a `denied` outcome.
#[must_use]
pub fn denied_detail(reason: &str) -> Value {
    json!({"outcome": "denied", "reason": reason})
}

/// Builds a detail object with a `failed` outcome.
#[must_use]
pub fn failed_detail(reason: &str) -> Value {
    json!({"outcome": "failed", "reason": reason})
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sf_core::ids::OrgId;
    use sqlx::Row;

    use super::*;
    use crate::{pool::Db, testing::test_db};

    async fn record_event(
        log: &AuditLog,
        db: &Db,
        org: Option<OrgId>,
        target: &str,
        detail: Value,
    ) -> i64 {
        let mut tx = db.pool().begin().await.expect("begins tx");
        let id = log
            .record(
                &mut tx,
                org,
                AuditActor::System,
                AuditAction::ProviderUpdated,
                target,
                detail,
                &AuditContext::default(),
            )
            .await
            .expect("records event");
        tx.commit().await.expect("commits");
        id
    }

    async fn disable_trigger(db: &Db) {
        sqlx::query("ALTER TABLE audit_events DISABLE TRIGGER audit_events_append_only")
            .execute(db.pool())
            .await
            .expect("disables append-only trigger in the test schema");
    }

    async fn seal_all(db: &Db, log: &AuditLog) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut total = 0;
        loop {
            total += log.seal_pending().await.expect("seals pending");
            let unsealed: i64 =
                sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE chain_seq IS NULL")
                    .fetch_one(db.pool())
                    .await
                    .expect("counts unsealed events");
            if unsealed == 0 {
                return total;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sealing did not finish while {unsealed} events remained unsealed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    async fn chain_rows(db: &Db, org: OrgId) -> Vec<(i64, i64, Option<Vec<u8>>)> {
        sqlx::query(
            "SELECT id, chain_seq, hash
             FROM audit_events
             WHERE org_id = $1
             ORDER BY chain_seq ASC NULLS LAST, id ASC",
        )
        .bind(org.as_uuid())
        .fetch_all(db.pool())
        .await
        .expect("reads chain rows")
        .iter()
        .map(|row| {
            (
                row.try_get("id").expect("id"),
                row.try_get("chain_seq").expect("chain_seq"),
                row.try_get("hash").expect("hash"),
            )
        })
        .collect()
    }

    #[test]
    fn canonical_json_sorts_keys_and_compacts_whitespace() {
        let value = json!({
            "b": 1,
            "a": {"d": [true, null, "x"], "c": 2},
        });
        assert_eq!(
            canonical_json(&value),
            r#"{"a":{"c":2,"d":[true,null,"x"]},"b":1}"#
        );
    }

    #[tokio::test]
    async fn trigger_refuses_delete_and_content_updates() {
        let Some(db) = test_db().await else { return };
        let log = AuditLog::new(db.clone());
        let id = record_event(&log, &db, Some(OrgId::new()), "target", json!({"a": 1})).await;
        let delete_error = sqlx::query("DELETE FROM audit_events WHERE id = $1")
            .bind(id)
            .execute(db.pool())
            .await
            .expect_err("delete must fail");
        assert!(
            delete_error.to_string().contains("append-only"),
            "{delete_error}"
        );
        let update_error =
            sqlx::query("UPDATE audit_events SET detail = '{\"a\": 2}' WHERE id = $1")
                .bind(id)
                .execute(db.pool())
                .await
                .expect_err("content update must fail");
        assert!(
            update_error.to_string().contains("append-only")
                || update_error.to_string().contains("chain columns"),
            "{update_error}"
        );
    }

    #[tokio::test]
    async fn fifty_concurrent_writers_across_three_orgs_seal_one_chain_each() {
        let Some(db) = test_db().await else { return };
        let log = Arc::new(AuditLog::new(db.clone()));
        let orgs = [OrgId::new(), OrgId::new(), OrgId::new()];
        let mut tasks = Vec::new();
        for index in 0..50_i64 {
            let log = Arc::clone(&log);
            let db = db.clone();
            let org = orgs[(index as usize) % orgs.len()];
            tasks.push(tokio::spawn(async move {
                record_event(
                    &log,
                    &db,
                    Some(org),
                    &format!("target-{index}"),
                    json!({"index": index}),
                )
                .await
            }));
        }
        for task in tasks {
            task.await.expect("writer task");
        }
        let sealed = seal_all(&db, &log).await;
        assert_eq!(sealed, 50);
        for org in orgs {
            let result = log.verify(org).await.expect("verifies");
            assert_eq!(result.events, result.sealed + result.unsealed);
            assert_eq!(result.unsealed, 0);
            assert_eq!(result.first_break, None);
            let rows = chain_rows(&db, org).await;
            assert!(!rows.is_empty());
            for (index, (_id, seq, hash)) in rows.iter().enumerate() {
                assert_eq!(*seq, i64::try_from(index).unwrap_or(0) + 1);
                assert!(hash.is_some());
            }
        }
    }

    #[tokio::test]
    async fn open_transaction_row_holds_back_sealing_later_rows() {
        let Some(db) = test_db().await else { return };
        let log = AuditLog::new(db.clone());
        let org = OrgId::new();
        let mut tx = db.pool().begin().await.expect("begins open tx");
        let open_id = log
            .record(
                &mut tx,
                Some(org),
                AuditActor::System,
                AuditAction::ProviderUpdated,
                "first",
                json!({"which": "open"}),
                &AuditContext::default(),
            )
            .await
            .expect("records open row");
        let later_id =
            record_event(&log, &db, Some(org), "second", json!({"which": "later"})).await;
        assert!(open_id < later_id);
        let sealed_while_open = log.seal_pending().await.expect("seal attempt");
        assert_eq!(sealed_while_open, 0);
        let sealed_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE org_id = $1 AND chain_seq IS NOT NULL",
        )
        .bind(org.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("counts sealed");
        assert_eq!(sealed_count, 0);
        tx.commit().await.expect("commits open tx");
        let sealed = seal_all(&db, &log).await;
        assert_eq!(sealed, 2);
        let rows = chain_rows(&db, org).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, open_id);
        assert_eq!(rows[0].1, 1);
        assert_eq!(rows[1].0, later_id);
        assert_eq!(rows[1].1, 2);
        let verified = log.verify(org).await.expect("verifies");
        assert_eq!(verified.first_break, None);
        assert_eq!(verified.sealed, 2);
    }

    #[tokio::test]
    async fn tampering_detail_delete_and_swap_are_reported_at_the_right_event() {
        let Some(db) = test_db().await else { return };
        let log = AuditLog::new(db.clone());

        let detail_org = OrgId::new();
        let mut detail_ids = Vec::new();
        for index in 0..4 {
            detail_ids.push(
                record_event(
                    &log,
                    &db,
                    Some(detail_org),
                    &format!("detail-{index}"),
                    json!({"index": index}),
                )
                .await,
            );
        }
        seal_all(&db, &log).await;
        disable_trigger(&db).await;
        sqlx::query("UPDATE audit_events SET detail = '{\"index\": 99}' WHERE id = $1")
            .bind(detail_ids[1])
            .execute(db.pool())
            .await
            .expect("tampers detail");
        let result = log.verify(detail_org).await.expect("verifies");
        let point = result.first_break.expect("detail break");
        assert_eq!(point.id, detail_ids[1]);
        assert_eq!(point.chain_seq, 2);

        let delete_org = OrgId::new();
        let mut delete_ids = Vec::new();
        for index in 0..4 {
            delete_ids.push(
                record_event(
                    &log,
                    &db,
                    Some(delete_org),
                    &format!("delete-{index}"),
                    json!({"index": index}),
                )
                .await,
            );
        }
        seal_all(&db, &log).await;
        sqlx::query("DELETE FROM audit_events WHERE id = $1")
            .bind(delete_ids[1])
            .execute(db.pool())
            .await
            .expect("deletes middle event");
        let result = log.verify(delete_org).await.expect("verifies");
        let point = result.first_break.expect("delete break");
        assert_eq!(point.id, delete_ids[2]);
        assert_eq!(point.chain_seq, 3);

        let swap_org = OrgId::new();
        let mut swap_ids = Vec::new();
        for index in 0..4 {
            swap_ids.push(
                record_event(
                    &log,
                    &db,
                    Some(swap_org),
                    &format!("swap-{index}"),
                    json!({"index": index}),
                )
                .await,
            );
        }
        seal_all(&db, &log).await;
        sqlx::query(
            "UPDATE audit_events
             SET detail = CASE id WHEN $1 THEN '{\"index\": 2}'::jsonb
                                  WHEN $2 THEN '{\"index\": 1}'::jsonb
                                  ELSE detail END
             WHERE id IN ($1, $2)",
        )
        .bind(swap_ids[1])
        .bind(swap_ids[2])
        .execute(db.pool())
        .await
        .expect("swaps details");
        let result = log.verify(swap_org).await.expect("verifies");
        let point = result.first_break.expect("swap break");
        assert_eq!(point.id, swap_ids[1]);
        assert_eq!(point.chain_seq, 2);
    }

    #[tokio::test]
    async fn events_without_an_organisation_get_their_own_chain() {
        let Some(db) = test_db().await else { return };
        let log = AuditLog::new(db.clone());
        record_event(&log, &db, None, "global-1", json!({"n": 1})).await;
        record_event(&log, &db, None, "global-2", json!({"n": 2})).await;
        seal_all(&db, &log).await;
        let rows: Vec<(i64, i64, Vec<u8>)> = sqlx::query(
            "SELECT id, chain_seq, hash
             FROM audit_events
             WHERE org_id IS NULL
             ORDER BY id ASC",
        )
        .fetch_all(db.pool())
        .await
        .expect("reads global rows")
        .iter()
        .map(|row| {
            (
                row.try_get("id").expect("id"),
                row.try_get("chain_seq").expect("chain_seq"),
                row.try_get("hash").expect("hash"),
            )
        })
        .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, 1);
        assert_eq!(rows[1].1, 2);
        let prev: Vec<u8> = sqlx::query_scalar(
            "SELECT prev_hash FROM audit_events WHERE org_id IS NULL ORDER BY id ASC LIMIT 1",
        )
        .fetch_one(db.pool())
        .await
        .expect("reads genesis prev hash");
        assert_eq!(prev, vec![0_u8; 32]);
        let second_prev: Vec<u8> = sqlx::query_scalar(
            "SELECT prev_hash FROM audit_events WHERE org_id IS NULL ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(db.pool())
        .await
        .expect("reads second prev hash");
        assert_eq!(second_prev, rows[0].2);
    }

    #[tokio::test]
    async fn events_without_an_org_share_one_chain() {
        let Some(db) = test_db().await else { return };
        let log = AuditLog::new(db.clone());
        let first = record_event(&log, &db, None, "global-a", json!({"n": 1})).await;
        let second = record_event(&log, &db, None, "global-b", json!({"n": 2})).await;
        seal_all(&db, &log).await;
        let rows = sqlx::query(
            "SELECT id, chain_seq, prev_hash
             FROM audit_events
             WHERE org_id IS NULL
             ORDER BY chain_seq ASC",
        )
        .fetch_all(db.pool())
        .await
        .expect("reads global chain");
        assert_eq!(rows.len(), 2);
        let first_id: i64 = rows[0].try_get("id").expect("id");
        let second_id: i64 = rows[1].try_get("id").expect("id");
        let first_seq: i64 = rows[0].try_get("chain_seq").expect("seq");
        let second_seq: i64 = rows[1].try_get("chain_seq").expect("seq");
        assert_eq!((first_id, first_seq), (first, 1));
        assert_eq!((second_id, second_seq), (second, 2));
        let first_prev: Vec<u8> = rows[0].try_get("prev_hash").expect("prev");
        assert_eq!(first_prev, vec![0_u8; 32]);
    }

    #[tokio::test]
    async fn racing_sealers_produce_one_consistent_chain() {
        let Some(db) = test_db().await else { return };
        let log = Arc::new(AuditLog::new(db.clone()));
        let org = OrgId::new();
        for index in 0..30 {
            record_event(
                &log,
                &db,
                Some(org),
                &format!("race-{index}"),
                json!({"index": index}),
            )
            .await;
        }
        let (left, right) = tokio::join!(
            tokio::spawn({
                let log = Arc::clone(&log);
                async move { log.seal_pending().await }
            }),
            tokio::spawn({
                let log = Arc::clone(&log);
                async move { log.seal_pending().await }
            }),
        );
        let left = left.expect("left task").expect("left seals");
        let right = right.expect("right task").expect("right seals");
        let rest = seal_all(&db, &log).await;
        assert_eq!(left + right + rest, 30);
        let result = log.verify(org).await.expect("verifies");
        assert_eq_verified(&result, 30);
        let head = log.head(org).await.expect("reads head");
        assert_eq!(head.chain_seq, Some(30));
        assert!(head.hash.is_some_and(|hash| hash.len() == 64));
    }

    fn assert_eq_verified(result: &AuditVerify, events: i64) {
        assert_eq!(result.events, events);
        assert_eq!(result.sealed, events);
        assert_eq!(result.unsealed, 0);
        assert_eq!(result.first_break, None);
    }
}
