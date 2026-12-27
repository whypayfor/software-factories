//! Postgres schema, migrations and implementations of the `sf-core` storage traits.

/// Postgres API key repository and resolution.
pub mod api_keys;
/// Append-only audit log repository.
pub mod audit;
/// Filesystem and S3-compatible implementations of the blob store.
pub mod blob_store;
/// Postgres computer repository.
pub mod computers;
/// Postgres implementation of the event bus.
pub mod event_bus;
/// Postgres implementation of the session event log.
pub mod event_store;
/// Postgres-backed GitHub App, installation and link state storage.
pub mod github;
/// Postgres-backed goal file names, objects, uploads and quotas.
pub mod goal_files;
/// Postgres-backed GitHub issues and comments created by goal agents.
pub mod goal_github_issues;
/// Postgres-backed goal schedules and their firing records.
pub mod goal_schedules;
/// Postgres-backed goals, members, tasks and goal agents.
pub mod goals;
/// Inbox queries and dismissal storage.
pub mod inbox;
/// Postgres-backed instance-wide settings.
pub mod instance_settings;
/// Postgres implementation of the job queue.
pub mod job_queue;
/// Postgres-backed login tokens and email/password sign-in.
pub mod login_tokens;
/// Postgres-backed personal and organisation memories.
pub mod memories;
/// Postgres-backed organisation memory digest settings and runs.
pub mod memory_digest;
/// Postgres-backed minions and their access and editor lists.
pub mod minions;
/// Organisation management repository.
pub mod org;
/// Argon2id password hashing and verification.
pub mod passwords;
/// Postgres-backed policy documents at instance and organisation scope.
pub mod policies;
/// Postgres connection pool, errors and migrations.
pub mod pool;
/// Postgres node pool lookup helpers.
pub mod pools;
/// Postgres model provider credentials and prices.
pub mod providers;
/// Postgres-backed pull requests tracked on goal boards.
pub mod pull_requests;
/// Postgres secrets repository with encrypted values and resolution.
pub mod secrets;
/// Postgres session repository.
pub mod sessions;
mod state_periods;
/// Postgres tenancy repository.
pub mod tenancy;
/// Test support for creating isolated databases and fixtures.
pub mod testing;
/// Postgres implementation of the usage ledger.
pub mod usage_ledger;

