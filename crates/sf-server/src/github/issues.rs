//! Creating GitHub issues and comments from goal tools.

use serde_json::{Value, json};
use sf_core::{
    ids::{GoalId, GoalTaskId, OrgId, SessionId},
    store::{StoreError, StoreResult},
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, AuditLog, GoalError, GoalGithubIssueKind,
    GoalGithubIssueRecord, GoalGithubIssueStore, NewGoalGithubIssue,
};
use time::{Duration as TimeDuration, OffsetDateTime, format_description::well_known::Rfc3339};

use super::{
    client::{GithubClient, GithubError, InstallationAccessToken, IssueRequestError},
    jwt::sign_app_jwt,
};
use crate::{audit::record_now, http::AppState};

/// Maximum issue title length in characters.
pub(crate) const MAX_ISSUE_TITLE_CHARS: usize = 256;
/// Maximum issue or comment body length in characters.
pub(crate) const MAX_ISSUE_BODY_CHARS: usize = 65_536;
/// Maximum labels accepted on one issue.
pub(crate) const MAX_ISSUE_LABELS: usize = 10;
/// Maximum length of one label in characters.
pub(crate) const MAX_LABEL_CHARS: usize = 50;
/// Issues one goal may create in a rolling 24 hours.
pub(crate) const ISSUE_LIMIT_24H: i64 = 20;
/// Comments one goal may post in a rolling 24 hours.
pub(crate) const COMMENT_LIMIT_24H: i64 = 100;
const RESERVATION_TTL: TimeDuration = TimeDuration::minutes(5);
const ISSUES_PERMISSION_MESSAGE: &str = "the GitHub App does not have the issues permission; an instance admin must add \"Issues: read and write\" in the app's settings on GitHub and the organisation must accept it";
const UNKNOWN_OUTCOME_MESSAGE: &str =
    "could not reach GitHub; the issue may or may not exist, check the repository before retrying";

/// Input fields for creating an issue.
#[derive(Debug, Clone)]
pub(crate) struct CreateIssueInput {
    /// Repository full name, `owner/name`.
    pub repository: String,
    /// Issue title.
    pub title: String,
    /// Optional issue body.
    pub body: Option<String>,
    /// Optional labels.
    pub labels: Vec<String>,
}

/// Input fields for commenting on an issue or pull request.
#[derive(Debug, Clone)]
pub(crate) struct CommentIssueInput {
    /// Repository full name, `owner/name`.
    pub repository: String,
    /// Issue or pull request number.
    pub number: i32,
    /// Comment body.
    pub body: String,
}

/// Errors from creating an issue or comment.
#[derive(Debug, thiserror::Error)]
pub(crate) enum IssueError {
    /// The server refused before or instead of calling GitHub.
    #[error("{message}")]
    Refused {
        /// Machine reason code.
        reason: &'static str,
        /// Plain sentence for people and models.
        message: String,
    },
    /// GitHub definitively refused the request with a 4xx response.
    #[error("{message}")]
    GithubRefused {
        /// GitHub's message.
        message: String,
    },
    /// A timeout, lost connection or 5xx left the outcome unknown.
    #[error("{UNKNOWN_OUTCOME_MESSAGE}")]
    UnknownOutcome,
    /// The input was invalid.
    #[error("{0}")]
    BadRequest(String),
    /// A goal operation conflicted with current state.
    #[error("{0}")]
    Conflict(String),
    /// The server could not reach GitHub or read its App credentials.
    #[error("{0}")]
    Github(String),
    /// Storage failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<GoalError> for IssueError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::Conflict("not found".to_owned()),
            GoalError::Conflict(message) => Self::Conflict(message),
            GoalError::BadRequest(message) => Self::BadRequest(message),
            GoalError::Store(error) => Self::Store(error),
        }
    }
}

impl From<StoreError> for IssueError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Plain sentence shown for a timeout, lost connection or 5xx.
#[must_use]
pub(crate) fn unknown_outcome_message() -> &'static str {
    UNKNOWN_OUTCOME_MESSAGE
}

