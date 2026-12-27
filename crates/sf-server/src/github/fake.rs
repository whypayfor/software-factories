//! Fake GitHub server used by control-plane tests.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    fmt::Write as _,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{OriginalUri, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use serde_json::{Value, json};
use sf_db::GithubAccountKind;
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

use super::TEST_PRIVATE_KEY_PEM;

const DEFAULT_TOKEN: &str = "ghs-test-token";
const DEFAULT_EXPIRES_AT: &str = "2026-12-17T01:00:00Z";

/// A fake GitHub HTTP server recording requests.
#[derive(Clone)]
pub(crate) struct FakeGithub {
    inner: Arc<Mutex<FakeState>>,
    token_started: Arc<Notify>,
    token_release: Arc<Notify>,
    issue_list_started: Arc<Notify>,
    issue_list_release: Arc<Notify>,
}

#[derive(Default)]
struct FakeState {
    users: BTreeMap<String, FakeUser>,
    installations: BTreeMap<i64, FakeInstallation>,
    token_installations: BTreeMap<String, Vec<i64>>,
    memberships: BTreeMap<(String, String), String>,
    requests: Vec<RecordedRequest>,
    token_responses: VecDeque<FakeToken>,
    token_failures: VecDeque<u16>,
    access_token_requests: Vec<Value>,
    issued_tokens: BTreeSet<String>,
    repositories: Vec<Value>,
    repository_details: BTreeMap<String, (i64, String)>,
    repository_branches: BTreeMap<String, BTreeSet<String>>,
    branch_heads: BTreeMap<(String, String), String>,
    compare_files: BTreeMap<(String, String, String), Vec<Value>>,
    block_next_token: bool,
    block_next_issue_list: bool,
    pull_requests: Vec<FakePullRequest>,
    pull_request_outcomes: VecDeque<FakePullRequestOutcome>,
    pull_request_requests: Vec<Value>,
    next_pull_number: i32,
    issues: Vec<FakeIssue>,
    issue_outcomes: VecDeque<FakeIssueOutcome>,
    issue_requests: Vec<Value>,
    next_issue_number: i32,
    comments: Vec<FakeComment>,
    comment_outcomes: VecDeque<FakeIssueOutcome>,
    comment_requests: Vec<Value>,
    next_comment_id: i64,
    graphql_failures: VecDeque<u16>,
    graphql_rate: Option<(i64, i64, Option<i64>)>,
    request_failures: VecDeque<(String, u16)>,
    check_runs: BTreeMap<(String, String), Vec<FakeCheckRun>>,
    base_url: String,
}

#[derive(Clone)]
pub(crate) struct FakeUser {
    pub(crate) id: i64,
    pub(crate) login: String,
}

#[derive(Clone)]
pub(crate) struct FakeInstallation {
    pub(crate) id: i64,
    pub(crate) account_id: i64,
    pub(crate) account_login: String,
    pub(crate) kind: GithubAccountKind,
    pub(crate) suspended_at: Option<String>,
    pub(crate) issues_permission: bool,
}

/// An issue stored by the fake GitHub server.
#[derive(Clone)]
pub(crate) struct FakeIssue {
    pub(crate) repository: String,
    pub(crate) number: i32,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) body: Option<String>,
    pub(crate) labels: Vec<String>,
}

/// A check run stored by the fake GitHub server.
#[derive(Clone)]
pub(crate) struct FakeCheckRun {
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) conclusion: Option<String>,
    pub(crate) head_sha: String,
    pub(crate) url: String,
}

impl FakeCheckRun {
    /// Creates a completed check run.
    pub(crate) fn completed(name: &str, conclusion: &str, head_sha: &str, url: &str) -> Self {
        Self {
            name: name.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some(conclusion.to_owned()),
            head_sha: head_sha.to_owned(),
            url: url.to_owned(),
        }
    }

    /// Creates a check run that is still running.
    pub(crate) fn running(name: &str, head_sha: &str, url: &str) -> Self {
        Self {
            name: name.to_owned(),
            status: "in_progress".to_owned(),
            conclusion: None,
            head_sha: head_sha.to_owned(),
            url: url.to_owned(),
        }
    }
}

/// A comment stored by the fake GitHub server.
#[derive(Clone)]
pub(crate) struct FakeComment {
    pub(crate) repository: String,
    pub(crate) number: i32,
    pub(crate) id: i64,
    pub(crate) url: String,
    pub(crate) body: String,
}

/// A scripted outcome for the next create-issue or comment call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FakeIssueOutcome {
    /// Create the issue or comment and return 201.
    Success,
    /// Refuse with the status and message without creating anything.
    Refuse { status: u16, message: String },
    /// Return a 500 without creating anything.
    ServerError,
}

#[derive(Clone)]
struct FakeToken {
    token: String,
    expires_at: String,
}

/// A pull request stored by the fake GitHub server.
#[derive(Clone)]
pub(crate) struct FakePullRequest {
    pub(crate) repository: String,
    pub(crate) node_id: String,
    pub(crate) number: i32,
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) head_ref: String,
    pub(crate) base_ref: String,
    pub(crate) head_sha: String,
    pub(crate) state: String,
    pub(crate) merged: bool,
    pub(crate) draft: bool,
    pub(crate) review_decision: Option<String>,
    pub(crate) checks_state: Option<String>,
}

/// A scripted outcome for the next create-pull-request call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FakePullRequestOutcome {
    /// Create the pull request and return 201.
    Success,
    /// Refuse with the status and message without creating anything.
    Refuse { status: u16, message: String },
    /// Return GitHub's 422 already-exists response without creating anything.
    AlreadyExists,
    /// Return a 500 without creating a pull request.
    ServerErrorWithoutCreate,
    /// Create the pull request, then return a 500.
    ServerErrorAfterCreate,
    /// Create the pull request, then hang until the client times out.
    HangAfterCreate,
}

/// A request recorded by the fake GitHub server.
#[derive(Clone)]
pub(crate) struct RecordedRequest {
    pub(crate) path: String,
    pub(crate) accept: Option<String>,
    pub(crate) api_version: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) authorization: Option<String>,
}

