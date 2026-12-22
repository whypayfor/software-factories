//! The `sf` command: API client.

use std::{
    collections::BTreeMap,
    env,
    io::{IsTerminal, Write},
};

mod server;
mod voice_model;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use sf_cli::{
    client::{
        AuditFilters, Client, CreateComputerRequest, CreateComputerResources, CreateGoalRequest,
        CreateGoalTaskRequest, CreateMinionRequest, CreateSecretRequest, CreateSessionRequest,
        SecretInjection, StartGoalAgentRequest, UpdateGoalRequest, UpdateGoalTaskRequest,
        UpdateMinionRequest,
    },
    commands::{self, CommandError, RunOptions},
    config::{self, ConfigValues},
    render,
};
use sf_core::{
    authz::BuiltinRole,
    compute::{EgressDefault, EgressPolicy, StopMode},
    ids::{ApprovalId, ComputerId, GoalId, PoolId, SecretId, SessionId, TeamId, UserId},
};
use sf_db::MinionId;
use tokio::io::AsyncReadExt;

#[derive(Parser)]
#[command(name = "sf", version = env!("SF_BUILD_VERSION"), about = "Software Factories command line client")]
struct Cli {
    /// API base URL
    #[arg(long, global = true)]
    url: Option<String>,
    /// API key or login token
    #[arg(long, global = true)]
    api_key: Option<String>,
    /// Default project slug
    #[arg(long, global = true)]
    project: Option<String>,
    /// Colourise output
    #[arg(long, global = true)]
    color: bool,
    /// Print one usage line per model call
    #[arg(long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check an API key and save it to the config file
    Login,
    /// Show the authenticated principal and permissions
    Whoami,
    /// Create a session, run a prompt and stream the result
    Run(RunArgs),
    /// Run and set up the control plane
    Server {
        #[command(subcommand)]
        command: server::ServerCommand,
    },
    /// Manage sessions
    Sessions {
        #[command(subcommand)]
        command: SessionsCommand,
    },
    /// Manage computers
    Computers {
        #[command(subcommand)]
        command: ComputersCommand,
    },
    /// Manage secrets
    Secrets {
        #[command(subcommand)]
        command: SecretsCommand,
    },
    /// Read and export the audit log
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// Manage organisation members
    Members {
        #[command(subcommand)]
        command: MembersCommand,
    },
    /// Manage organisation teams
    Teams {
        #[command(subcommand)]
        command: TeamsCommand,
    },
    /// Manage organisation projects
    Projects {
        #[command(subcommand)]
        command: ProjectsCommand,
    },
    /// Manage minions
    Minions {
        #[command(subcommand)]
        command: MinionsCommand,
    },
    /// Manage goals, their tasks and agents
    Goals {
        #[command(subcommand)]
        command: GoalsCommand,
    },
    /// Inspect pools and nodes and issue join tokens
    Nodes {
        #[command(subcommand)]
        command: NodesCommand,
    },
}

#[derive(Subcommand)]
enum NodesCommand {
    /// List pools and their nodes
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Issue a one-time join token for a pool
    JoinToken {
        /// Pool id
        #[arg(long)]
        pool: PoolId,
        /// Minutes until the token expires (5 to 1440)
        #[arg(long, default_value_t = 60)]
        ttl_minutes: u32,
    },
}

#[derive(Args, Clone, Default)]
struct AuditFilterArgs {
    /// Actor id or actor kind (user, service_account, agent, system, cli)
    #[arg(long)]
    actor: Option<String>,
    /// Actor kind (user, service_account, agent, system, cli)
    #[arg(long)]
    actor_kind: Option<String>,
    /// Principal an agent acted on behalf of
    #[arg(long)]
    on_behalf_of: Option<String>,
    /// Include agent events in list results
    #[arg(long)]
    include_agents: bool,
    /// Exact action or area.*
    #[arg(long)]
    action: Option<String>,
    /// Exact target
    #[arg(long)]
    target: Option<String>,
    /// Session id
    #[arg(long)]
    session: Option<String>,
    /// Computer id
    #[arg(long)]
    computer: Option<String>,
    /// Entity to read activity for, as kind:id (user, minion, computer, session, goal)
    #[arg(long)]
    entity: Option<String>,
    /// Earliest timestamp, RFC 3339
    #[arg(long)]
    since: Option<String>,
    /// Latest timestamp, RFC 3339
    #[arg(long)]
    until: Option<String>,
    /// Maximum number of events
    #[arg(long)]
    limit: Option<u32>,
    /// Pagination cursor
    #[arg(long)]
    cursor: Option<String>,
}

