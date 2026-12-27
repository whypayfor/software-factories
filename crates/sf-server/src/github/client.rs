//! GitHub REST and OAuth client.

use std::time::Duration;

use reqwest::{Method, Url, header};
use serde::{Deserialize, de::DeserializeOwned};
use sf_core::protected_paths::FileChange;
use sf_db::GithubAccountKind;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const COMPARE_FILE_LIMIT: usize = 300;

const USER_AGENT: &str = "software-factories";
const ACCEPT: &str = "application/vnd.github+json";
const API_VERSION: &str = "2026-03-10";

/// An error from a GitHub request or response.
#[derive(Debug, thiserror::Error)]
pub enum GithubError {
    /// The HTTP request failed.
    #[error("github request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// A configured GitHub URL is invalid.
    #[error("invalid github url")]
    InvalidUrl,
    /// GitHub returned a non-success status.
    #[error("github returned status {0}")]
    Status(u16),
    /// GitHub returned an unexpected payload.
    #[error("invalid github response: {0}")]
    InvalidResponse(&'static str),
    /// An App private key could not be parsed or used.
    #[error("jwt signing failed: {0}")]
    Jwt(&'static str),
}

/// A GitHub user account.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GithubUser {
    /// GitHub's numeric user id.
    pub id: i64,
    /// GitHub login name.
    pub login: String,
}

/// The App details returned by a manifest conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestApp {
    /// GitHub's numeric App id.
    pub id: i64,
    /// GitHub's App slug.
    pub slug: String,
    /// OAuth client id.
    pub client_id: String,
    /// OAuth client secret.
    pub client_secret: String,
    /// Webhook secret.
    pub webhook_secret: String,
    /// Private key PEM.
    pub pem: String,
}

/// A repository covered by an installation, as returned by the REST API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepository {
    /// GitHub's numeric repository id.
    pub id: i64,
    /// Owner and repository name, such as `octo/repo`.
    pub full_name: String,
    /// The repository's default branch.
    pub default_branch: String,
}

/// A pull request returned by the REST API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubPullRequest {
    /// GitHub's GraphQL node id.
    pub node_id: String,
    /// Pull request number within the repository.
    pub number: i32,
    /// Web URL.
    pub url: String,
    /// REST state, normally `open` or `closed`.
    pub state: String,
    /// Whether the pull request was merged.
    pub merged: bool,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Title.
    pub title: String,
    /// Head branch name.
    pub head_ref: String,
    /// Head commit sha.
    pub head_sha: String,
    /// Base branch name.
    pub base_ref: String,
}

/// One pull request returned by the GraphQL poller query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolledPullRequest {
    /// GraphQL node id.
    pub node_id: String,
    /// Pull request number.
    pub number: i32,
    /// Web URL.
    pub url: String,
    /// GraphQL state, normally `OPEN` or `CLOSED`.
    pub state: String,
    /// Whether the pull request was merged.
    pub merged: bool,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Review decision string, when set.
    pub review_decision: Option<String>,
    /// Head commit sha.
    pub head_sha: String,
    /// Combined check rollup state, when present.
    pub checks_state: Option<String>,
}

/// Files changed between two commits, as reported by GitHub's compare API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparedFiles {
    /// Changed files, at most 300.
    pub files: Vec<FileChange>,
    /// Whether GitHub stopped at its 300-file limit.
    pub truncated: bool,
}

/// Result of one GraphQL nodes query, including rate-limit headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestPollResponse {
    /// Nodes returned, in the order requested, skipping deleted nodes.
    pub nodes: Vec<PolledPullRequest>,
    /// Remaining REST/GraphQL requests, when reported.
    pub rate_remaining: Option<i64>,
    /// Hourly request limit, when reported.
    pub rate_limit: Option<i64>,
    /// When the rate limit window resets, when reported.
    pub rate_reset: Option<OffsetDateTime>,
}

/// How a create-pull-request call failed.
#[derive(Debug, thiserror::Error)]
pub enum PullRequestRequestError {
    /// The request may have been applied, but its result is not known.
    #[error("github request outcome is unknown: {0}")]
    Unknown(String),
    /// GitHub definitely refused the request.
    #[error("{message}")]
    Refused {
        /// HTTP status, or 0 when no request was sent.
        status: u16,
        /// GitHub's message.
        message: String,
    },
    /// GitHub reports a pull request for this head already exists.
    #[error("a pull request already exists for this head")]
    AlreadyExists,
    /// GitHub returned a response the client could not understand.
    #[error("invalid github response: {0}")]
    Invalid(&'static str),
}

/// An issue returned by the REST API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubIssue {
    /// Issue number within the repository.
    pub number: i32,
    /// Web URL.
    pub url: String,
    /// Title.
    pub title: String,
}