impl FakeGithub {
    /// Creates an empty fake GitHub state.
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeState::default())),
            token_started: Arc::new(Notify::new()),
            token_release: Arc::new(Notify::new()),
            issue_list_started: Arc::new(Notify::new()),
            issue_list_release: Arc::new(Notify::new()),
        }
    }

    fn set_base_url(&self, base_url: String) {
        self.inner.lock().expect("fake lock").base_url = base_url;
    }

    /// Adds a repository with its default branch and other existing branches.
    pub(crate) fn add_repository(
        &self,
        full_name: &str,
        id: i64,
        default_branch: &str,
        branches: &[&str],
    ) {
        let mut state = self.inner.lock().expect("fake lock");
        state
            .repository_details
            .insert(full_name.to_owned(), (id, default_branch.to_owned()));
        {
            let set = state
                .repository_branches
                .entry(full_name.to_owned())
                .or_default();
            set.insert(default_branch.to_owned());
            for branch in branches {
                set.insert((*branch).to_owned());
            }
        }
        state
            .branch_heads
            .entry((full_name.to_owned(), default_branch.to_owned()))
            .or_insert_with(|| "branch-sha".to_owned());
        for branch in branches {
            state
                .branch_heads
                .entry((full_name.to_owned(), (*branch).to_owned()))
                .or_insert_with(|| "branch-sha".to_owned());
        }
        let entry = json!({
            "full_name": full_name,
            "default_branch": default_branch,
            "private": false,
            "id": id,
        });
        if let Some(existing) = state
            .repositories
            .iter_mut()
            .find(|value| value["full_name"] == full_name)
        {
            *existing = entry;
        } else {
            state.repositories.push(entry);
        }
    }

    /// Removes a repository from the fake.
    pub(crate) fn remove_repository(&self, full_name: &str) {
        let mut state = self.inner.lock().expect("fake lock");
        state.repository_details.remove(full_name);
        state.repository_branches.remove(full_name);
        state
            .repositories
            .retain(|value| value["full_name"] != full_name);
        state
            .check_runs
            .retain(|(repository, _), _| repository != full_name);
    }

    /// Adds an issue to the fake and returns its web URL.
    pub(crate) fn add_issue(
        &self,
        full_name: &str,
        number: i32,
        title: &str,
        author: &str,
    ) -> String {
        let mut state = self.inner.lock().expect("fake lock");
        let base_url = if state.base_url.is_empty() {
            "https://github.com".to_owned()
        } else {
            state.base_url.clone()
        };
        state.next_issue_number = state.next_issue_number.max(number + 1);
        let url = format!("{base_url}/{full_name}/issues/{number}");
        state.issues.push(FakeIssue {
            repository: full_name.to_owned(),
            number,
            url: url.clone(),
            title: title.to_owned(),
            author: author.to_owned(),
            body: None,
            labels: Vec::new(),
        });
        url
    }

    /// Replaces the check runs returned for a repository branch.
    pub(crate) fn set_check_runs(&self, full_name: &str, branch: &str, runs: Vec<FakeCheckRun>) {
        self.inner
            .lock()
            .expect("fake lock")
            .check_runs
            .insert((full_name.to_owned(), branch.to_owned()), runs);
    }

    /// Sets the head commit reported for a repository branch.
    pub(crate) fn set_branch_head(&self, full_name: &str, branch: &str, sha: &str) {
        let mut state = self.inner.lock().expect("fake lock");
        state
            .repository_branches
            .entry(full_name.to_owned())
            .or_default()
            .insert(branch.to_owned());
        state
            .branch_heads
            .insert((full_name.to_owned(), branch.to_owned()), sha.to_owned());
    }

    /// Sets the files returned by the compare API for a base and head branch pair.
    pub(crate) fn set_compare_files(
        &self,
        full_name: &str,
        base: &str,
        head: &str,
        files: Vec<Value>,
    ) {
        self.inner.lock().expect("fake lock").compare_files.insert(
            (full_name.to_owned(), base.to_owned(), head.to_owned()),
            files,
        );
    }

    /// Makes the next request whose recorded path contains `fragment` fail with `status`.
    pub(crate) fn fail_next_request(&self, fragment: &str, status: u16) {
        self.inner
            .lock()
            .expect("fake lock")
            .request_failures
            .push_back((fragment.to_owned(), status));
    }

    fn take_failure(&self, path: &str) -> Option<u16> {
        let mut state = self.inner.lock().expect("fake lock");
        let index = state
            .request_failures
            .iter()
            .position(|(fragment, _)| path.contains(fragment))?;
        state
            .request_failures
            .remove(index)
            .map(|(_, status)| status)
    }

    /// Queues the outcome of the next create-pull-request call.
    pub(crate) fn queue_pull_request_outcome(&self, outcome: FakePullRequestOutcome) {
        self.inner
            .lock()
            .expect("fake lock")
            .pull_request_outcomes
            .push_back(outcome);
    }

    /// Queues the outcome of the next create-issue call.
    pub(crate) fn queue_issue_outcome(&self, outcome: FakeIssueOutcome) {
        self.inner
            .lock()
            .expect("fake lock")
            .issue_outcomes
            .push_back(outcome);
    }

    /// Queues the outcome of the next create-issue-comment call.
    pub(crate) fn queue_comment_outcome(&self, outcome: FakeIssueOutcome) {
        self.inner
            .lock()
            .expect("fake lock")
            .comment_outcomes
            .push_back(outcome);
    }

    /// Returns all issues stored by the fake.
    pub(crate) fn issues(&self) -> Vec<FakeIssue> {
        self.inner.lock().expect("fake lock").issues.clone()
    }

    /// Returns the decoded bodies sent to create-issue endpoints.
    pub(crate) fn issue_requests(&self) -> Vec<Value> {
        self.inner.lock().expect("fake lock").issue_requests.clone()
    }

    /// Returns all comments stored by the fake.
    pub(crate) fn comments(&self) -> Vec<FakeComment> {
        self.inner.lock().expect("fake lock").comments.clone()
    }

    /// Returns comments stored on one pull request.
    pub(crate) fn pull_request_comments(&self, full_name: &str, number: i32) -> Vec<FakeComment> {
        self.inner
            .lock()
            .expect("fake lock")
            .comments
            .iter()
            .filter(|comment| comment.repository == full_name && comment.number == number)
            .cloned()
            .collect()
    }

    /// Returns the decoded bodies sent to create-comment endpoints.
    pub(crate) fn comment_requests(&self) -> Vec<Value> {
        self.inner
            .lock()
            .expect("fake lock")
            .comment_requests
            .clone()
    }

    /// Seeds an open pull request and returns its node id.
    pub(crate) fn add_open_pull_request(
        &self,
        full_name: &str,
        number: i32,
        head: &str,
        base: &str,
        title: &str,
    ) -> String {
        let mut state = self.inner.lock().expect("fake lock");
        let node_id = format!("PR_{number}");
        let base_url = if state.base_url.is_empty() {
            "https://github.com".to_owned()
        } else {
            state.base_url.clone()
        };
        state.next_pull_number = state.next_pull_number.max(number + 1);
        state.pull_requests.push(FakePullRequest {
            repository: full_name.to_owned(),
            node_id: node_id.clone(),
            number,
            url: format!("{base_url}/{full_name}/pull/{number}"),
            title: title.to_owned(),
            author: "octocat".to_owned(),
            head_ref: head.to_owned(),
            base_ref: base.to_owned(),
            head_sha: format!("sha-{number}"),
            state: "open".to_owned(),
            merged: false,
            draft: false,
            review_decision: None,
            checks_state: None,
        });
        node_id
    }

    /// Returns all pull requests stored by the fake.
    pub(crate) fn pull_requests(&self) -> Vec<FakePullRequest> {
        self.inner.lock().expect("fake lock").pull_requests.clone()
    }

    /// Returns the decoded bodies sent to create-pull-request endpoints.
    pub(crate) fn pull_request_requests(&self) -> Vec<Value> {
        self.inner
            .lock()
            .expect("fake lock")
            .pull_request_requests
            .clone()
    }

    /// Changes fields on a stored pull request by node id.
    pub(crate) fn update_pull_request(
        &self,
        node_id: &str,
        update: impl FnOnce(&mut FakePullRequest),
    ) -> bool {
        let mut state = self.inner.lock().expect("fake lock");
        let Some(pull) = state
            .pull_requests
            .iter_mut()
            .find(|pull| pull.node_id == node_id)
        else {
            return false;
        };
        update(pull);
        true
    }

    /// Sets the rate-limit headers returned by GraphQL queries.
    pub(crate) fn set_graphql_rate_limit(&self, remaining: i64, limit: i64, reset: Option<i64>) {
        self.inner.lock().expect("fake lock").graphql_rate = Some((remaining, limit, reset));
    }

    /// Makes the next GraphQL query fail with `status`.
    pub(crate) fn fail_next_graphql(&self, status: u16) {
        self.inner
            .lock()
            .expect("fake lock")
            .graphql_failures
            .push_back(status);
    }

    fn record(&self, path: &str, headers: &HeaderMap) {
        let value = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        self.inner
            .lock()
            .expect("fake lock")
            .requests
            .push(RecordedRequest {
                path: path.to_owned(),
                accept: value("accept"),
                api_version: value("x-github-api-version"),
                user_agent: value("user-agent"),
                authorization: value("authorization"),
            });
    }

    /// Adds a user access token mapping to a GitHub user.
    pub(crate) fn add_user(&self, token: &str, id: i64, login: &str) {
        self.inner.lock().expect("fake lock").users.insert(
            token.to_owned(),
            FakeUser {
                id,
                login: login.to_owned(),
            },
        );
    }

    /// Adds an installation to the fake GitHub.
    pub(crate) fn add_installation(&self, installation: FakeInstallation) {
        self.inner
            .lock()
            .expect("fake lock")
            .installations
            .insert(installation.id, installation);
    }

    /// Sets the installations visible to a user token.
    pub(crate) fn set_token_installations(&self, token: &str, ids: Vec<i64>) {
        self.inner
            .lock()
            .expect("fake lock")
            .token_installations
            .insert(token.to_owned(), ids);
    }

    /// Sets a user's role in an organisation.
    pub(crate) fn set_membership(&self, org: &str, username: &str, role: &str) {
        self.inner
            .lock()
            .expect("fake lock")
            .memberships
            .insert((org.to_owned(), username.to_owned()), role.to_owned());
    }

    /// Queues installation token responses in order.
    pub(crate) fn set_token_responses(&self, responses: Vec<(String, String)>) {
        let mut state = self.inner.lock().expect("fake lock");
        state.token_responses = responses
            .into_iter()
            .map(|(token, expires_at)| FakeToken { token, expires_at })
            .collect();
    }

    /// Makes the next `count` token requests fail with `status`.
    pub(crate) fn fail_next_token_requests(&self, status: u16, count: usize) {
        let mut state = self.inner.lock().expect("fake lock");
        for _ in 0..count {
            state.token_failures.push_back(status);
        }
    }

    /// Blocks the next token request until [`Self::release_token`] is called.
    pub(crate) fn block_next_token(&self) {
        self.inner.lock().expect("fake lock").block_next_token = true;
    }

    /// Waits until a blocked token request has reached the fake.
    pub(crate) async fn wait_token_started(&self) {
        self.token_started.notified().await;
    }

    /// Releases a token request blocked by [`Self::block_next_token`].
    pub(crate) fn release_token(&self) {
        self.token_release.notify_one();
    }

    /// Blocks the next issue-list request until [`Self::release_issue_list`] is called.
    pub(crate) fn block_next_issue_list(&self) {
        self.inner.lock().expect("fake lock").block_next_issue_list = true;
    }

    /// Waits until a blocked issue-list request has reached the fake.
    pub(crate) async fn wait_issue_list_started(&self) {
        self.issue_list_started.notified().await;
    }

    /// Releases an issue-list request blocked by [`Self::block_next_issue_list`].
    pub(crate) fn release_issue_list(&self) {
        self.issue_list_release.notify_one();
    }

    /// Sets the repositories returned by `GET /installation/repositories`.
    pub(crate) fn set_repositories(&self, repositories: Vec<Value>) {
        self.inner.lock().expect("fake lock").repositories = repositories;
    }

    /// Returns the recorded requests.
    pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
        let inner = self.inner.lock().expect("fake lock");
        inner.requests.clone()
    }

    /// Returns the decoded request bodies sent to token minting endpoints.
    pub(crate) fn access_token_requests(&self) -> Vec<Value> {
        self.inner
            .lock()
            .expect("fake lock")
            .access_token_requests
            .clone()
    }

    /// Returns how many token minting requests the fake received.
    pub(crate) fn token_issue_count(&self) -> usize {
        self.inner
            .lock()
            .expect("fake lock")
            .requests
            .iter()
            .filter(|request| request.path.ends_with("/access_tokens"))
            .count()
    }
}