pub use api_keys::ApiKeys;
pub use audit::{
    ActivityEntity, AuditAction, AuditActor, AuditChainBreak, AuditContext, AuditCredential,
    AuditCursor, AuditEventRow, AuditFilter, AuditHead, AuditLog, AuditPage, AuditVerify,
    UnknownAuditAction, canonical_json, sha256_bytes, sha256_hex,
};
pub use blob_store::{FsBlobStore, S3BlobStore, S3BlobStoreConfig, S3BlobStoreError};
pub use computers::{ComputerRow, Computers, NewComputer, RestartDecision};
pub use event_bus::PgEventBus;
pub use event_store::PgEventStore;
pub use github::{
    GithubAccountKind, GithubApp, GithubAppCredentials, GithubInstallation, GithubLinkState,
    GithubLinkStatePurpose, GithubStateError, GithubStore, NewGithubApp, NewGithubInstallation,
};
pub use goal_files::{
    DEFAULT_DIR_MODE, DEFAULT_FILE_MODE, DEFAULT_QUOTA_BYTES, DEFAULT_QUOTA_ENTRIES,
    GoalFileAuthor, GoalFileEntry, GoalFileError, GoalFileGcStats, GoalFileKind, GoalFilePage,
    GoalFileStore, GoalFileUploadRecord, GoalFileUsage, MAX_GOAL_FILE_BYTES, MAX_LIST_LIMIT,
    NewGoalUpload, PRESIGN_TTL, StartedUpload, goal_file_object_key, goal_file_staging_key,
    validate_goal_file_path,
};
pub use goal_github_issues::{
    GoalGithubIssueKind, GoalGithubIssueRecord, GoalGithubIssueStore, NewGoalGithubIssue,
};
pub use goal_schedules::{
    DEFAULT_GOAL_RUN_PAGE, DueSchedule, GithubEventKind, GithubScheduleCursor, GithubScheduleEvent,
    GithubSchedulePoll, GithubTrigger, GoalRunId, GoalRunPage, GoalRunRecord, GoalRunStatus,
    GoalScheduleRecord, GoalScheduleRunRecord, GoalScheduleStore,
    GoalScheduleStore as ScheduleStore, MAX_GITHUB_FAILED_CHECKS, MAX_GITHUB_TITLE_CHARS,
    MAX_GOAL_RUN_PAGE, MAX_GOAL_SCHEDULES, MAX_RUN_REPORT_CHARS, MAX_RUN_SUMMARY_CHARS,
    MAX_SCHEDULE_PROMPT_CHARS, MAX_SCHEDULE_RUNS, MAX_SCHEDULE_TITLE_CHARS, NewGoalSchedule,
    OverLimitRun, ScheduleCreatedVia, ScheduleDisabledReason, ScheduleFireResult, ScheduleId,
    ScheduleOutcome, ScheduleTrigger, UpdateGoalSchedule, github_trigger_json,
    next_schedule_occurrence, validate_github_trigger, validate_schedule_cron,
};
pub use goals::{
    CurrentGoalRun, GoalAgentRecord, GoalCounts, GoalError, GoalId, GoalMemberRecord,
    GoalMessageKind, GoalMessageRecord, GoalPromptPart, GoalRecord, GoalRole, GoalStatus,
    GoalStore, GoalTaskId, GoalTaskRecord, GoalThreadSession, GoalVisibility, NewGoal, NewGoalTask,
    Placement, PostedGoalMessage, StartGoalAgent, StartedAgent, StartedOrchestrator,
    TaskAgentRecord, TaskCounts, TaskStatus, UpdateGoal, UpdateGoalTask, WakeupKind,
    truncate_wakeup_result,
};
pub use inbox::{InboxItem, InboxKind, InboxListing};
pub use instance_settings::InstanceSettingsStore;
pub use job_queue::PgJobQueue;
pub use login_tokens::{LoginOutcome, LoginSession, LoginTokens};
pub use memories::{
    MAX_MEMORY_LIST_LIMIT, MAX_MEMORY_TEXT_CHARS, MAX_ORG_MEMORIES, MAX_USER_MEMORIES,
    MemoryAuthor, MemoryError, MemoryKind, MemoryRecord, MemoryScope, MemoryStore,
    looks_like_secret, normalize_memory_text, validate_memory_text,
};
pub use memory_digest::{
    DIGEST_FAILURES_TO_DISABLE, DIGEST_INTERVAL_HOURS, DIGEST_TIMEOUT_MINUTES, DIGEST_WINDOW_DAYS,
    DigestGoal, DigestPullRequest, DigestRunStatus, DigestTask, DigestTrigger, MAX_DIGEST_ENTRIES,
    MAX_DIGEST_ENTRY_CHARS, MAX_DIGEST_GOALS, MAX_DIGEST_LINK_ENTRIES, MAX_DIGEST_PULL_REQUESTS,
    MAX_DIGEST_TASKS, MIN_DIGEST_ENTRIES, MemoryDigestError, MemoryDigestRun, MemoryDigestRunId,
    MemoryDigestStore, OrgDigestSettings, default_project_for_org, format_digest_link,
    render_digest_input,
};
pub use minions::{
    MinionAccessRecord, MinionComputer, MinionEditorRecord, MinionError, MinionId, MinionRecord,
    MinionResources, MinionStore, MinionSubject, NewMinion, UpdateMinion,
};
pub use org::{
    AcceptedInvite, AccessSource, Actor, ApiKeyRecord, ArchiveResult, BindingScope, BindingSubject,
    CreatedApiKey, CreatedInvite, EffectiveAccess, InviteId, InviteRecord, MemberRecord, OrgError,
    OrgStore, ProjectAccess, RoleBindingId, RoleBindingRecord, RoleChange, ServiceAccountRecord,
    TeamRecord, TeamRef,
};
pub use passwords::{MIN_PASSWORD_LEN, PasswordError, hash_password, verify_password};
pub use policies::{PolicyError, PolicyStore, ProtectedPathsSettings};
pub use pool::{Db, DbError};
pub use pools::{PersonalPool, find_pool, has_online_node_for_org, personal_pool};
pub use providers::{
    ModelPriceRow, ProviderKind, ProviderRow, Providers, ResolvedProvider, SecretKey,
};
pub use pull_requests::{
    GoalPullRequestRecord, GoalPullRequestStore, GoalTaskPullRequestRecord, NewGoalPullRequest,
    OpenedPullRequest, PolledPullRequestUpdate, PullRequestChecks, PullRequestId,
    PullRequestReview, PullRequestState, ReconciledPullRequest,
};
pub use secrets::{
    SecretMaterial, SecretOwner, SecretOwnerKind, SecretRow, SecretValidationError, Secrets,
    resolve_secret_materials, validate_secret, validate_secret_hosts, validate_secret_injection,
    validate_secret_name, validate_secret_value,
};
pub use sessions::{NewSession, SessionExtras, SessionManifest, SessionUsage, Sessions};
pub use tenancy::{Bootstrap, Org, Project, SetPasswordError, Tenancy, User};
pub use testing::{
    insert_test_node, insert_test_pool, insert_test_session, test_database_url, test_db,
};
pub use usage_ledger::PgUsageLedger;