/// One issue or pull request returned by the repository issues listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubIssueListItem {
    /// Issue or pull request number.
    pub number: i64,
    /// Title.
    pub title: String,
    /// Author login.
    pub author: String,
    /// Web URL.
    pub url: String,
    /// Whether the entry is a pull request.
    pub pull_request: bool,
}

/// One check run returned for a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubCheckRun {
    /// Check run name.
    pub name: String,
    /// Lifecycle status, such as `completed` or `in_progress`.
    pub status: String,
    /// Conclusion when completed.
    pub conclusion: Option<String>,
    /// Web URL.
    pub url: String,
    /// Head commit SHA the check run ran on.
    pub head_sha: String,
}

/// An issue comment returned by the REST API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubIssueComment {
    /// Web URL.
    pub url: String,
}

/// How a create-issue or create-comment call failed.
#[derive(Debug, thiserror::Error)]
pub enum IssueRequestError {
    /// The request may have been applied, but its result is not known.
    #[error("github request outcome is unknown: {0}")]
    Unknown(String),
    /// GitHub definitely refused the request.
    #[error("{message}")]
    Refused {
        /// GitHub's message.
        message: String,
    },
}

/// A GitHub App installation as reported by GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationInfo {
    /// GitHub's installation id.
    pub id: i64,
    /// Account id the App is installed on.
    pub account_id: i64,
    /// Account login the App is installed on.
    pub account_login: String,
    /// Whether the account is an organisation or a user.
    pub account_kind: GithubAccountKind,
    /// Suspension timestamp, when suspended.
    pub suspended_at: Option<String>,
}

/// The permissions requested for an installation token used by goal computers.
pub fn goal_token_permissions() -> serde_json::Value {
    serde_json::json!({
        "contents": "write",
        "metadata": "read",
        "pull_requests": "read",
        "checks": "read",
        "statuses": "read",
    })
}

/// An installation access token with its expiry. Its debug form hides the token.
#[derive(Clone, PartialEq, Eq)]
pub struct InstallationAccessToken {
    /// The token value.
    pub token: String,
    /// When GitHub expires the token.
    pub expires_at: OffsetDateTime,
}

impl std::fmt::Debug for InstallationAccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstallationAccessToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// One repository covered by an installation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstallationRepository {
    /// Owner and repository name, such as `octo/repo`.
    pub full_name: String,
    /// The repository's default branch.
    pub default_branch: String,
    /// Whether the repository is private.
    pub private: bool,
}

/// A page of repositories covered by an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationRepositories {
    /// Total number of repositories covered by the installation.
    pub total_count: i64,
    /// Repositories on this page.
    pub repositories: Vec<InstallationRepository>,
}

/// A user's organisation membership.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OrgMembership {
    /// Membership state, normally `active` or `pending`.
    #[serde(default = "default_active_state")]
    pub state: String,
    /// Membership role, normally `admin`, `member` or `billing_manager`.
    pub role: String,
}

impl OrgMembership {
    /// Whether the membership is an active organisation owner.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.state == "active" && self.role == "admin"
    }
}

fn default_active_state() -> String {
    "active".to_owned()
}

#[derive(Debug, Deserialize)]
struct RawManifestConversion {
    id: i64,
    slug: String,
    client_id: String,
    client_secret: String,
    #[serde(default)]
    webhook_secret: Option<String>,
    pem: String,
}