impl FakeInstallation {
    /// Creates an organisation installation.
    pub(crate) fn org(id: i64, account_id: i64, login: &str, suspended_at: Option<&str>) -> Self {
        Self {
            id,
            account_id,
            account_login: login.to_owned(),
            kind: GithubAccountKind::Organization,
            suspended_at: suspended_at.map(str::to_owned),
            issues_permission: true,
        }
    }

    /// Creates a user installation.
    pub(crate) fn user(id: i64, account_id: i64, login: &str) -> Self {
        Self {
            id,
            account_id,
            account_login: login.to_owned(),
            kind: GithubAccountKind::User,
            suspended_at: None,
            issues_permission: true,
        }
    }

    /// Marks the installation as lacking the App's issues permission.
    #[must_use]
    pub(crate) fn without_issues_permission(mut self) -> Self {
        self.issues_permission = false;
        self
    }
}

fn installation_json(installation: &FakeInstallation) -> Value {
    let target_type = match installation.kind {
        GithubAccountKind::Organization => "Organization",
        GithubAccountKind::User => "User",
    };
    json!({
        "id": installation.id,
        "account": {
            "id": installation.account_id,
            "login": installation.account_login,
        },
        "target_type": target_type,
        "suspended_at": installation.suspended_at,
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_owned)
}

fn pull_request_json(pull: &FakePullRequest) -> Value {
    json!({
        "id": pull.number,
        "node_id": pull.node_id,
        "number": pull.number,
        "html_url": pull.url,
        "url": pull.url,
        "state": pull.state,
        "merged": pull.merged,
        "draft": pull.draft,
        "title": pull.title,
        "head": {"ref": pull.head_ref, "sha": pull.head_sha},
        "base": {"ref": pull.base_ref, "sha": "base-sha"},
    })
}

fn graphql_node(pull: &FakePullRequest) -> Value {
    let rollup = match &pull.checks_state {
        Some(state) => json!({"state": state}),
        None => Value::Null,
    };
    json!({
        "id": pull.node_id,
        "number": pull.number,
        "url": pull.url,
        "state": if pull.state == "open" { "OPEN" } else { "CLOSED" },
        "merged": pull.merged,
        "isDraft": pull.draft,
        "reviewDecision": pull.review_decision,
        "headRefOid": pull.head_sha,
        "statusCheckRollup": rollup,
    })
}

fn create_stored_pull_request(
    state: &mut FakeState,
    owner: &str,
    repo: &str,
    body: &Value,
) -> FakePullRequest {
    let full_name = format!("{owner}/{repo}");
    let number = state.next_pull_number.max(1);
    state.next_pull_number = number + 1;
    let base_url = if state.base_url.is_empty() {
        "https://github.com".to_owned()
    } else {
        state.base_url.clone()
    };
    let head = body["head"].as_str().unwrap_or_default().to_owned();
    let head_sha = state
        .branch_heads
        .get(&(full_name.clone(), head.clone()))
        .cloned()
        .unwrap_or_else(|| "branch-sha".to_owned());
    let pull = FakePullRequest {
        repository: full_name.clone(),
        node_id: format!("PR_{number}"),
        number,
        url: format!("{base_url}/{full_name}/pull/{number}"),
        title: body["title"].as_str().unwrap_or_default().to_owned(),
        author: "octocat".to_owned(),
        head_ref: head.clone(),
        base_ref: body["base"].as_str().unwrap_or_default().to_owned(),
        head_sha,
        state: "open".to_owned(),
        merged: false,
        draft: body["draft"].as_bool().unwrap_or(false),
        review_decision: None,
        checks_state: None,
    };
    state.pull_requests.push(pull.clone());
    pull
}

fn token_authorized(state: &FakeState, headers: &HeaderMap) -> bool {
    bearer_token(headers).is_some_and(|token| state.issued_tokens.contains(&token))
}

fn failure_status(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn get_repository(
    State(fake): State<FakeGithub>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    let path = format!("/api/v3/repos/{full_name}");
    fake.record(&path, &headers);
    if let Some(status) = fake.take_failure(&path) {
        return (
            failure_status(status),
            Json(json!({"message": "fake failure"})),
        );
    }
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    let Some((id, default_branch)) = state.repository_details.get(&full_name) else {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
    };
    (
        StatusCode::OK,
        Json(json!({
            "id": id,
            "full_name": full_name,
            "default_branch": default_branch,
        })),
    )
}

async fn get_branch(
    State(fake): State<FakeGithub>,
    Path((owner, repo, branch)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    fake.record(
        &format!("/api/v3/repos/{full_name}/branches/{branch}"),
        &headers,
    );
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    let exists = state
        .repository_branches
        .get(&full_name)
        .is_some_and(|branches| branches.contains(&branch));
    if exists {
        let sha = state
            .branch_heads
            .get(&(full_name, branch.clone()))
            .cloned()
            .unwrap_or_else(|| "branch-sha".to_owned());
        (
            StatusCode::OK,
            Json(json!({"name": branch, "commit": {"sha": sha}})),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "Branch not found"})),
        )
    }
}

