//! Polling GitHub repository events for goal schedules.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde_json::json;
use sf_core::{ids::OrgId, store::StoreError};
use sf_db::{
    AuditAction, AuditActor, AuditContext, GithubEventKind, GithubScheduleCursor,
    GithubScheduleEvent, GithubSchedulePoll, GoalError, GoalScheduleStore,
    goal_schedules::ScheduleFireAttempt,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{
    client::{GithubCheckRun, GithubClient, GithubError, InstallationAccessToken},
    jwt::sign_app_jwt,
};
use crate::{audit::record_now, goals::ScheduleRunner, http::AppState};

const POLL_INTERVAL: Duration = Duration::from_secs(120);
const POLL_LEASE: time::Duration = time::Duration::minutes(5);
const MAX_EVENTS_PER_PASS: usize = 5;
const TOKEN_REFRESH_MARGIN: time::Duration = time::Duration::minutes(5);

type TokenCache = Arc<Mutex<HashMap<i64, InstallationAccessToken>>>;

/// Errors from resolving GitHub access or polling a schedule.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ScheduleGithubError {
    /// Access was refused; the reason matches the issue and pull request tools.
    #[error("{message}")]
    Refused {
        /// Machine reason code.
        reason: &'static str,
        /// Plain sentence for people and models.
        message: String,
    },
    /// GitHub or the App credentials could not be reached or read.
    #[error("{0}")]
    Github(String),
    /// Storage failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for ScheduleGithubError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<GoalError> for ScheduleGithubError {
    fn from(error: GoalError) -> Self {
        match error {
            GoalError::NotFound => Self::Store(StoreError::NotFound),
            GoalError::Conflict(message) | GoalError::BadRequest(message) => {
                Self::Store(StoreError::Conflict(message))
            }
            GoalError::Store(error) => Self::Store(error),
        }
    }
}

fn refusal(reason: &'static str) -> ScheduleGithubError {
    ScheduleGithubError::Refused {
        reason,
        message: refusal_message(reason),
    }
}

fn refusal_message(reason: &str) -> String {
    match reason {
        "no_installation" => "the organisation has no linked GitHub installation".to_owned(),
        "installation_suspended" => "the GitHub installation is suspended".to_owned(),
        "repository_not_covered" => {
            "the GitHub installation does not cover this repository".to_owned()
        }
        _ => reason.replace('_', " "),
    }
}

fn github_error(error: GithubError) -> ScheduleGithubError {
    ScheduleGithubError::Github(error.to_string())
}

struct ResolvedRepository {
    full_name: String,
    default_branch: String,
}

struct GithubAccess {
    client: GithubClient,
    token: String,
    repository: ResolvedRepository,
}

async fn record_token_issued(
    state: &AppState,
    org: OrgId,
    installation_id: i64,
    expires_at: OffsetDateTime,
) -> Result<(), ScheduleGithubError> {
    let expires = expires_at
        .format(&Rfc3339)
        .unwrap_or_else(|_| expires_at.to_string());
    record_now(
        &state.audit,
        Some(org),
        AuditActor::System,
        AuditAction::GithubTokenIssued,
        &installation_id.to_string(),
        json!({
            "installation_id": installation_id,
            "permissions": {
                "issues": "read",
                "pull_requests": "read",
                "checks": "read",
            },
            "expires_at": expires,
        }),
        &AuditContext::default(),
    )
    .await?;
    Ok(())
}

async fn find_repository_by_name(
    client: &GithubClient,
    token: &str,
    repository_name: &str,
) -> Result<Option<ResolvedRepository>, ScheduleGithubError> {
    let mut page = 1_u32;
    loop {
        let listing = client
            .list_installation_repositories(token, page, 100)
            .await
            .map_err(github_error)?;
        for repository in &listing.repositories {
            if repository
                .full_name
                .split_once('/')
                .is_some_and(|(_, name)| name == repository_name)
            {
                return Ok(Some(ResolvedRepository {
                    full_name: repository.full_name.clone(),
                    default_branch: repository.default_branch.clone(),
                }));
            }
        }
        let fetched = i64::from(page) * 100;
        if fetched >= listing.total_count || listing.repositories.is_empty() {
            return Ok(None);
        }
        page += 1;
    }
}

