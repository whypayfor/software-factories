//! Opening, reconciling and polling pull requests on goal boards.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde_json::{Value, json};
use sf_core::{
    authz::Principal,
    ids::{GoalId, OrgId, PullRequestId, SessionId},
    policy::Decision,
    protected_paths::FileChange,
    store::{StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, AuditLog, GithubInstallation, GithubStore, GoalError,
    GoalPullRequestRecord, GoalPullRequestStore, GoalRecord, NewGoalPullRequest, OpenedPullRequest,
    PolicyStore, PolledPullRequestUpdate, PullRequestChecks, PullRequestReview, PullRequestState,
    ReconciledPullRequest,
};
use time::{Duration as TimeDuration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{
    client::{
        GithubClient, GithubError, GithubPullRequest, InstallationAccessToken, PolledPullRequest,
        PullRequestPollResponse, PullRequestRequestError,
    },
    jwt::sign_app_jwt,
};
use crate::{audit::record_now, http::AppState};

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const TOKEN_REFRESH_MARGIN: TimeDuration = TimeDuration::minutes(5);
const RECONCILE_INTERVAL: TimeDuration = TimeDuration::seconds(60);
/// How long a request may stay in `opening` before its outcome counts as unknown.
const STALE_OPENING_AFTER: TimeDuration = TimeDuration::seconds(120);
const RATE_LIMIT_BACKOFF: TimeDuration = TimeDuration::minutes(15);
const ERROR_BACKOFF_BASE: TimeDuration = TimeDuration::seconds(120);
const ERROR_BACKOFF_CAP: TimeDuration = TimeDuration::minutes(15);
const PROTECTED_LIST_LIMIT: usize = 20;
const CUTOFF_FILE_PATH: &str = "(file list cut off at 300 files)";

/// Input fields for opening a pull request.
#[derive(Debug, Clone)]
pub(crate) struct OpenPullRequestInput {
    /// Repository full name, `owner/name`.
    pub repository: String,
    /// Head branch.
    pub head: String,
    /// Base branch; the repository default when absent.
    pub base: Option<String>,
    /// Title.
    pub title: String,
    /// Body text, without the server's footer line.
    pub body: Option<String>,
    /// Whether to open it as a draft.
    pub draft: bool,
    /// Task number on the goal, when tied to one.
    pub task: Option<i32>,
}

/// How a successful open request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenPullRequestOutcome {
    /// The server opened a new pull request.
    Opened,
    /// A pull request for this head was already tracked or already existed.
    AlreadyTracked,
    /// GitHub did not answer clearly; the record is `unknown`.
    Unknown,
}

/// The record and outcome of an open request.
#[derive(Debug)]
pub(crate) struct OpenPullRequestResult {
    /// Stored pull request record.
    pub record: GoalPullRequestRecord,
    /// Outcome kind.
    pub outcome: OpenPullRequestOutcome,
}

/// Errors from opening a pull request.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenPullRequestError {
    /// The server refused before calling GitHub.
    #[error("{message}")]
    Refused {
        /// Machine reason code.
        reason: &'static str,
        /// Plain sentence for people and models.
        message: String,
    },
    /// GitHub definitively refused to create the pull request.
    #[error("{message}")]
    GithubRefused {
        /// GitHub's message.
        message: String,
        /// The stored failed record.
        record: Box<GoalPullRequestRecord>,
    },
    /// The request was invalid.
    #[error("{0}")]
    BadRequest(String),
    /// The server could not reach GitHub or read its App credentials.
    #[error("{0}")]
    Github(String),
    /// The protected files comparison could not be completed.
    #[error("{0}")]
    ProtectedPaths(String),
    /// A goal operation conflicted with current state.
    #[error("{0}")]
    Conflict(String),
    /// Storage failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<GoalError> for OpenPullRequestError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::Conflict("not found".to_owned()),
            GoalError::Conflict(message) => Self::Conflict(message),
            GoalError::BadRequest(message) => Self::BadRequest(message),
            GoalError::Store(error) => Self::Store(error),
        }
    }
}

impl From<StoreError> for OpenPullRequestError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Errors from polling or refreshing pull requests.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PullRequestSyncError {
    /// The pull request or goal does not exist.
    #[error("not found")]
    NotFound,
    /// The request conflicts with current state or GitHub availability.
    #[error("{0}")]
    Conflict(String),
    /// GitHub could not be reached or answered unexpectedly.
    #[error("{0}")]
    Github(String),
    /// Storage failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<GoalError> for PullRequestSyncError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::NotFound,
            GoalError::Conflict(message) => Self::Conflict(message),
            GoalError::BadRequest(message) => Self::Conflict(message),
            GoalError::Store(error) => Self::Store(error),
        }
    }
}

impl From<StoreError> for PullRequestSyncError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

fn refusal_message(reason: &str) -> String {
    match reason {
        "no_installation" => "the organisation has no linked GitHub installation".to_owned(),
        "installation_suspended" => "the GitHub installation is suspended".to_owned(),
        "repository_not_covered" => {
            "the GitHub installation does not cover this repository".to_owned()
        }
        "head_equals_base" => "the head branch is the base branch".to_owned(),
        "head_branch_missing" => "the head branch does not exist on GitHub".to_owned(),
        _ => reason.replace('_', " "),
    }
}

fn validate_repository(raw: &str) -> Result<(String, String), OpenPullRequestError> {
    let trimmed = raw.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(OpenPullRequestError::BadRequest(
            "repository must be owner/name".to_owned(),
        ));
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(name) || name.contains('/') {
        return Err(OpenPullRequestError::BadRequest(
            "repository must be owner/name".to_owned(),
        ));
    }
    Ok((owner.to_owned(), name.to_owned()))
}

fn sanitize_one_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn footer_line(goal_name: &str, task: Option<(i32, &str)>) -> String {
    let goal = sanitize_one_line(goal_name);
    match task {
        Some((number, title)) => format!(
            "Opened by Software Factories for goal \"{goal}\", task T-{number} \"{}\".",
            sanitize_one_line(title)
        ),
        None => format!("Opened by Software Factories for goal \"{goal}\", no task."),
    }
}

fn final_body(body: Option<&str>, notice: Option<&str>, footer: &str) -> String {
    let mut parts = Vec::new();
    if let Some(body) = body.filter(|body| !body.is_empty()) {
        parts.push(body.to_owned());
    }
    if let Some(notice) = notice {
        parts.push(notice.to_owned());
    }
    parts.push(footer.to_owned());
    parts.join("\n\n")
}

fn decision_name(decision: Decision) -> &'static str {
    match decision {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
        Decision::Deny => "deny",
    }
}

fn cutoff_change() -> FileChange {
    FileChange {
        path: CUTOFF_FILE_PATH.to_owned(),
        previous_path: None,
        removed: false,
        additions: 0,
        deletions: 0,
    }
}

/// Shows a path as inline code, where GitHub renders no markdown and notifies nobody.
fn code_span(path: &str) -> String {
    let mut shown = String::new();
    for ch in path.chars() {
        if ch.is_control() || (ch.is_whitespace() && ch != ' ') {
            shown.push_str(&format!("\\u{{{:x}}}", u32::from(ch)));
        } else {
            shown.push(ch);
        }
    }
    let mut fence = "`".to_owned();
    while shown.contains(&fence) {
        fence.push('`');
    }
    if fence.len() > 1 {
        format!("{fence} {shown} {fence}")
    } else {
        format!("{fence}{shown}{fence}")
    }
}

fn describe_file(file: &FileChange) -> String {
    if file.path == CUTOFF_FILE_PATH {
        return "the file list was cut off at 300 files; more files changed and were not checked"
            .to_owned();
    }
    let mut label = String::new();
    if let Some(previous) = &file.previous_path {
        label.push_str(&code_span(previous));
        label.push_str(" -> ");
    }
    label.push_str(&code_span(&file.path));
    if file.removed {
        label.push_str(" (removed)");
    }
    label.push_str(&format!(" (+{}, -{})", file.additions, file.deletions));
    label
}

fn protected_file_lines(files: &[FileChange]) -> String {
    let mut lines: Vec<String> = files
        .iter()
        .take(PROTECTED_LIST_LIMIT)
        .map(|file| format!("- {}", describe_file(file)))
        .collect();
    if files.len() > PROTECTED_LIST_LIMIT {
        lines.push(format!(
            "- and {} more files",
            files.len() - PROTECTED_LIST_LIMIT
        ));
    }
    lines.join("\n")
}

/// Formats a one-line summary of protected files with line counts.
#[must_use]
pub(crate) fn protected_file_summary(files: &[FileChange]) -> String {
    let mut parts: Vec<String> = files
        .iter()
        .take(PROTECTED_LIST_LIMIT)
        .map(describe_file)
        .collect();
    if files.len() > PROTECTED_LIST_LIMIT {
        parts.push(format!(
            "and {} more files",
            files.len() - PROTECTED_LIST_LIMIT
        ));
    }
    parts.join(", ")
}

fn protected_notice(files: &[FileChange]) -> String {
    format!(
        "**Protected files changed.** This pull request is a draft and needs a person's review:\n{}",
        protected_file_lines(files)
    )
}

fn protected_comment(files: &[FileChange]) -> String {
    format!(
        "**Protected files changed.** This pull request changes protected files and needs a person's review:\n{}",
        protected_file_lines(files)
    )
}

fn protected_wakeup_line(prefix: &str, files: &[FileChange]) -> String {
    format!(
        "{prefix}: changes protected files: {}",
        protected_file_summary(files)
    )
}

#[allow(clippy::too_many_arguments)]
async fn audit_protected_hit(
    audit: &AuditLog,
    org: OrgId,
    goal_id: GoalId,
    actor: AuditActor,
    context: &AuditContext,
    repository: &str,
    head: &str,
    base: &str,
    head_sha: &str,
    on_match: Decision,
    outcome: &str,
    task: Option<i32>,
    files: &[FileChange],
) -> Result<(), OpenPullRequestError> {
    record_now(
        audit,
        Some(org),
        actor,
        AuditAction::PullRequestProtectedPathsHit,
        &goal_id.to_string(),
        json!({
            "repository": repository,
            "head": head,
            "base": base,
            "head_sha": head_sha,
            "on_match": decision_name(on_match),
            "outcome": outcome,
            "task": task,
            "files": files,
        }),
        context,
    )
    .await
    .map(|_| ())
    .map_err(OpenPullRequestError::Store)
}

#[allow(clippy::too_many_arguments)]
async fn audit_protected_refusal(
    audit: &AuditLog,
    org: OrgId,
    goal_id: GoalId,
    actor: AuditActor,
    context: &AuditContext,
    repository: &str,
    head: &str,
    head_sha: &str,
    task: Option<i32>,
    files: &[FileChange],
) -> Result<(), OpenPullRequestError> {
    record_now(
        audit,
        Some(org),
        actor,
        AuditAction::PullRequestOpenRefused,
        &goal_id.to_string(),
        json!({
            "reason": "protected_paths",
            "repository": repository,
            "head": head,
            "head_sha": head_sha,
            "task": task,
            "files": files,
        }),
        context,
    )
    .await
    .map(|_| ())
    .map_err(OpenPullRequestError::Store)
}

#[allow(clippy::too_many_arguments)]
async fn audit_refusal(
    audit: &AuditLog,
    org: OrgId,
    goal_id: GoalId,
    actor: AuditActor,
    context: &AuditContext,
    reason: &'static str,
    repository: &str,
    head: &str,
    task: Option<i32>,
) -> Result<(), OpenPullRequestError> {
    record_now(
        audit,
        Some(org),
        actor,
        AuditAction::PullRequestOpenRefused,
        &goal_id.to_string(),
        json!({
            "reason": reason,
            "repository": repository,
            "head": head,
            "task": task,
        }),
        context,
    )
    .await
    .map(|_| ())
    .map_err(OpenPullRequestError::Store)
}

async fn record_token_issued(
    audit: &AuditLog,
    org: OrgId,
    installation_id: i64,
    permissions: Value,
    repository: Option<&str>,
    expires_at: OffsetDateTime,
) -> StoreResult<()> {
    let expires = expires_at
        .format(&Rfc3339)
        .unwrap_or_else(|_| expires_at.to_string());
    let mut detail = json!({
        "installation_id": installation_id,
        "permissions": permissions,
        "expires_at": expires,
    });
    if let Some(repository) = repository {
        detail["repositories"] = json!([repository]);
    }
    record_now(
        audit,
        Some(org),
        AuditActor::System,
        AuditAction::GithubTokenIssued,
        &installation_id.to_string(),
        detail,
        &AuditContext::default(),
    )
    .await
    .map(|_| ())
}