async fn list_pull_requests(
    State(fake): State<FakeGithub>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    fake.record(&format!("/api/v3/repos/{full_name}/pulls"), &headers);
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    let head_filter = query
        .get("head")
        .and_then(|value| value.split_once(':').map(|(_, branch)| branch.to_owned()));
    let state_filter = query.get("state").map(String::as_str).unwrap_or("open");
    let pulls: Vec<Value> = state
        .pull_requests
        .iter()
        .filter(|pull| pull.repository == full_name)
        .filter(|pull| state_filter == "all" || state_filter == pull.state)
        .filter(|pull| {
            head_filter
                .as_ref()
                .is_none_or(|head| head == &pull.head_ref)
        })
        .map(pull_request_json)
        .collect();
    (StatusCode::OK, Json(Value::Array(pulls)))
}

async fn list_issues(
    State(fake): State<FakeGithub>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    let path = format!("/api/v3/repos/{full_name}/issues");
    fake.record(&path, &headers);
    if let Some(status) = fake.take_failure(&path) {
        return (
            failure_status(status),
            Json(json!({"message": "fake failure"})),
        );
    }
    let block = {
        let mut state = fake.inner.lock().expect("fake lock");
        let block = state.block_next_issue_list;
        if block {
            state.block_next_issue_list = false;
        }
        block
    };
    if block {
        fake.issue_list_started.notify_one();
        fake.issue_list_release.notified().await;
    }
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    if !state.repository_details.contains_key(&full_name) {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
    }
    let state_filter = query.get("state").map(String::as_str).unwrap_or("open");
    let descending = query.get("direction").map(String::as_str).unwrap_or("desc") == "desc";
    let per_page = query
        .get("per_page")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(30)
        .clamp(1, 100);
    let base_url = if state.base_url.is_empty() {
        "https://github.com".to_owned()
    } else {
        state.base_url.clone()
    };
    let mut items: Vec<(i32, bool, Value)> = Vec::new();
    for issue in state
        .issues
        .iter()
        .filter(|issue| issue.repository == full_name)
    {
        if state_filter == "closed" {
            continue;
        }
        items.push((
            issue.number,
            false,
            json!({
                "number": issue.number,
                "title": issue.title,
                "html_url": issue.url,
                "state": "open",
                "user": {"login": issue.author},
            }),
        ));
    }
    for pull in state
        .pull_requests
        .iter()
        .filter(|pull| pull.repository == full_name)
    {
        if state_filter != "all" && state_filter != pull.state {
            continue;
        }
        items.push((
            pull.number,
            true,
            json!({
                "number": pull.number,
                "title": pull.title,
                "html_url": pull.url,
                "state": pull.state,
                "user": {"login": pull.author},
                "pull_request": {
                    "url": format!("{base_url}/api/v3/repos/{full_name}/pulls/{}", pull.number),
                },
            }),
        ));
    }
    if descending {
        items.sort_by_key(|item| std::cmp::Reverse((item.0, item.1)));
    } else {
        items.sort_by_key(|item| (item.0, item.1));
    }
    let values: Vec<Value> = items
        .into_iter()
        .take(per_page)
        .map(|(_, _, item)| item)
        .collect();
    (StatusCode::OK, Json(Value::Array(values)))
}