fn refusal_message(reason: &str) -> String {
    match reason {
        "no_installation" => "the organisation has no linked GitHub installation".to_owned(),
        "installation_suspended" => "the GitHub installation is suspended".to_owned(),
        "repository_not_covered" => {
            "the GitHub installation does not cover this repository".to_owned()
        }
        "issues_permission_missing" => ISSUES_PERMISSION_MESSAGE.to_owned(),
        "issue_limit_reached" => {
            format!("a goal can create at most {ISSUE_LIMIT_24H} issues in any rolling 24 hours")
        }
        "comment_limit_reached" => {
            format!("a goal can post at most {COMMENT_LIMIT_24H} comments in any rolling 24 hours")
        }
        _ => reason.replace('_', " "),
    }
}

fn validate_repository(raw: &str) -> Result<(String, String), IssueError> {
    let trimmed = raw.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(IssueError::BadRequest(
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
        return Err(IssueError::BadRequest(
            "repository must be owner/name".to_owned(),
        ));
    }
    Ok((owner.to_owned(), name.to_owned()))
}

fn validate_title(raw: &str) -> Result<String, IssueError> {
    let title = raw.trim();
    let chars = title.chars().count();
    if chars == 0 || chars > MAX_ISSUE_TITLE_CHARS {
        return Err(IssueError::BadRequest(format!(
            "title must be between 1 and {MAX_ISSUE_TITLE_CHARS} characters"
        )));
    }
    Ok(title.to_owned())
}

fn validate_body(raw: &str, required_non_empty: bool) -> Result<(), IssueError> {
    if required_non_empty && raw.trim().is_empty() {
        return Err(IssueError::BadRequest("body must not be empty".to_owned()));
    }
    if raw.chars().count() > MAX_ISSUE_BODY_CHARS {
        return Err(IssueError::BadRequest(format!(
            "body must be at most {MAX_ISSUE_BODY_CHARS} characters"
        )));
    }
    Ok(())
}

fn validate_labels(labels: &[String]) -> Result<(), IssueError> {
    if labels.len() > MAX_ISSUE_LABELS {
        return Err(IssueError::BadRequest(format!(
            "at most {MAX_ISSUE_LABELS} labels are allowed"
        )));
    }
    if labels
        .iter()
        .any(|label| label.chars().count() > MAX_LABEL_CHARS)
    {
        return Err(IssueError::BadRequest(format!(
            "each label must be at most {MAX_LABEL_CHARS} characters"
        )));
    }
    Ok(())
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
) -> Result<(), IssueError> {
    record_now(
        audit,
        Some(org),
        actor,
        AuditAction::GithubIssueRefused,
        &goal_id.to_string(),
        json!({
            "reason": reason,
            "repository": repository,
        }),
        context,
    )
    .await
    .map(|_| ())
    .map_err(IssueError::Store)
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

struct IssueAccess {
    client: GithubClient,
    owner: String,
    repo: String,
    repository: String,
    issue_token: InstallationAccessToken,
}

#[allow(clippy::too_many_arguments)]
async fn authorize_access(
    state: &AppState,
    org: OrgId,
    goal_id: GoalId,
    owner: String,
    repo_name: String,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<IssueAccess, IssueError> {
    let requested_repository = format!("{owner}/{repo_name}");
    let github = state.github_store();
    let Some(installation) = github.installation_for_org(org).await? else {
        audit_refusal(
            &state.audit,
            org,
            goal_id,
            actor,
            context,
            "no_installation",
            &requested_repository,
        )
        .await?;
        return Err(IssueError::Refused {
            reason: "no_installation",
            message: refusal_message("no_installation"),
        });
    };
    if installation.suspended_at.is_some() {
        audit_refusal(
            &state.audit,
            org,
            goal_id,
            actor,
            context,
            "installation_suspended",
            &requested_repository,
        )
        .await?;
        return Err(IssueError::Refused {
            reason: "installation_suspended",
            message: refusal_message("installation_suspended"),
        });
    }
    let Some(credentials) = github.credentials().await? else {
        return Err(IssueError::Github(
            "the github app is not configured".to_owned(),
        ));
    };
    let now = OffsetDateTime::now_utc();
    let client = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)
        .map_err(|error| IssueError::Github(error.to_string()))?;
    let app_jwt = sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)
        .map_err(|error| IssueError::Github(error.to_string()))?;
    let read_token = client
        .create_read_installation_token(&app_jwt, installation.installation_id)
        .await
        .map_err(|error| IssueError::Github(error.to_string()))?;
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
                goal_id,
                actor,
                context,
                "repository_not_covered",
                &requested_repository,
            )
            .await?;
            return Err(IssueError::Refused {
                reason: "repository_not_covered",
                message: refusal_message("repository_not_covered"),
            });
        }
        Err(error) => return Err(IssueError::Github(error.to_string())),
    };
    let (repo_owner, repo_path) = repository
        .full_name
        .split_once('/')
        .ok_or_else(|| IssueError::Github("github returned an invalid repository".to_owned()))?;
    let issue_token = match client
        .create_issue_token(
            &app_jwt,
            installation.installation_id,
            &repository.full_name,
        )
        .await
    {
        Ok(token) => token,
        Err(GithubError::Status(422)) => {
            audit_refusal(
                &state.audit,
                org,
                goal_id,
                actor,
                context,
                "issues_permission_missing",
                &repository.full_name,
            )
            .await?;
            return Err(IssueError::Refused {
                reason: "issues_permission_missing",
                message: refusal_message("issues_permission_missing"),
            });
        }
        Err(error) => return Err(IssueError::Github(error.to_string())),
    };
    record_token_issued(
        &state.audit,
        org,
        installation.installation_id,
        json!({"issues": "write"}),
        Some(&repository.full_name),
        issue_token.expires_at,
    )
    .await?;
    Ok(IssueAccess {
        client,
        owner: repo_owner.to_owned(),
        repo: repo_path.to_owned(),
        repository: repository.full_name,
        issue_token,
    })
}

