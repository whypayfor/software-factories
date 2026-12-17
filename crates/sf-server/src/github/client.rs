//! GitHub REST and OAuth client.

use std::time::Duration;

use reqwest::{Method, Url, header};
use serde::{Deserialize, de::DeserializeOwned};
use sf_db::GithubAccountKind;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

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

/// A small client for the GitHub web and API endpoints used by the control plane.
pub struct GithubClient {
    http: reqwest::Client,
    web_url: String,
    api_url: String,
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
        Ok(Self {
            http,
            web_url: web_url.trim_end_matches('/').to_owned(),
            api_url: api_url.trim_end_matches('/').to_owned(),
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