async fn list_check_runs(
    State(fake): State<FakeGithub>,
    Path((owner, repo, branch)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    let path = format!("/api/v3/repos/{full_name}/commits/{branch}/check-runs");
    fake.record(&path, &headers);
    if let Some(status) = fake.take_failure(&path) {
        return (
            failure_status(status),
            Json(json!({"message": "fake failure"})),
        );
    }
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    if !state.repository_details.contains_key(&full_name) {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
    }
    let runs = state
        .check_runs
        .get(&(full_name, branch))
        .cloned()
        .unwrap_or_default();
    let values: Vec<Value> = runs
        .iter()
        .map(|run| {
            json!({
                "name": run.name,
                "status": run.status,
                "conclusion": run.conclusion,
                "html_url": run.url,
                "head_sha": run.head_sha,
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({"total_count": values.len(), "check_runs": values})),
    )
}

async fn compare_commits(
    State(fake): State<FakeGithub>,
    OriginalUri(uri): OriginalUri,
    Path((owner, repo, spec)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    let path = uri.path().to_owned();
    fake.record(&path, &headers);
    if let Some(status) = fake.take_failure(&path) {
        return (
            failure_status(status),
            Json(json!({"message": "fake failure"})),
        );
    }
    let state = fake.inner.lock().expect("fake lock");
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    let Some((base, head)) = spec.split_once("...") else {
        return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
    };
    let files = state
        .compare_files
        .get(&(full_name, base.to_owned(), head.to_owned()))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .take(300)
        .collect::<Vec<_>>();
    (StatusCode::OK, Json(json!({"files": files})))
}

async fn create_pull_request(
    State(fake): State<FakeGithub>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    fake.record(&format!("/api/v3/repos/{full_name}/pulls"), &headers);
    let outcome = {
        let mut state = fake.inner.lock().expect("fake lock");
        if !token_authorized(&state, &headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            );
        }
        if !state.repository_details.contains_key(&full_name) {
            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
        }
        state.pull_request_requests.push(body.clone());
        state
            .pull_request_outcomes
            .pop_front()
            .unwrap_or(FakePullRequestOutcome::Success)
    };
    match outcome {
        FakePullRequestOutcome::Success => {
            let pull = {
                let mut state = fake.inner.lock().expect("fake lock");
                create_stored_pull_request(&mut state, &owner, &repo, &body)
            };
            (StatusCode::CREATED, Json(pull_request_json(&pull)))
        }
        FakePullRequestOutcome::Refuse { status, message } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (status, Json(json!({"message": message})))
        }
        FakePullRequestOutcome::AlreadyExists => {
            let head = body["head"].as_str().unwrap_or_default();
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "message": "Validation Failed",
                    "errors": [{
                        "resource": "PullRequest",
                        "code": "custom",
                        "field": "head",
                        "message": format!("A pull request already exists for {owner}:{head}."),
                    }],
                })),
            )
        }
        FakePullRequestOutcome::ServerErrorWithoutCreate => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": "Server Error"})),
        ),
        FakePullRequestOutcome::ServerErrorAfterCreate => {
            let _ = {
                let mut state = fake.inner.lock().expect("fake lock");
                create_stored_pull_request(&mut state, &owner, &repo, &body)
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"message": "Server Error"})),
            )
        }
        FakePullRequestOutcome::HangAfterCreate => {
            let pull = {
                let mut state = fake.inner.lock().expect("fake lock");
                create_stored_pull_request(&mut state, &owner, &repo, &body)
            };
            tokio::time::sleep(Duration::from_secs(5)).await;
            (StatusCode::CREATED, Json(pull_request_json(&pull)))
        }
    }
}

