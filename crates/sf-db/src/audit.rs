//! Append-only audit log for security-relevant actions.

use serde_json::{Value, json};
use sf_core::{
    authz::Principal,
    ids::{ApiKeyId, ComputerId, OrgId, ServiceAccountId, SessionId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::{Postgres, QueryBuilder, Row, Transaction, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{goals::GoalId, minions::MinionId, pool::Db};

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
    /// Credit was added to or removed from an org.
    CreditGranted,
    /// A session was created.
    SessionCreated,
    /// A session's run was cancelled.
    SessionCancelled,
    /// A session ended.
    SessionEnded,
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
    /// The instance was bootstrapped.
    InstanceBootstrapped,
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
    /// A GitHub App installation was linked to an organisation.
    GithubInstallationLinked,
    /// A GitHub App installation was unlinked from an organisation.
    GithubInstallationUnlinked,
    /// A GitHub App installation link attempt was refused.
    GithubLinkRefused,
    /// A message was posted to a goal thread.
    GoalMessagePosted,
    /// A goal's orchestrator session was started.
    GoalOrchestratorStarted,
    /// An installation access token was minted for goal computers.
    GithubTokenIssued,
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
        Self::PriceSet,
        Self::SecretCreated,
        Self::SecretUpdated,
        Self::SecretDeleted,
        Self::SecretDelivered,
        Self::SecretUsed,
        Self::CreditGranted,
        Self::SessionCreated,
        Self::SessionCancelled,
        Self::SessionEnded,
        Self::ApprovalDecided,
        Self::AgentRunStarted,
        Self::AgentRunEnded,
        Self::AgentToolCall,
        Self::ComputerCreated,
        Self::ComputerStarted,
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
        Self::InstanceBootstrapped,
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
        Self::GithubInstallationLinked,
        Self::GithubInstallationUnlinked,
        Self::GithubLinkRefused,
        Self::GoalMessagePosted,
        Self::GoalOrchestratorStarted,
        Self::GithubTokenIssued,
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
            Self::PriceSet => "price.set",
            Self::SecretCreated => "secret.created",
            Self::SecretUpdated => "secret.updated",
            Self::SecretDeleted => "secret.deleted",
            Self::SecretDelivered => "secret.delivered",
            Self::SecretUsed => "secret.used",
            Self::CreditGranted => "credit.granted",
            Self::SessionCreated => "session.created",
            Self::SessionCancelled => "session.cancelled",
            Self::SessionEnded => "session.ended",
            Self::ApprovalDecided => "approval.decided",
            Self::AgentRunStarted => "agent.run_started",
            Self::AgentRunEnded => "agent.run_ended",
            Self::AgentToolCall => "agent.tool_call",
            Self::ComputerCreated => "computer.created",
            Self::ComputerStarted => "computer.started",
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
            Self::InstanceBootstrapped => "instance.bootstrapped",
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
            Self::GithubInstallationLinked => "github.installation_linked",
            Self::GithubInstallationUnlinked => "github.installation_unlinked",
            Self::GithubLinkRefused => "github.link_refused",
            Self::GoalMessagePosted => "goal.message_posted",
            Self::GoalOrchestratorStarted => "goal.orchestrator_started",
            Self::GithubTokenIssued => "github.token_issued",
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
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, ts, actor_kind, actor_user_id, actor_service_account_id,
                    actor_session_id, actor_display, on_behalf_of_kind, on_behalf_of_id,
                    credential_kind, credential_id, action, target, detail,
                    client_ip, user_agent, session_id, computer_id
             FROM audit_events
             WHERE org_id = ",
        );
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
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, ts, actor_kind, actor_user_id, actor_service_account_id,
                    actor_session_id, actor_display, on_behalf_of_kind, on_behalf_of_id,
                    credential_kind, credential_id, action, target, detail,
                    client_ip, user_agent, session_id, computer_id
             FROM audit_events
             WHERE org_id = ",
        );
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