async fn resolve_access(
    state: &AppState,
    tokens: Option<&TokenCache>,
    org: OrgId,
    repository_name: &str,
    now: OffsetDateTime,
) -> Result<GithubAccess, ScheduleGithubError> {
    let github = state.github_store();
    let Some(installation) = github.installation_for_org(org).await? else {
        return Err(refusal("no_installation"));
    };
    if installation.suspended_at.is_some() {
        return Err(refusal("installation_suspended"));
    }
    let Some(credentials) = github.credentials().await? else {
        return Err(ScheduleGithubError::Github(
            "the github app is not configured".to_owned(),
        ));
    };
    let client = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)
        .map_err(github_error)?;
    let app_jwt = sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)
        .map_err(|error| ScheduleGithubError::Github(error.to_string()))?;
    let cached = tokens.and_then(|cache| {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&installation.installation_id)
            .filter(|token| token.expires_at - now > TOKEN_REFRESH_MARGIN)
            .cloned()
    });
    let token = match cached {
        Some(token) => token,
        None => {
            let minted = client
                .create_event_read_token(&app_jwt, installation.installation_id)
                .await
                .map_err(github_error)?;
            record_token_issued(state, org, installation.installation_id, minted.expires_at)
                .await?;
            if let Some(cache) = tokens {
                cache
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(installation.installation_id, minted.clone());
            }
            minted
        }
    };
    let repository = match client
        .get_repository(&token.token, &installation.account_login, repository_name)
        .await
    {
        Ok(repository) => ResolvedRepository {
            full_name: repository.full_name,
            default_branch: repository.default_branch,
        },
        Err(GithubError::Status(404)) => {
            match find_repository_by_name(&client, &token.token, repository_name).await? {
                Some(repository) => repository,
                None => return Err(refusal("repository_not_covered")),
            }
        }
        Err(error) => return Err(github_error(error)),
    };
    Ok(GithubAccess {
        client,
        token: token.token,
        repository,
    })
}

/// Checks the organisation's GitHub installation covers a repository.
pub(crate) async fn check_trigger_access(
    state: &AppState,
    org: OrgId,
    repository: &str,
) -> Result<(), ScheduleGithubError> {
    resolve_access(state, None, org, repository, OffsetDateTime::now_utc())
        .await
        .map(|_| ())
}

fn split_full_name(full_name: &str) -> Result<(String, String), ScheduleGithubError> {
    let Some((owner, repository)) = full_name.split_once('/') else {
        return Err(ScheduleGithubError::Github(
            "github returned an invalid repository".to_owned(),
        ));
    };
    if owner.is_empty() || repository.is_empty() || repository.contains('/') {
        return Err(ScheduleGithubError::Github(
            "github returned an invalid repository".to_owned(),
        ));
    }
    Ok((owner.to_owned(), repository.to_owned()))
}

struct FailedHead {
    sha: String,
    failed_checks: Vec<String>,
    url: String,
}

fn failed_head(runs: &[GithubCheckRun]) -> Option<FailedHead> {
    let failing: Vec<&GithubCheckRun> = runs
        .iter()
        .filter(|run| {
            run.status == "completed"
                && run.conclusion.as_deref().is_some_and(|conclusion| {
                    matches!(conclusion, "failure" | "timed_out" | "startup_failure")
                })
        })
        .collect();
    let first = *failing.first()?;
    let failed_checks = failing
        .iter()
        .filter(|run| run.head_sha == first.head_sha)
        .map(|run| run.name.clone())
        .collect();
    Some(FailedHead {
        sha: first.head_sha.clone(),
        failed_checks,
        url: first.url.clone(),
    })
}

/// Polls GitHub repository events for schedules and fires them.
pub(crate) struct GithubEventPoller {
    state: AppState,
    runner: ScheduleRunner,
    tokens: TokenCache,
}

impl GithubEventPoller {
    /// Creates a poller from control-plane state.
    #[must_use]
    pub(crate) fn new(state: AppState) -> Self {
        let runner = ScheduleRunner::new(state.clone());
        Self {
            state,
            runner,
            tokens: TokenCache::default(),
        }
    }