fn create_stored_issue(state: &mut FakeState, owner: &str, repo: &str, body: &Value) -> FakeIssue {
    let full_name = format!("{owner}/{repo}");
    let number = state.next_issue_number.max(1);
    state.next_issue_number = number + 1;
    let base_url = if state.base_url.is_empty() {
        "https://github.com".to_owned()
    } else {
        state.base_url.clone()
    };
    let labels = body["labels"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let issue = FakeIssue {
        repository: full_name.clone(),
        number,
        url: format!("{base_url}/{full_name}/issues/{number}"),
        title: body["title"].as_str().unwrap_or_default().to_owned(),
        author: "octocat".to_owned(),
        body: body["body"].as_str().map(str::to_owned),
        labels,
    };
    state.issues.push(issue.clone());
    issue
}

async fn create_issue(
    State(fake): State<FakeGithub>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    fake.record(&format!("/api/v3/repos/{full_name}/issues"), &headers);
    let outcome = {
        let mut state = fake.inner.lock().expect("fake lock");
        if !token_authorized(&state, &headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            );
        }
        if !state.repository_details.contains_key(&full_name) {
            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
        }
        state.issue_requests.push(body.clone());
        state
            .issue_outcomes
            .pop_front()
            .unwrap_or(FakeIssueOutcome::Success)
    };
    match outcome {
        FakeIssueOutcome::Success => {
            let issue = {
                let mut state = fake.inner.lock().expect("fake lock");
                create_stored_issue(&mut state, &owner, &repo, &body)
            };
            (
                StatusCode::CREATED,
                Json(json!({
                    "number": issue.number,
                    "html_url": issue.url,
                    "title": issue.title,
                    "body": issue.body,
                    "labels": issue.labels,
                })),
            )
        }
        FakeIssueOutcome::Refuse { status, message } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (status, Json(json!({"message": message})))
        }
        FakeIssueOutcome::ServerError => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": "Server Error"})),
        ),
    }
}

async fn create_issue_comment(
    State(fake): State<FakeGithub>,
    Path((owner, repo, number)): Path<(String, String, i32)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let full_name = format!("{owner}/{repo}");
    fake.record(
        &format!("/api/v3/repos/{full_name}/issues/{number}/comments"),
        &headers,
    );
    let outcome = {
        let mut state = fake.inner.lock().expect("fake lock");
        if !token_authorized(&state, &headers) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            );
        }
        if !state.repository_details.contains_key(&full_name) {
            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
        }
        let issue_exists = state
            .issues
            .iter()
            .any(|issue| issue.repository == full_name && issue.number == number);
        let pull_exists = state
            .pull_requests
            .iter()
            .any(|pull| pull.repository == full_name && pull.number == number);
        if !issue_exists && !pull_exists {
            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
        }
        state.comment_requests.push(body.clone());
        state
            .comment_outcomes
            .pop_front()
            .unwrap_or(FakeIssueOutcome::Success)
    };
    match outcome {
        FakeIssueOutcome::Success => {
            let comment = {
                let mut state = fake.inner.lock().expect("fake lock");
                let id = state.next_comment_id.max(1);
                state.next_comment_id = id + 1;
                let base_url = if state.base_url.is_empty() {
                    "https://github.com".to_owned()
                } else {
                    state.base_url.clone()
                };
                let comment = FakeComment {
                    repository: full_name.clone(),
                    number,
                    id,
                    url: format!("{base_url}/{full_name}/issues/{number}#issuecomment-{id}"),
                    body: body["body"].as_str().unwrap_or_default().to_owned(),
                };
                state.comments.push(comment.clone());
                comment
            };
            (
                StatusCode::CREATED,
                Json(json!({
                    "id": comment.id,
                    "html_url": comment.url,
                    "body": comment.body,
                })),
            )
        }
        FakeIssueOutcome::Refuse { status, message } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (status, Json(json!({"message": message})))
        }
        FakeIssueOutcome::ServerError => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"message": "Server Error"})),
        ),
    }
}

async fn graphql(
    State(fake): State<FakeGithub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, HeaderMap, Json<Value>) {
    fake.record("/api/graphql", &headers);
    let ids: Vec<String> = body["variables"]["ids"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut state = fake.inner.lock().expect("fake lock");
    let mut response_headers = HeaderMap::new();
    if let Some((remaining, limit, reset)) = state.graphql_rate {
        if let Ok(value) = header::HeaderValue::from_str(&remaining.to_string()) {
            response_headers.insert("x-ratelimit-remaining", value);
        }
        if let Ok(value) = header::HeaderValue::from_str(&limit.to_string()) {
            response_headers.insert("x-ratelimit-limit", value);
        }
        if let Some(reset) = reset
            && let Ok(value) = header::HeaderValue::from_str(&reset.to_string())
        {
            response_headers.insert("x-ratelimit-reset", value);
        }
    }
    if !token_authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            response_headers,
            Json(json!({"message": "Bad credentials"})),
        );
    }
    if let Some(status) = state.graphql_failures.pop_front() {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return (
            status,
            response_headers,
            Json(json!({"message": "fake graphql failure"})),
        );
    }
    let nodes: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            state
                .pull_requests
                .iter()
                .find(|pull| pull.node_id == id)
                .map(graphql_node)
                .unwrap_or(Value::Null)
        })
        .collect();
    (
        StatusCode::OK,
        response_headers,
        Json(json!({"data": {"nodes": nodes}})),
    )
}