/// Creates a GitHub issue for a goal and records it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_issue(
    state: &AppState,
    org: OrgId,
    goal_id: GoalId,
    input: CreateIssueInput,
    session_id: SessionId,
    task_id: Option<GoalTaskId>,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<GoalGithubIssueRecord, IssueError> {
    let (owner, repo_name) = validate_repository(&input.repository)?;
    let title = validate_title(&input.title)?;
    if let Some(body) = input.body.as_deref() {
        validate_body(body, false)?;
    }
    validate_labels(&input.labels)?;
    let requested_repository = format!("{owner}/{repo_name}");
    let store = GoalGithubIssueStore::new(state.db.clone());
    let now = OffsetDateTime::now_utc();
    let Some(reservation_id) = store
        .reserve(
            goal_id,
            GoalGithubIssueKind::Issue,
            ISSUE_LIMIT_24H,
            now - TimeDuration::hours(24),
            now,
            now + RESERVATION_TTL,
        )
        .await?
    else {
        audit_refusal(
            &state.audit,
            org,
            goal_id,
            actor,
            context,
            "issue_limit_reached",
            &requested_repository,
        )
        .await?;
        return Err(IssueError::Refused {
            reason: "issue_limit_reached",
            message: refusal_message("issue_limit_reached"),
        });
    };
    let access = match authorize_access(state, org, goal_id, owner, repo_name, actor, context).await
    {
        Ok(access) => access,
        Err(error) => {
            store.release_reservation(goal_id, reservation_id).await?;
            return Err(error);
        }
    };
    let issue = match access
        .client
        .create_issue(
            &access.issue_token.token,
            &access.owner,
            &access.repo,
            &title,
            input.body.as_deref(),
            &input.labels,
        )
        .await
    {
        Ok(issue) => issue,
        Err(error) => {
            store.release_reservation(goal_id, reservation_id).await?;
            return Err(match error {
                IssueRequestError::Refused { message } => IssueError::GithubRefused { message },
                IssueRequestError::Unknown(_) => IssueError::UnknownOutcome,
            });
        }
    };
    let record = store
        .record_reserved_audited(
            actor,
            context,
            NewGoalGithubIssue {
                org_id: org,
                goal_id,
                session_id,
                task_id,
                kind: GoalGithubIssueKind::Issue,
                repository: access.repository,
                number: issue.number,
                url: issue.url,
                title: Some(issue.title),
                created_at: OffsetDateTime::now_utc(),
            },
            reservation_id,
        )
        .await?;
    Ok(record)
}