    fn store(&self) -> GoalScheduleStore {
        GoalScheduleStore::new(self.state.db.clone())
    }

    /// Polls every GitHub-triggered schedule once and returns how many runs fired.
    pub(crate) async fn poll_once(&self) -> Result<usize, GoalError> {
        let store = self.store();
        let schedules = store.github_poll_schedules().await?;
        let now = OffsetDateTime::now_utc();
        let mut fired = 0;
        for schedule in schedules {
            match self.poll_schedule(&schedule, now).await {
                Ok(count) => fired += count,
                Err(ScheduleGithubError::Refused { reason, .. }) => warn!(
                    schedule_id = %schedule.schedule_id,
                    reason,
                    "github schedule access refused"
                ),
                Err(ScheduleGithubError::Github(error)) => {
                    self.tokens
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clear();
                    warn!(
                        schedule_id = %schedule.schedule_id,
                        error = %error,
                        "github schedule poll failed"
                    );
                }
                Err(ScheduleGithubError::Store(error)) => warn!(
                    schedule_id = %schedule.schedule_id,
                    error = %error,
                    "github schedule poll failed"
                ),
            }
        }
        Ok(fired)
    }

    async fn poll_schedule(
        &self,
        poll: &GithubSchedulePoll,
        now: OffsetDateTime,
    ) -> Result<usize, ScheduleGithubError> {
        let store = self.store();
        let claim_now = OffsetDateTime::now_utc();
        let lease_until = claim_now + POLL_LEASE;
        if !store
            .claim_github_poll_lease(poll.schedule_id, claim_now, lease_until)
            .await?
        {
            return Ok(0);
        }
        let result = self.poll_claimed(poll, now).await;
        if let Err(error) = store
            .release_github_poll_lease(poll.schedule_id, lease_until)
            .await
        {
            return match result {
                Ok(_) => Err(ScheduleGithubError::from(error)),
                Err(original) => {
                    warn!(
                        schedule_id = %poll.schedule_id,
                        error = %error,
                        "failed to release github poll lease"
                    );
                    Err(original)
                }
            };
        }
        result
    }