fn fake_router(fake: FakeGithub) -> Router {
    async fn oauth_token(
        State(fake): State<FakeGithub>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        fake.record("/login/oauth/access_token", &headers);
        let code = body["code"].as_str().unwrap_or_default();
        if code == "bad-code" {
            return (
                StatusCode::OK,
                Json(json!({"error": "bad_verification_code"})),
            );
        }
        let token = format!("tok-{code}");
        (
            StatusCode::OK,
            Json(json!({
                "access_token": token,
                "token_type": "bearer",
                "scope": "",
            })),
        )
    }

    async fn convert_manifest(
        State(fake): State<FakeGithub>,
        Path(code): Path<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record(
            &format!("/api/v3/app-manifests/{code}/conversions"),
            &headers,
        );
        (
            StatusCode::CREATED,
            Json(json!({
                "id": 4242,
                "slug": "software-factory",
                "node_id": "MDM6QXBwNDI0Mg==",
                "client_id": "Iv1.fake-client",
                "client_secret": "client-secret",
                "webhook_secret": "webhook-secret",
                "pem": TEST_PRIVATE_KEY_PEM,
                "name": "software-factory",
                "owner": {"id": 1, "login": "octoadmin"},
                "html_url": "https://github.com/apps/software-factory",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "permissions": {"contents": "write"},
                "events": ["pull_request"],
            })),
        )
    }

    async fn get_user_by_login(
        State(fake): State<FakeGithub>,
        Path(login): Path<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record(&format!("/api/v3/users/{login}"), &headers);
        if login == "software-factory[bot]" {
            (StatusCode::OK, Json(json!({"id": 777, "login": login})))
        } else {
            (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})))
        }
    }

    async fn authenticated_user(
        State(fake): State<FakeGithub>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record("/api/v3/user", &headers);
        let Some(token) = bearer_token(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Requires authentication"})),
            );
        };
        let user = fake
            .inner
            .lock()
            .expect("fake lock")
            .users
            .get(&token)
            .cloned();
        match user {
            Some(user) => (
                StatusCode::OK,
                Json(json!({"id": user.id, "login": user.login})),
            ),
            None => (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            ),
        }
    }

    async fn user_installations(
        State(fake): State<FakeGithub>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record("/api/v3/user/installations", &headers);
        let Some(token) = bearer_token(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Requires authentication"})),
            );
        };
        let inner = fake.inner.lock().expect("fake lock");
        let ids = inner
            .token_installations
            .get(&token)
            .cloned()
            .unwrap_or_default();
        let installations: Vec<Value> = ids
            .into_iter()
            .filter_map(|id| inner.installations.get(&id))
            .map(installation_json)
            .collect();
        (
            StatusCode::OK,
            Json(json!({
                "total_count": installations.len(),
                "installations": installations,
            })),
        )
    }

    async fn get_installation(
        State(fake): State<FakeGithub>,
        Path(id): Path<i64>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record(&format!("/api/v3/app/installations/{id}"), &headers);
        let Some(token) = bearer_token(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Requires authentication"})),
            );
        };
        if token.split('.').count() != 3 {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "A JSON web token could not be decoded"})),
            );
        }
        let installation = fake
            .inner
            .lock()
            .expect("fake lock")
            .installations
            .get(&id)
            .cloned();
        match installation {
            Some(installation) => (StatusCode::OK, Json(installation_json(&installation))),
            None => (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"}))),
        }
    }

    async fn create_access_token(
        State(fake): State<FakeGithub>,
        Path(id): Path<i64>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        fake.record(
            &format!("/api/v3/app/installations/{id}/access_tokens"),
            &headers,
        );
        let qualified = body
            .get("repositories")
            .and_then(Value::as_array)
            .is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name.as_str().is_none_or(|name| name.contains('/')))
            });
        if qualified {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(
                    json!({"message": "There is at least one repository that does not exist or is not accessible to the parent installation."}),
                ),
            );
        }
        let requests_issues = body
            .get("permissions")
            .and_then(|permissions| permissions.get("issues"))
            .is_some();
        let (block, missing_issues_permission) = {
            let mut state = fake.inner.lock().expect("fake lock");
            state.access_token_requests.push(body);
            let block = state.block_next_token;
            if block {
                state.block_next_token = false;
            }
            let missing = requests_issues
                && state
                    .installations
                    .get(&id)
                    .is_some_and(|installation| !installation.issues_permission);
            (block, missing)
        };
        if block {
            fake.token_started.notify_one();
            fake.token_release.notified().await;
        }
        if missing_issues_permission {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"message": "The app does not have the issues permission"})),
            );
        }
        let failure = {
            let mut state = fake.inner.lock().expect("fake lock");
            state.token_failures.pop_front()
        };
        if let Some(status) = failure {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            return (status, Json(json!({"message": "fake token failure"})));
        }
        let Some(token) = bearer_token(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Requires authentication"})),
            );
        };
        if token.split('.').count() != 3 {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "A JSON web token could not be decoded"})),
            );
        }
        let mut state = fake.inner.lock().expect("fake lock");
        if !state.installations.contains_key(&id) {
            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
        }
        let response = state
            .token_responses
            .pop_front()
            .unwrap_or_else(|| FakeToken {
                token: DEFAULT_TOKEN.to_owned(),
                expires_at: DEFAULT_EXPIRES_AT.to_owned(),
            });
        state.issued_tokens.insert(response.token.clone());
        (
            StatusCode::CREATED,
            Json(json!({
                "token": response.token,
                "expires_at": response.expires_at,
            })),
        )
    }

    async fn installation_repositories(
        State(fake): State<FakeGithub>,
        headers: HeaderMap,
        Query(query): Query<BTreeMap<String, String>>,
    ) -> (StatusCode, Json<Value>) {
        let page = query
            .get("page")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let per_page = query
            .get("per_page")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(30)
            .clamp(1, 100);
        fake.record(
            &format!("/api/v3/installation/repositories?page={page}&per_page={per_page}"),
            &headers,
        );
        let Some(token) = bearer_token(&headers) else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Requires authentication"})),
            );
        };
        let inner = fake.inner.lock().expect("fake lock");
        if !inner.issued_tokens.contains(&token) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            );
        }
        let total = inner.repositories.len();
        let start = (page - 1).saturating_mul(per_page).min(total);
        let end = start.saturating_add(per_page).min(total);
        let repositories = inner.repositories[start..end].to_vec();
        (
            StatusCode::OK,
            Json(json!({
                "total_count": total,
                "repositories": repositories,
            })),
        )
    }

    async fn org_membership(
        State(fake): State<FakeGithub>,
        Path((org, username)): Path<(String, String)>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        fake.record(
            &format!("/api/v3/orgs/{org}/memberships/{username}"),
            &headers,
        );
        if bearer_token(&headers).as_deref() != Some("ghs-test-token") {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Bad credentials"})),
            );
        }
        let role = fake
            .inner
            .lock()
            .expect("fake lock")
            .memberships
            .get(&(org, username))
            .cloned();
        match role {
            Some(role) => (
                StatusCode::OK,
                Json(json!({"state": "active", "role": role})),
            ),
            None => (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"}))),
        }
    }

    let api = Router::new()
        .route("/app-manifests/{code}/conversions", post(convert_manifest))
        .route("/users/{login}", get(get_user_by_login))
        .route("/user", get(authenticated_user))
        .route("/user/installations", get(user_installations))
        .route("/app/installations/{id}", get(get_installation))
        .route(
            "/app/installations/{id}/access_tokens",
            post(create_access_token),
        )
        .route("/installation/repositories", get(installation_repositories))
        .route("/orgs/{org}/memberships/{username}", get(org_membership))
        .route("/repos/{owner}/{repo}", get(get_repository))
        .route("/repos/{owner}/{repo}/branches/{branch}", get(get_branch))
        .route("/repos/{owner}/{repo}/compare/{spec}", get(compare_commits))
        .route(
            "/repos/{owner}/{repo}/pulls",
            get(list_pull_requests).post(create_pull_request),
        )
        .route(
            "/repos/{owner}/{repo}/pulls/{number}/comments",
            post(create_issue_comment),
        )
        .route(
            "/repos/{owner}/{repo}/issues",
            get(list_issues).post(create_issue),
        )
        .route(
            "/repos/{owner}/{repo}/commits/{branch}/check-runs",
            get(list_check_runs),
        )
        .route(
            "/repos/{owner}/{repo}/issues/{number}/comments",
            post(create_issue_comment),
        )
        .with_state(fake.clone());
    Router::new()
        .route("/login/oauth/access_token", post(oauth_token))
        .route("/api/graphql", post(graphql))
        .nest("/api/v3", api)
        .with_state(fake)
}