#[derive(Debug, Deserialize)]
struct RawOAuthResponse {
    access_token: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawInstallation {
    id: i64,
    account: RawAccount,
    target_type: String,
    #[serde(default)]
    suspended_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAccount {
    id: i64,
    login: String,
}

#[derive(Debug, Deserialize)]
struct RawInstallations {
    installations: Vec<RawInstallation>,
}

#[derive(Debug, Deserialize)]
struct RawAccessToken {
    token: String,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRepositories {
    total_count: i64,
    repositories: Vec<InstallationRepository>,
}

#[derive(Debug, Deserialize)]
struct RawRepository {
    id: i64,
    full_name: String,
    default_branch: String,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    node_id: String,
    number: i32,
    html_url: String,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    draft: bool,
    title: String,
    head: RawPullRef,
    base: RawPullRef,
}

#[derive(Debug, Deserialize)]
struct RawPullRef {
    #[serde(rename = "ref")]
    ref_name: String,
    #[serde(default)]
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawIssue {
    number: i32,
    html_url: String,
    title: String,
}

#[derive(Debug, Deserialize)]
struct RawIssueListItem {
    number: i64,
    title: String,
    html_url: String,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawUser {
    login: String,
}

#[derive(Debug, Deserialize)]
struct RawCheckRuns {
    #[serde(default)]
    check_runs: Vec<RawCheckRun>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRun {
    name: String,
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    html_url: String,
    head_sha: String,
}

#[derive(Debug, Deserialize)]
struct RawIssueComment {
    html_url: String,
}

#[derive(Debug, Deserialize)]
struct RawCompare {
    #[serde(default)]
    files: Vec<RawCompareFile>,
}

#[derive(Debug, Deserialize)]
struct RawCompareFile {
    filename: String,
    #[serde(default)]
    previous_filename: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
}

#[derive(Debug, Deserialize)]
struct RawBranch {
    commit: RawBranchCommit,
}

#[derive(Debug, Deserialize)]
struct RawBranchCommit {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawGraphqlResponse {
    data: Option<RawGraphqlData>,
    #[serde(default)]
    errors: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawGraphqlData {
    #[serde(default)]
    nodes: Vec<Option<RawGraphqlPullRequest>>,
}

#[derive(Debug, Deserialize)]
struct RawGraphqlPullRequest {
    id: String,
    number: i32,
    url: String,
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default, rename = "isDraft")]
    draft: bool,
    #[serde(default, rename = "reviewDecision")]
    review_decision: Option<String>,
    #[serde(default, rename = "headRefOid")]
    head_sha: String,
    #[serde(default, rename = "statusCheckRollup")]
    status_check_rollup: Option<RawCheckRollup>,
}

#[derive(Debug, Deserialize)]
struct RawCheckRollup {
    #[serde(default)]
    state: Option<String>,
}

/// A small client for the GitHub web and API endpoints used by the control plane.
pub struct GithubClient {
    http: reqwest::Client,
    web_url: String,
    api_url: String,
    graphql_url: String,
}

impl GithubClient {
    /// Creates a client pointed at `web_url` and `api_url`.
    pub fn new(web_url: &str, api_url: &str) -> Result<Self, GithubError> {
        let web = Url::parse(web_url).map_err(|_| GithubError::InvalidUrl)?;
        let api = Url::parse(api_url).map_err(|_| GithubError::InvalidUrl)?;
        for url in [&web, &api] {
            if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                return Err(GithubError::InvalidUrl);
            }
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let api_url = api_url.trim_end_matches('/').to_owned();
        let graphql_url = if api_url == "https://api.github.com" {
            "https://api.github.com/graphql".to_owned()
        } else if let Some(base) = api_url.strip_suffix("/api/v3") {
            format!("{base}/api/graphql")
        } else {
            format!("{api_url}/graphql")
        };
        Ok(Self {
            http,
            web_url: web_url.trim_end_matches('/').to_owned(),
            api_url,
            graphql_url,
        })
    }

    /// Converts a manifest flow code into the App's ids and secrets.
    pub async fn convert_manifest(&self, code: &str) -> Result<ManifestApp, GithubError> {
        let url = join_url(&self.api_url, &["app-manifests", code, "conversions"])?;
        let request = self
            .request(Method::POST, url)
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawManifestConversion>(self.http.execute(request)).await?;
        Ok(ManifestApp {
            id: response.id,
            slug: response.slug,
            client_id: response.client_id,
            client_secret: response.client_secret,
            webhook_secret: response.webhook_secret.unwrap_or_default(),
            pem: response.pem,
        })
    }

    /// Fetches a public GitHub user by login.
    pub async fn get_user_by_login(&self, login: &str) -> Result<GithubUser, GithubError> {
        let url = join_url(&self.api_url, &["users", login])?;
        let request = self
            .request(Method::GET, url)
            .build()
            .map_err(GithubError::Http)?;
        send_json(self.http.execute(request)).await
    }

    /// Exchanges an OAuth code for a user access token.
    pub async fn exchange_oauth_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
    ) -> Result<String, GithubError> {
        let url = join_url(&self.web_url, &["login", "oauth", "access_token"])?;
        let request = self
            .request(Method::POST, url)
            .json(&serde_json::json!({
                "client_id": client_id,
                "client_secret": client_secret,
                "code": code,
            }))
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawOAuthResponse>(self.http.execute(request)).await?;
        if response.error.is_some() {
            return Err(GithubError::InvalidResponse("oauth exchange failed"));
        }
        response
            .access_token
            .ok_or(GithubError::InvalidResponse("oauth token missing"))
    }

    /// Fetches the authenticated user for a user access token.
    pub async fn get_authenticated_user(
        &self,
        user_token: &str,
    ) -> Result<GithubUser, GithubError> {
        let url = join_url(&self.api_url, &["user"])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(user_token)
            .build()
            .map_err(GithubError::Http)?;
        send_json(self.http.execute(request)).await
    }

    /// Lists the App installations a user access token can see.
    pub async fn list_user_installations(
        &self,
        user_token: &str,
    ) -> Result<Vec<InstallationInfo>, GithubError> {
        let mut url = join_url(&self.api_url, &["user", "installations"])?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let request = self
            .request(Method::GET, url)
            .bearer_auth(user_token)
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawInstallations>(self.http.execute(request)).await?;
        response
            .installations
            .into_iter()
            .map(installation_from_raw)
            .collect()
    }

    /// Fetches one installation as the GitHub App.
    pub async fn get_installation(
        &self,
        app_jwt: &str,
        installation_id: i64,
    ) -> Result<InstallationInfo, GithubError> {
        let id = installation_id.to_string();
        let url = join_url(&self.api_url, &["app", "installations", &id])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(app_jwt)
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawInstallation>(self.http.execute(request)).await?;
        installation_from_raw(response)
    }

    /// Fetches a user's membership of an organisation as an installation.
    pub async fn org_membership(
        &self,
        installation_token: &str,
        org: &str,
        username: &str,
    ) -> Result<OrgMembership, GithubError> {
        let url = join_url(&self.api_url, &["orgs", org, "memberships", username])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(installation_token)
            .build()
            .map_err(GithubError::Http)?;
        send_json(self.http.execute(request)).await
    }

    /// Creates an installation access token scoped to reading organisation membership.
    pub async fn create_installation_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
    ) -> Result<String, GithubError> {
        let id = installation_id.to_string();
        let url = join_url(
            &self.api_url,
            &["app", "installations", &id, "access_tokens"],
        )?;
        let request = self
            .request(Method::POST, url)
            .bearer_auth(app_jwt)
            .json(&serde_json::json!({"permissions": {"members": "read"}}))
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawAccessToken>(self.http.execute(request)).await?;
        Ok(response.token)
    }

    /// Mints an installation access token with the permissions goal computers need.
    pub async fn create_goal_installation_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
    ) -> Result<InstallationAccessToken, GithubError> {
        let id = installation_id.to_string();
        let url = join_url(
            &self.api_url,
            &["app", "installations", &id, "access_tokens"],
        )?;
        let request = self
            .request(Method::POST, url)
            .bearer_auth(app_jwt)
            .json(&serde_json::json!({"permissions": goal_token_permissions()}))
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawAccessToken>(self.http.execute(request)).await?;
        let expires_at = response
            .expires_at
            .ok_or(GithubError::InvalidResponse("expires_at missing"))?;
        let expires_at = OffsetDateTime::parse(&expires_at, &Rfc3339)
            .map_err(|_| GithubError::InvalidResponse("invalid expires_at"))?;
        Ok(InstallationAccessToken {
            token: response.token,
            expires_at,
        })
    }

    /// Lists one page of repositories covered by an installation.
    pub async fn list_installation_repositories(
        &self,
        installation_token: &str,
        page: u32,
        per_page: u32,
    ) -> Result<InstallationRepositories, GithubError> {
        let mut url = join_url(&self.api_url, &["installation", "repositories"])?;
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("per_page", &per_page.to_string());
        let request = self
            .request(Method::GET, url)
            .bearer_auth(installation_token)
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawRepositories>(self.http.execute(request)).await?;
        Ok(InstallationRepositories {
            total_count: response.total_count,
            repositories: response.repositories,
        })
    }

    /// Fetches a repository with an installation token.
    pub async fn get_repository(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<GithubRepository, GithubError> {
        let url = join_url(&self.api_url, &["repos", owner, repo])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let raw: RawRepository = send_json(self.http.execute(request)).await?;
        Ok(GithubRepository {
            id: raw.id,
            full_name: raw.full_name,
            default_branch: raw.default_branch,
        })
    }

    /// Lists recent issues and pull requests in a repository, newest first.
    pub async fn list_repository_issues(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<GithubIssueListItem>, GithubError> {
        let mut url = join_url(&self.api_url, &["repos", owner, repo, "issues"])?;
        url.query_pairs_mut()
            .append_pair("state", "all")
            .append_pair("sort", "created")
            .append_pair("direction", "desc")
            .append_pair("per_page", "30");
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let raws: Vec<RawIssueListItem> = send_json(self.http.execute(request)).await?;
        Ok(raws
            .into_iter()
            .map(|raw| GithubIssueListItem {
                number: raw.number,
                title: raw.title,
                author: raw
                    .user
                    .map_or_else(|| "ghost".to_owned(), |user| user.login),
                url: raw.html_url,
                pull_request: raw.pull_request.is_some(),
            })
            .collect())
    }

    /// Lists check runs for a branch, up to 100.
    pub async fn list_check_runs(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<GithubCheckRun>, GithubError> {
        let mut url = join_url(
            &self.api_url,
            &["repos", owner, repo, "commits", branch, "check-runs"],
        )?;
        url.query_pairs_mut().append_pair("per_page", "100");
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let raw: RawCheckRuns = send_json(self.http.execute(request)).await?;
        Ok(raw
            .check_runs
            .into_iter()
            .map(|run| GithubCheckRun {
                name: run.name,
                status: run.status,
                conclusion: run.conclusion,
                url: run.html_url,
                head_sha: run.head_sha,
            })
            .collect())
    }

    /// Returns whether an installation token can read a branch from a repository.
    pub async fn branch_exists(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<bool, GithubError> {
        let url = join_url(&self.api_url, &["repos", owner, repo, "branches", branch])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let response = self.http.execute(request).await?;
        if response.status().as_u16() == 404 {
            return Ok(false);
        }
        if response.status().is_success() {
            Ok(true)
        } else {
            Err(GithubError::Status(response.status().as_u16()))
        }
    }

    /// Returns the head commit of a branch, or `None` when the branch does not exist.
    pub async fn branch_head(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        branch: &str,
    ) -> Result<Option<String>, GithubError> {
        let url = join_url(&self.api_url, &["repos", owner, repo, "branches", branch])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let response = self.http.execute(request).await?;
        if response.status().as_u16() == 404 {
            return Ok(None);
        }
        let status = response.status();
        if !status.is_success() {
            return Err(GithubError::Status(status.as_u16()));
        }
        let raw: RawBranch = response
            .json()
            .await
            .map_err(|_| GithubError::InvalidResponse("invalid branch"))?;
        Ok(Some(raw.commit.sha))
    }

    /// Lists the files changed between `base` and `head`.
    pub async fn compare_commits(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<ComparedFiles, GithubError> {
        let range = format!("{base}...{head}");
        let url = join_url(&self.api_url, &["repos", owner, repo, "compare", &range])?;
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let raw: RawCompare = send_json(self.http.execute(request)).await?;
        let truncated = raw.files.len() >= COMPARE_FILE_LIMIT;
        let files = raw
            .files
            .into_iter()
            .take(COMPARE_FILE_LIMIT)
            .map(|file| FileChange {
                path: file.filename,
                previous_path: file
                    .previous_filename
                    .filter(|previous| !previous.is_empty()),
                removed: file.status == "removed",
                additions: file.additions,
                deletions: file.deletions,
            })
            .collect();
        Ok(ComparedFiles { files, truncated })
    }

    /// Finds a pull request on a repository by head branch.
    pub async fn find_pull_request_by_head(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        head: &str,
        open_only: bool,
    ) -> Result<Option<GithubPullRequest>, GithubError> {
        let mut url = join_url(&self.api_url, &["repos", owner, repo, "pulls"])?;
        url.query_pairs_mut()
            .append_pair("state", if open_only { "open" } else { "all" })
            .append_pair("head", &format!("{owner}:{head}"));
        let request = self
            .request(Method::GET, url)
            .bearer_auth(token)
            .build()
            .map_err(GithubError::Http)?;
        let response = self.http.execute(request).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(GithubError::Status(status.as_u16()));
        }
        let raws: Vec<RawPullRequest> = response
            .json()
            .await
            .map_err(|_| GithubError::InvalidResponse("invalid pull request list"))?;
        let wanted_state = if open_only { Some("open") } else { None };
        Ok(raws.into_iter().map(pull_request_from_raw).find(|pull| {
            pull.head_ref == head
                && wanted_state.is_none_or(|state| pull.state.eq_ignore_ascii_case(state))
        }))
    }

    /// Creates a pull request and classifies the outcome for decision 35.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_pull_request(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<GithubPullRequest, PullRequestRequestError> {
        let url = join_url(&self.api_url, &["repos", owner, repo, "pulls"])
            .map_err(|_| PullRequestRequestError::Invalid("invalid github url"))?;
        let request = self
            .request(Method::POST, url)
            .bearer_auth(token)
            .timeout(pr_request_timeout())
            .json(&serde_json::json!({
                "title": title,
                "head": head,
                "base": base,
                "body": body,
                "draft": draft,
            }))
            .build()
            .map_err(|_| PullRequestRequestError::Invalid("invalid github request"))?;
        let response = match self.http.execute(request).await {
            Ok(response) => response,
            Err(error) => {
                if error.is_connect() && !error.is_timeout() {
                    return Err(PullRequestRequestError::Refused {
                        status: 0,
                        message: error.to_string(),
                    });
                }
                return Err(PullRequestRequestError::Unknown(error.to_string()));
            }
        };
        let status = response.status();
        if status.is_success() {
            let raw: RawPullRequest = response.json().await.map_err(|_| {
                PullRequestRequestError::Unknown("invalid github response after create".to_owned())
            })?;
            return Ok(pull_request_from_raw(raw));
        }
        let text = response.text().await.unwrap_or_default();
        if status.as_u16() == 422 && text.to_ascii_lowercase().contains("already exists") {
            return Err(PullRequestRequestError::AlreadyExists);
        }
        if status.is_server_error() {
            return Err(PullRequestRequestError::Unknown(format!(
                "github returned status {}",
                status.as_u16()
            )));
        }
        let message = github_error_message(&text)
            .unwrap_or_else(|| format!("github returned status {}", status.as_u16()));
        Err(PullRequestRequestError::Refused {
            status: status.as_u16(),
            message,
        })
    }

    /// Mints an installation token limited to one repository and pull request writes.
    ///
    /// `repository` may be `owner/name` or a bare name; GitHub accepts only the
    /// bare name here and answers 422 to an owner-qualified one.
    pub async fn create_pull_request_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
        repository: &str,
    ) -> Result<InstallationAccessToken, GithubError> {
        let name = repository
            .rsplit_once('/')
            .map_or(repository, |(_, name)| name);
        self.mint_installation_token(
            app_jwt,
            installation_id,
            serde_json::json!({
                "repositories": [name],
                "permissions": {"pull_requests": "write"},
            }),
        )
        .await
    }

    /// Mints an installation token limited to one repository and contents reads.
    ///
    /// `repository` may be `owner/name` or a bare name; GitHub accepts only the
    /// bare name here and answers 422 to an owner-qualified one.
    pub async fn create_compare_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
        repository: &str,
    ) -> Result<InstallationAccessToken, GithubError> {
        let name = repository
            .rsplit_once('/')
            .map_or(repository, |(_, name)| name);
        self.mint_installation_token(
            app_jwt,
            installation_id,
            serde_json::json!({
                "repositories": [name],
                "permissions": {"contents": "read"},
            }),
        )
        .await
    }

    /// Mints an installation token limited to one repository and issue writes.
    ///
    /// `repository` may be `owner/name` or a bare name; GitHub accepts only the
    /// bare name here and answers 422 to an owner-qualified one.
    pub async fn create_issue_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
        repository: &str,
    ) -> Result<InstallationAccessToken, GithubError> {
        let name = repository
            .rsplit_once('/')
            .map_or(repository, |(_, name)| name);
        self.mint_installation_token(
            app_jwt,
            installation_id,
            serde_json::json!({
                "repositories": [name],
                "permissions": {"issues": "write"},
            }),
        )
        .await
    }

    /// Creates an issue and classifies the outcome.
    pub async fn create_issue(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        title: &str,
        body: Option<&str>,
        labels: &[String],
    ) -> Result<GithubIssue, IssueRequestError> {
        let url = join_url(&self.api_url, &["repos", owner, repo, "issues"])
            .map_err(|_| IssueRequestError::Unknown("invalid github url".to_owned()))?;
        let mut payload = serde_json::json!({
            "title": title,
            "labels": labels,
        });
        if let Some(body) = body {
            payload["body"] = serde_json::json!(body);
        }
        let request = self
            .request(Method::POST, url)
            .bearer_auth(token)
            .timeout(pr_request_timeout())
            .json(&payload)
            .build()
            .map_err(|_| IssueRequestError::Unknown("invalid github request".to_owned()))?;
        let response = send_issue_request(self.http.execute(request)).await?;
        let raw: RawIssue = response.json().await.map_err(|_| {
            IssueRequestError::Unknown("invalid github response after create".to_owned())
        })?;
        Ok(GithubIssue {
            number: raw.number,
            url: raw.html_url,
            title: raw.title,
        })
    }

    /// Posts a comment on an issue or pull request and classifies the outcome.
    pub async fn create_issue_comment(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
        number: i32,
        body: &str,
    ) -> Result<GithubIssueComment, IssueRequestError> {
        let number = number.to_string();
        let url = join_url(
            &self.api_url,
            &["repos", owner, repo, "issues", &number, "comments"],
        )
        .map_err(|_| IssueRequestError::Unknown("invalid github url".to_owned()))?;
        let request = self
            .request(Method::POST, url)
            .bearer_auth(token)
            .timeout(pr_request_timeout())
            .json(&serde_json::json!({"body": body}))
            .build()
            .map_err(|_| IssueRequestError::Unknown("invalid github request".to_owned()))?;
        let response = send_issue_request(self.http.execute(request)).await?;
        let raw: RawIssueComment = response.json().await.map_err(|_| {
            IssueRequestError::Unknown("invalid github response after create".to_owned())
        })?;
        Ok(GithubIssueComment { url: raw.html_url })
    }

    /// Mints an installation token that can read issues, pull requests and checks.
    pub async fn create_event_read_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
    ) -> Result<InstallationAccessToken, GithubError> {
        self.mint_installation_token(
            app_jwt,
            installation_id,
            serde_json::json!({
                "permissions": {
                    "issues": "read",
                    "pull_requests": "read",
                    "checks": "read",
                }
            }),
        )
        .await
    }

    /// Mints an installation token with read-only contents, pull requests, checks and statuses.
    pub async fn create_read_installation_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
    ) -> Result<InstallationAccessToken, GithubError> {
        self.mint_installation_token(
            app_jwt,
            installation_id,
            serde_json::json!({
                "permissions": {
                    "contents": "read",
                    "pull_requests": "read",
                    "checks": "read",
                    "statuses": "read",
                }
            }),
        )
        .await
    }

    async fn mint_installation_token(
        &self,
        app_jwt: &str,
        installation_id: i64,
        body: serde_json::Value,
    ) -> Result<InstallationAccessToken, GithubError> {
        let id = installation_id.to_string();
        let url = join_url(
            &self.api_url,
            &["app", "installations", &id, "access_tokens"],
        )?;
        let request = self
            .request(Method::POST, url)
            .bearer_auth(app_jwt)
            .json(&body)
            .build()
            .map_err(GithubError::Http)?;
        let response = send_json::<RawAccessToken>(self.http.execute(request)).await?;
        let expires_at = response
            .expires_at
            .ok_or(GithubError::InvalidResponse("expires_at missing"))?;
        let expires_at = OffsetDateTime::parse(&expires_at, &Rfc3339)
            .map_err(|_| GithubError::InvalidResponse("invalid expires_at"))?;
        Ok(InstallationAccessToken {
            token: response.token,
            expires_at,
        })
    }

    /// Runs one GraphQL nodes query over pull request node ids.
    pub async fn query_pull_requests(
        &self,
        token: &str,
        node_ids: &[String],
    ) -> Result<PullRequestPollResponse, GithubError> {
        let url = Url::parse(&self.graphql_url).map_err(|_| GithubError::InvalidUrl)?;
        let query = "query($ids: [ID!]!) { nodes(ids: $ids) { ... on PullRequest { id number url state merged isDraft reviewDecision headRefOid statusCheckRollup { state } } } }";
        let request = self
            .request(Method::POST, url)
            .bearer_auth(token)
            .json(&serde_json::json!({
                "query": query,
                "variables": {"ids": node_ids},
            }))
            .build()
            .map_err(GithubError::Http)?;
        let response = self.http.execute(request).await?;
        let header_i64 = |name: &str| -> Option<i64> {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<i64>().ok())
        };
        let rate_remaining = header_i64("x-ratelimit-remaining");
        let rate_limit = header_i64("x-ratelimit-limit");
        let rate_reset = header_i64("x-ratelimit-reset")
            .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok());
        let status = response.status();
        if !status.is_success() {
            return Err(GithubError::Status(status.as_u16()));
        }
        let raw: RawGraphqlResponse = response
            .json()
            .await
            .map_err(|_| GithubError::InvalidResponse("invalid graphql response"))?;
        let data = raw
            .data
            .ok_or(GithubError::InvalidResponse(if raw.errors.is_some() {
                "graphql errors"
            } else {
                "graphql data missing"
            }))?;
        let nodes = data
            .nodes
            .into_iter()
            .flatten()
            .map(|node| PolledPullRequest {
                node_id: node.id,
                number: node.number,
                url: node.url,
                state: node.state,
                merged: node.merged,
                draft: node.draft,
                review_decision: node.review_decision,
                head_sha: node.head_sha,
                checks_state: node.status_check_rollup.and_then(|rollup| rollup.state),
            })
            .collect();
        Ok(PullRequestPollResponse {
            nodes,
            rate_remaining,
            rate_limit,
            rate_reset,
        })
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header(header::ACCEPT, ACCEPT)
            .header("X-GitHub-Api-Version", API_VERSION)
            .header(header::USER_AGENT, USER_AGENT)
    }
}