/// Comments on a GitHub issue or pull request for a goal and records it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn comment_on_issue(
    state: &AppState,
    org: OrgId,
    goal_id: GoalId,
    input: CommentIssueInput,
    session_id: SessionId,
    task_id: Option<GoalTaskId>,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<GoalGithubIssueRecord, IssueError> {
    let (owner, repo_name) = validate_repository(&input.repository)?;
    if input.number <= 0 {
        return Err(IssueError::BadRequest(
            "number must be a positive integer".to_owned(),
        ));
    }
    validate_body(&input.body, true)?;
    let requested_repository = format!("{owner}/{repo_name}");
    let store = GoalGithubIssueStore::new(state.db.clone());
    let now = OffsetDateTime::now_utc();
    let Some(reservation_id) = store
        .reserve(
            goal_id,
            GoalGithubIssueKind::Comment,
            COMMENT_LIMIT_24H,
            now - TimeDuration::hours(24),
            now,
            now + RESERVATION_TTL,
        )
        .await?
    else {
        audit_refusal(
            &state.audit,
            org,
            goal_id,
            actor,
            context,
            "comment_limit_reached",
            &requested_repository,
        )
        .await?;
        return Err(IssueError::Refused {
            reason: "comment_limit_reached",
            message: refusal_message("comment_limit_reached"),
        });
    };
    let access = match authorize_access(state, org, goal_id, owner, repo_name, actor, context).await
    {
        Ok(access) => access,
        Err(error) => {
            store.release_reservation(goal_id, reservation_id).await?;
            return Err(error);
        }
    };
    let comment = match access
        .client
        .create_issue_comment(
            &access.issue_token.token,
            &access.owner,
            &access.repo,
            input.number,
            &input.body,
        )
        .await
    {
        Ok(comment) => comment,
        Err(error) => {
            store.release_reservation(goal_id, reservation_id).await?;
            return Err(match error {
                IssueRequestError::Refused { message } => IssueError::GithubRefused { message },
                IssueRequestError::Unknown(_) => IssueError::UnknownOutcome,
            });
        }
    };
    let record = store
        .record_reserved_audited(
            actor,
            context,
            NewGoalGithubIssue {
                org_id: org,
                goal_id,
                session_id,
                task_id,
                kind: GoalGithubIssueKind::Comment,
                repository: access.repository,
                number: input.number,
                url: comment.url,
                title: None,
                created_at: OffsetDateTime::now_utc(),
            },
            reservation_id,
        )
        .await?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_enforces_title_body_and_label_limits() {
        assert!(validate_title("").is_err());
        assert!(validate_title(&"x".repeat(MAX_ISSUE_TITLE_CHARS)).is_ok());
        assert!(validate_title(&"x".repeat(MAX_ISSUE_TITLE_CHARS + 1)).is_err());
        assert!(validate_body("", true).is_err());
        assert!(validate_body("   ", true).is_err());
        assert!(validate_body("ok", true).is_ok());
        assert!(validate_body("", false).is_ok());
        assert!(validate_body(&"x".repeat(MAX_ISSUE_BODY_CHARS), true).is_ok());
        assert!(validate_body(&"x".repeat(MAX_ISSUE_BODY_CHARS + 1), true).is_err());
        let labels = vec!["a".to_owned(); MAX_ISSUE_LABELS];
        assert!(validate_labels(&labels).is_ok());
        assert!(validate_labels(&vec!["a".to_owned(); MAX_ISSUE_LABELS + 1]).is_err());
        assert!(validate_labels(&["x".repeat(MAX_LABEL_CHARS)]).is_ok());
        assert!(validate_labels(&["x".repeat(MAX_LABEL_CHARS + 1)]).is_err());
    }
}