    async fn poll_claimed(
        &self,
        poll: &GithubSchedulePoll,
        now: OffsetDateTime,
    ) -> Result<usize, ScheduleGithubError> {
        let access = resolve_access(
            &self.state,
            Some(&self.tokens),
            poll.org_id,
            &poll.github.repository,
            now,
        )
        .await?;
        let store = self.store();
        let Some(cursor) = store.github_cursor(poll.schedule_id).await? else {
            let baseline = self.baseline(&access, poll, now).await?;
            store.save_github_cursor(&baseline).await?;
            return Ok(0);
        };
        let mut cursor = cursor;
        let (owner, repository) = split_full_name(&access.repository.full_name)?;
        let wants_issue = poll.github.events.contains(&GithubEventKind::IssueOpened);
        let wants_pull = poll
            .github
            .events
            .contains(&GithubEventKind::PullRequestOpened);
        let wants_ci = poll.github.events.contains(&GithubEventKind::CiFailed);
        let mut candidates = Vec::new();
        if wants_issue || wants_pull {
            let items = access
                .client
                .list_repository_issues(&access.token, &owner, &repository)
                .await
                .map_err(github_error)?;
            let last_issue = cursor.last_issue_number.unwrap_or(0);
            let last_pull = cursor.last_pull_request_number.unwrap_or(0);
            let mut merged: Vec<(i64, bool, GithubScheduleEvent)> = Vec::new();
            for item in items {
                if item.pull_request {
                    if wants_pull && item.number > last_pull {
                        merged.push((
                            item.number,
                            true,
                            GithubScheduleEvent::PullRequestOpened {
                                repository: access.repository.full_name.clone(),
                                number: item.number,
                                title: item.title,
                                author: item.author,
                                url: item.url,
                            },
                        ));
                    }
                } else if wants_issue && item.number > last_issue {
                    merged.push((
                        item.number,
                        false,
                        GithubScheduleEvent::IssueOpened {
                            repository: access.repository.full_name.clone(),
                            number: item.number,
                            title: item.title,
                            author: item.author,
                            url: item.url,
                        },
                    ));
                }
            }
            merged.sort_by_key(|(number, is_pull, _)| (*number, *is_pull));
            candidates = merged;
        }
        let mut ci_failure = None;
        if wants_ci {
            let runs = access
                .client
                .list_check_runs(
                    &access.token,
                    &owner,
                    &repository,
                    &access.repository.default_branch,
                )
                .await
                .map_err(github_error)?;
            if let Some(failure) = failed_head(&runs)
                && Some(&failure.sha) != cursor.last_failed_sha.as_ref()
            {
                ci_failure = Some(failure);
            }
        }
        let mut handled = 0_usize;
        let mut fired = 0_usize;
        for (number, is_pull, event) in candidates {
            if handled >= MAX_EVENTS_PER_PASS {
                break;
            }
            let attempt = self
                .runner
                .run_github(poll.org_id, poll.goal_id, poll.schedule_id, &event)
                .await?;
            if !matches!(attempt, ScheduleFireAttempt::Fired(_)) {
                break;
            }
            handled += 1;
            fired += 1;
            if is_pull {
                cursor.last_pull_request_number =
                    Some(cursor.last_pull_request_number.unwrap_or(0).max(number));
            } else {
                cursor.last_issue_number = Some(cursor.last_issue_number.unwrap_or(0).max(number));
            }
        }
        if let Some(failure) = ci_failure
            && handled < MAX_EVENTS_PER_PASS
        {
            let event = GithubScheduleEvent::CiFailed {
                repository: access.repository.full_name.clone(),
                branch: access.repository.default_branch.clone(),
                commit: failure.sha.clone(),
                failed_checks: failure.failed_checks.clone(),
                url: failure.url.clone(),
            };
            let attempt = self
                .runner
                .run_github(poll.org_id, poll.goal_id, poll.schedule_id, &event)
                .await?;
            if matches!(attempt, ScheduleFireAttempt::Fired(_)) {
                fired += 1;
                cursor.last_failed_sha = Some(failure.sha);
            }
        }
        cursor.polled_at = now;
        store.save_github_cursor(&cursor).await?;
        Ok(fired)
    }

    async fn baseline(
        &self,
        access: &GithubAccess,
        poll: &GithubSchedulePoll,
        now: OffsetDateTime,
    ) -> Result<GithubScheduleCursor, ScheduleGithubError> {
        let (owner, repository) = split_full_name(&access.repository.full_name)?;
        let mut cursor = GithubScheduleCursor {
            schedule_id: poll.schedule_id,
            last_issue_number: None,
            last_pull_request_number: None,
            last_failed_sha: None,
            polled_at: now,
        };
        let wants_issue = poll.github.events.contains(&GithubEventKind::IssueOpened);
        let wants_pull = poll
            .github
            .events
            .contains(&GithubEventKind::PullRequestOpened);
        if wants_issue || wants_pull {
            let items = access
                .client
                .list_repository_issues(&access.token, &owner, &repository)
                .await
                .map_err(github_error)?;
            for item in items {
                if item.pull_request {
                    cursor.last_pull_request_number = Some(
                        cursor
                            .last_pull_request_number
                            .unwrap_or(0)
                            .max(item.number),
                    );
                } else {
                    cursor.last_issue_number =
                        Some(cursor.last_issue_number.unwrap_or(0).max(item.number));
                }
            }
        }
        if poll.github.events.contains(&GithubEventKind::CiFailed) {
            let runs = access
                .client
                .list_check_runs(
                    &access.token,
                    &owner,
                    &repository,
                    &access.repository.default_branch,
                )
                .await
                .map_err(github_error)?;
            if let Some(failure) = failed_head(&runs) {
                cursor.last_failed_sha = Some(failure.sha);
            }
        }
        Ok(cursor)
    }

    /// Polls every 120 seconds until `shutdown` is cancelled.
    pub(crate) async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = self.poll_once().await {
                warn!(error = %error, "github schedule poll pass failed");
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }
}