/// A running fake GitHub server.
pub(crate) struct FakeServer {
    pub(crate) base_url: String,
    pub(crate) fake: FakeGithub,
    task: JoinHandle<()>,
}

impl FakeServer {
    /// Starts a fake GitHub server on a loopback port.
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds fake github");
        let addr = listener.local_addr().expect("fake github address");
        let fake = FakeGithub::new();
        let base_url = format!("http://{addr}");
        fake.set_base_url(base_url.clone());
        let app = fake_router(fake.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url,
            fake,
            task,
        }
    }

    /// Adds the users, installations and memberships the linking tests use.
    pub(crate) fn configure_linking(&self) {
        self.fake.add_user("tok-admin", 1001, "octoadmin");
        self.fake.add_user("tok-member", 1002, "octomember");
        self.fake.add_user("tok-other", 1003, "octoother");
        self.fake
            .add_installation(FakeInstallation::org(7001, 501, "acme-github", None));
        self.fake
            .add_installation(FakeInstallation::org(7002, 502, "other-github", None));
        self.fake
            .add_installation(FakeInstallation::user(7003, 1001, "octoadmin"));
        self.fake
            .set_token_installations("tok-admin", vec![7001, 7002, 7003]);
        self.fake.set_token_installations("tok-member", vec![7001]);
        self.fake.set_token_installations("tok-other", vec![7003]);
        self.fake
            .set_membership("acme-github", "octoadmin", "admin");
        self.fake
            .set_membership("acme-github", "octomember", "member");
        self.fake
            .set_membership("other-github", "octoadmin", "admin");
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct CaptureSubscriber {
    buffer: Arc<Mutex<String>>,
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = CaptureVisitor { out: String::new() };
        event.record(&mut visitor);
        let metadata = event.metadata();
        let mut buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(
            buffer,
            "{} {} {}",
            metadata.level(),
            metadata.target(),
            visitor.out
        );
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct CaptureVisitor {
    out: String,
}

impl tracing::field::Visit for CaptureVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        let _ = write!(self.out, "{}={value:?} ", field.name());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        let _ = write!(self.out, "{}={value} ", field.name());
    }
}

/// Captures tracing output in memory for assertions.
pub(crate) struct LogCapture {
    buffer: Arc<Mutex<String>>,
}

impl LogCapture {
    /// Creates an empty capture buffer.
    pub(crate) fn new() -> Self {
        Self {
            buffer: Arc::new(Mutex::new(String::new())),
        }
    }

    /// Installs the capture subscriber on the current thread.
    pub(crate) fn install(&self) -> tracing::subscriber::DefaultGuard {
        tracing::subscriber::set_default(CaptureSubscriber {
            buffer: Arc::clone(&self.buffer),
        })
    }

    /// Returns everything captured so far.
    pub(crate) fn contents(&self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