fn join_url(base: &str, segments: &[&str]) -> Result<Url, GithubError> {
    let mut url = Url::parse(base).map_err(|_| GithubError::InvalidUrl)?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| GithubError::InvalidUrl)?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}

async fn send_json<T: DeserializeOwned>(
    request: impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
) -> Result<T, GithubError> {
    let response = request.await?;
    let status = response.status();
    if !status.is_success() {
        return Err(GithubError::Status(status.as_u16()));
    }
    response
        .json::<T>()
        .await
        .map_err(|_| GithubError::InvalidResponse("invalid json"))
}

async fn send_issue_request(
    request: impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
) -> Result<reqwest::Response, IssueRequestError> {
    let response = request
        .await
        .map_err(|error| IssueRequestError::Unknown(error.to_string()))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    if status.is_server_error() {
        return Err(IssueRequestError::Unknown(format!(
            "github returned status {}",
            status.as_u16()
        )));
    }
    let message = github_error_message(&text)
        .unwrap_or_else(|| format!("github returned status {}", status.as_u16()));
    Err(IssueRequestError::Refused { message })
}

fn pull_request_from_raw(raw: RawPullRequest) -> GithubPullRequest {
    GithubPullRequest {
        node_id: raw.node_id,
        number: raw.number,
        url: raw.html_url,
        state: raw.state,
        merged: raw.merged,
        draft: raw.draft,
        title: raw.title,
        head_ref: raw.head.ref_name,
        head_sha: raw.head.sha,
        base_ref: raw.base.ref_name,
    }
}

fn github_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

#[cfg(not(test))]
fn pr_request_timeout() -> Duration {
    Duration::from_secs(15)
}

#[cfg(test)]
fn pr_request_timeout() -> Duration {
    Duration::from_millis(250)
}

fn installation_from_raw(raw: RawInstallation) -> Result<InstallationInfo, GithubError> {
    let account_kind = if raw.target_type.eq_ignore_ascii_case("organization") {
        GithubAccountKind::Organization
    } else if raw.target_type.eq_ignore_ascii_case("user") {
        GithubAccountKind::User
    } else {
        return Err(GithubError::InvalidResponse("unknown account kind"));
    };
    Ok(InstallationInfo {
        id: raw.id,
        account_id: raw.account.id,
        account_login: raw.account.login,
        account_kind,
        suspended_at: raw.suspended_at,
    })
}