#[derive(Subcommand)]
enum AuditCommand {
    /// List audit events
    List {
        #[command(flatten)]
        filters: AuditFilterArgs,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Export audit events as JSON Lines
    Export {
        #[command(flatten)]
        filters: AuditFilterArgs,
    },
    /// Verify the organisation's audit hash chain
    Verify,
}

#[derive(Subcommand)]
enum MembersCommand {
    /// List members of the organisation
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Invite an email address to the organisation
    Invite {
        /// Email address to invite
        email: String,
        /// Role to grant on acceptance
        #[arg(long, value_enum, default_value_t = RoleArg::Member)]
        role: RoleArg,
        /// Team id to add the member to; repeatable
        #[arg(long = "team")]
        teams: Vec<TeamId>,
    },
    /// Remove a member from the organisation
    Remove {
        /// User id
        user: UserId,
    },
    /// Change a member's organisation role
    SetRole {
        /// User id
        user: UserId,
        /// New organisation role
        #[arg(long, value_enum)]
        role: RoleArg,
    },
}

#[derive(Subcommand)]
enum TeamsCommand {
    /// List teams in the organisation
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a team
    Create {
        /// Team name
        name: String,
    },
    /// Rename a team
    Rename {
        /// Team id
        id: TeamId,
        /// New team name
        name: String,
    },
    /// Delete a team
    Delete {
        /// Team id
        id: TeamId,
    },
    /// Add a user to a team
    AddMember {
        /// Team id
        team: TeamId,
        /// User id
        user: UserId,
    },
    /// Remove a user from a team
    RemoveMember {
        /// Team id
        team: TeamId,
        /// User id
        user: UserId,
    },
}

#[derive(Subcommand)]
enum ProjectsCommand {
    /// Create a project
    Create {
        /// Project slug
        slug: String,
        /// Display name; defaults to the slug
        #[arg(long)]
        name: Option<String>,
    },
    /// Archive a project
    Archive {
        /// Project slug
        slug: String,
    },
}

#[derive(Subcommand)]
enum MinionsCommand {
    /// List minions visible to the caller
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one minion
    Show {
        /// Minion id
        id: MinionId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a minion
    Create {
        /// Minion name
        name: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Default model as provider/model
        #[arg(long = "default-model", visible_alias = "model")]
        default_model: Option<String>,
        /// Standing instructions
        #[arg(long)]
        instructions: Option<String>,
        /// Only editors and owners may change it
        #[arg(long)]
        lock: bool,
    },
    /// Update a minion
    Update {
        /// Minion id
        id: MinionId,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
        /// New default model as provider/model
        #[arg(long = "default-model", visible_alias = "model")]
        default_model: Option<String>,
        /// Clear the default model
        #[arg(long = "clear-default-model", conflicts_with = "default_model")]
        clear_default_model: bool,
        /// New standing instructions
        #[arg(long)]
        instructions: Option<String>,
        /// Lock the minion
        #[arg(long, conflicts_with = "unlock")]
        lock: bool,
        /// Unlock the minion
        #[arg(long, conflicts_with = "lock")]
        unlock: bool,
    },
    /// Delete a minion
    Rm {
        /// Minion id
        id: MinionId,
    },
    /// Grant a user or team access to a minion
    Grant {
        /// Minion id
        id: MinionId,
        /// Subject kind
        #[arg(long, value_enum)]
        kind: MinionSubjectKindArg,
        /// User or team id
        subject: String,
    },
    /// Revoke a user or team's access to a minion
    Revoke {
        /// Minion id
        id: MinionId,
        /// Subject kind
        #[arg(long, value_enum)]
        kind: MinionSubjectKindArg,
        /// User or team id
        subject: String,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MinionSubjectKindArg {
    User,
    Team,
}

impl MinionSubjectKindArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Team => "team",
        }
    }
}

#[derive(Subcommand)]
enum GoalsCommand {
    /// List goals in the project
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a goal
    Create {
        /// Goal name
        name: String,
        /// Visibility: private or shared
        #[arg(long, value_enum, default_value_t = GoalVisibilityArg::Private)]
        visibility: GoalVisibilityArg,
        /// Minion id or name for a shared goal
        #[arg(long)]
        minion: Option<String>,
        /// Prebuilt image reference
        #[arg(long)]
        image: Option<String>,
        /// Default placement: fresh or shared
        #[arg(long, value_enum)]
        default_placement: Option<PlacementArg>,
        /// Maximum number of live agents (1 to 50)
        #[arg(long)]
        max_agents: Option<i32>,
        /// Total spend cap in US dollars
        #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
        max_cost: Option<u64>,
        /// Spend cap per run in US dollars
        #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
        max_run_cost: Option<u64>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Update fields of a goal
    Update {
        /// Goal id
        id: GoalId,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New status: active, paused, done or archived
        #[arg(long)]
        status: Option<String>,
        /// New default placement: fresh or shared
        #[arg(long, value_enum)]
        default_placement: Option<PlacementArg>,
        /// New maximum number of live agents (1 to 50)
        #[arg(long)]
        max_agents: Option<i32>,
        /// New total spend cap in US dollars
        #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
        max_cost: Option<u64>,
        /// New spend cap per run in US dollars
        #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
        max_run_cost: Option<u64>,
        /// New prebuilt image reference
        #[arg(long)]
        image: Option<String>,
        /// New orchestrator model as provider/model
        #[arg(long)]
        orchestrator_model: Option<String>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one goal
    Show {
        /// Goal id
        id: GoalId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Post a message to the goal thread
    Say {
        /// Goal id
        goal: GoalId,
        /// Message text
        text: String,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the goal thread and its orchestrator transcripts
    Thread {
        /// Goal id
        goal: GoalId,
        /// Keep streaming new orchestrator output
        #[arg(long)]
        follow: bool,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// List pull requests tracked on a goal board
    Prs {
        /// Goal id
        goal: GoalId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage goal tasks
    Tasks {
        #[command(subcommand)]
        command: GoalTasksCommand,
    },
    /// Start goal agents
    Agents {
        #[command(subcommand)]
        command: GoalAgentsCommand,
    },
    /// Browse and change files in a goal
    Files {
        #[command(subcommand)]
        command: GoalFilesCommand,
    },
}

#[derive(Subcommand)]
enum GoalFilesCommand {
    /// List a directory in a goal's file store
    Ls {
        /// Goal id
        goal: GoalId,
        /// Directory to list
        #[arg(long, default_value = "/")]
        dir: String,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Write a goal file to standard output
    Cat {
        /// Goal id
        goal: GoalId,
        /// Path within the goal
        path: String,
    },
    /// Upload a file into a goal
    Put {
        /// Goal id
        goal: GoalId,
        /// Path within the goal
        path: String,
        /// Local file to upload; reads standard input when omitted or -
        source: Option<std::path::PathBuf>,
        /// Local file to upload
        #[arg(long = "file", conflicts_with = "source")]
        file: Option<std::path::PathBuf>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a file or empty directory from a goal
    Rm {
        /// Goal id
        goal: GoalId,
        /// Path within the goal
        path: String,
    },
    /// Rename a file or directory in a goal
    Mv {
        /// Goal id
        goal: GoalId,
        /// Source path within the goal
        from: String,
        /// Destination path within the goal
        to: String,
        /// Replace an existing destination
        #[arg(long)]
        replace: bool,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum GoalTasksCommand {
    /// Add a task to a goal
    Add {
        /// Goal id
        goal: GoalId,
        /// Task title
        title: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Task number this task depends on; repeatable
        #[arg(long = "depends-on")]
        depends_on: Vec<i32>,
        /// Place this task after this task number
        #[arg(long)]
        after: Option<i32>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// List tasks on a goal
    List {
        /// Goal id
        goal: GoalId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Change or reorder one task
    Set {
        /// Goal id
        goal: GoalId,
        /// Task number
        number: i32,
        /// New title
        #[arg(long)]
        title: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
        /// New status
        #[arg(long, value_enum)]
        status: Option<TaskStatusArg>,
        /// New result
        #[arg(long)]
        result: Option<String>,
        /// Dependency task number; repeatable
        #[arg(long = "depends-on")]
        depends_on: Vec<i32>,
        /// Replace dependencies with an empty list
        #[arg(long = "clear-depends-on")]
        clear_depends_on: bool,
        /// Place this task after this task number
        #[arg(long)]
        after: Option<i32>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum GoalAgentsCommand {
    /// Start an agent on a goal
    Start {
        /// Goal id
        goal: GoalId,
        /// Task number to work on
        #[arg(long)]
        task: Option<i32>,
        /// Initial prompt
        #[arg(long)]
        prompt: Option<String>,
        /// Session title
        #[arg(long)]
        title: Option<String>,
        /// Model as provider/model
        #[arg(long)]
        model: Option<String>,
        /// Placement: fresh or shared
        #[arg(long, value_enum)]
        placement: Option<PlacementArg>,
        /// Extra instructions
        #[arg(long)]
        instructions: Option<String>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum GoalVisibilityArg {
    Private,
    Shared,
}

impl GoalVisibilityArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Shared => "shared",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum PlacementArg {
    Fresh,
    Shared,
}

impl PlacementArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Shared => "shared",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum TaskStatusArg {
    Todo,
    #[value(name = "in_progress", alias = "in-progress")]
    InProgress,
    Blocked,
    #[value(name = "in_review", alias = "in-review")]
    InReview,
    Done,
    Cancelled,
}

impl TaskStatusArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::InReview => "in_review",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum RoleArg {
    Owner,
    Admin,
    Member,
    Viewer,
}

impl From<RoleArg> for BuiltinRole {
    fn from(role: RoleArg) -> Self {
        match role {
            RoleArg::Owner => Self::Owner,
            RoleArg::Admin => Self::Admin,
            RoleArg::Member => Self::Member,
            RoleArg::Viewer => Self::Viewer,
        }
    }
}

#[derive(Args)]
struct RunArgs {
    /// Model as provider/model
    #[arg(long)]
    model: Option<String>,
    /// Session title
    #[arg(long)]
    title: Option<String>,
    /// Print the session id and exit without streaming
    #[arg(long)]
    detach: bool,
    /// Keep the session open for more prompts after the run
    #[arg(long)]
    keep: bool,
    /// Stop the session once its model spend reaches this many US dollars
    #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
    max_cost: Option<u64>,
    /// Attach the session to an existing running computer
    #[arg(long)]
    computer: Option<ComputerId>,
    /// Working directory for the agent inside the computer
    #[arg(long)]
    cwd: Option<String>,
    /// Minion to run as
    #[arg(long)]
    minion: Option<MinionId>,
    /// Prompt to send
    prompt: String,
}

#[derive(Subcommand)]
enum SessionsCommand {
    /// Create a session
    Create {
        /// Model as provider/model; defaults to the minion's default model
        #[arg(long)]
        model: Option<String>,
        /// Minion to run as
        #[arg(long)]
        minion: Option<MinionId>,
        /// Session title
        #[arg(long)]
        title: Option<String>,
        /// Initial prompt
        #[arg(long)]
        prompt: Option<String>,
        /// Keep the session open after its run
        #[arg(long)]
        keep: bool,
        /// Spend cap in US dollars
        #[arg(long, value_name = "USD", value_parser = parse_usd_micros)]
        max_cost: Option<u64>,
        /// Attach to an existing running computer
        #[arg(long)]
        computer: Option<ComputerId>,
        /// Working directory for the agent
        #[arg(long)]
        cwd: Option<String>,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// List sessions in the project
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one session
    Show {
        /// Session id
        id: SessionId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a session's manifest
    Manifest {
        /// Session id
        id: SessionId,
    },
    /// Render stored events for a session
    Logs {
        /// Session id
        id: SessionId,
        /// Keep streaming new events after the stored ones
        #[arg(long)]
        follow: bool,
    },
    /// Send a prompt and stream until the run ends
    Prompt {
        /// Session id
        id: SessionId,
        /// Prompt text
        text: String,
    },
    /// Cancel the session's current run
    Cancel {
        /// Session id
        id: SessionId,
    },
    /// Approve an approval request
    Approve {
        /// Session id
        id: SessionId,
        /// Approval id
        approval_id: ApprovalId,
    },
    /// Deny an approval request
    Deny {
        /// Session id
        id: SessionId,
        /// Approval id
        approval_id: ApprovalId,
    },
}

#[derive(Subcommand)]
enum ComputersCommand {
    /// List computers in the project
    List {
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Show one computer
    Show {
        /// Computer id
        id: ComputerId,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a computer
    Create {
        #[command(flatten)]
        args: CreateComputerArgs,
    },
    /// Stop a computer
    Stop {
        /// Computer id
        id: ComputerId,
        /// How to stop the computer
        #[arg(long, value_enum, default_value_t = StopModeArg::Shutdown)]
        mode: StopModeArg,
    },
    /// Start a computer
    Start {
        /// Computer id
        id: ComputerId,
    },
    /// Destroy a computer
    Rm {
        /// Computer id
        id: ComputerId,
    },
    /// Run a command in a computer without a terminal
    Exec {
        /// Computer id
        id: ComputerId,
        /// Working directory inside the computer
        #[arg(long)]
        cwd: Option<String>,
        /// Command and arguments
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Open an interactive terminal in a computer
    Shell {
        /// Computer id
        id: ComputerId,
        /// Command and arguments (defaults to bash -l)
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// List a directory in a computer
    Ls {
        /// Target as <computer id>:/abs/path
        target: String,
    },
    /// Copy a single file between the local machine and a computer
    Cp {
        /// Source path or <computer id>:/abs/path
        src: String,
        /// Destination path or <computer id>:/abs/path
        dst: String,
    },
}

#[derive(Subcommand)]
enum SecretsCommand {
    /// List secrets for an owner without values
    List {
        /// Owner: me, org or service_account:<id>
        #[arg(long, default_value = "me")]
        owner: String,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a secret; the value comes from an environment variable or stdin
    Set(SecretSetArgs),
    /// Delete a secret
    Rm {
        /// Secret id
        id: SecretId,
    },
}

#[derive(Args)]
#[command(group(
    ArgGroup::new("secret_value_source")
        .required(true)
        .args(["value_env", "stdin"])
))]
#[command(group(
    ArgGroup::new("secret_injection")
        .required(true)
        .args(["bearer", "header", "basic_auth"])
))]
struct SecretSetArgs {
    /// Secret name
    name: String,
    /// Owner: me, org or service_account:<id>
    #[arg(long, default_value = "me")]
    owner: String,
    /// Host the secret may be sent to; repeatable
    #[arg(long = "host", required = true)]
    hosts: Vec<String>,
    /// Inject as an Authorization bearer header
    #[arg(long, conflicts_with_all = ["header", "basic_auth"])]
    bearer: bool,
    /// Header to inject the value into
    #[arg(long, conflicts_with_all = ["bearer", "basic_auth"])]
    header: Option<String>,
    /// Text placed before the value in the header
    #[arg(long, requires = "header")]
    prefix: Option<String>,
    /// Inject as HTTP basic auth with this username
    #[arg(long, conflicts_with_all = ["bearer", "header"])]
    basic_auth: Option<String>,
    /// Name of the environment variable holding the secret value
    #[arg(long, conflicts_with = "stdin")]
    value_env: Option<String>,
    /// Read the secret value from standard input
    #[arg(long, conflicts_with = "value_env")]
    stdin: bool,
}

#[derive(Args)]
struct CreateComputerArgs {
    /// Number of virtual CPUs
    #[arg(long)]
    vcpus: Option<u16>,
    /// Memory in MiB
    #[arg(long)]
    memory_mib: Option<u32>,
    /// Disk in GiB
    #[arg(long)]
    disk_gib: Option<u32>,
    /// Display name
    #[arg(long)]
    name: Option<String>,
    /// Keep the computer until it is explicitly destroyed
    #[arg(long)]
    persistent: bool,
    /// OCI image reference
    #[arg(long)]
    image: Option<String>,
    /// Environment variable as KEY=VALUE; repeatable
    #[arg(long = "env", value_name = "KEY=VALUE", value_parser = parse_env_pair)]
    env: Vec<(String, String)>,
    /// Lifetime in seconds for an ephemeral computer
    #[arg(long)]
    ttl_secs: Option<u64>,
    /// Default outbound egress decision for hosts not listed
    #[arg(long, value_enum)]
    egress_default: Option<EgressDefaultArg>,
    /// Hostname or *.wildcard to allow through egress; repeatable
    #[arg(long = "allow-host")]
    allow_hosts: Vec<String>,
    /// Hostname or *.wildcard to deny through egress; repeatable
    #[arg(long = "deny-host")]
    deny_hosts: Vec<String>,
    /// Minion to run as
    #[arg(long)]
    minion: Option<MinionId>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum EgressDefaultArg {
    Allow,
    Deny,
}

impl From<EgressDefaultArg> for EgressDefault {
    fn from(value: EgressDefaultArg) -> Self {
        match value {
            EgressDefaultArg::Allow => Self::Allow,
            EgressDefaultArg::Deny => Self::Deny,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StopModeArg {
    Pause,
    Suspend,
    Shutdown,
    Kill,
}

impl From<StopModeArg> for StopMode {
    fn from(mode: StopModeArg) -> Self {
        match mode {
            StopModeArg::Pause => Self::Pause,
            StopModeArg::Suspend => Self::Suspend,
            StopModeArg::Shutdown => Self::Shutdown,
            StopModeArg::Kill => Self::Kill,
        }
    }
}

#[tokio::main]
async fn main() {
    match run().await {
        Ok(code) => {
            let _ = std::io::stdout().flush();
            std::process::exit(code);
        }
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}

/// Runs the CLI, handling server commands before loading client configuration.
async fn run() -> Result<i32, CommandError> {
    let cli = Cli::parse();
    let cli = match cli.command {
        Command::Server { command } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            return match server::run(command).await {
                Ok(()) => Ok(0),
                Err(error) => {
                    eprintln!("error: {error:#}");
                    Ok(1)
                }
            };
        }
        command => Cli { command, ..cli },
    };
    let config_path = config::config_path(
        env::var_os("XDG_CONFIG_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )?;
    let file = config::load_file_config(&config_path)?;
    let flags = ConfigValues {
        url: cli.url,
        api_key: cli.api_key,
        project: cli.project,
    };
    let environment = ConfigValues {
        url: env::var("SF_URL").ok(),
        api_key: env::var("SF_API_KEY").ok(),
        project: env::var("SF_PROJECT").ok(),
    };
    let config = config::resolve_config(flags, environment, file.into(), &config_path)?;
    let client = Client::new(config.url.clone(), config.api_key.clone());
    let color = render::should_color(
        cli.color,
        std::io::stdout().is_terminal(),
        env::var_os("NO_COLOR").is_some(),
    );
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    match cli.command {
        Command::Server { .. } => unreachable!("server commands return before this point"),
        Command::Login => {
            commands::login(&client, &config, &config_path).await?;
            Ok(0)
        }
        Command::Whoami => {
            commands::whoami(&client, &mut stdout).await?;
            Ok(0)
        }
        Command::Run(args) => {
            let model = args
                .model
                .or_else(|| env::var("SF_MODEL").ok().filter(|value| !value.is_empty()));
            if model.is_none() && args.minion.is_none() {
                return Err(CommandError::MissingModel);
            }
            let project = config::require_project(&config, &config_path)?;
            commands::run(
                &client,
                RunOptions {
                    project,
                    model: model.as_deref(),
                    minion: args.minion,
                    title: args.title.as_deref(),
                    detach: args.detach,
                    keep: args.keep,
                    max_cost_micros: args.max_cost,
                    computer_id: args.computer,
                    cwd: args.cwd.as_deref(),
                    prompt: &args.prompt,
                    color,
                    verbose: cli.verbose,
                },
                &mut stdout,
                &mut stderr,
            )
            .await
        }
        Command::Sessions { command } => match command {
            SessionsCommand::Create {
                model,
                minion,
                title,
                prompt,
                keep,
                max_cost,
                computer,
                cwd,
                json,
            } => {
                let project = config::require_project(&config, &config_path)?;
                let request = CreateSessionRequest {
                    model,
                    minion: minion.map(|id| id.to_string()),
                    prompt,
                    title,
                    end_when_idle: (!keep).then_some(true),
                    max_cost_micros: max_cost,
                    computer_id: computer,
                    cwd,
                };
                commands::sessions_create(&client, project, &request, json, &mut stdout).await?;
                Ok(0)
            }
            SessionsCommand::List { json } => {
                let project = config::require_project(&config, &config_path)?;
                commands::sessions_list(&client, project, json, &mut stdout).await?;
                Ok(0)
            }
            SessionsCommand::Show { id, json } => {
                commands::sessions_show(&client, id, json, &mut stdout).await?;
                Ok(0)
            }
            SessionsCommand::Manifest { id } => {
                commands::sessions_manifest(&client, id, &mut stdout).await?;
                Ok(0)
            }
            SessionsCommand::Logs { id, follow } => {
                commands::sessions_logs(&client, id, follow, color, cli.verbose, &mut stdout)
                    .await?;
                Ok(0)
            }
            SessionsCommand::Prompt { id, text } => {
                commands::sessions_prompt(
                    &client,
                    id,
                    &text,
                    color,
                    cli.verbose,
                    &mut stdout,
                    &mut stderr,
                )
                .await
            }
            SessionsCommand::Cancel { id } => {
                commands::sessions_cancel(&client, id).await?;
                Ok(0)
            }
            SessionsCommand::Approve { id, approval_id } => {
                commands::sessions_answer(&client, id, approval_id, true).await?;
                Ok(0)
            }
            SessionsCommand::Deny { id, approval_id } => {
                commands::sessions_answer(&client, id, approval_id, false).await?;
                Ok(0)
            }
        },
        Command::Computers { command } => match command {
            ComputersCommand::List { json } => {
                let project = config::require_project(&config, &config_path)?;
                commands::computers_list(&client, project, json, &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Show { id, json } => {
                commands::computers_show(&client, id, json, &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Create { args } => {
                let project = config::require_project(&config, &config_path)?;
                let request = create_computer_request(args);
                commands::computers_create(&client, project, &request, &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Stop { id, mode } => {
                commands::computers_stop(&client, id, mode.into(), &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Start { id } => {
                commands::computers_start(&client, id, &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Rm { id } => {
                commands::computers_rm(&client, id).await?;
                Ok(0)
            }
            ComputersCommand::Exec { id, cwd, argv } => {
                let stdin: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> =
                    if std::io::stdin().is_terminal() {
                        None
                    } else {
                        Some(Box::new(tokio::io::stdin()))
                    };
                commands::computers_exec(
                    &client,
                    id,
                    &argv,
                    cwd.as_deref(),
                    stdin,
                    &mut stdout,
                    &mut stderr,
                )
                .await
            }
            ComputersCommand::Shell { id, argv } => {
                let argv = if argv.is_empty() {
                    vec!["bash".to_owned(), "-l".to_owned()]
                } else {
                    argv
                };
                commands::computers_shell(&client, id, &argv, &mut stdout, &mut stderr).await
            }
            ComputersCommand::Ls { target } => {
                commands::computers_ls(&client, &target, &mut stdout).await?;
                Ok(0)
            }
            ComputersCommand::Cp { src, dst } => {
                commands::computers_cp(&client, &src, &dst).await?;
                Ok(0)
            }
        },
        Command::Secrets { command } => match command {
            SecretsCommand::List { owner, json } => {
                commands::secrets_list(&client, &owner, json, &mut stdout).await?;
                Ok(0)
            }
            SecretsCommand::Set(args) => {
                let injection = secret_injection(&args)?;
                let value = match (&args.value_env, args.stdin) {
                    (Some(name), false) => env::var(name)
                        .ok()
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| {
                            CommandError::InvalidArgument(format!(
                                "environment variable {name} is not set"
                            ))
                        })?,
                    (None, true) => {
                        let mut value = String::new();
                        tokio::io::stdin().read_to_string(&mut value).await?;
                        if value.ends_with('\n') {
                            value.pop();
                            if value.ends_with('\r') {
                                value.pop();
                            }
                        }
                        value
                    }
                    (Some(_), true) => {
                        return Err(CommandError::InvalidArgument(
                            "pass only one of --value-env or --stdin".to_owned(),
                        ));
                    }
                    (None, false) => {
                        return Err(CommandError::InvalidArgument(
                            "pass one of --value-env or --stdin".to_owned(),
                        ));
                    }
                };
                let request = CreateSecretRequest {
                    name: args.name,
                    value,
                    hosts: args.hosts,
                    injection,
                };
                commands::secrets_set(&client, &args.owner, &request, &mut stdout).await?;
                Ok(0)
            }
            SecretsCommand::Rm { id } => {
                commands::secrets_rm(&client, id).await?;
                Ok(0)
            }
        },
        Command::Audit { command } => match command {
            AuditCommand::List { filters, json } => {
                commands::audit_list(&client, &audit_filters(filters), json, &mut stdout).await?;
                Ok(0)
            }
            AuditCommand::Export { filters } => {
                commands::audit_export(&client, &audit_filters(filters), &mut stdout).await?;
                Ok(0)
            }
            AuditCommand::Verify => commands::audit_verify(&client, &mut stdout).await,
        },
        Command::Members { command } => match command {
            MembersCommand::List { json } => {
                commands::members_list(&client, json, &mut stdout).await?;
                Ok(0)
            }
            MembersCommand::Invite { email, role, teams } => {
                commands::members_invite(&client, &email, role.into(), &teams, &mut stdout).await?;
                Ok(0)
            }
            MembersCommand::Remove { user } => {
                commands::members_remove(&client, user).await?;
                Ok(0)
            }
            MembersCommand::SetRole { user, role } => {
                commands::members_set_role(&client, user, role.into(), &mut stdout).await?;
                Ok(0)
            }
        },
        Command::Teams { command } => match command {
            TeamsCommand::List { json } => {
                commands::teams_list(&client, json, &mut stdout).await?;
                Ok(0)
            }
            TeamsCommand::Create { name } => {
                commands::teams_create(&client, &name, &mut stdout).await?;
                Ok(0)
            }
            TeamsCommand::Rename { id, name } => {
                commands::teams_rename(&client, id, &name, &mut stdout).await?;
                Ok(0)
            }
            TeamsCommand::Delete { id } => {
                commands::teams_delete(&client, id).await?;
                Ok(0)
            }
            TeamsCommand::AddMember { team, user } => {
                commands::teams_add_member(&client, team, user).await?;
                Ok(0)
            }
            TeamsCommand::RemoveMember { team, user } => {
                commands::teams_remove_member(&client, team, user).await?;
                Ok(0)
            }
        },
        Command::Projects { command } => match command {
            ProjectsCommand::Create { slug, name } => {
                let name = name.unwrap_or_else(|| slug.clone());
                commands::projects_create(&client, &slug, &name, &mut stdout).await?;
                Ok(0)
            }
            ProjectsCommand::Archive { slug } => {
                commands::projects_archive(&client, &slug, &mut stdout).await?;
                Ok(0)
            }
        },
        Command::Minions { command } => match command {
            MinionsCommand::List { json } => {
                commands::minions_list(&client, json, &mut stdout).await?;
                Ok(0)
            }
            MinionsCommand::Show { id, json } => {
                commands::minions_show(&client, id, json, &mut stdout).await?;
                Ok(0)
            }
            MinionsCommand::Create {
                name,
                description,
                default_model,
                instructions,
                lock,
            } => {
                let request = CreateMinionRequest {
                    name,
                    description,
                    default_model,
                    instructions,
                    locked: lock.then_some(true),
                };
                commands::minions_create(&client, &request, &mut stdout).await?;
                Ok(0)
            }
            MinionsCommand::Update {
                id,
                name,
                description,
                default_model,
                clear_default_model,
                instructions,
                lock,
                unlock,
            } => {
                let default_model = if clear_default_model {
                    Some(None)
                } else {
                    default_model.map(Some)
                };
                let locked = if lock {
                    Some(true)
                } else if unlock {
                    Some(false)
                } else {
                    None
                };
                let request = UpdateMinionRequest {
                    name,
                    description,
                    default_model,
                    instructions,
                    locked,
                };
                commands::minions_update(&client, id, &request, &mut stdout).await?;
                Ok(0)
            }
            MinionsCommand::Rm { id } => {
                commands::minions_rm(&client, id).await?;
                Ok(0)
            }
            MinionsCommand::Grant { id, kind, subject } => {
                commands::minions_grant(&client, id, kind.as_str(), &subject).await?;
                Ok(0)
            }
            MinionsCommand::Revoke { id, kind, subject } => {
                commands::minions_revoke(&client, id, kind.as_str(), &subject).await?;
                Ok(0)
            }
        },
        Command::Goals { command } => match command {
            GoalsCommand::List { json } => {
                let project = config::require_project(&config, &config_path)?;
                commands::goals_list(&client, project, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Create {
                name,
                visibility,
                minion,
                image,
                default_placement,
                max_agents,
                max_cost,
                max_run_cost,
                json,
            } => {
                let project = config::require_project(&config, &config_path)?;
                let max_cost_micros = max_cost
                    .map(|value| {
                        i64::try_from(value).map_err(|_| {
                            CommandError::InvalidArgument("max cost is too large".to_owned())
                        })
                    })
                    .transpose()?;
                let max_run_cost_micros = max_run_cost
                    .map(|value| {
                        i64::try_from(value).map_err(|_| {
                            CommandError::InvalidArgument("max run cost is too large".to_owned())
                        })
                    })
                    .transpose()?;
                let request = CreateGoalRequest {
                    name,
                    visibility: visibility.as_str().to_owned(),
                    minion,
                    image,
                    default_placement: default_placement.map(|value| value.as_str().to_owned()),
                    max_agents,
                    max_cost_micros,
                    max_run_cost_micros,
                };
                commands::goals_create(&client, project, &request, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Update {
                id,
                name,
                status,
                default_placement,
                max_agents,
                max_cost,
                max_run_cost,
                image,
                orchestrator_model,
                json,
            } => {
                let max_cost_micros = max_cost
                    .map(|value| {
                        i64::try_from(value).map_err(|_| {
                            CommandError::InvalidArgument("max cost is too large".to_owned())
                        })
                    })
                    .transpose()?
                    .map(Some);
                let max_run_cost_micros = max_run_cost
                    .map(|value| {
                        i64::try_from(value).map_err(|_| {
                            CommandError::InvalidArgument("max run cost is too large".to_owned())
                        })
                    })
                    .transpose()?
                    .map(Some);
                let request = UpdateGoalRequest {
                    name,
                    status,
                    default_placement: default_placement.map(|value| value.as_str().to_owned()),
                    max_agents,
                    max_cost_micros,
                    max_run_cost_micros,
                    image: image.map(Some),
                    orchestrator_model: orchestrator_model.map(Some),
                };
                commands::goals_update(&client, id, &request, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Show { id, json } => {
                commands::goals_show(&client, id, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Say { goal, text, json } => {
                commands::goals_say(&client, goal, &text, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Thread { goal, follow, json } => {
                commands::goals_thread(&client, goal, follow, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Prs { goal, json } => {
                commands::goals_prs(&client, goal, json, &mut stdout).await?;
                Ok(0)
            }
            GoalsCommand::Tasks { command } => match command {
                GoalTasksCommand::Add {
                    goal,
                    title,
                    description,
                    depends_on,
                    after,
                    json,
                } => {
                    let request = CreateGoalTaskRequest {
                        title,
                        description,
                        depends_on: (!depends_on.is_empty()).then_some(depends_on),
                        after,
                    };
                    commands::goals_tasks_add(&client, goal, &request, json, &mut stdout).await?;
                    Ok(0)
                }
                GoalTasksCommand::List { goal, json } => {
                    commands::goals_tasks_list(&client, goal, json, &mut stdout).await?;
                    Ok(0)
                }
                GoalTasksCommand::Set {
                    goal,
                    number,
                    title,
                    description,
                    status,
                    result,
                    depends_on,
                    clear_depends_on,
                    after,
                    json,
                } => {
                    let request = UpdateGoalTaskRequest {
                        title,
                        description,
                        status: status.map(|value| value.as_str().to_owned()),
                        result,
                        depends_on: if clear_depends_on {
                            Some(Vec::new())
                        } else if depends_on.is_empty() {
                            None
                        } else {
                            Some(depends_on)
                        },
                        after,
                    };
                    commands::goals_tasks_set(&client, goal, number, &request, json, &mut stdout)
                        .await?;
                    Ok(0)
                }
            },
            GoalsCommand::Agents { command } => match command {
                GoalAgentsCommand::Start {
                    goal,
                    task,
                    prompt,
                    title,
                    model,
                    placement,
                    instructions,
                    json,
                } => {
                    let request = StartGoalAgentRequest {
                        task,
                        prompt,
                        title,
                        model,
                        placement: placement.map(|value| value.as_str().to_owned()),
                        instructions,
                    };
                    commands::goals_agents_start(&client, goal, &request, json, &mut stdout)
                        .await?;
                    Ok(0)
                }
            },
            GoalsCommand::Files { command } => match command {
                GoalFilesCommand::Ls {
                    goal,
                    dir,
                    cursor,
                    json,
                } => {
                    commands::goals_files_ls(
                        &client,
                        goal,
                        &dir,
                        cursor.as_deref(),
                        json,
                        &mut stdout,
                    )
                    .await?;
                    Ok(0)
                }
                GoalFilesCommand::Cat { goal, path } => {
                    commands::goals_files_cat(&client, goal, &path, &mut stdout).await?;
                    Ok(0)
                }
                GoalFilesCommand::Put {
                    goal,
                    path,
                    source,
                    file,
                    json,
                } => {
                    let source = file.or(source);
                    commands::goals_files_put(
                        &client,
                        goal,
                        &path,
                        source.as_deref(),
                        json,
                        &mut stdout,
                    )
                    .await?;
                    Ok(0)
                }
                GoalFilesCommand::Rm { goal, path } => {
                    commands::goals_files_rm(&client, goal, &path).await?;
                    Ok(0)
                }
                GoalFilesCommand::Mv {
                    goal,
                    from,
                    to,
                    replace,
                    json,
                } => {
                    commands::goals_files_mv(&client, goal, &from, &to, replace, json, &mut stdout)
                        .await?;
                    Ok(0)
                }
            },
        },
        Command::Nodes { command } => match command {
            NodesCommand::List { json } => {
                commands::nodes_list(&client, json, &mut stdout).await?;
                Ok(0)
            }
            NodesCommand::JoinToken { pool, ttl_minutes } => {
                commands::nodes_join_token(&client, pool, ttl_minutes, &mut stdout).await?;
                Ok(0)
            }
        },
    }
}

fn secret_injection(args: &SecretSetArgs) -> Result<SecretInjection, CommandError> {
    if args.bearer {
        return Ok(SecretInjection::Header {
            header: "authorization".to_owned(),
            prefix: "Bearer ".to_owned(),
        });
    }
    if let Some(header) = &args.header {
        return Ok(SecretInjection::Header {
            header: header.clone(),
            prefix: args.prefix.clone().unwrap_or_default(),
        });
    }
    if let Some(username) = &args.basic_auth {
        return Ok(SecretInjection::BasicAuth {
            username: username.clone(),
        });
    }
    Err(CommandError::InvalidArgument(
        "pass one of --bearer, --header or --basic-auth".to_owned(),
    ))
}

fn audit_filters(args: AuditFilterArgs) -> AuditFilters {
    AuditFilters {
        actor: args.actor,
        actor_kind: args.actor_kind,
        on_behalf_of: args.on_behalf_of,
        include_agents: args.include_agents.then_some(true),
        action: args.action,
        target: args.target,
        session: args.session,
        computer: args.computer,
        entity: args.entity,
        since: args.since,
        until: args.until,
        limit: args.limit,
        cursor: args.cursor,
    }
}

fn create_computer_request(args: CreateComputerArgs) -> CreateComputerRequest {
    let resources = if args.vcpus.is_some() || args.memory_mib.is_some() || args.disk_gib.is_some()
    {
        Some(CreateComputerResources {
            vcpus: args.vcpus,
            memory_mib: args.memory_mib,
            disk_gib: args.disk_gib,
        })
    } else {
        None
    };
    let env: Option<BTreeMap<String, String>> = if args.env.is_empty() {
        None
    } else {
        Some(args.env.into_iter().collect())
    };
    let egress = if args.egress_default.is_some()
        || !args.allow_hosts.is_empty()
        || !args.deny_hosts.is_empty()
    {
        Some(EgressPolicy {
            default: args.egress_default.unwrap_or(EgressDefaultArg::Deny).into(),
            allow_hosts: args.allow_hosts,
            deny_hosts: args.deny_hosts,
        })
    } else {
        None
    };
    CreateComputerRequest {
        name: args.name,
        resources,
        persistent: args.persistent.then_some(true),
        image: args.image,
        egress,
        env,
        ttl_secs: args.ttl_secs,
        minion: args.minion.map(|id| id.to_string()),
    }
}

fn parse_env_pair(value: &str) -> Result<(String, String), String> {
    let Some((key, val)) = value.split_once('=') else {
        return Err("expected KEY=VALUE".to_owned());
    };
    if key.is_empty() {
        return Err("environment variable name must not be empty".to_owned());
    }
    Ok((key.to_owned(), val.to_owned()))
}

/// Parses a dollar amount such as `0.25` into micro-dollars.
fn parse_usd_micros(value: &str) -> Result<u64, String> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits = |part: &str| part.chars().all(|c| c.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty())
        || !digits(whole)
        || !digits(fraction)
        || fraction.len() > 6
    {
        return Err(
            "expected a dollar amount such as 0.25, with at most six decimal places".to_owned(),
        );
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole
            .parse()
            .map_err(|_| "amount is too large".to_owned())?
    };
    let fraction: u64 = format!("{fraction:0<6}")
        .parse()
        .map_err(|_| "invalid amount".to_owned())?;
    whole
        .checked_mul(1_000_000)
        .and_then(|micros| micros.checked_add(fraction))
        .ok_or_else(|| "amount is too large".to_owned())
}

#[cfg(test)]
mod usd_tests {
    use super::parse_usd_micros;

    #[test]
    fn parses_dollar_amounts_into_micro_dollars() {
        assert_eq!(parse_usd_micros("0.25"), Ok(250_000));
        assert_eq!(parse_usd_micros("3"), Ok(3_000_000));
        assert_eq!(parse_usd_micros(".000001"), Ok(1));
        assert_eq!(parse_usd_micros("1.5"), Ok(1_500_000));
    }

    #[test]
    fn rejects_malformed_or_too_precise_amounts() {
        for bad in ["", ".", "-1", "1.0000001", "abc", "1e3"] {
            assert!(parse_usd_micros(bad).is_err(), "{bad}");
        }
    }
}
#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn computers_create_flags_are_optional() {
        let cli = Cli::try_parse_from(["sf", "computers", "create"]).expect("parses");
        match cli.command {
            Command::Computers {
                command: ComputersCommand::Create { args },
            } => {
                assert_eq!(args.vcpus, None);
                assert_eq!(args.memory_mib, None);
                assert_eq!(args.disk_gib, None);
                assert_eq!(args.name, None);
                assert!(!args.persistent);
                assert_eq!(args.image, None);
                assert!(args.env.is_empty());
                assert_eq!(args.ttl_secs, None);
                assert!(args.egress_default.is_none());
                assert!(args.allow_hosts.is_empty());
                assert!(args.deny_hosts.is_empty());
                assert_eq!(
                    serde_json::to_value(create_computer_request(args)).expect("serializes"),
                    serde_json::json!({})
                );
            }
            _ => panic!("expected computers create"),
        }
    }

    #[test]
    fn computers_create_flags_build_expected_request_body() {
        let cli = Cli::try_parse_from([
            "sf",
            "computers",
            "create",
            "--image",
            "ghcr.io/acme/dev:1",
            "--env",
            "FOO=bar",
            "--env",
            "WITH_EQUALS=a=b",
            "--ttl-secs",
            "7200",
            "--egress-default",
            "allow",
            "--allow-host",
            "example.com",
            "--allow-host",
            "*.github.com",
            "--deny-host",
            "evil.example",
        ])
        .expect("parses");
        match cli.command {
            Command::Computers {
                command: ComputersCommand::Create { args },
            } => {
                assert_eq!(
                    serde_json::to_value(create_computer_request(args)).expect("serializes"),
                    serde_json::json!({
                        "image": "ghcr.io/acme/dev:1",
                        "env": {"FOO": "bar", "WITH_EQUALS": "a=b"},
                        "ttl_secs": 7200,
                        "egress": {
                            "default": "allow",
                            "allow_hosts": ["example.com", "*.github.com"],
                            "deny_hosts": ["evil.example"],
                        },
                    })
                );
            }
            _ => panic!("expected computers create"),
        }
    }

    #[test]
    fn computers_create_egress_hosts_without_default_deny() {
        let cli = Cli::try_parse_from(["sf", "computers", "create", "--allow-host", "example.com"])
            .expect("parses");
        match cli.command {
            Command::Computers {
                command: ComputersCommand::Create { args },
            } => {
                assert_eq!(
                    serde_json::to_value(create_computer_request(args)).expect("serializes"),
                    serde_json::json!({
                        "egress": {
                            "default": "deny",
                            "allow_hosts": ["example.com"],
                            "deny_hosts": [],
                        },
                    })
                );
            }
            _ => panic!("expected computers create"),
        }
    }

    #[test]
    fn computers_create_rejects_env_without_equals() {
        assert!(Cli::try_parse_from(["sf", "computers", "create", "--env", "NOEQUALS"]).is_err());
        assert!(Cli::try_parse_from(["sf", "computers", "create", "--env", "=value"]).is_err());
    }

    #[test]
    fn run_accepts_computer_and_cwd_flags() {
        let computer = ComputerId::new();
        let cli = Cli::try_parse_from([
            "sf",
            "run",
            "--model",
            "m",
            "--computer",
            &computer.to_string(),
            "--cwd",
            "/app",
            "hello",
        ])
        .expect("parses");
        match cli.command {
            Command::Run(args) => {
                assert_eq!(args.computer, Some(computer));
                assert_eq!(args.cwd.as_deref(), Some("/app"));
            }
            _ => panic!("expected run"),
        }
    }

    #[test]
    fn secrets_set_requires_env_or_stdin_value_and_never_takes_a_value_argument() {
        let cli = Cli::try_parse_from([
            "sf",
            "secrets",
            "set",
            "API_KEY",
            "--host",
            "api.example.com",
            "--bearer",
            "--value-env",
            "API_KEY_VALUE",
        ])
        .expect("parses");
        match cli.command {
            Command::Secrets {
                command: SecretsCommand::Set(args),
            } => {
                assert_eq!(args.name, "API_KEY");
                assert_eq!(args.owner, "me");
                assert_eq!(args.hosts, vec!["api.example.com".to_owned()]);
                assert!(args.bearer);
                assert_eq!(args.value_env.as_deref(), Some("API_KEY_VALUE"));
                assert!(!args.stdin);
                assert_eq!(
                    secret_injection(&args).expect("injection"),
                    SecretInjection::Header {
                        header: "authorization".to_owned(),
                        prefix: "Bearer ".to_owned(),
                    }
                );
            }
            _ => panic!("expected secrets set"),
        }
        let cli = Cli::try_parse_from([
            "sf",
            "secrets",
            "set",
            "GIT_TOKEN",
            "--owner",
            "org",
            "--host",
            "github.com",
            "--basic-auth",
            "git",
            "--stdin",
        ])
        .expect("parses");
        match cli.command {
            Command::Secrets {
                command: SecretsCommand::Set(args),
            } => {
                assert_eq!(
                    secret_injection(&args).expect("injection"),
                    SecretInjection::BasicAuth {
                        username: "git".to_owned(),
                    }
                );
                assert!(args.stdin);
            }
            _ => panic!("expected secrets set"),
        }
        assert!(
            Cli::try_parse_from([
                "sf",
                "secrets",
                "set",
                "API_KEY",
                "--host",
                "api.example.com",
                "--bearer",
                "--value",
                "not-allowed",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "sf",
                "secrets",
                "set",
                "API_KEY",
                "--host",
                "api.example.com",
                "--bearer",
            ])
            .is_err()
        );
    }

    #[test]
    fn nodes_commands_parse_pool_and_ttl() {
        let pool = PoolId::new();
        let cli = Cli::try_parse_from(["sf", "nodes", "join-token", "--pool", &pool.to_string()])
            .expect("parses default ttl");
        match cli.command {
            Command::Nodes {
                command:
                    NodesCommand::JoinToken {
                        pool: parsed,
                        ttl_minutes,
                    },
            } => {
                assert_eq!(parsed, pool);
                assert_eq!(ttl_minutes, 60);
            }
            _ => panic!("expected nodes join-token"),
        }
        let cli = Cli::try_parse_from([
            "sf",
            "nodes",
            "join-token",
            "--pool",
            &pool.to_string(),
            "--ttl-minutes",
            "15",
        ])
        .expect("parses ttl");
        match cli.command {
            Command::Nodes {
                command: NodesCommand::JoinToken { ttl_minutes, .. },
            } => assert_eq!(ttl_minutes, 15),
            _ => panic!("expected nodes join-token"),
        }
        let cli = Cli::try_parse_from(["sf", "nodes", "list", "--json"]).expect("parses list");
        match cli.command {
            Command::Nodes {
                command: NodesCommand::List { json },
            } => assert!(json),
            _ => panic!("expected nodes list"),
        }
    }

    #[test]
    fn goals_commands_parse() {
        let goal = GoalId::new();
        let cli = Cli::try_parse_from([
            "sf",
            "goals",
            "create",
            "Billing",
            "--visibility",
            "shared",
            "--minion",
            "default",
            "--max-agents",
            "3",
            "--max-cost",
            "2.5",
            "--max-run-cost",
            "1.25",
        ])
        .expect("parses");
        match cli.command {
            Command::Goals {
                command:
                    GoalsCommand::Create {
                        name,
                        visibility,
                        minion,
                        max_agents,
                        max_cost,
                        max_run_cost,
                        ..
                    },
            } => {
                assert_eq!(name, "Billing");
                assert_eq!(visibility.as_str(), "shared");
                assert_eq!(minion.as_deref(), Some("default"));
                assert_eq!(max_agents, Some(3));
                assert_eq!(max_cost, Some(2_500_000));
                assert_eq!(max_run_cost, Some(1_250_000));
            }
            _ => panic!("expected goals create"),
        }
        let cli = Cli::try_parse_from([
            "sf",
            "goals",
            "update",
            &goal.to_string(),
            "--max-run-cost",
            "0.75",
        ])
        .expect("parses update");
        match cli.command {
            Command::Goals {
                command:
                    GoalsCommand::Update {
                        id, max_run_cost, ..
                    },
            } => {
                assert_eq!(id, goal);
                assert_eq!(max_run_cost, Some(750_000));
            }
            _ => panic!("expected goals update"),
        }
        let cli = Cli::try_parse_from([
            "sf",
            "goals",
            "tasks",
            "add",
            &goal.to_string(),
            "Write docs",
            "--depends-on",
            "1",
            "--depends-on",
            "2",
        ])
        .expect("parses");
        let Command::Goals {
            command:
                GoalsCommand::Tasks {
                    command:
                        GoalTasksCommand::Add {
                            title, depends_on, ..
                        },
                },
        } = cli.command
        else {
            panic!("expected goals tasks add");
        };
        assert_eq!(title, "Write docs");
        assert_eq!(depends_on, vec![1, 2]);
        let cli = Cli::try_parse_from([
            "sf",
            "goals",
            "tasks",
            "set",
            &goal.to_string(),
            "1",
            "--status",
            "in_progress",
            "--clear-depends-on",
            "--after",
            "2",
        ])
        .expect("parses");
        let Command::Goals {
            command:
                GoalsCommand::Tasks {
                    command:
                        GoalTasksCommand::Set {
                            number,
                            status,
                            clear_depends_on,
                            after,
                            ..
                        },
                },
        } = cli.command
        else {
            panic!("expected goals tasks set");
        };
        assert_eq!(number, 1);
        assert_eq!(status.expect("status").as_str(), "in_progress");
        assert!(clear_depends_on);
        assert_eq!(after, Some(2));
        let cli = Cli::try_parse_from([
            "sf",
            "goals",
            "agents",
            "start",
            &goal.to_string(),
            "--task",
            "1",
            "--placement",
            "shared",
        ])
        .expect("parses");
        match cli.command {
            Command::Goals {
                command: GoalsCommand::Agents { command },
            } => match command {
                GoalAgentsCommand::Start {
                    task, placement, ..
                } => {
                    assert_eq!(task, Some(1));
                    assert_eq!(placement.expect("placement").as_str(), "shared");
                }
            },
            _ => panic!("expected goals agents start"),
        }
        let cli = Cli::try_parse_from(["sf", "goals", "say", &goal.to_string(), "hi there"])
            .expect("parses");
        let Command::Goals {
            command: GoalsCommand::Say {
                goal: parsed, text, ..
            },
        } = cli.command
        else {
            panic!("expected goals say");
        };
        assert_eq!(parsed, goal);
        assert_eq!(text, "hi there");
        let cli = Cli::try_parse_from(["sf", "goals", "thread", &goal.to_string(), "--follow"])
            .expect("parses");
        let Command::Goals {
            command:
                GoalsCommand::Thread {
                    goal: parsed,
                    follow,
                    ..
                },
        } = cli.command
        else {
            panic!("expected goals thread");
        };
        assert_eq!(parsed, goal);
        assert!(follow);
    }

    #[test]
    fn computers_ls_and_cp_parse_targets() {
        let computer = ComputerId::new();
        let target = format!("{computer}:/workspace");
        let cli = Cli::try_parse_from(["sf", "computers", "ls", &target]).expect("parses ls");
        match cli.command {
            Command::Computers {
                command: ComputersCommand::Ls { target: parsed },
            } => assert_eq!(parsed, target),
            _ => panic!("expected computers ls"),
        }
        let cli = Cli::try_parse_from(["sf", "computers", "cp", "./local.txt", &target])
            .expect("parses cp");
        match cli.command {
            Command::Computers {
                command: ComputersCommand::Cp { src, dst },
            } => {
                assert_eq!(src, "./local.txt");
                assert_eq!(dst, target);
            }
            _ => panic!("expected computers cp"),
        }
    }
}

#[cfg(test)]
mod goal_prs_parse_tests {
    use super::*;

    #[test]
    fn goals_prs_parses_goal_and_json_flag() {
        let goal = GoalId::new();
        let cli = Cli::try_parse_from(["sf", "goals", "prs", &goal.to_string(), "--json"])
            .expect("parses");
        match cli.command {
            Command::Goals {
                command: GoalsCommand::Prs { goal: parsed, json },
            } => {
                assert_eq!(parsed, goal);
                assert!(json);
            }
            _ => panic!("expected goals prs"),
        }
    }
}