fn pull_request_state(pr: &GithubPullRequest) -> PullRequestState {
    if pr.merged {
        PullRequestState::Merged
    } else if pr.state.eq_ignore_ascii_case("closed") {
        PullRequestState::Closed
    } else {
        PullRequestState::Open
    }
}

fn opened_from_github(pr: &GithubPullRequest, synced_at: OffsetDateTime) -> OpenedPullRequest {
    OpenedPullRequest {
        number: pr.number,
        node_id: pr.node_id.clone(),
        head_sha: pr.head_sha.clone(),
        url: pr.url.clone(),
        title: pr.title.clone(),
        state: pull_request_state(pr),
        draft: pr.draft,
        review: PullRequestReview::None,
        checks: PullRequestChecks::None,
        synced_at,
    }
}

/// Opens a pull request for a goal, applying idempotence and decision 35.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_pull_request(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    input: OpenPullRequestInput,
    principal: Principal,
    session_id: Option<SessionId>,
    actor: AuditActor,
    context: &AuditContext,
    allow_deny: bool,
) -> Result<OpenPullRequestResult, OpenPullRequestError> {
    let (owner, repo_name) = validate_repository(&input.repository)?;
    let head = input.head.trim().to_owned();
    if head.is_empty() {
        return Err(OpenPullRequestError::BadRequest(
            "head is required".to_owned(),
        ));
    }
    let title = input.title.trim().to_owned();
    if title.is_empty() {
        return Err(OpenPullRequestError::BadRequest(
            "title is required".to_owned(),
        ));
    }
    let base_input = match input.base.as_deref().map(str::trim) {
        Some("") => {
            return Err(OpenPullRequestError::BadRequest(
                "base must not be empty".to_owned(),
            ));
        }
        Some(base) => Some(base.to_owned()),
        None => None,
    };
    let requested_repository = format!("{owner}/{repo_name}");
    let prs = GoalPullRequestStore::new(state.db.clone());
    let task = match input.task {
        Some(number) => {
            let tasks = state.goal_store().list_tasks(org, goal.id).await?;
            let task = tasks
                .into_iter()
                .find(|task| task.number == number)
                .ok_or_else(|| {
                    OpenPullRequestError::BadRequest(format!("task T-{number} was not found"))
                })?;
            Some((task.id, task.number, task.title))
        }
        None => None,
    };
    if let Some(existing) = prs
        .find_active_by_head(goal.id, &requested_repository, &head)
        .await?
    {
        let outcome = if existing.state == PullRequestState::Unknown {
            OpenPullRequestOutcome::Unknown
        } else {
            OpenPullRequestOutcome::AlreadyTracked
        };
        return Ok(OpenPullRequestResult {
            record: existing,
            outcome,
        });
    }
    let github = state.github_store();
    let Some(installation) = github.installation_for_org(org).await? else {
        audit_refusal(
            &state.audit,
            org,
            goal.id,
            actor,
            context,
            "no_installation",
            &requested_repository,
            &head,
            task.as_ref().map(|task| task.1),
        )
        .await?;
        return Err(OpenPullRequestError::Refused {
            reason: "no_installation",
            message: refusal_message("no_installation"),
        });
    };
    if installation.suspended_at.is_some() {
        audit_refusal(
            &state.audit,
            org,
            goal.id,
            actor,
            context,
            "installation_suspended",
            &requested_repository,
            &head,
            task.as_ref().map(|task| task.1),
        )
        .await?;
        return Err(OpenPullRequestError::Refused {
            reason: "installation_suspended",
            message: refusal_message("installation_suspended"),
        });
    }
    let Some(credentials) = github.credentials().await? else {
        return Err(OpenPullRequestError::Github(
            "the github app is not configured".to_owned(),
        ));
    };
    let now = OffsetDateTime::now_utc();
    let client = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)
        .map_err(|error| OpenPullRequestError::Github(error.to_string()))?;
    let app_jwt = sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)
        .map_err(|error| OpenPullRequestError::Github(error.to_string()))?;
    let read_token = client
        .create_read_installation_token(&app_jwt, installation.installation_id)
        .await
        .map_err(|error| OpenPullRequestError::Github(error.to_string()))?;
    record_token_issued(
        &state.audit,
        org,
        installation.installation_id,
        json!({
            "contents": "read",
            "pull_requests": "read",
            "checks": "read",
            "statuses": "read",
        }),
        None,
        read_token.expires_at,
    )
    .await?;
    let repository = match client
        .get_repository(&read_token.token, &owner, &repo_name)
        .await
    {
        Ok(repository) => repository,
        Err(GithubError::Status(404)) => {
            audit_refusal(
                &state.audit,
                org,
                goal.id,
                actor,
                context,
                "repository_not_covered",
                &requested_repository,
                &head,
                task.as_ref().map(|task| task.1),
            )
            .await?;
            return Err(OpenPullRequestError::Refused {
                reason: "repository_not_covered",
                message: refusal_message("repository_not_covered"),
            });
        }
        Err(error) => {
            return Err(OpenPullRequestError::Github(error.to_string()));
        }
    };
    let (repo_owner, repo_path) = repository.full_name.split_once('/').ok_or_else(|| {
        OpenPullRequestError::Github("github returned an invalid repository".to_owned())
    })?;
    let repo_owner = repo_owner.to_owned();
    let repo_path = repo_path.to_owned();
    let base = base_input.unwrap_or_else(|| repository.default_branch.clone());
    let head_sha = match client
        .branch_head(&read_token.token, &repo_owner, &repo_path, &head)
        .await
    {
        Ok(Some(sha)) => sha,
        Ok(None) => {
            audit_refusal(
                &state.audit,
                org,
                goal.id,
                actor,
                context,
                "head_branch_missing",
                &repository.full_name,
                &head,
                task.as_ref().map(|task| task.1),
            )
            .await?;
            return Err(OpenPullRequestError::Refused {
                reason: "head_branch_missing",
                message: refusal_message("head_branch_missing"),
            });
        }
        Err(error) => return Err(OpenPullRequestError::Github(error.to_string())),
    };
    if head == base {
        audit_refusal(
            &state.audit,
            org,
            goal.id,
            actor,
            context,
            "head_equals_base",
            &repository.full_name,
            &head,
            task.as_ref().map(|task| task.1),
        )
        .await?;
        return Err(OpenPullRequestError::Refused {
            reason: "head_equals_base",
            message: refusal_message("head_equals_base"),
        });
    }
    if let Some(existing) = prs
        .find_active_by_head(goal.id, &repository.full_name, &head)
        .await?
    {
        let outcome = if existing.state == PullRequestState::Unknown {
            OpenPullRequestOutcome::Unknown
        } else {
            OpenPullRequestOutcome::AlreadyTracked
        };
        return Ok(OpenPullRequestResult {
            record: existing,
            outcome,
        });
    }
    let protected = PolicyStore::new(state.db.clone())
        .protected_paths_for_org(org)
        .await?;
    let mut protected_files = Vec::new();
    let mut protected_checked_sha = None;
    let mut effective_draft = input.draft;
    let mut notice = None;
    if protected.on_match != Decision::Allow {
        let compare_token = client
            .create_compare_token(
                &app_jwt,
                installation.installation_id,
                &repository.full_name,
            )
            .await
            .map_err(|error| {
                OpenPullRequestError::ProtectedPaths(format!(
                    "could not check protected files on github: {error}"
                ))
            })?;
        record_token_issued(
            &state.audit,
            org,
            installation.installation_id,
            json!({"contents": "read"}),
            Some(&repository.full_name),
            compare_token.expires_at,
        )
        .await?;
        let compared = client
            .compare_commits(&compare_token.token, &repo_owner, &repo_path, &base, &head)
            .await
            .map_err(|error| {
                OpenPullRequestError::ProtectedPaths(format!(
                    "could not check protected files on github: {error}"
                ))
            })?;
        protected_files = protected
            .hits(&compared.files)
            .into_iter()
            .cloned()
            .collect();
        if compared.truncated {
            protected_files.push(cutoff_change());
        }
        protected_checked_sha = Some(head_sha.clone());
        if !protected_files.is_empty() {
            let refuse = protected.on_match == Decision::Deny && allow_deny;
            let outcome = if refuse { "denied" } else { "draft" };
            audit_protected_hit(
                &state.audit,
                org,
                goal.id,
                actor,
                context,
                &repository.full_name,
                &head,
                &base,
                &head_sha,
                protected.on_match,
                outcome,
                task.as_ref().map(|task| task.1),
                &protected_files,
            )
            .await?;
            if refuse {
                audit_protected_refusal(
                    &state.audit,
                    org,
                    goal.id,
                    actor,
                    context,
                    &repository.full_name,
                    &head,
                    &head_sha,
                    task.as_ref().map(|task| task.1),
                    &protected_files,
                )
                .await?;
                return Err(OpenPullRequestError::Refused {
                    reason: "protected_paths",
                    message: format!(
                        "the pull request changes protected files: {}",
                        protected_file_summary(&protected_files)
                    ),
                });
            }
            effective_draft = true;
            notice = Some(protected_notice(&protected_files));
        }
    }
    let footer = footer_line(
        &goal.name,
        task.as_ref().map(|task| (task.1, task.2.as_str())),
    );
    let body = final_body(input.body.as_deref(), notice.as_deref(), &footer);
    let request_document = json!({
        "repository": repository.full_name,
        "head": head,
        "base": base,
        "title": title,
        "body": body,
        "draft": effective_draft,
    });
    let request_id = Uuid::now_v7().to_string();
    let opening = prs
        .insert_opening(NewGoalPullRequest {
            goal_id: goal.id,
            task_id: task.as_ref().map(|task| task.0),
            session_id,
            installation_id: installation.installation_id,
            repo_id: repository.id,
            repository: repository.full_name.clone(),
            head_ref: head.clone(),
            base_ref: base.clone(),
            title: title.clone(),
            draft: effective_draft,
            protected_files,
            protected_checked_sha,
            opened_by: principal,
            request_id,
            request: request_document,
            created_at: now,
        })
        .await;
    let opening = match opening {
        Ok(record) => record,
        Err(GoalError::Conflict(_)) => {
            if let Some(existing) = prs
                .find_active_by_head(goal.id, &repository.full_name, &head)
                .await?
            {
                let outcome = if existing.state == PullRequestState::Unknown {
                    OpenPullRequestOutcome::Unknown
                } else {
                    OpenPullRequestOutcome::AlreadyTracked
                };
                return Ok(OpenPullRequestResult {
                    record: existing,
                    outcome,
                });
            }
            return Err(OpenPullRequestError::Conflict(
                "could not record the pull request".to_owned(),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let pr_token = match client
        .create_pull_request_token(
            &app_jwt,
            installation.installation_id,
            &repository.full_name,
        )
        .await
    {
        Ok(token) => token,
        Err(error) => {
            let message = error.to_string();
            let record = prs
                .mark_github_refused(org, opening.id, &message, actor, context)
                .await?;
            return Err(OpenPullRequestError::GithubRefused {
                message,
                record: Box::new(record),
            });
        }
    };
    record_token_issued(
        &state.audit,
        org,
        installation.installation_id,
        json!({"pull_requests": "write"}),
        Some(&repository.full_name),
        pr_token.expires_at,
    )
    .await?;
    match client
        .create_pull_request(
            &pr_token.token,
            &repo_owner,
            &repo_path,
            &head,
            &base,
            &title,
            &body,
            effective_draft,
        )
        .await
    {
        Ok(pull) => {
            let opened = opened_from_github(&pull, OffsetDateTime::now_utc());
            let record = prs
                .mark_opened(org, opening.id, opened, false, actor, context)
                .await?;
            Ok(OpenPullRequestResult {
                record,
                outcome: OpenPullRequestOutcome::Opened,
            })
        }
        Err(PullRequestRequestError::AlreadyExists) => {
            match client
                .find_pull_request_by_head(&pr_token.token, &repo_owner, &repo_path, &head, false)
                .await
            {
                Ok(Some(pull)) => {
                    let opened = opened_from_github(&pull, OffsetDateTime::now_utc());
                    let record = prs
                        .mark_opened(org, opening.id, opened, true, actor, context)
                        .await?;
                    Ok(OpenPullRequestResult {
                        record,
                        outcome: OpenPullRequestOutcome::AlreadyTracked,
                    })
                }
                Ok(None) => {
                    let message =
                        "github reported an existing pull request but it could not be found"
                            .to_owned();
                    let record = prs
                        .mark_github_refused(org, opening.id, &message, actor, context)
                        .await?;
                    Err(OpenPullRequestError::GithubRefused {
                        message,
                        record: Box::new(record),
                    })
                }
                Err(error) => {
                    let message = format!("could not fetch the existing pull request: {error}");
                    let record = prs
                        .mark_github_refused(org, opening.id, &message, actor, context)
                        .await?;
                    Err(OpenPullRequestError::GithubRefused {
                        message,
                        record: Box::new(record),
                    })
                }
            }
        }
        Err(PullRequestRequestError::Refused { message, .. }) => {
            let record = prs
                .mark_github_refused(org, opening.id, &message, actor, context)
                .await?;
            Err(OpenPullRequestError::GithubRefused {
                message,
                record: Box::new(record),
            })
        }
        Err(PullRequestRequestError::Unknown(detail)) => {
            let record = prs
                .mark_unknown(org, opening.id, &detail, actor, context)
                .await?;
            Ok(OpenPullRequestResult {
                record,
                outcome: OpenPullRequestOutcome::Unknown,
            })
        }
        Err(PullRequestRequestError::Invalid(message)) => {
            let record = prs
                .mark_github_refused(org, opening.id, message, actor, context)
                .await?;
            Err(OpenPullRequestError::GithubRefused {
                message: message.to_owned(),
                record: Box::new(record),
            })
        }
    }
}

/// Formats the plain sentence a model or person sees for an unknown record.
#[must_use]
pub(crate) fn unknown_outcome_sentence(record: &GoalPullRequestRecord) -> String {
    format!(
        "The outcome of opening a pull request for {} from {} is unknown; the server will check GitHub before it can be attempted again.",
        record.repository, record.head_ref
    )
}

#[derive(Clone, Default)]
struct InstallationBackoff {
    failures: u32,
    next_poll_at: Option<OffsetDateTime>,
}

#[derive(Default)]
struct PollerState {
    backoff: HashMap<i64, InstallationBackoff>,
}

/// Polls GitHub for tracked pull requests and reconciles unknown outcomes.
pub(crate) struct PullRequestPoller {
    github: GithubStore,
    prs: GoalPullRequestStore,
    policies: PolicyStore,
    audit: AuditLog,
    clock: Mutex<Option<OffsetDateTime>>,
    state: Mutex<PollerState>,
    tokens: Mutex<HashMap<i64, InstallationAccessToken>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PullRequestPoller {
    /// Creates a poller from its GitHub, pull-request and audit handles.
    #[must_use]
    pub(crate) fn new(github: GithubStore, prs: GoalPullRequestStore, audit: AuditLog) -> Self {
        let policies = PolicyStore::new(prs.database());
        Self {
            github,
            prs,
            policies,
            audit,
            clock: Mutex::new(None),
            state: Mutex::new(PollerState::default()),
            tokens: Mutex::new(HashMap::new()),
        }
    }

    /// Freezes the poller's clock for tests.
    #[cfg(test)]
    pub(crate) fn set_time(&self, now: OffsetDateTime) {
        *lock(&self.clock) = Some(now);
    }

    fn now(&self) -> OffsetDateTime {
        match *lock(&self.clock) {
            Some(now) => now,
            None => OffsetDateTime::now_utc(),
        }
    }

    fn is_due(&self, installation_id: i64, now: OffsetDateTime) -> bool {
        lock(&self.state)
            .backoff
            .get(&installation_id)
            .and_then(|entry| entry.next_poll_at)
            .is_none_or(|next| now >= next)
    }

    fn schedule_success(
        &self,
        installation_id: i64,
        now: OffsetDateTime,
        rate: Option<&PullRequestPollResponse>,
    ) {
        let mut next = now + TimeDuration::seconds(60);
        if let Some(response) = rate
            && let (Some(remaining), Some(limit)) = (response.rate_remaining, response.rate_limit)
            && limit > 0
            && i128::from(remaining) * 10 < i128::from(limit)
        {
            next = response
                .rate_reset
                .filter(|reset| *reset > now)
                .unwrap_or(now + RATE_LIMIT_BACKOFF);
            info!(
                installation_id,
                remaining,
                limit,
                next_poll_at = %next,
                "backing off github pull request polling for rate limit"
            );
        }
        let mut state = lock(&self.state);
        state.backoff.insert(
            installation_id,
            InstallationBackoff {
                failures: 0,
                next_poll_at: Some(next),
            },
        );
    }

    fn schedule_error(&self, installation_id: i64, now: OffsetDateTime) {
        let mut state = lock(&self.state);
        let entry = state.backoff.entry(installation_id).or_default();
        entry.failures = entry.failures.saturating_add(1);
        let shift = entry.failures.saturating_sub(1).min(4);
        let seconds = ERROR_BACKOFF_BASE
            .whole_seconds()
            .saturating_mul(1_i64 << shift)
            .min(ERROR_BACKOFF_CAP.whole_seconds());
        entry.next_poll_at = Some(now + TimeDuration::seconds(seconds));
        lock(&self.tokens).remove(&installation_id);
    }

    async fn installation_token(
        &self,
        client: &GithubClient,
        app_jwt: &str,
        installation: &GithubInstallation,
        now: OffsetDateTime,
    ) -> Result<InstallationAccessToken, PullRequestSyncError> {
        if let Some(cached) = lock(&self.tokens)
            .get(&installation.installation_id)
            .cloned()
            && cached.expires_at - now > TOKEN_REFRESH_MARGIN
        {
            return Ok(cached);
        }
        let minted = client
            .create_read_installation_token(app_jwt, installation.installation_id)
            .await
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        record_token_issued(
            &self.audit,
            installation.org_id,
            installation.installation_id,
            json!({
                "contents": "read",
                "pull_requests": "read",
                "checks": "read",
                "statuses": "read",
            }),
            None,
            minted.expires_at,
        )
        .await
        .map_err(PullRequestSyncError::from)?;
        lock(&self.tokens).insert(installation.installation_id, minted.clone());
        Ok(minted)
    }

    /// Polls every installation once and returns how many records changed.
    pub(crate) async fn poll_once(&self) -> Result<usize, PullRequestSyncError> {
        let now = self.now();
        self.prs
            .mark_stale_opening_unknown(now - STALE_OPENING_AFTER)
            .await?;
        let installations = self.github.list_installations().await?;
        let mut changed = 0;
        for installation in installations {
            let installation_id = installation.installation_id;
            if installation.suspended_at.is_some() {
                lock(&self.tokens).remove(&installation_id);
                continue;
            }
            if !self.is_due(installation_id, now) {
                continue;
            }
            let records = self
                .prs
                .list_pollable_for_installation(installation_id)
                .await?;
            if records.is_empty() {
                self.schedule_success(installation_id, now, None);
                continue;
            }
            let open_node_ids: Vec<String> = records
                .iter()
                .filter(|record| record.state == PullRequestState::Open)
                .filter_map(|record| record.node_id.clone())
                .collect();
            let due_unknown: Vec<GoalPullRequestRecord> = records
                .into_iter()
                .filter(|record| {
                    record.state == PullRequestState::Unknown
                        && record.reconcile_attempts < 2
                        && record.reconcile_checked_at.is_none_or(|checked| {
                            record.reconcile_attempts == 0 || now >= checked + RECONCILE_INTERVAL
                        })
                })
                .collect();
            if open_node_ids.is_empty() && due_unknown.is_empty() {
                self.schedule_success(installation_id, now, None);
                continue;
            }
            let Some(credentials) = self.github.credentials().await? else {
                warn!(
                    installation_id,
                    "github app credentials are missing; skipping pull request poll"
                );
                self.schedule_error(installation_id, now);
                continue;
            };
            let Ok(client) = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)
            else {
                warn!(
                    installation_id,
                    "github app urls are invalid; skipping poll"
                );
                self.schedule_error(installation_id, now);
                continue;
            };
            let Ok(app_jwt) =
                sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)
            else {
                warn!(
                    installation_id,
                    "github app private key could not sign; skipping poll"
                );
                self.schedule_error(installation_id, now);
                continue;
            };
            let token = match self
                .installation_token(&client, &app_jwt, &installation, now)
                .await
            {
                Ok(token) => token,
                Err(error) => {
                    warn!(
                        installation_id,
                        error = %error,
                        "failed to mint github read token for polling"
                    );
                    self.schedule_error(installation_id, now);
                    continue;
                }
            };
            let mut had_error = false;
            for record in due_unknown {
                match self
                    .reconcile_unknown(&client, &token, installation.org_id, record, now)
                    .await
                {
                    Ok(()) => changed += 1,
                    Err(PullRequestSyncError::Github(message)) => {
                        warn!(
                            installation_id,
                            error = %message,
                            "failed to reconcile unknown pull request outcome"
                        );
                        had_error = true;
                    }
                    Err(error) => return Err(error),
                }
            }
            let mut rate = None;
            if !open_node_ids.is_empty() {
                match client
                    .query_pull_requests(&token.token, &open_node_ids)
                    .await
                {
                    Ok(response) => {
                        let by_id: HashMap<&str, &PolledPullRequest> = response
                            .nodes
                            .iter()
                            .map(|node| (node.node_id.as_str(), node))
                            .collect();
                        let open_records: Vec<GoalPullRequestRecord> = self
                            .prs
                            .list_pollable_for_installation(installation_id)
                            .await?
                            .into_iter()
                            .filter(|record| record.state == PullRequestState::Open)
                            .collect();
                        for record in open_records {
                            let Some(node_id) = record.node_id.as_deref() else {
                                continue;
                            };
                            if let Some(node) = by_id.get(node_id) {
                                let updated = self
                                    .apply_polled(installation.org_id, record.id, node, now)
                                    .await?;
                                changed += 1;
                                if let Err(error) = self
                                    .check_protected_push(&client, &app_jwt, &installation, updated)
                                    .await
                                {
                                    warn!(
                                        installation_id,
                                        error = %error,
                                        "failed to check protected files after pull request push"
                                    );
                                }
                            }
                        }
                        rate = Some(response);
                    }
                    Err(error) => {
                        warn!(
                            installation_id,
                            error = %error,
                            "github pull request poll query failed"
                        );
                        had_error = true;
                    }
                }
            }
            if had_error {
                self.schedule_error(installation_id, now);
            } else {
                self.schedule_success(installation_id, now, rate.as_ref());
            }
        }
        Ok(changed)
    }

    async fn reconcile_unknown(
        &self,
        client: &GithubClient,
        token: &InstallationAccessToken,
        org: OrgId,
        record: GoalPullRequestRecord,
        now: OffsetDateTime,
    ) -> Result<(), PullRequestSyncError> {
        let Some((owner, repo)) = record.repository.split_once('/') else {
            return Err(PullRequestSyncError::Github(
                "pull request repository is invalid".to_owned(),
            ));
        };
        let found = client
            .find_pull_request_by_head(&token.token, owner, repo, &record.head_ref, true)
            .await
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        match found {
            Some(pull) => {
                self.prs
                    .mark_reconciled_open(
                        org,
                        record.id,
                        ReconciledPullRequest {
                            number: pull.number,
                            node_id: pull.node_id,
                            head_sha: pull.head_sha,
                            url: pull.url,
                            title: pull.title,
                            draft: pull.draft,
                            synced_at: now,
                        },
                    )
                    .await?;
            }
            None => {
                if record.reconcile_attempts == 0 {
                    self.prs.record_reconcile_attempt(record.id, now).await?;
                } else {
                    self.prs.mark_reconcile_failed(org, record.id, now).await?;
                }
            }
        }
        Ok(())
    }

    async fn apply_polled(
        &self,
        org: OrgId,
        id: PullRequestId,
        node: &PolledPullRequest,
        now: OffsetDateTime,
    ) -> Result<GoalPullRequestRecord, PullRequestSyncError> {
        let new_state = if node.merged {
            PullRequestState::Merged
        } else if node.state.eq_ignore_ascii_case("closed") {
            PullRequestState::Closed
        } else {
            PullRequestState::Open
        };
        let new_review = match node
            .review_decision
            .as_deref()
            .map(str::to_ascii_uppercase)
            .as_deref()
        {
            Some("APPROVED") => PullRequestReview::Approved,
            Some("CHANGES_REQUESTED") => PullRequestReview::ChangesRequested,
            Some("REVIEW_REQUIRED") => PullRequestReview::ReviewRequired,
            _ => PullRequestReview::None,
        };
        let new_checks = match node
            .checks_state
            .as_deref()
            .map(str::to_ascii_uppercase)
            .as_deref()
        {
            Some("SUCCESS") => PullRequestChecks::Success,
            Some("FAILURE" | "ERROR") => PullRequestChecks::Failure,
            Some("PENDING" | "EXPECTED") => PullRequestChecks::Pending,
            _ => PullRequestChecks::None,
        };
        let record = self
            .prs
            .apply_poll_update(
                org,
                id,
                PolledPullRequestUpdate {
                    state: new_state,
                    draft: node.draft,
                    review: new_review,
                    checks: new_checks,
                    head_sha: node.head_sha.clone(),
                    title: None,
                    url: Some(node.url.clone()),
                    synced_at: now,
                },
                |current| {
                    let prefix = match current.task_number {
                        Some(task) => format!(
                            "T-{task}'s pull request {}#{}",
                            current.repository,
                            current.number.unwrap_or_default()
                        ),
                        None => format!(
                            "pull request {}#{}",
                            current.repository,
                            current.number.unwrap_or_default()
                        ),
                    };
                    let mut wakeups = Vec::new();
                    if new_state == PullRequestState::Merged
                        && current.state != PullRequestState::Merged
                    {
                        wakeups.push(format!("{prefix}: merged"));
                    } else if new_state == PullRequestState::Closed
                        && current.state != PullRequestState::Closed
                    {
                        wakeups.push(format!("{prefix}: closed"));
                    }
                    if new_checks == PullRequestChecks::Failure
                        && current.checks != PullRequestChecks::Failure
                    {
                        wakeups.push(format!("{prefix}: checks failed"));
                    } else if new_checks == PullRequestChecks::Success
                        && current.checks != PullRequestChecks::Success
                    {
                        wakeups.push(format!("{prefix}: checks passed"));
                    }
                    if new_review == PullRequestReview::Approved
                        && current.review != PullRequestReview::Approved
                    {
                        wakeups.push(format!("{prefix}: review approved"));
                    } else if new_review == PullRequestReview::ChangesRequested
                        && current.review != PullRequestReview::ChangesRequested
                    {
                        wakeups.push(format!("{prefix}: changes requested"));
                    }
                    wakeups
                },
            )
            .await?;
        Ok(record)
    }

    async fn check_protected_push(
        &self,
        client: &GithubClient,
        app_jwt: &str,
        installation: &GithubInstallation,
        record: GoalPullRequestRecord,
    ) -> Result<(), PullRequestSyncError> {
        if record.state != PullRequestState::Open {
            return Ok(());
        }
        if record.protected_checked_sha.as_deref() == Some(record.head_sha.as_str()) {
            return Ok(());
        }
        let paths = self
            .policies
            .protected_paths_for_org(installation.org_id)
            .await
            .map_err(PullRequestSyncError::Store)?;
        if paths.on_match == Decision::Allow {
            return Ok(());
        }
        let Some((owner, repo)) = record.repository.split_once('/') else {
            return Err(PullRequestSyncError::Github(
                "pull request repository is invalid".to_owned(),
            ));
        };
        let compare_token = client
            .create_compare_token(app_jwt, installation.installation_id, &record.repository)
            .await
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        record_token_issued(
            &self.audit,
            installation.org_id,
            installation.installation_id,
            json!({"contents": "read"}),
            Some(&record.repository),
            compare_token.expires_at,
        )
        .await
        .map_err(PullRequestSyncError::from)?;
        let compared = client
            .compare_commits(
                &compare_token.token,
                owner,
                repo,
                &record.base_ref,
                &record.head_ref,
            )
            .await
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        let mut hits: Vec<FileChange> = paths.hits(&compared.files).into_iter().cloned().collect();
        if compared.truncated {
            hits.push(cutoff_change());
        }
        let has_new = hits.iter().any(|hit| {
            !record
                .protected_files
                .iter()
                .any(|known| known.path == hit.path && known.removed == hit.removed)
        });
        if has_new {
            let Some(number) = record.number else {
                return Err(PullRequestSyncError::Github(
                    "open pull request has no number".to_owned(),
                ));
            };
            let comment_token = client
                .create_pull_request_token(
                    app_jwt,
                    installation.installation_id,
                    &record.repository,
                )
                .await
                .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
            record_token_issued(
                &self.audit,
                installation.org_id,
                installation.installation_id,
                json!({"pull_requests": "write"}),
                Some(&record.repository),
                comment_token.expires_at,
            )
            .await
            .map_err(PullRequestSyncError::from)?;
            client
                .create_issue_comment(
                    &comment_token.token,
                    owner,
                    repo,
                    number,
                    &protected_comment(&hits),
                )
                .await
                .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        }
        let on_match = (!hits.is_empty()).then(|| decision_name(paths.on_match));
        let outcome = (!hits.is_empty()).then_some(if has_new { "commented" } else { "unchanged" });
        let wakeup = has_new.then_some({
            |current: &GoalPullRequestRecord, files: &[FileChange]| {
                let prefix = match current.task_number {
                    Some(task) => format!(
                        "T-{task}'s pull request {}#{}",
                        current.repository,
                        current.number.unwrap_or_default()
                    ),
                    None => format!(
                        "pull request {}#{}",
                        current.repository,
                        current.number.unwrap_or_default()
                    ),
                };
                protected_wakeup_line(&prefix, files)
            }
        });
        self.prs
            .record_protected_check(
                installation.org_id,
                record.id,
                &record.head_sha,
                hits,
                on_match,
                outcome,
                wakeup,
                AuditActor::System,
            )
            .await?;
        Ok(())
    }

    /// Polls one pull request now and returns its updated record.
    pub(crate) async fn refresh_one(
        &self,
        org: OrgId,
        goal_id: GoalId,
        id: PullRequestId,
    ) -> Result<GoalPullRequestRecord, PullRequestSyncError> {
        let Some(record) = self.prs.get(org, goal_id, id).await? else {
            return Err(PullRequestSyncError::NotFound);
        };
        if !matches!(
            record.state,
            PullRequestState::Open | PullRequestState::Unknown
        ) {
            return Ok(record);
        }
        let installation = self
            .github
            .installation_by_id(record.installation_id)
            .await?
            .ok_or_else(|| {
                PullRequestSyncError::Conflict("github installation is not linked".to_owned())
            })?;
        if installation.suspended_at.is_some() {
            return Err(PullRequestSyncError::Conflict(
                "github installation is suspended".to_owned(),
            ));
        }
        let credentials = self.github.credentials().await?.ok_or_else(|| {
            PullRequestSyncError::Conflict("github app is not configured".to_owned())
        })?;
        let now = self.now();
        let client = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        let app_jwt = sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        let token = self
            .installation_token(&client, &app_jwt, &installation, now)
            .await?;
        if record.state == PullRequestState::Unknown {
            let due = record.reconcile_attempts < 2
                && (record.reconcile_attempts == 0
                    || record
                        .reconcile_checked_at
                        .is_none_or(|checked| now >= checked + RECONCILE_INTERVAL));
            if due {
                self.reconcile_unknown(&client, &token, org, record.clone(), now)
                    .await?;
            }
            return self
                .prs
                .get(org, goal_id, id)
                .await?
                .ok_or(PullRequestSyncError::NotFound);
        }
        let Some(node_id) = record.node_id.clone() else {
            return Ok(record);
        };
        let response = client
            .query_pull_requests(&token.token, std::slice::from_ref(&node_id))
            .await
            .map_err(|error| PullRequestSyncError::Github(error.to_string()))?;
        if let Some(node) = response.nodes.iter().find(|node| node.node_id == node_id) {
            let updated = self.apply_polled(org, record.id, node, now).await?;
            if let Err(error) = self
                .check_protected_push(&client, &app_jwt, &installation, updated)
                .await
            {
                warn!(
                    pull_request_id = %record.id,
                    error = %error,
                    "failed to check protected files while refreshing a pull request"
                );
            }
        }
        self.prs
            .get(org, goal_id, id)
            .await?
            .ok_or(PullRequestSyncError::NotFound)
    }

    /// Runs the poll loop every 60 seconds until `shutdown` is cancelled.
    pub(crate) async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = self.poll_once().await {
                warn!(error = %error, "github pull request poll pass failed");
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::{
        policy::Decision,
        protected_paths::{ProtectedPath, ProtectedPaths},
    };
    use sf_db::{
        GithubAccountKind, GoalStore, GoalTaskId, GoalVisibility, NewGithubApp,
        NewGithubInstallation, NewGoal, NewGoalTask, Placement, PolicyStore,
    };
    use time::macros::datetime;

    use super::*;
    use crate::{
        github::{
            TEST_PRIVATE_KEY_PEM,
            fake::{FakeInstallation, FakePullRequestOutcome, FakeServer, LogCapture},
        },
        http::test_support::{RouteEnv, request, send_json, test_env},
    };

    const REPO: &str = "acme/repo";
    const INSTALLATION_ID: i64 = 7001;

    async fn link_github(env: &RouteEnv, fake: &FakeServer, suspended: bool) {
        fake.fake.add_installation(FakeInstallation::org(
            INSTALLATION_ID,
            501,
            "acme-github",
            None,
        ));
        env.state
            .github_store()
            .create_app_audited(
                NewGithubApp {
                    app_id: 9101,
                    slug: "software-factory".to_owned(),
                    client_id: "Iv1.test-client".to_owned(),
                    bot_user_id: 9102,
                    web_url: fake.base_url.clone(),
                    api_url: format!("{}/api/v3", fake.base_url),
                    private_key: TEST_PRIVATE_KEY_PEM.to_owned(),
                    client_secret: "client-secret".to_owned(),
                    webhook_secret: "webhook-secret".to_owned(),
                    webhooks_enabled: false,
                    created_by: env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("creates app");
        env.state
            .github_store()
            .link_installation_audited(
                NewGithubInstallation {
                    installation_id: INSTALLATION_ID,
                    org_id: env.org,
                    account_id: 501,
                    account_login: "acme-github".to_owned(),
                    account_kind: GithubAccountKind::Organization,
                    suspended_at: suspended.then(OffsetDateTime::now_utc),
                    linked_by: env.owner_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("links installation");
    }

    async fn create_goal(env: &RouteEnv, name: &str) -> GoalId {
        GoalStore::new(env.db.clone())
            .create_audited(
                env.org,
                AuditActor::System,
                env.owner_user,
                NewGoal {
                    project_id: env.project,
                    name: name.to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    orchestrator_model: None,
                    default_placement: Placement::Fresh,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates goal")
            .id
    }

    async fn create_task(env: &RouteEnv, goal: GoalId, title: &str) -> GoalTaskId {
        GoalStore::new(env.db.clone())
            .create_task_audited(
                env.org,
                AuditActor::System,
                goal,
                Some(env.owner_user),
                None,
                NewGoalTask {
                    title: title.to_owned(),
                    description: String::new(),
                    depends_on: Vec::new(),
                    after: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates task")
            .id
    }

    async fn post_open(
        env: &RouteEnv,
        goal: GoalId,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/pull-requests"),
            Some(token),
            Some(&body),
        )
        .await
    }

    async fn wakeup_lines(env: &RouteEnv, goal: GoalId) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT text FROM goal_wakeups
             WHERE goal_id = $1 AND kind = 'pull_request_changed'
             ORDER BY id ASC",
        )
        .bind(goal.as_uuid())
        .fetch_all(env.db.pool())
        .await
        .expect("reads wakeups")
    }

    async fn goal_record(env: &RouteEnv, goal: GoalId, id: PullRequestId) -> GoalPullRequestRecord {
        GoalPullRequestStore::new(env.db.clone())
            .get(env.org, goal, id)
            .await
            .expect("reads pull request")
            .expect("pull request exists")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_succeeds_with_scoped_token_footer_audit_and_no_token_leak() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["feature", "other"]);
        fake.fake.set_token_responses(vec![
            (
                "ghs-read-token-marker".to_owned(),
                "2026-12-17T01:00:00Z".to_owned(),
            ),
            (
                "ghs-compare-token-marker".to_owned(),
                "2026-12-17T01:00:00Z".to_owned(),
            ),
            (
                "ghs-pr-token-marker".to_owned(),
                "2026-12-17T01:00:00Z".to_owned(),
            ),
        ]);
        let goal = create_goal(&env, "Ship widgets").await;
        create_task(&env, goal, "Add widget").await;
        let capture = LogCapture::new();
        let body;
        {
            let _guard = capture.install();
            let (status, response) = post_open(
                &env,
                goal,
                &env.owner_key,
                json!({
                    "repository": REPO,
                    "head": "feature",
                    "title": "Widget pull request",
                    "body": "First line",
                    "draft": true,
                    "task": 1,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {response}");
            body = response;
        }
        let id: PullRequestId = body["id"].as_str().expect("id").parse().expect("parses");
        let record = goal_record(&env, goal, id).await;
        assert_eq!(record.state, PullRequestState::Open);
        assert_eq!(record.repository, REPO);
        assert_eq!(record.number, Some(1));
        assert_eq!(record.task_number, Some(1));
        assert_eq!(record.task_id, Some(record.task_id.expect("task id")));
        assert_eq!(record.head_ref, "feature");
        assert_eq!(record.base_ref, "main");
        assert_eq!(record.url, format!("{}/acme/repo/pull/1", fake.base_url));
        assert!(record.draft);
        assert_eq!(record.session_id, None);
        assert!(!record.request_id.is_empty());
        let footer = footer_line("Ship widgets", Some((1, "Add widget")));
        assert!(footer.contains("Ship widgets"));
        assert!(footer.contains("T-1"));
        assert!(footer.contains("Add widget"));
        assert!(!footer.contains('\n'));
        let sent_body = fake.fake.pull_request_requests();
        assert_eq!(sent_body.len(), 1);
        assert_eq!(sent_body[0]["title"], "Widget pull request");
        assert_eq!(sent_body[0]["head"], "feature");
        assert_eq!(sent_body[0]["base"], "main");
        assert_eq!(sent_body[0]["draft"], true);
        assert_eq!(
            sent_body[0]["body"].as_str().expect("body"),
            format!("First line\n\n{footer}")
        );
        assert_eq!(record.request["title"], sent_body[0]["title"]);
        assert_eq!(record.request["body"], sent_body[0]["body"]);
        assert_eq!(record.request["head"], sent_body[0]["head"]);
        assert_eq!(record.request["base"], sent_body[0]["base"]);
        assert_eq!(record.request["draft"], sent_body[0]["draft"]);
        assert_eq!(record.request["repository"], REPO);
        let token_requests = fake.fake.access_token_requests();
        assert_eq!(token_requests.len(), 3, "{token_requests:?}");
        assert_eq!(
            token_requests[1],
            json!({
                "repositories": ["repo"],
                "permissions": {"contents": "read"},
            })
        );
        assert_eq!(
            token_requests[2],
            json!({
                "repositories": ["repo"],
                "permissions": {"pull_requests": "write"},
            })
        );
        assert!(
            token_requests[2].get("permissions").expect("permissions")["pull_requests"] == "write"
        );
        assert!(token_requests[2]["permissions"].get("contents").is_none());
        assert!(
            token_requests[2]["repositories"]
                .as_array()
                .expect("repos")
                .len()
                == 1
        );
        let create_requests: Vec<_> = fake
            .fake
            .requests()
            .into_iter()
            .filter(|recorded| recorded.path == format!("/api/v3/repos/{REPO}/pulls"))
            .collect();
        assert!(!create_requests.is_empty());
        let create_req = create_requests.last().expect("create request");
        assert_eq!(
            create_req.authorization.as_deref(),
            Some("Bearer ghs-pr-token-marker")
        );
        assert!(!body.to_string().contains("ghs-read-token-marker"));
        assert!(!body.to_string().contains("ghs-compare-token-marker"));
        assert!(!body.to_string().contains("ghs-pr-token-marker"));
        let audit_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit");
        assert!(
            audit_rows
                .iter()
                .any(|row| row.contains("pull_request.opened"))
        );
        for row in audit_rows {
            assert!(!row.contains("ghs-read-token-marker"), "leaked: {row}");
            assert!(!row.contains("ghs-compare-token-marker"), "leaked: {row}");
            assert!(!row.contains("ghs-pr-token-marker"), "leaked: {row}");
        }
        let logs = capture.contents();
        assert!(!logs.contains("ghs-read-token-marker"));
        assert!(!logs.contains("ghs-compare-token-marker"));
        assert!(!logs.contains("ghs-pr-token-marker"));
        let (status, tasks) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/tasks"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            tasks["tasks"][0]["pull_request"]["url"],
            format!("{}/acme/repo/pull/1", fake.base_url)
        );
        assert_eq!(tasks["tasks"][0]["pull_request"]["number"], 1);
    }

    #[tokio::test]
    async fn refusals_have_reasons_and_are_audited_without_records() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let goal = create_goal(&env, "Refusals").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "No install"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {body}");
        assert_eq!(body["error"]["code"], "no_installation");

        link_github(&env, &fake, true).await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Suspended"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "installation_suspended");

        sqlx::query("UPDATE github_installations SET suspended_at = NULL")
            .execute(env.db.pool())
            .await
            .expect("unsuspends installation");
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": "acme/other", "head": "feature", "title": "Uncovered"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "repository_not_covered");

        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "missing", "title": "Missing head"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "head_branch_missing");

        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "main", "title": "Same branch"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "head_equals_base");

        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT detail->>'reason' FROM audit_events
             WHERE action = 'pull_request.open_refused'
             ORDER BY id ASC",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads refusal audit");
        assert_eq!(
            reasons,
            vec![
                "no_installation",
                "installation_suspended",
                "repository_not_covered",
                "head_branch_missing",
                "head_equals_base",
            ]
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM goal_pull_requests")
            .fetch_one(env.db.pool())
            .await
            .expect("counts pull requests");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn repeat_request_and_github_422_return_the_existing_record() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["feature", "other"]);
        let goal = create_goal(&env, "Idempotent").await;
        let body = json!({"repository": REPO, "head": "feature", "title": "First"});
        let (status, first) = post_open(&env, goal, &env.owner_key, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "response was {first}");
        let first_id = first["id"].as_str().expect("id").to_owned();
        assert_eq!(fake.fake.pull_request_requests().len(), 1);
        let token_count = fake.fake.access_token_requests().len();
        let (status, second) = post_open(&env, goal, &env.owner_key, body).await;
        assert_eq!(status, StatusCode::CREATED, "response was {second}");
        assert_eq!(second["id"], first_id.as_str());
        assert_eq!(second["state"], "open");
        assert_eq!(fake.fake.pull_request_requests().len(), 1);
        assert_eq!(fake.fake.access_token_requests().len(), token_count);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM goal_pull_requests")
            .fetch_one(env.db.pool())
            .await
            .expect("counts rows");
        assert_eq!(rows, 1);

        let other_goal = create_goal(&env, "Already on GitHub").await;
        let node_id = fake
            .fake
            .add_open_pull_request(REPO, 42, "other", "main", "Already there");
        assert_eq!(node_id, "PR_42");
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::AlreadyExists);
        let (status, published) = post_open(
            &env,
            other_goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "other", "title": "Second"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {published}");
        assert_eq!(published["number"], 42);
        assert_eq!(published["title"], "Already there");
        assert_eq!(published["state"], "open");
        let id: PullRequestId = published["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("parses");
        let record = goal_record(&env, other_goal, id).await;
        assert_eq!(record.number, Some(42));
        assert_eq!(record.node_id.as_deref(), Some("PR_42"));
        assert_eq!(record.url, format!("{}/acme/repo/pull/42", fake.base_url));
        assert_eq!(fake.fake.pull_request_requests().len(), 2);
        let existing: bool = sqlx::query_scalar(
            "SELECT (detail->>'existing')::boolean FROM audit_events
             WHERE action = 'pull_request.opened' AND target = $1",
        )
        .bind(other_goal.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads audit");
        assert!(existing);
    }

    #[tokio::test]
    async fn unknown_outcome_is_not_retried_and_reconciles_to_open() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["hang", "server"]);
        let goal = create_goal(&env, "Unknown hangs").await;
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::HangAfterCreate);
        let body = json!({"repository": REPO, "head": "hang", "title": "Hang PR"});
        let (status, unknown) = post_open(&env, goal, &env.owner_key, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "response was {unknown}");
        assert_eq!(unknown["state"], "unknown");
        let id: PullRequestId = unknown["id"].as_str().expect("id").parse().expect("parses");
        let record = goal_record(&env, goal, id).await;
        assert_eq!(record.state, PullRequestState::Unknown);
        assert_eq!(record.number, None);
        assert_eq!(record.request_id, unknown["request_id"]);
        assert!(!record.request_id.is_empty());
        assert_eq!(record.request["title"], "Hang PR");
        assert_eq!(record.request["head"], "hang");
        let request_count = fake.fake.pull_request_requests().len();
        let token_count = fake.fake.access_token_requests().len();
        let (status, repeat) = post_open(&env, goal, &env.owner_key, body).await;
        assert_eq!(status, StatusCode::CREATED, "response was {repeat}");
        assert_eq!(repeat["id"], unknown["id"]);
        assert_eq!(repeat["state"], "unknown");
        assert_eq!(fake.fake.pull_request_requests().len(), request_count);
        assert_eq!(fake.fake.access_token_requests().len(), token_count);

        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        poller.set_time(datetime!(2026-12-17 00:00:00 UTC));
        poller.poll_once().await.expect("reconciles");
        let reconciled = goal_record(&env, goal, id).await;
        assert_eq!(reconciled.state, PullRequestState::Open);
        assert_eq!(reconciled.number, Some(1));
        assert_eq!(reconciled.node_id.as_deref(), Some("PR_1"));
        assert_eq!(
            reconciled.url,
            format!("{}/acme/repo/pull/1", fake.base_url)
        );
        let outcome: String = sqlx::query_scalar(
            "SELECT detail->>'outcome' FROM audit_events
             WHERE action = 'pull_request.reconciled'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads reconciled audit");
        assert_eq!(outcome, "found");

        let server_goal = create_goal(&env, "Unknown server").await;
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::ServerErrorAfterCreate);
        let (status, server_unknown) = post_open(
            &env,
            server_goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "server", "title": "Server PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {server_unknown}");
        assert_eq!(server_unknown["state"], "unknown");
        assert!(
            fake.fake
                .pull_requests()
                .iter()
                .any(|pull| pull.head_ref == "server")
        );
    }

    #[tokio::test]
    async fn interrupted_opening_request_becomes_unknown_after_two_minutes_and_reconciles() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["crash"]);
        let goal = create_goal(&env, "Interrupted open").await;
        let (status, opened) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "crash", "title": "Crash PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {opened}");
        let id: PullRequestId = opened["id"].as_str().expect("id").parse().expect("parses");
        sqlx::query(
            "UPDATE goal_pull_requests
             SET state = 'opening', number = NULL, node_id = NULL, url = ''
             WHERE id = $1",
        )
        .bind(id.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("rewinds the record to an interrupted request");
        let created = goal_record(&env, goal, id).await.created_at;

        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        poller.set_time(created + TimeDuration::seconds(119));
        poller.poll_once().await.expect("polls");
        assert_eq!(
            goal_record(&env, goal, id).await.state,
            PullRequestState::Opening
        );

        let later = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        later.set_time(created + TimeDuration::seconds(121));
        later.poll_once().await.expect("reconciles");
        let reconciled = goal_record(&env, goal, id).await;
        assert_eq!(reconciled.state, PullRequestState::Open);
        assert_eq!(reconciled.number, Some(1));
        let error: String = sqlx::query_scalar(
            "SELECT detail->>'error' FROM audit_events
             WHERE action = 'pull_request.outcome_unknown'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads unknown audit");
        assert_eq!(error, "the request was interrupted before github answered");
        assert_eq!(fake.fake.pull_request_requests().len(), 1);
    }

    #[tokio::test]
    async fn unknown_outcome_reconciles_to_failed_only_after_two_looks_a_minute_apart() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["ghost", "retry"]);
        let goal = create_goal(&env, "Unknown missing").await;
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::ServerErrorWithoutCreate);
        let body = json!({"repository": REPO, "head": "ghost", "title": "Ghost PR"});
        let (status, unknown) = post_open(&env, goal, &env.owner_key, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "response was {unknown}");
        assert_eq!(unknown["state"], "unknown");
        let id: PullRequestId = unknown["id"].as_str().expect("id").parse().expect("parses");
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let start = datetime!(2026-12-17 00:00:00 UTC);
        poller.set_time(start);
        poller.poll_once().await.expect("first look");
        let after_first = goal_record(&env, goal, id).await;
        assert_eq!(after_first.state, PullRequestState::Unknown);
        assert_eq!(after_first.reconcile_attempts, 1);
        assert_eq!(after_first.reconcile_checked_at, Some(start));
        let request_count = fake.fake.requests().len();
        poller.set_time(start + TimeDuration::seconds(30));
        poller.poll_once().await.expect("not due yet");
        assert_eq!(fake.fake.requests().len(), request_count);
        assert_eq!(
            goal_record(&env, goal, id).await.state,
            PullRequestState::Unknown
        );
        poller.set_time(start + TimeDuration::seconds(61));
        poller.poll_once().await.expect("second look");
        let failed = goal_record(&env, goal, id).await;
        assert_eq!(failed.state, PullRequestState::Failed);
        assert_eq!(
            failed.failure_reason.as_deref(),
            Some("no open pull request was found on GitHub after two checks")
        );
        let reconciled_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'pull_request.reconciled'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts reconciled audit");
        assert_eq!(reconciled_count, 1);
        let outcome: String = sqlx::query_scalar(
            "SELECT detail->>'outcome' FROM audit_events
             WHERE action = 'pull_request.reconciled'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads outcome");
        assert_eq!(outcome, "not_found");
        let requests_before = fake.fake.pull_request_requests().len();
        let (status, retried) = post_open(&env, goal, &env.owner_key, body).await;
        assert_eq!(status, StatusCode::CREATED, "response was {retried}");
        assert_eq!(retried["state"], "open");
        assert_ne!(retried["id"], unknown["id"]);
        assert_eq!(fake.fake.pull_request_requests().len(), requests_before + 1);
    }

    #[tokio::test]
    async fn reconcile_attempts_and_transitions_ignore_duplicate_callers() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["ghost", "retry"]);
        let goal = create_goal(&env, "Reconcile duplicates").await;
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::ServerErrorWithoutCreate);
        let (status, unknown) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "ghost", "title": "Ghost PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {unknown}");
        let id: PullRequestId = unknown["id"].as_str().expect("id").parse().expect("parses");
        let store = GoalPullRequestStore::new(env.db.clone());
        let now = datetime!(2026-12-17 00:00:00 UTC);
        store
            .record_reconcile_attempt(id, now)
            .await
            .expect("records first attempt");
        store
            .record_reconcile_attempt(id, now + TimeDuration::seconds(1))
            .await
            .expect("ignores duplicate attempt");
        let attempted = goal_record(&env, goal, id).await;
        assert_eq!(attempted.reconcile_attempts, 1);
        assert_eq!(attempted.reconcile_checked_at, Some(now));
        store
            .mark_reconciled_open(
                env.org,
                id,
                ReconciledPullRequest {
                    number: 7,
                    node_id: "PR_7".to_owned(),
                    head_sha: "abc123".to_owned(),
                    url: format!("{}/acme/repo/pull/7", fake.base_url),
                    title: "Ghost PR".to_owned(),
                    draft: false,
                    synced_at: now + TimeDuration::seconds(61),
                },
            )
            .await
            .expect("marks open");
        store
            .mark_reconcile_failed(env.org, id, now + TimeDuration::seconds(122))
            .await
            .expect("ignores failed transition after open");
        let reconciled = goal_record(&env, goal, id).await;
        assert_eq!(reconciled.state, PullRequestState::Open);
        assert_eq!(reconciled.failure_reason, None);
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'pull_request.reconciled'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts reconciled audit");
        assert_eq!(audit_count, 1);
    }

    #[tokio::test]
    async fn poller_updates_each_change_once_and_queues_one_wakeup_per_change() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["checks", "closed"]);
        let goal = create_goal(&env, "Poller changes").await;
        let task1 = create_task(&env, goal, "Checks task").await;
        create_task(&env, goal, "Second task").await;
        create_task(&env, goal, "Third task").await;
        let (status, open_checks) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({
                "repository": REPO,
                "head": "checks",
                "title": "Checks PR",
                "task": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {open_checks}");
        let checks_id: PullRequestId = open_checks["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("parses");
        let (status, open_closed) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({
                "repository": REPO,
                "head": "closed",
                "title": "Closed PR",
                "task": 2,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {open_closed}");
        let closed_id: PullRequestId = open_closed["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("parses");
        let pulls = fake.fake.pull_requests();
        let node_checks = pulls
            .iter()
            .find(|pull| pull.head_ref == "checks")
            .expect("checks PR")
            .node_id
            .clone();
        let node_closed = pulls
            .iter()
            .find(|pull| pull.head_ref == "closed")
            .expect("closed PR")
            .node_id
            .clone();
        let _ = task1;
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let mut now = OffsetDateTime::now_utc();
        poller.set_time(now);
        poller.poll_once().await.expect("initial poll");
        assert!(wakeup_lines(&env, goal).await.is_empty());

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_checks, |pull| {
            pull.checks_state = Some("FAILURE".to_owned());
        });
        poller.poll_once().await.expect("checks failure poll");
        assert_eq!(
            wakeup_lines(&env, goal).await,
            vec!["T-1's pull request acme/repo#1: checks failed".to_owned()]
        );
        assert_eq!(
            goal_record(&env, goal, checks_id).await.checks,
            PullRequestChecks::Failure
        );

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        poller.poll_once().await.expect("unchanged poll");
        assert_eq!(wakeup_lines(&env, goal).await.len(), 1);

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_checks, |pull| {
            pull.checks_state = Some("SUCCESS".to_owned());
        });
        poller.poll_once().await.expect("checks success poll");
        assert_eq!(
            goal_record(&env, goal, checks_id).await.checks,
            PullRequestChecks::Success
        );

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_checks, |pull| {
            pull.review_decision = Some("CHANGES_REQUESTED".to_owned());
        });
        poller.poll_once().await.expect("changes requested poll");
        assert_eq!(
            goal_record(&env, goal, checks_id).await.review,
            PullRequestReview::ChangesRequested
        );

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_checks, |pull| {
            pull.review_decision = Some("APPROVED".to_owned());
        });
        poller.poll_once().await.expect("approved poll");
        assert_eq!(
            goal_record(&env, goal, checks_id).await.review,
            PullRequestReview::Approved
        );

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_checks, |pull| {
            pull.merged = true;
            pull.state = "closed".to_owned();
        });
        poller.poll_once().await.expect("merged poll");
        let merged = goal_record(&env, goal, checks_id).await;
        assert_eq!(merged.state, PullRequestState::Merged);
        let task_status: String =
            sqlx::query_scalar("SELECT status FROM goal_tasks WHERE goal_id = $1 AND number = 1")
                .bind(goal.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads task status");
        assert_eq!(task_status, "todo");

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        fake.fake.update_pull_request(&node_closed, |pull| {
            pull.state = "closed".to_owned();
        });
        poller.poll_once().await.expect("closed poll");
        let closed = goal_record(&env, goal, closed_id).await;
        assert_eq!(closed.state, PullRequestState::Closed);
        assert_eq!(
            wakeup_lines(&env, goal).await,
            vec![
                "T-1's pull request acme/repo#1: checks failed".to_owned(),
                "T-1's pull request acme/repo#1: checks passed".to_owned(),
                "T-1's pull request acme/repo#1: changes requested".to_owned(),
                "T-1's pull request acme/repo#1: review approved".to_owned(),
                "T-1's pull request acme/repo#1: merged".to_owned(),
                "T-2's pull request acme/repo#2: closed".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn stale_poller_snapshot_does_not_duplicate_wakeups_or_regress_merged_state() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let goal = create_goal(&env, "Stale snapshots").await;
        create_task(&env, goal, "Task").await;
        let (status, opened) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Snapshot PR", "task": 1}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {opened}");
        let id: PullRequestId = opened["id"].as_str().expect("id").parse().expect("parses");
        let record = goal_record(&env, goal, id).await;
        let node_id = record.node_id.clone().expect("node id");
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let now = OffsetDateTime::now_utc() + TimeDuration::seconds(1);
        let merged = PolledPullRequest {
            node_id: node_id.clone(),
            number: 1,
            url: format!("{}/acme/repo/pull/1", fake.base_url),
            state: "closed".to_owned(),
            merged: true,
            draft: false,
            review_decision: Some("APPROVED".to_owned()),
            head_sha: "abc123".to_owned(),
            checks_state: Some("FAILURE".to_owned()),
        };
        poller
            .apply_polled(env.org, id, &merged, now)
            .await
            .expect("applies merged state");
        poller
            .apply_polled(env.org, id, &merged, now)
            .await
            .expect("applies concurrent duplicate snapshot");
        assert_eq!(
            wakeup_lines(&env, goal).await,
            vec![
                "T-1's pull request acme/repo#1: merged".to_owned(),
                "T-1's pull request acme/repo#1: checks failed".to_owned(),
                "T-1's pull request acme/repo#1: review approved".to_owned(),
            ]
        );
        let newer_merged = PolledPullRequest {
            checks_state: Some("SUCCESS".to_owned()),
            review_decision: Some("CHANGES_REQUESTED".to_owned()),
            head_sha: "def456".to_owned(),
            ..merged.clone()
        };
        poller
            .apply_polled(env.org, id, &newer_merged, now + TimeDuration::seconds(122))
            .await
            .expect("applies newer merged state");
        let stale_merged = PolledPullRequest {
            checks_state: Some("FAILURE".to_owned()),
            review_decision: Some("APPROVED".to_owned()),
            head_sha: "abc123".to_owned(),
            ..merged.clone()
        };
        poller
            .apply_polled(env.org, id, &stale_merged, now + TimeDuration::seconds(61))
            .await
            .expect("ignores older snapshot");
        let stale_open = PolledPullRequest {
            node_id,
            number: 1,
            url: format!("{}/acme/repo/pull/1", fake.base_url),
            state: "open".to_owned(),
            merged: false,
            draft: false,
            review_decision: None,
            head_sha: "old".to_owned(),
            checks_state: None,
        };
        poller
            .apply_polled(env.org, id, &stale_open, now + TimeDuration::seconds(183))
            .await
            .expect("ignores open snapshot for merged pull request");
        let after = goal_record(&env, goal, id).await;
        assert_eq!(after.state, PullRequestState::Merged);
        assert_eq!(after.checks, PullRequestChecks::Success);
        assert_eq!(after.review, PullRequestReview::ChangesRequested);
        assert_eq!(after.head_sha, "def456");
        assert_eq!(wakeup_lines(&env, goal).await.len(), 5);
    }

    #[tokio::test]
    async fn poller_skips_when_nothing_is_open_and_backs_off_on_rate_limit_and_errors() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let start = datetime!(2026-12-17 00:00:00 UTC);
        poller.set_time(start);
        poller.poll_once().await.expect("empty poll");
        assert!(fake.fake.requests().is_empty());

        let goal = create_goal(&env, "Backoff").await;
        let (status, opened) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Backoff PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {opened}");
        let reset = start.unix_timestamp() + 3600;
        fake.fake.set_graphql_rate_limit(50, 1000, Some(reset));
        let queries = |fake: &FakeServer| {
            fake.fake
                .requests()
                .into_iter()
                .filter(|recorded| recorded.path == "/api/graphql")
                .count()
        };
        poller.set_time(start + TimeDuration::seconds(61));
        poller.poll_once().await.expect("rate limited poll");
        assert_eq!(queries(&fake), 1);
        poller.set_time(start + TimeDuration::seconds(122));
        poller.poll_once().await.expect("backoff poll");
        assert_eq!(queries(&fake), 1);
        poller.set_time(start + TimeDuration::seconds(3601));
        fake.fake.set_graphql_rate_limit(900, 1000, None);
        poller.poll_once().await.expect("after reset poll");
        assert_eq!(queries(&fake), 2);

        poller.set_time(start + TimeDuration::seconds(3662));
        fake.fake.fail_next_graphql(500);
        poller.poll_once().await.expect("error poll");
        assert_eq!(queries(&fake), 3);
        poller.set_time(start + TimeDuration::seconds(3722));
        poller.poll_once().await.expect("error backoff poll");
        assert_eq!(queries(&fake), 3);
        poller.set_time(start + TimeDuration::seconds(3783));
        poller.poll_once().await.expect("after error backoff poll");
        assert_eq!(queries(&fake), 4);
    }

    #[tokio::test]
    async fn list_and_refresh_permissions_follow_goal_membership() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let (_, minions) =
            send_json(&env.state, "GET", "/v1/minions", Some(&env.owner_key), None).await;
        let minion_id = minions["minions"]
            .as_array()
            .expect("minions")
            .iter()
            .find(|minion| minion["is_default"] == true)
            .expect("default minion")["id"]
            .as_str()
            .expect("minion id")
            .to_owned();
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/goals",
            Some(&env.owner_key),
            Some(&json!({
                "name": "Shared pull requests",
                "visibility": "shared",
                "minion": minion_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let goal: GoalId = created["id"]
            .as_str()
            .expect("goal id")
            .parse()
            .expect("parses");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/members"),
            Some(&env.owner_key),
            Some(&json!({"user": env.member_user.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, opened) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Shared PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {opened}");
        let pr_id = opened["id"].as_str().expect("id");

        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/pull-requests"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let item = &listed["pull_requests"][0];
        assert_eq!(item["repository"], REPO);
        assert_eq!(item["number"], 1);
        assert_eq!(item["title"], "Shared PR");
        assert_eq!(item["state"], "open");
        assert_eq!(item["draft"], false);
        assert_eq!(item["checks"], "none");
        assert_eq!(item["review"], "none");
        assert!(item["task"].is_null());
        assert_eq!(item["url"], format!("{}/acme/repo/pull/1", fake.base_url));
        for token in [&env.member_key, &env.viewer_key] {
            let (status, _) = send_json(
                &env.state,
                "GET",
                &format!("/v1/goals/{goal}/pull-requests"),
                Some(token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/goals/{goal}/pull-requests"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for token in [&env.viewer_key, &env.other_org_key] {
            let (status, _) = post_open(
                &env,
                goal,
                token,
                json!({"repository": REPO, "head": "feature", "title": "Again"}),
            )
            .await;
            if token == &env.viewer_key {
                assert_eq!(status, StatusCode::FORBIDDEN);
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
        }
        let response = request(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/pull-requests/{pr_id}/refresh"),
            Some(&env.viewer_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let (status, refreshed) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/pull-requests/{pr_id}/refresh"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {refreshed}");
        assert_eq!(refreshed["state"], "open");
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/goals/{goal}/pull-requests/{pr_id}/refresh"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn definite_github_refusal_is_failed_with_github_message_and_audited() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let goal = create_goal(&env, "Refused by GitHub").await;
        fake.fake
            .queue_pull_request_outcome(FakePullRequestOutcome::Refuse {
                status: 403,
                message: "Resource not accessible by integration".to_owned(),
            });
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Refused PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {body}");
        assert_eq!(body["error"]["code"], "github_refused");
        assert_eq!(
            body["error"]["message"],
            "Resource not accessible by integration"
        );
        let record: (String, Option<String>) = sqlx::query_as(
            "SELECT state, failure_reason FROM goal_pull_requests WHERE goal_id = $1",
        )
        .bind(goal.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .expect("reads record");
        assert_eq!(record.0, "failed");
        assert_eq!(
            record.1.as_deref(),
            Some("Resource not accessible by integration")
        );
        let audit_reason: String = sqlx::query_scalar(
            "SELECT detail->>'reason' FROM audit_events
             WHERE action = 'pull_request.open_refused' AND target = $1",
        )
        .bind(goal.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads audit");
        assert_eq!(audit_reason, "Resource not accessible by integration");
        assert!(fake.fake.pull_requests().is_empty());
    }

    fn compare_file(
        path: &str,
        status: &str,
        previous: Option<&str>,
        additions: u64,
        deletions: u64,
    ) -> Value {
        let mut value = json!({
            "filename": path,
            "status": status,
            "additions": additions,
            "deletions": deletions,
        });
        if let Some(previous) = previous {
            value["previous_filename"] = json!(previous);
        }
        value
    }

    async fn set_protected_paths(env: &RouteEnv, paths: ProtectedPaths) {
        PolicyStore::new(env.db.clone())
            .set_org_protected_paths_audited(
                env.org,
                paths,
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("stores protected paths");
    }

    async fn latest_audit_detail(env: &RouteEnv, action: &str, target: &str) -> Value {
        sqlx::query_scalar(
            "SELECT detail FROM audit_events
             WHERE action = $1 AND target = $2
             ORDER BY id DESC LIMIT 1",
        )
        .bind(action)
        .bind(target)
        .fetch_one(env.db.pool())
        .await
        .expect("reads audit detail")
    }

    #[tokio::test]
    async fn ask_drafts_hit_with_escaped_files_capped_listing_and_audit_without_diff() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["hit", "clean"]);
        let mut files = vec![
            json!({
                "filename": "tests/edited.rs",
                "status": "modified",
                "additions": 5,
                "deletions": 2,
                "patch": "SECRET_DIFF_CONTENT",
            }),
            json!({
                "filename": "tests/@evil](x).rs",
                "status": "modified",
                "additions": 1,
                "deletions": 1,
                "patch": "SECRET_DIFF_CONTENT",
            }),
        ];
        for index in 0..21 {
            files.push(compare_file(
                &format!("tests/extra-{index:02}.rs"),
                "modified",
                None,
                1,
                1,
            ));
        }
        fake.fake.set_compare_files(REPO, "main", "hit", files);
        fake.fake.set_compare_files(
            REPO,
            "main",
            "clean",
            vec![
                compare_file("tests/new.rs", "added", None, 40, 0),
                compare_file("src/lib.rs", "modified", None, 5, 9),
            ],
        );
        let goal = create_goal(&env, "Protected ask").await;
        create_task(&env, goal, "Change tests").await;
        let (status, hit) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({
                "repository": REPO,
                "head": "hit",
                "title": "Touches tests",
                "body": "Agent body",
                "task": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {hit}");
        assert_eq!(hit["draft"], true);
        assert_eq!(
            hit["protected_files"].as_array().expect("protected").len(),
            23
        );
        let id: PullRequestId = hit["id"].as_str().expect("id").parse().expect("parses");
        let record = goal_record(&env, goal, id).await;
        assert!(record.draft);
        assert_eq!(record.protected_files.len(), 23);
        assert_eq!(record.protected_checked_sha.as_deref(), Some("branch-sha"));
        let sent = fake.fake.pull_request_requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["draft"], true);
        let body = sent[0]["body"].as_str().expect("body");
        assert!(body.starts_with("Agent body\n\n**Protected files changed.**"));
        assert!(body.contains("- `tests/edited.rs` (+5, -2)"), "{body}");
        assert!(body.contains("- `tests/@evil](x).rs` (+1, -1)"), "{body}");
        assert!(!body.contains("SECRET_DIFF_CONTENT"));
        assert!(body.contains("and 3 more files"), "{body}");
        let notice_at = body.find("Protected files changed").expect("notice");
        let footer_at = body.find("Opened by Software Factories").expect("footer");
        assert!(notice_at < footer_at);
        let detail =
            latest_audit_detail(&env, "pull_request.protected_paths_hit", &goal.to_string()).await;
        assert_eq!(detail["outcome"], "draft");
        assert_eq!(detail["on_match"], "ask");
        assert_eq!(detail["head_sha"], "branch-sha");
        assert_eq!(detail["files"].as_array().expect("files").len(), 23);
        assert_eq!(detail["files"][0]["path"], "tests/edited.rs");
        assert_eq!(detail["files"][0]["additions"], 5);
        assert_eq!(detail["files"][0]["deletions"], 2);
        let audit_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit");
        assert!(
            audit_rows
                .iter()
                .all(|row| !row.contains("SECRET_DIFF_CONTENT"))
        );

        let second_goal = create_goal(&env, "Protected clean").await;
        let (status, clean) = post_open(
            &env,
            second_goal,
            &env.owner_key,
            json!({
                "repository": REPO,
                "head": "clean",
                "title": "Only adds tests",
                "body": "Clean body",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {clean}");
        assert_eq!(clean["draft"], false);
        assert_eq!(clean["protected_files"], json!([]));
        let clean_id: PullRequestId = clean["id"].as_str().expect("id").parse().expect("parses");
        let clean_record = goal_record(&env, second_goal, clean_id).await;
        assert!(!clean_record.draft);
        assert!(clean_record.protected_files.is_empty());
        assert_eq!(
            clean_record.protected_checked_sha.as_deref(),
            Some("branch-sha")
        );
        let clean_sent = fake.fake.pull_request_requests();
        let clean_body = clean_sent[1]["body"].as_str().expect("clean body");
        assert!(!clean_body.contains("Protected files changed"));
        assert_eq!(
            clean_body,
            format!("Clean body\n\n{}", footer_line("Protected clean", None))
        );
        let hit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'pull_request.protected_paths_hit'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts hits");
        assert_eq!(hit_count, 1);
        let compare_tokens: Vec<Value> = fake
            .fake
            .access_token_requests()
            .into_iter()
            .filter(|request| request["permissions"] == json!({"contents": "read"}))
            .collect();
        assert_eq!(compare_tokens.len(), 2, "{compare_tokens:?}");
        assert_eq!(compare_tokens[0]["repositories"], json!(["repo"]));
        assert_eq!(
            compare_tokens[0]["permissions"],
            json!({"contents": "read"})
        );
    }

    #[tokio::test]
    async fn only_added_test_lines_pass_but_removed_and_renamed_files_hit() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        fake.fake.set_compare_files(
            REPO,
            "main",
            "feature",
            vec![
                compare_file("tests/new.rs", "added", None, 30, 0),
                compare_file("tests/changed.rs", "modified", None, 2, 1),
                compare_file("tests/removed.rs", "removed", None, 0, 0),
                compare_file("src/new.rs", "renamed", Some("tests/old.rs"), 0, 0),
            ],
        );
        let goal = create_goal(&env, "Rename and remove").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Remove tests"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        assert_eq!(body["draft"], true);
        let paths: Vec<&str> = body["protected_files"]
            .as_array()
            .expect("protected")
            .iter()
            .map(|file| file["path"].as_str().expect("path"))
            .collect();
        assert_eq!(
            paths,
            vec!["tests/changed.rs", "tests/removed.rs", "src/new.rs"]
        );
        let files = body["protected_files"].as_array().expect("protected");
        assert_eq!(files[1]["removed"], true);
        assert_eq!(files[2]["previous_path"], "tests/old.rs");
        let detail =
            latest_audit_detail(&env, "pull_request.protected_paths_hit", &goal.to_string()).await;
        assert_eq!(detail["files"][0]["path"], "tests/changed.rs");
        assert_eq!(detail["files"][0]["additions"], 2);
        assert_eq!(detail["files"][0]["deletions"], 1);
        assert_eq!(detail["files"][1]["removed"], true);
        assert_eq!(detail["files"][2]["previous_path"], "tests/old.rs");
    }

    #[tokio::test]
    async fn allow_skips_the_comparison_entirely() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        fake.fake.set_compare_files(
            REPO,
            "main",
            "feature",
            vec![compare_file("tests/a.rs", "modified", None, 1, 2)],
        );
        set_protected_paths(
            &env,
            ProtectedPaths {
                rules: ProtectedPaths::recommended().rules,
                on_match: Decision::Allow,
            },
        )
        .await;
        fake.fake.fail_next_request("/compare", 500);
        let goal = create_goal(&env, "Guard off").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Allowed"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        assert_eq!(body["draft"], false);
        assert_eq!(body["protected_files"], json!([]));
        let id: PullRequestId = body["id"].as_str().expect("id").parse().expect("parses");
        let record = goal_record(&env, goal, id).await;
        assert_eq!(record.protected_checked_sha, None);
        assert!(
            fake.fake
                .requests()
                .iter()
                .all(|request| !request.path.contains("/compare"))
        );
        let token_requests = fake.fake.access_token_requests();
        assert_eq!(
            token_requests.len(),
            2,
            "only read and pull request tokens: {token_requests:?}"
        );
        let hits: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'pull_request.protected_paths_hit'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts hits");
        assert_eq!(hits, 0);
    }

    #[tokio::test]
    async fn cut_off_file_list_counts_as_hit() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let files: Vec<Value> = (0..300)
            .map(|index| compare_file(&format!("docs/file-{index:03}.md"), "modified", None, 1, 0))
            .collect();
        fake.fake.set_compare_files(REPO, "main", "feature", files);
        let goal = create_goal(&env, "Cut off").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Too many files"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        assert_eq!(body["draft"], true);
        assert_eq!(body["protected_files"][0]["path"], CUTOFF_FILE_PATH);
        let sent = fake.fake.pull_request_requests();
        assert!(
            sent[0]["body"]
                .as_str()
                .expect("body")
                .contains("cut off at 300 files")
        );
        let detail =
            latest_audit_detail(&env, "pull_request.protected_paths_hit", &goal.to_string()).await;
        assert_eq!(detail["files"][0]["path"], CUTOFF_FILE_PATH);
    }

    #[tokio::test]
    async fn comparison_error_fails_open_with_clear_message_and_no_record() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        fake.fake.fail_next_request("/compare", 500);
        let goal = create_goal(&env, "Compare fails").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Broken compare"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains("could not check protected files on github"),
            "{body}"
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM goal_pull_requests")
            .fetch_one(env.db.pool())
            .await
            .expect("counts records");
        assert_eq!(count, 0);
        assert!(fake.fake.pull_request_requests().is_empty());
    }

    #[tokio::test]
    async fn person_pull_request_under_deny_becomes_draft_not_refused() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        fake.fake.set_compare_files(
            REPO,
            "main",
            "feature",
            vec![compare_file(
                ".github/workflows/ci.yml",
                "modified",
                None,
                1,
                1,
            )],
        );
        set_protected_paths(
            &env,
            ProtectedPaths {
                on_match: Decision::Deny,
                ..ProtectedPaths::recommended()
            },
        )
        .await;
        let goal = create_goal(&env, "Person under deny").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature", "title": "Person PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        assert_eq!(body["draft"], true);
        assert_eq!(
            body["protected_files"][0]["path"],
            ".github/workflows/ci.yml"
        );
        let detail =
            latest_audit_detail(&env, "pull_request.protected_paths_hit", &goal.to_string()).await;
        assert_eq!(detail["on_match"], "deny");
        assert_eq!(detail["outcome"], "draft");
        let refused: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'pull_request.open_refused'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("counts refusals");
        assert_eq!(refused, 0);
    }

    #[tokio::test]
    async fn branch_names_with_slashes_are_encoded_in_compare() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["feature/deep"]);
        fake.fake.set_compare_files(
            REPO,
            "main",
            "feature/deep",
            vec![compare_file("tests/a.rs", "modified", None, 1, 1)],
        );
        let goal = create_goal(&env, "Slashed branch").await;
        let (status, body) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "feature/deep", "title": "Slashed"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {body}");
        assert_eq!(body["draft"], true);
        let compare_path = fake
            .fake
            .requests()
            .into_iter()
            .map(|request| request.path)
            .find(|path| path.contains("/compare/"))
            .expect("compare request");
        assert!(
            compare_path.contains("main...feature%2Fdeep"),
            "{compare_path}"
        );
    }

    #[tokio::test]
    async fn later_push_adds_hit_comments_once_wakes_and_does_not_repeat() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake.add_repository(REPO, 901, "main", &["feature"]);
        let goal = create_goal(&env, "Push hit").await;
        create_task(&env, goal, "Change CI").await;
        let (status, opened) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({
                "repository": REPO,
                "head": "feature",
                "title": "Push hit PR",
                "task": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {opened}");
        let id: PullRequestId = opened["id"].as_str().expect("id").parse().expect("parses");
        let pulls = fake.fake.pull_requests();
        let node_id = pulls[0].node_id.clone();
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let mut now = OffsetDateTime::now_utc() + TimeDuration::seconds(1);
        poller.set_time(now);
        poller.poll_once().await.expect("initial poll");
        assert!(fake.fake.pull_request_comments(REPO, 1).is_empty());
        let compare_count = fake
            .fake
            .requests()
            .iter()
            .filter(|request| request.path.contains("/compare/"))
            .count();
        assert_eq!(compare_count, 1, "only the opening comparison");

        fake.fake.set_branch_head(REPO, "feature", "push-one");
        fake.fake.update_pull_request(&node_id, |pull| {
            pull.head_sha = "push-one".to_owned();
        });
        fake.fake.set_compare_files(
            REPO,
            "main",
            "feature",
            vec![json!({
                "filename": ".github/workflows/ci.yml",
                "status": "modified",
                "additions": 3,
                "deletions": 1,
                "patch": "SECRET_DIFF_CONTENT",
            })],
        );
        now += TimeDuration::seconds(61);
        poller.set_time(now);
        poller.poll_once().await.expect("push poll");
        let comments = fake.fake.pull_request_comments(REPO, 1);
        assert_eq!(comments.len(), 1);
        assert!(
            comments[0]
                .body
                .contains("`.github/workflows/ci.yml` (+3, -1)")
        );
        assert!(!comments[0].body.contains("SECRET_DIFF_CONTENT"));
        assert_eq!(
            wakeup_lines(&env, goal).await,
            vec![
                "T-1's pull request acme/repo#1: changes protected files: `.github/workflows/ci.yml` (+3, -1)"
                    .to_owned()
            ]
        );
        let record = goal_record(&env, goal, id).await;
        assert_eq!(record.protected_checked_sha.as_deref(), Some("push-one"));
        assert_eq!(record.protected_files.len(), 1);
        let detail =
            latest_audit_detail(&env, "pull_request.protected_paths_hit", &goal.to_string()).await;
        assert_eq!(detail["outcome"], "commented");
        assert_eq!(detail["head_sha"], "push-one");
        assert_eq!(detail["files"][0]["path"], ".github/workflows/ci.yml");
        assert_eq!(detail["files"][0]["additions"], 3);
        assert_eq!(detail["files"][0]["deletions"], 1);
        let audit_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit");
        assert!(
            audit_rows
                .iter()
                .all(|row| !row.contains("SECRET_DIFF_CONTENT"))
        );

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        poller.poll_once().await.expect("repeat poll");
        assert_eq!(fake.fake.pull_request_comments(REPO, 1).len(), 1);
        assert_eq!(wakeup_lines(&env, goal).await.len(), 1);
        let compare_after = fake
            .fake
            .requests()
            .iter()
            .filter(|request| request.path.contains("/compare/"))
            .count();
        assert_eq!(compare_after, 2, "one compare for the changed head");

        for (sha, status, comments) in [("push-two", "modified", 1), ("push-three", "removed", 2)] {
            fake.fake.set_branch_head(REPO, "feature", sha);
            fake.fake.update_pull_request(&node_id, |pull| {
                pull.head_sha = sha.to_owned();
            });
            fake.fake.set_compare_files(
                REPO,
                "main",
                "feature",
                vec![compare_file(".github/workflows/ci.yml", status, None, 0, 9)],
            );
            now += TimeDuration::seconds(61);
            poller.set_time(now);
            poller.poll_once().await.expect("later poll");
            assert_eq!(
                fake.fake.pull_request_comments(REPO, 1).len(),
                comments,
                "after {sha}"
            );
        }
    }

    #[test]
    fn a_path_cannot_leave_its_code_span() {
        assert_eq!(code_span("tests/@a_b.rs"), "`tests/@a_b.rs`");
        assert_eq!(code_span("a` @b `c"), "`` a` @b `c ``");
        assert_eq!(code_span("a\n@b"), "`a\\u{a}@b`");
    }

    #[tokio::test]
    async fn failed_push_comparison_is_retried_without_blocking_other_pull_requests() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository("acme/one", 911, "main", &["feature"]);
        fake.fake
            .add_repository("acme/two", 912, "main", &["feature"]);
        let goal = create_goal(&env, "Retry compare").await;
        for repo in ["acme/one", "acme/two"] {
            let (status, body) = post_open(
                &env,
                goal,
                &env.owner_key,
                json!({"repository": repo, "head": "feature", "title": repo}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "response was {body}");
        }
        let pulls = fake.fake.pull_requests();
        let one_pull = pulls
            .iter()
            .find(|pull| pull.repository == "acme/one")
            .expect("one");
        let two_pull = pulls
            .iter()
            .find(|pull| pull.repository == "acme/two")
            .expect("two");
        let one = one_pull.node_id.clone();
        let two = two_pull.node_id.clone();
        let one_number = one_pull.number;
        let two_number = two_pull.number;
        fake.fake.update_pull_request(&one, |pull| {
            pull.head_sha = "push-one".to_owned();
        });
        fake.fake.update_pull_request(&two, |pull| {
            pull.head_sha = "push-two".to_owned();
        });
        fake.fake.set_compare_files(
            "acme/one",
            "main",
            "feature",
            vec![compare_file("tests/one.rs", "modified", None, 1, 1)],
        );
        fake.fake.set_compare_files(
            "acme/two",
            "main",
            "feature",
            vec![compare_file("tests/two.rs", "modified", None, 2, 2)],
        );
        fake.fake.fail_next_request("acme/one/compare", 500);
        let poller = PullRequestPoller::new(
            env.state.github_store(),
            GoalPullRequestStore::new(env.db.clone()),
            env.state.audit.clone(),
        );
        let mut now = OffsetDateTime::now_utc() + TimeDuration::seconds(1);
        poller.set_time(now);
        poller.poll_once().await.expect("first push poll");
        assert!(
            fake.fake
                .pull_request_comments("acme/one", one_number)
                .is_empty()
        );
        assert_eq!(
            fake.fake
                .pull_request_comments("acme/two", two_number)
                .len(),
            1
        );
        let records = GoalPullRequestStore::new(env.db.clone())
            .list_for_goal(env.org, goal)
            .await
            .expect("lists pulls");
        let one_record = records
            .iter()
            .find(|record| record.repository == "acme/one")
            .expect("one record");
        assert_eq!(
            one_record.protected_checked_sha.as_deref(),
            Some("branch-sha")
        );
        let wakes = wakeup_lines(&env, goal).await;
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0].contains("tests/two.rs"), "{wakes:?}");

        now += TimeDuration::seconds(61);
        poller.set_time(now);
        poller.poll_once().await.expect("retry push poll");
        assert_eq!(
            fake.fake
                .pull_request_comments("acme/one", one_number)
                .len(),
            1
        );
        assert_eq!(
            fake.fake
                .pull_request_comments("acme/two", two_number)
                .len(),
            1
        );
        let wakes = wakeup_lines(&env, goal).await;
        assert_eq!(wakes.len(), 2);
        assert!(wakes.iter().any(|line| line.contains("tests/one.rs")));
        let records = GoalPullRequestStore::new(env.db.clone())
            .list_for_goal(env.org, goal)
            .await
            .expect("lists pulls");
        let one_record = records
            .iter()
            .find(|record| record.repository == "acme/one")
            .expect("one record");
        assert_eq!(
            one_record.protected_checked_sha.as_deref(),
            Some("push-one")
        );
    }

    #[tokio::test]
    async fn organisation_rules_reset_and_other_org_isolation_apply() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        link_github(&env, &fake, false).await;
        fake.fake
            .add_repository(REPO, 901, "main", &["one", "two", "three"]);
        for head in ["one", "two"] {
            fake.fake.set_compare_files(
                REPO,
                "main",
                head,
                vec![compare_file("docs/guide.md", "modified", None, 1, 1)],
            );
        }
        fake.fake.set_compare_files(
            REPO,
            "main",
            "three",
            vec![compare_file("docs/guide.md", "modified", None, 1, 1)],
        );
        set_protected_paths(
            &env,
            ProtectedPaths {
                rules: vec![ProtectedPath {
                    pattern: "docs/**".to_owned(),
                    allow_additions: false,
                }],
                on_match: Decision::Ask,
            },
        )
        .await;
        let goal = create_goal(&env, "Own rules").await;
        let (status, own) = post_open(
            &env,
            goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "one", "title": "Own rule hit"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {own}");
        assert_eq!(own["draft"], true);
        assert_eq!(own["protected_files"][0]["path"], "docs/guide.md");

        let reset = PolicyStore::new(env.db.clone())
            .reset_org_protected_paths_audited(
                env.org,
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("resets rules");
        assert!(reset.is_default);
        let second_goal = create_goal(&env, "After reset").await;
        let (status, reset_pr) = post_open(
            &env,
            second_goal,
            &env.owner_key,
            json!({"repository": REPO, "head": "two", "title": "After reset"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {reset_pr}");
        assert_eq!(reset_pr["draft"], false);
        assert_eq!(reset_pr["protected_files"], json!([]));

        set_protected_paths(
            &env,
            ProtectedPaths {
                rules: vec![ProtectedPath {
                    pattern: "docs/**".to_owned(),
                    allow_additions: false,
                }],
                on_match: Decision::Deny,
            },
        )
        .await;
        fake.fake
            .add_installation(FakeInstallation::org(7002, 502, "globex-github", None));
        env.state
            .github_store()
            .link_installation_audited(
                NewGithubInstallation {
                    installation_id: 7002,
                    org_id: env.other_org,
                    account_id: 502,
                    account_login: "globex-github".to_owned(),
                    account_kind: GithubAccountKind::Organization,
                    suspended_at: None,
                    linked_by: env.other_user,
                },
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("links other installation");
        let other_goal = GoalStore::new(env.db.clone())
            .create_audited(
                env.other_org,
                AuditActor::System,
                env.other_user,
                NewGoal {
                    project_id: env.other_project,
                    name: "Other org goal".to_owned(),
                    visibility: GoalVisibility::Private,
                    minion_id: None,
                    image: None,
                    orchestrator_model: None,
                    default_placement: Placement::Fresh,
                    max_agents: 5,
                    max_cost_micros: None,
                    max_run_cost_micros: None,
                },
                &AuditContext::default(),
            )
            .await
            .expect("creates other goal")
            .id;
        let (status, other) = post_open(
            &env,
            other_goal,
            &env.other_org_key,
            json!({"repository": REPO, "head": "three", "title": "Other org PR"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {other}");
        assert_eq!(other["draft"], false);
        assert_eq!(other["protected_files"], json!([]));
    }
}
