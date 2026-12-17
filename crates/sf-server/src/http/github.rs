//! GitHub App and installation management HTTP handlers.

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sf_core::{
    authz::{Permission, Principal},
    ids::{OrgId, UserId},
    store::StoreError,
};
use sf_db::{
    AuditAction, AuditActor, AuditContext, GithubAccountKind, GithubAppCredentials,
    GithubLinkState, GithubLinkStatePurpose, GithubStateError, NewGithubApp, NewGithubInstallation,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{AppState, auth::Auth, error::ApiError};
use crate::github::{
    client::{GithubClient, GithubError, GithubUser, InstallationInfo},
    jwt::sign_app_jwt,
};

const STATE_TTL: time::Duration = time::Duration::minutes(10);
const DEFAULT_WEB_URL: &str = "https://github.com";
const DEFAULT_API_URL: &str = "https://api.github.com";
const MAX_APP_NAME_CHARS: usize = 100;

/// Request body for starting the App manifest flow.
#[derive(Debug, Deserialize)]
pub(super) struct CreateAppManifestRequest {
    name: String,
    github_org: Option<String>,
    web_url: Option<String>,
    public: Option<bool>,
    origin: String,
}

/// Response for starting the App manifest flow.
#[derive(Debug, Serialize)]
pub(super) struct ManifestResponse {
    post_url: String,
    manifest: Value,
    state: String,
}

/// Response with a URL for the browser to open.
#[derive(Debug, Serialize)]
pub(super) struct UrlResponse {
    url: String,
}

/// Body for the App manifest callback.
#[derive(Debug, Deserialize)]
pub(super) struct AppCallbackRequest {
    code: String,
    state: String,
}

/// Body for the OAuth installation callback.
#[derive(Debug, Deserialize)]
pub(super) struct OAuthCallbackRequest {
    code: Option<String>,
    state: Option<String>,
    installation_id: Option<i64>,
}

/// App summary returned by the GitHub status route.
#[derive(Debug, Serialize)]
pub(super) struct GithubAppSummary {
    slug: String,
    web_url: String,
}

/// Installation summary returned by the GitHub status route.
#[derive(Debug, Serialize)]
pub(super) struct GithubInstallationSummary {
    installation_id: i64,
    account_login: String,
    account_kind: &'static str,
    suspended: bool,
}

/// Response for the GitHub status route.
#[derive(Debug, Serialize)]
pub(super) struct GithubStatusResponse {
    app: Option<GithubAppSummary>,
    installation: Option<GithubInstallationSummary>,
}

enum LinkOutcome {
    Linked,
    Refused {
        reason: &'static str,
        installation_id: Option<i64>,
    },
}

fn require_user(auth: &Auth) -> Result<UserId, ApiError> {
    match auth.0.principal {
        Principal::User(id) => Ok(id),
        Principal::ServiceAccount(_) => Err(ApiError::BadRequest(
            "github flows require a user principal".to_owned(),
        )),
    }
}

fn normalize_http_origin(raw: &str) -> Result<String, ApiError> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|_| ApiError::BadRequest("origin must be an http(s) origin".to_owned()))?;
    let path_ok = parsed.path().is_empty() || parsed.path() == "/";
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !path_ok
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ApiError::BadRequest(
            "origin must be an http(s) origin with no path".to_owned(),
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn normalize_github_org(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let valid = raw.len() <= 100
        && !raw.starts_with('-')
        && !raw.ends_with('-')
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if !valid {
        return Err(ApiError::BadRequest("invalid github_org".to_owned()));
    }
    Ok(Some(raw.to_owned()))
}

fn api_url_for(web_url: &str) -> String {
    if web_url == DEFAULT_WEB_URL {
        DEFAULT_API_URL.to_owned()
    } else {
        format!("{web_url}/api/v3")
    }
}

async fn consume_state_for_callback(
    state: &AppState,
    raw_state: &str,
) -> Result<GithubLinkState, ApiError> {
    match state.github_store().consume_state(raw_state).await {
        Ok(link_state) => Ok(link_state),
        Err(GithubStateError::NotFound) => Err(ApiError::BadRequest("invalid state".to_owned())),
        Err(GithubStateError::Used) => Err(ApiError::BadRequest("state already used".to_owned())),
        Err(GithubStateError::Expired) => Err(ApiError::BadRequest("state expired".to_owned())),
        Err(GithubStateError::Store(error)) => Err(error.into()),
    }
}

fn refused_response(reason: &'static str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": {
                "code": reason,
                "message": reason.replace('_', " "),
            }
        })),
    )
        .into_response()
}

async fn refuse_link(
    state: &AppState,
    org: Option<OrgId>,
    actor: AuditActor,
    installation_id: Option<i64>,
    reason: &'static str,
    context: &AuditContext,
) -> Result<Response, ApiError> {
    let target = org.map_or_else(|| "github".to_owned(), |org| org.to_string());
    crate::audit::record_now(
        &state.audit,
        org,
        actor,
        AuditAction::GithubLinkRefused,
        &target,
        json!({
            "reason": reason,
            "org_id": org.map(|org| org.to_string()),
            "installation_id": installation_id,
        }),
        context,
    )
    .await?;
    Ok(refused_response(reason))
}

async fn github_status(
    state: &AppState,
    org: Option<OrgId>,
) -> Result<GithubStatusResponse, ApiError> {
    let org = org.ok_or(ApiError::NotFound)?;
    let github = state.github_store();
    let app = github.app().await?;
    let installation = github.installation_for_org(org).await?;
    Ok(GithubStatusResponse {
        app: app.map(|app| GithubAppSummary {
            slug: app.slug,
            web_url: app.web_url,
        }),
        installation: installation.map(|installation| GithubInstallationSummary {
            installation_id: installation.installation_id,
            account_login: installation.account_login,
            account_kind: installation.account_kind.as_str(),
            suspended: installation.suspended_at.is_some(),
        }),
    })
}

/// Returns the App status and the caller org's installation.
pub(super) async fn status(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<GithubStatusResponse>, ApiError> {
    Ok(Json(github_status(&state, auth.0.org).await?))
}

/// Starts the manifest flow for creating the instance's GitHub App.
pub(super) async fn create_app_manifest(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<CreateAppManifestRequest>, JsonRejection>,
) -> Result<Json<ManifestResponse>, ApiError> {
    auth.require(Permission::InstanceManage, None)?;
    let user_id = require_user(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > MAX_APP_NAME_CHARS {
        return Err(ApiError::BadRequest(
            "name must be between 1 and 100 characters".to_owned(),
        ));
    }
    let origin = normalize_http_origin(&request.origin)?;
    let web_url = match request.web_url.as_deref() {
        Some(web_url) => normalize_http_origin(web_url)?,
        None => DEFAULT_WEB_URL.to_owned(),
    };
    let github_org = normalize_github_org(request.github_org.as_deref())?;
    let github = state.github_store();
    if github.app().await?.is_some() {
        return Err(ApiError::Conflict("github app already exists".to_owned()));
    }
    let api_url = api_url_for(&web_url);
    let state_value = github
        .create_state(
            GithubLinkStatePurpose::CreateApp,
            None,
            user_id,
            Some(&web_url),
            Some(&api_url),
            STATE_TTL,
        )
        .await?;
    let post_url = match github_org.as_deref() {
        Some(org) => format!("{web_url}/organizations/{org}/settings/apps/new"),
        None => format!("{web_url}/settings/apps/new"),
    };
    let manifest = json!({
        "name": name,
        "url": origin,
        "public": request.public.unwrap_or(false),
        "redirect_url": format!("{origin}/settings/github/app-callback"),
        "callback_urls": [format!("{origin}/settings/github/callback")],
        "request_oauth_on_install": true,
        "hook_attributes": {
            "url": format!("{origin}/v1/github/webhook"),
            "active": false,
        },
        "default_events": [
            "pull_request",
            "pull_request_review",
            "check_suite",
            "status",
        ],
        "default_permissions": {
            "contents": "write",
            "pull_requests": "write",
            "checks": "read",
            "statuses": "read",
            "members": "read",
        },
    });
    Ok(Json(ManifestResponse {
        post_url,
        manifest,
        state: state_value,
    }))
}

/// Completes the manifest flow and stores the created GitHub App.
pub(super) async fn app_callback(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<AppCallbackRequest>, JsonRejection>,
) -> Result<Json<GithubStatusResponse>, ApiError> {
    auth.require(Permission::InstanceManage, None)?;
    let user_id = require_user(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.code.trim().is_empty() {
        return Err(ApiError::BadRequest("code is required".to_owned()));
    }
    let context = auth.audit_context(None, None);
    let link_state = consume_state_for_callback(&state, &request.state).await?;
    if link_state.purpose != GithubLinkStatePurpose::CreateApp {
        return Err(ApiError::BadRequest("invalid state".to_owned()));
    }
    if link_state.user_id != user_id {
        return Err(ApiError::Forbidden);
    }
    let web_url = link_state.web_url.as_deref().unwrap_or(DEFAULT_WEB_URL);
    let api_url = link_state
        .api_url
        .clone()
        .unwrap_or_else(|| api_url_for(web_url));
    let client = GithubClient::new(web_url, &api_url)
        .map_err(|error| ApiError::Internal(Box::new(error)))?;
    let app = client
        .convert_manifest(&request.code)
        .await
        .map_err(|error| ApiError::Internal(Box::new(error)))?;
    let bot_login = format!("{}[bot]", app.slug);
    let bot = client
        .get_user_by_login(&bot_login)
        .await
        .map_err(|error| ApiError::Internal(Box::new(error)))?;
    let new_app = NewGithubApp {
        app_id: app.id,
        slug: app.slug,
        client_id: app.client_id,
        bot_user_id: bot.id,
        web_url: web_url.to_owned(),
        api_url,
        private_key: app.pem,
        client_secret: app.client_secret,
        webhook_secret: app.webhook_secret,
        webhooks_enabled: false,
        created_by: link_state.user_id,
    };
    state
        .github_store()
        .create_app_audited(new_app, AuditActor::User(link_state.user_id), &context)
        .await?;
    Ok(Json(github_status(&state, auth.0.org).await?))
}

/// Starts installing the GitHub App and linking the new installation.
pub(super) async fn install(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<UrlResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require(Permission::GithubManage, None)?;
    let user_id = require_user(&auth)?;
    let github = state.github_store();
    let app = github
        .app()
        .await?
        .ok_or_else(|| ApiError::Conflict("github app is not configured".to_owned()))?;
    let state_value = github
        .create_state(
            GithubLinkStatePurpose::Install,
            Some(org),
            user_id,
            Some(&app.web_url),
            Some(&app.api_url),
            STATE_TTL,
        )
        .await?;
    let mut url =
        reqwest::Url::parse(&app.web_url).map_err(|error| ApiError::Internal(Box::new(error)))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| ApiError::Internal(Box::new(GithubError::InvalidUrl)))?;
        path.pop_if_empty()
            .push("apps")
            .push(&app.slug)
            .push("installations")
            .push("new");
    }
    url.query_pairs_mut().append_pair("state", &state_value);
    Ok(Json(UrlResponse {
        url: url.to_string(),
    }))
}

/// Starts the OAuth flow for linking an existing installation.
pub(super) async fn link(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<UrlResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require(Permission::GithubManage, None)?;
    let user_id = require_user(&auth)?;
    let github = state.github_store();
    let app = github
        .app()
        .await?
        .ok_or_else(|| ApiError::Conflict("github app is not configured".to_owned()))?;
    let state_value = github
        .create_state(
            GithubLinkStatePurpose::Link,
            Some(org),
            user_id,
            Some(&app.web_url),
            Some(&app.api_url),
            STATE_TTL,
        )
        .await?;
    let mut url =
        reqwest::Url::parse(&app.web_url).map_err(|error| ApiError::Internal(Box::new(error)))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| ApiError::Internal(Box::new(GithubError::InvalidUrl)))?;
        path.pop_if_empty()
            .push("login")
            .push("oauth")
            .push("authorize");
    }
    url.query_pairs_mut()
        .append_pair("client_id", &app.client_id)
        .append_pair("state", &state_value);
    Ok(Json(UrlResponse {
        url: url.to_string(),
    }))
}

/// Completes installation linking after OAuth and the installation checks.
pub(super) async fn oauth_callback(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<OAuthCallbackRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    auth.require(Permission::GithubManage, None)?;
    let user_id = require_user(&auth)?;
    let auth_org = auth.0.org;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let context = auth.audit_context(None, None);
    let Some(raw_state) = request.state.as_deref().filter(|value| !value.is_empty()) else {
        return refuse_link(
            &state,
            None,
            AuditActor::User(user_id),
            request.installation_id,
            "missing_state",
            &context,
        )
        .await;
    };
    let link_state = match state.github_store().consume_state(raw_state).await {
        Ok(link_state) => link_state,
        Err(error) => {
            let reason = match error {
                GithubStateError::NotFound => "invalid_state",
                GithubStateError::Used => "state_used",
                GithubStateError::Expired => "state_expired",
                GithubStateError::Store(error) => {
                    return Err(error.into());
                }
            };
            return refuse_link(
                &state,
                None,
                AuditActor::User(user_id),
                request.installation_id,
                reason,
                &context,
            )
            .await;
        }
    };
    let actor = AuditActor::User(link_state.user_id);
    let some_org = link_state.org_id;
    if link_state.user_id != user_id || some_org != auth_org {
        return refuse_link(
            &state,
            some_org,
            AuditActor::User(user_id),
            request.installation_id,
            "wrong_user",
            &context,
        )
        .await;
    }
    if !matches!(
        link_state.purpose,
        GithubLinkStatePurpose::Install | GithubLinkStatePurpose::Link
    ) {
        return refuse_link(
            &state,
            some_org,
            actor,
            request.installation_id,
            "invalid_purpose",
            &context,
        )
        .await;
    }
    let Some(org) = some_org else {
        return refuse_link(
            &state,
            None,
            actor,
            request.installation_id,
            "invalid_state",
            &context,
        )
        .await;
    };
    let github = state.github_store();
    let Some(credentials) = github.credentials().await? else {
        return refuse_link(
            &state,
            Some(org),
            actor,
            request.installation_id,
            "app_not_configured",
            &context,
        )
        .await;
    };
    let Some(code) = request.code.as_deref().filter(|value| !value.is_empty()) else {
        return refuse_link(
            &state,
            Some(org),
            actor,
            request.installation_id,
            "missing_code",
            &context,
        )
        .await;
    };
    let outcome = perform_link(
        &state,
        &credentials,
        &link_state,
        org,
        code,
        request.installation_id,
        &context,
    )
    .await?;
    match outcome {
        LinkOutcome::Linked => Ok(Json(github_status(&state, auth_org).await?).into_response()),
        LinkOutcome::Refused {
            reason,
            installation_id,
        } => refuse_link(&state, Some(org), actor, installation_id, reason, &context).await,
    }
}

async fn perform_link(
    state: &AppState,
    credentials: &GithubAppCredentials,
    link_state: &GithubLinkState,
    org: OrgId,
    code: &str,
    requested_installation_id: Option<i64>,
    context: &AuditContext,
) -> Result<LinkOutcome, ApiError> {
    let github = state.github_store();
    let app = &credentials.app;
    let client = GithubClient::new(&app.web_url, &app.api_url)
        .map_err(|error| ApiError::Internal(Box::new(error)))?;
    let user_token = match client
        .exchange_oauth_code(&app.client_id, &credentials.client_secret, code)
        .await
    {
        Ok(token) => token,
        Err(_) => return Ok(link_refused("oauth_failed", requested_installation_id)),
    };
    let github_user = match client.get_authenticated_user(&user_token).await {
        Ok(user) => user,
        Err(_) => {
            drop(user_token);
            return Ok(link_refused("oauth_failed", requested_installation_id));
        }
    };
    let installations = match client.list_user_installations(&user_token).await {
        Ok(installations) => installations,
        Err(_) => {
            drop(user_token);
            return Ok(link_refused("oauth_failed", requested_installation_id));
        }
    };
    drop(user_token);
    let app_jwt = sign_app_jwt(
        &credentials.private_key,
        &app.client_id,
        OffsetDateTime::now_utc(),
    )
    .map_err(|error| ApiError::Internal(Box::new(error)))?;
    let selected = if let Some(installation_id) = requested_installation_id {
        if !installations
            .iter()
            .any(|installation| installation.id == installation_id)
        {
            return Ok(link_refused(
                "installation_not_visible",
                Some(installation_id),
            ));
        }
        match client.get_installation(&app_jwt, installation_id).await {
            Ok(installation) => installation,
            Err(GithubError::Status(404)) => {
                return Ok(link_refused(
                    "installation_not_visible",
                    Some(installation_id),
                ));
            }
            Err(_) => {
                return Ok(link_refused("github_unavailable", Some(installation_id)));
            }
        }
    } else {
        if link_state.purpose != GithubLinkStatePurpose::Link {
            return Ok(link_refused("missing_installation_id", None));
        }
        let mut candidates = Vec::new();
        for installation in installations {
            let administers =
                match user_administers(&client, &app_jwt, &github_user, &installation).await {
                    Ok(value) => value,
                    Err(_) => return Ok(link_refused("github_unavailable", None)),
                };
            if !administers {
                continue;
            }
            if github.installation_by_id(installation.id).await?.is_some() {
                continue;
            }
            candidates.push(installation);
        }
        if candidates.is_empty() {
            return Ok(link_refused("no_installation", None));
        }
        if candidates.len() > 1 {
            return Ok(link_refused("multiple_installations", None));
        }
        candidates.remove(0)
    };
    let administers = match user_administers(&client, &app_jwt, &github_user, &selected).await {
        Ok(value) => value,
        Err(_) => {
            return Ok(link_refused("github_unavailable", Some(selected.id)));
        }
    };
    if !administers {
        let reason = match selected.account_kind {
            GithubAccountKind::Organization => "not_org_admin",
            GithubAccountKind::User => "not_account_owner",
        };
        return Ok(link_refused(reason, Some(selected.id)));
    }
    if github.installation_by_id(selected.id).await?.is_some()
        || github.installation_for_org(org).await?.is_some()
    {
        return Ok(link_refused("already_linked", Some(selected.id)));
    }
    let suspended_at = selected
        .suspended_at
        .as_deref()
        .map(|value| {
            OffsetDateTime::parse(value, &Rfc3339)
                .map_err(|error| ApiError::Internal(Box::new(error)))
        })
        .transpose()?;
    let installation = NewGithubInstallation {
        installation_id: selected.id,
        org_id: org,
        account_id: selected.account_id,
        account_login: selected.account_login.clone(),
        account_kind: selected.account_kind,
        suspended_at,
        linked_by: link_state.user_id,
    };
    match github
        .link_installation_audited(installation, AuditActor::User(link_state.user_id), context)
        .await
    {
        Ok(_) => Ok(LinkOutcome::Linked),
        Err(StoreError::Conflict(_)) => Ok(link_refused("already_linked", Some(selected.id))),
        Err(error) => Err(error.into()),
    }
}

async fn user_administers(
    client: &GithubClient,
    app_jwt: &str,
    github_user: &GithubUser,
    installation: &InstallationInfo,
) -> Result<bool, GithubError> {
    match installation.account_kind {
        GithubAccountKind::User => Ok(installation.account_id == github_user.id),
        GithubAccountKind::Organization => {
            let installation_token = client
                .create_installation_token(app_jwt, installation.id)
                .await?;
            let membership = client
                .org_membership(
                    &installation_token,
                    &installation.account_login,
                    &github_user.login,
                )
                .await;
            drop(installation_token);
            Ok(membership?.is_admin())
        }
    }
}

fn link_refused(reason: &'static str, installation_id: Option<i64>) -> LinkOutcome {
    LinkOutcome::Refused {
        reason,
        installation_id,
    }
}

/// Unlinks the caller org's GitHub App installation.
pub(super) async fn unlink_installation(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<StatusCode, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require(Permission::GithubManage, None)?;
    let actor = AuditActor::from_principal(auth.0.principal);
    state
        .github_store()
        .unlink_installation_audited(org, actor, &auth.audit_context(None, None))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    use axum::{
        Json, Router,
        extract::{Path, State},
        http::{HeaderMap, StatusCode, header},
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        ids::UserId,
    };
    use sf_db::{ApiKeys, GithubAccountKind};
    use sqlx::Row;
    use tokio::{net::TcpListener, task::JoinHandle};

    use crate::{
        github::TEST_PRIVATE_KEY_PEM,
        http::test_support::{RouteEnv, request, send_json, test_env},
    };

    #[derive(Clone)]
    struct FakeGithub {
        inner: Arc<Mutex<FakeState>>,
    }

    #[derive(Default)]
    struct FakeState {
        users: BTreeMap<String, FakeUser>,
        installations: BTreeMap<i64, FakeInstallation>,
        token_installations: BTreeMap<String, Vec<i64>>,
        memberships: BTreeMap<(String, String), String>,
        requests: Vec<RecordedRequest>,
    }

    #[derive(Clone)]
    struct FakeUser {
        id: i64,
        login: String,
    }

    #[derive(Clone)]
    struct FakeInstallation {
        id: i64,
        account_id: i64,
        account_login: String,
        kind: GithubAccountKind,
        suspended_at: Option<String>,
    }

    struct RecordedRequest {
        path: String,
        accept: Option<String>,
        api_version: Option<String>,
        user_agent: Option<String>,
    }

    impl FakeGithub {
        fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(FakeState::default())),
            }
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
                });
        }

        fn add_user(&self, token: &str, id: i64, login: &str) {
            self.inner.lock().expect("fake lock").users.insert(
                token.to_owned(),
                FakeUser {
                    id,
                    login: login.to_owned(),
                },
            );
        }

        fn add_installation(&self, installation: FakeInstallation) {
            self.inner
                .lock()
                .expect("fake lock")
                .installations
                .insert(installation.id, installation);
        }

        fn set_token_installations(&self, token: &str, ids: Vec<i64>) {
            self.inner
                .lock()
                .expect("fake lock")
                .token_installations
                .insert(token.to_owned(), ids);
        }

        fn set_membership(&self, org: &str, username: &str, role: &str) {
            self.inner
                .lock()
                .expect("fake lock")
                .memberships
                .insert((org.to_owned(), username.to_owned()), role.to_owned());
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            let inner = self.inner.lock().expect("fake lock");
            inner
                .requests
                .iter()
                .map(|request| RecordedRequest {
                    path: request.path.clone(),
                    accept: request.accept.clone(),
                    api_version: request.api_version.clone(),
                    user_agent: request.user_agent.clone(),
                })
                .collect()
        }
    }

    impl FakeInstallation {
        fn org(id: i64, account_id: i64, login: &str, suspended_at: Option<&str>) -> Self {
            Self {
                id,
                account_id,
                account_login: login.to_owned(),
                kind: GithubAccountKind::Organization,
                suspended_at: suspended_at.map(str::to_owned),
            }
        }

        fn user(id: i64, account_id: i64, login: &str) -> Self {
            Self {
                id,
                account_id,
                account_login: login.to_owned(),
                kind: GithubAccountKind::User,
                suspended_at: None,
            }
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
            _body: Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            fake.record(
                &format!("/api/v3/app/installations/{id}/access_tokens"),
                &headers,
            );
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
            let exists = fake
                .inner
                .lock()
                .expect("fake lock")
                .installations
                .contains_key(&id);
            if !exists {
                return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
            }
            (
                StatusCode::CREATED,
                Json(json!({
                    "token": "ghs-test-token",
                    "expires_at": "2026-12-17T01:00:00Z",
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
            .route("/orgs/{org}/memberships/{username}", get(org_membership))
            .with_state(fake.clone());
        Router::new()
            .route("/login/oauth/access_token", post(oauth_token))
            .nest("/api/v3", api)
            .with_state(fake)
    }

    struct FakeServer {
        base_url: String,
        fake: FakeGithub,
        task: JoinHandle<()>,
    }

    impl FakeServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds fake github");
            let addr = listener.local_addr().expect("fake github address");
            let fake = FakeGithub::new();
            let app = fake_router(fake.clone());
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                base_url: format!("http://{addr}"),
                fake,
                task,
            }
        }

        fn configure_linking(&self) {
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

    async fn make_user(
        env: &RouteEnv,
        email: &str,
        role: BuiltinRole,
        instance_admin: bool,
    ) -> (UserId, String) {
        let user = env
            .state
            .tenancy
            .create_user(email, email, instance_admin)
            .await
            .expect("creates user");
        env.state
            .tenancy
            .bind_role(env.org, None, Principal::User(user.id), role)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(user.id), "test", None, None)
            .await
            .expect("creates key");
        (user.id, key)
    }

    fn manifest_body(fake: &FakeServer) -> Value {
        json!({
            "name": "Software Factory",
            "origin": "https://sf.example.test",
            "web_url": fake.base_url,
            "public": false,
        })
    }

    async fn create_app(env: &RouteEnv, fake: &FakeServer, instance_key: &str) -> Value {
        let (status, manifest) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(instance_key),
            Some(&manifest_body(fake)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {manifest}");
        let state = manifest["state"].as_str().expect("state string");
        let (status, body) = send_callback(
            env,
            "/v1/github/app/callback",
            None,
            &json!({"code": "manifest-code", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {body}");
        let (status, body) = send_callback(
            env,
            "/v1/github/app/callback",
            Some(instance_key),
            &json!({"code": "manifest-code", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        manifest
    }

    async fn send_callback(
        env: &RouteEnv,
        path: &str,
        key: Option<&str>,
        body: &Value,
    ) -> (StatusCode, Value) {
        send_json(&env.state, "POST", path, key, Some(body)).await
    }

    fn assert_refused(status: StatusCode, body: &Value, reason: &str) {
        assert_eq!(status, StatusCode::CONFLICT, "response was {body}");
        assert_eq!(body["error"]["code"], reason, "response was {body}");
    }

    async fn start_flow(env: &RouteEnv, path: &str, key: &str) -> (String, String) {
        let (status, body) = send_json(&env.state, "POST", path, Some(key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        let url = body["url"].as_str().expect("url string");
        let parsed = reqwest::Url::parse(url).expect("url parses");
        let state = parsed
            .query_pairs()
            .find(|(name, _)| name == "state")
            .map(|(_, value)| value.into_owned())
            .expect("state query");
        (url.to_owned(), state)
    }

    fn git_string(value: &Value) -> String {
        value.as_str().expect("string").to_owned()
    }

    #[tokio::test]
    async fn client_sends_documented_headers() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        let instance = make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        create_app(&env, &fake, &instance.1).await;
        let requests = fake.fake.requests();
        assert!(!requests.is_empty());
        for recorded in requests {
            assert_eq!(
                recorded.accept.as_deref(),
                Some("application/vnd.github+json"),
                "{}",
                recorded.path
            );
            assert_eq!(
                recorded.api_version.as_deref(),
                Some("2026-03-10"),
                "{}",
                recorded.path
            );
            assert_eq!(
                recorded.user_agent.as_deref(),
                Some("software-factories"),
                "{}",
                recorded.path
            );
        }
    }

    #[tokio::test]
    async fn manifest_route_returns_documented_manifest_and_refuses_second_app() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (_, admin_key) = make_user(&env, "admin@example.com", BuiltinRole::Admin, false).await;

        for key in [&env.member_key, &env.viewer_key, &admin_key] {
            let (status, _) = send_json(
                &env.state,
                "POST",
                "/v1/github/app/manifest",
                Some(key),
                Some(&manifest_body(&fake)),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let bad_origin = json!({
            "name": "Software Factory",
            "origin": "https://sf.example.test/app",
            "web_url": fake.base_url,
        });
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(&instance_key),
            Some(&bad_origin),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let body = json!({
            "name": "Software Factory",
            "github_org": "acme-github",
            "origin": "https://sf.example.test",
            "web_url": fake.base_url,
            "public": true,
        });
        let (status, manifest) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(&instance_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {manifest}");
        assert_eq!(
            manifest["post_url"],
            format!(
                "{}/organizations/acme-github/settings/apps/new",
                fake.base_url
            )
        );
        let state = git_string(&manifest["state"]);
        assert_eq!(state.len(), 64);
        assert_eq!(
            manifest["manifest"],
            json!({
                "name": "Software Factory",
                "url": "https://sf.example.test",
                "public": true,
                "redirect_url": "https://sf.example.test/settings/github/app-callback",
                "callback_urls": ["https://sf.example.test/settings/github/callback"],
                "request_oauth_on_install": true,
                "hook_attributes": {
                    "url": "https://sf.example.test/v1/github/webhook",
                    "active": false,
                },
                "default_events": [
                    "pull_request",
                    "pull_request_review",
                    "check_suite",
                    "status",
                ],
                "default_permissions": {
                    "contents": "write",
                    "pull_requests": "write",
                    "checks": "read",
                    "statuses": "read",
                    "members": "read",
                },
            })
        );
        let row =
            sqlx::query("SELECT row_to_json(s)::text AS row, state_hash FROM github_link_states s")
                .fetch_one(env.db.pool())
                .await
                .expect("reads state row");
        let state_hash: Vec<u8> = row.try_get("state_hash").expect("state hash");
        let row_json: String = row.try_get("row").expect("row json");
        assert_eq!(state_hash.len(), 32);
        assert_ne!(state_hash, state.as_bytes());
        assert!(!row_json.contains(&state));
        assert_eq!(row_json.matches(&state).count(), 0);

        let (status, body) = send_callback(
            &env,
            "/v1/github/app/callback",
            Some(&instance_key),
            &json!({"code": "manifest-code", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(
            body,
            json!({
                "app": {"slug": "software-factory", "web_url": fake.base_url},
                "installation": null,
            })
        );

        let (status, conflict) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(&instance_key),
            Some(&manifest_body(&fake)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {conflict}");
    }

    #[tokio::test]
    async fn app_callback_stores_encrypted_app_and_refuses_reused_state() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        let (instance_id, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let manifest = create_app(&env, &fake, &instance_key).await;
        let state = git_string(&manifest["state"]);
        let _ = state;

        let row = sqlx::query(
            "SELECT app_id, slug, client_id, bot_user_id, web_url, api_url,
                    webhooks_enabled, created_by, private_key_enc, client_secret_enc,
                    webhook_secret_enc
             FROM github_app",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads app row");
        assert_eq!(row.try_get::<i64, _>("app_id").expect("app id"), 4242);
        assert_eq!(
            row.try_get::<String, _>("slug").expect("slug"),
            "software-factory"
        );
        assert_eq!(
            row.try_get::<String, _>("client_id").expect("client id"),
            "Iv1.fake-client"
        );
        assert_eq!(row.try_get::<i64, _>("bot_user_id").expect("bot id"), 777);
        assert_eq!(
            row.try_get::<String, _>("web_url").expect("web url"),
            fake.base_url
        );
        assert_eq!(
            row.try_get::<String, _>("api_url").expect("api url"),
            format!("{}/api/v3", fake.base_url)
        );
        assert!(
            !row.try_get::<bool, _>("webhooks_enabled")
                .expect("webhooks")
        );
        assert_eq!(
            row.try_get::<uuid::Uuid, _>("created_by")
                .expect("created by"),
            instance_id.as_uuid()
        );
        let private_enc: Vec<u8> = row.try_get("private_key_enc").expect("private key");
        let client_enc: Vec<u8> = row.try_get("client_secret_enc").expect("client secret");
        let webhook_enc: Vec<u8> = row.try_get("webhook_secret_enc").expect("webhook secret");
        for encrypted in [&private_enc, &client_enc, &webhook_enc] {
            assert!(!encrypted.is_empty());
        }
        assert!(
            !private_enc
                .windows(TEST_PRIVATE_KEY_PEM.len())
                .any(|window| window == TEST_PRIVATE_KEY_PEM.as_bytes())
        );
        assert!(
            !client_enc
                .windows(b"client-secret".len())
                .any(|window| window == b"client-secret")
        );
        assert!(
            !webhook_enc
                .windows(b"webhook-secret".len())
                .any(|window| window == b"webhook-secret")
        );
        let row_json: String = sqlx::query_scalar("SELECT row_to_json(a)::text FROM github_app a")
            .fetch_one(env.db.pool())
            .await
            .expect("reads app json");
        assert!(!row_json.contains("BEGIN RSA PRIVATE KEY"));
        assert!(!row_json.contains("client-secret"));
        assert!(!row_json.contains("webhook-secret"));

        let credentials = env
            .state
            .github_store()
            .credentials()
            .await
            .expect("reads credentials")
            .expect("app exists");
        assert_eq!(credentials.private_key, TEST_PRIVATE_KEY_PEM);
        assert_eq!(credentials.client_secret, "client-secret");
        assert_eq!(credentials.webhook_secret, "webhook-secret");

        let audit: String = sqlx::query_scalar(
            "SELECT row_to_json(a)::text FROM audit_events a WHERE action = 'github.app_created'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads app audit");
        let audit: Value = serde_json::from_str(&audit).expect("audit parses");
        assert_eq!(audit["target"], "4242");
        assert!(!audit.to_string().contains("BEGIN RSA PRIVATE KEY"));
        assert!(!audit.to_string().contains("client-secret"));
        assert!(!audit.to_string().contains("webhook-secret"));

        let (status, body) = send_callback(
            &env,
            "/v1/github/app/callback",
            Some(&instance_key),
            &json!({"code": "manifest-code", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {body}");
        let app_count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_app")
            .fetch_one(env.db.pool())
            .await
            .expect("counts apps");
        assert_eq!(app_count, 1);
    }

    #[tokio::test]
    async fn app_callback_refuses_unauthenticated_wrong_user_and_expired_state() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (_, other_key) =
            make_user(&env, "other-instance@example.com", BuiltinRole::Owner, true).await;
        let body = json!({
            "name": "Software Factory",
            "origin": "https://sf.example.test",
            "web_url": fake.base_url,
        });
        let (status, manifest) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(&instance_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {manifest}");
        let state = git_string(&manifest["state"]);
        let callback_body = json!({"code": "manifest-code", "state": state});
        let (status, response) =
            send_callback(&env, "/v1/github/app/callback", None, &callback_body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {response}");
        for key in [&env.member_key, &env.viewer_key, &env.owner_key] {
            let (status, response) =
                send_callback(&env, "/v1/github/app/callback", Some(key), &callback_body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "response was {response}");
        }
        let (status, response) = send_callback(
            &env,
            "/v1/github/app/callback",
            Some(&other_key),
            &callback_body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {response}");
        let app_count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_app")
            .fetch_one(env.db.pool())
            .await
            .expect("counts apps");
        assert_eq!(app_count, 0);
        let (status, response) = send_callback(
            &env,
            "/v1/github/app/callback",
            Some(&instance_key),
            &callback_body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {response}");
        let app_count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_app")
            .fetch_one(env.db.pool())
            .await
            .expect("counts apps");
        assert_eq!(app_count, 0);

        let (status, manifest) = send_json(
            &env.state,
            "POST",
            "/v1/github/app/manifest",
            Some(&instance_key),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {manifest}");
        let state = git_string(&manifest["state"]);
        sqlx::query("UPDATE github_link_states SET expires_at = now() - interval '1 minute'")
            .execute(env.db.pool())
            .await
            .expect("expires states");
        let (status, response) = send_callback(
            &env,
            "/v1/github/app/callback",
            Some(&instance_key),
            &json!({"code": "manifest-code", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "response was {response}");
    }

    #[tokio::test]
    async fn linking_succeeds_and_status_unlink_and_permissions_work() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        fake.configure_linking();
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (admin_id, admin_key) =
            make_user(&env, "admin@example.com", BuiltinRole::Admin, false).await;

        let (status, empty) =
            send_json(&env.state, "GET", "/v1/github", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty, json!({"app": null, "installation": null}));
        let (status, _) = send_json(&env.state, "GET", "/v1/github", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        create_app(&env, &fake, &instance_key).await;
        let (status, with_app) =
            send_json(&env.state, "GET", "/v1/github", Some(&env.viewer_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            with_app["app"],
            json!({"slug": "software-factory", "web_url": fake.base_url})
        );
        assert!(with_app["installation"].is_null());

        for key in [&env.member_key, &env.viewer_key] {
            for path in ["/v1/github/install", "/v1/github/link"] {
                let (status, _) = send_json(&env.state, "POST", path, Some(key), None).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            }
            let response = request(
                &env.state,
                "DELETE",
                "/v1/github/installation",
                Some(key),
                None,
                &[],
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }

        let (install_url, state) = start_flow(&env, "/v1/github/install", &admin_key).await;
        assert!(
            install_url.starts_with(&format!(
                "{}/apps/software-factory/installations/new?state=",
                fake.base_url
            )),
            "install url was {install_url}"
        );
        let callback_body = json!({"code": "admin", "installation_id": 7001, "state": state});
        let (status, response) =
            send_callback(&env, "/v1/github/oauth/callback", None, &callback_body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {response}");
        for key in [&env.member_key, &env.viewer_key] {
            let (status, response) =
                send_callback(&env, "/v1/github/oauth/callback", Some(key), &callback_body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "response was {response}");
        }
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &callback_body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {response}");
        assert_eq!(
            response,
            json!({
                "app": {"slug": "software-factory", "web_url": fake.base_url},
                "installation": {
                    "installation_id": 7001,
                    "account_login": "acme-github",
                    "account_kind": "organization",
                    "suspended": false,
                },
            })
        );

        let (status, linked) =
            send_json(&env.state, "GET", "/v1/github", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            linked["installation"],
            json!({
                "installation_id": 7001,
                "account_login": "acme-github",
                "account_kind": "organization",
                "suspended": false,
            })
        );
        let row = sqlx::query(
            "SELECT installation_id, org_id, account_id, account_login, account_kind,
                    suspended_at, linked_by
             FROM github_installations",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads installation");
        assert_eq!(row.try_get::<i64, _>("installation_id").expect("id"), 7001);
        assert_eq!(
            row.try_get::<uuid::Uuid, _>("org_id").expect("org"),
            env.org.as_uuid()
        );
        assert_eq!(row.try_get::<i64, _>("account_id").expect("account"), 501);
        assert_eq!(
            row.try_get::<String, _>("account_login").expect("login"),
            "acme-github"
        );
        assert_eq!(
            row.try_get::<String, _>("account_kind").expect("kind"),
            "organization"
        );
        assert_eq!(
            row.try_get::<uuid::Uuid, _>("linked_by")
                .expect("linked by"),
            admin_id.as_uuid()
        );
        let audit: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'github.installation_linked'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads linked audit");
        assert_eq!(audit["org_id"], env.org.to_string());
        assert_eq!(audit["account_login"], "acme-github");

        let response = request(
            &env.state,
            "DELETE",
            "/v1/github/installation",
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, unlinked) =
            send_json(&env.state, "GET", "/v1/github", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(unlinked["installation"].is_null());
        assert_eq!(unlinked["app"]["slug"], "software-factory");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_installations")
            .fetch_one(env.db.pool())
            .await
            .expect("counts installations");
        assert_eq!(count, 0);
        let audit: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'github.installation_unlinked'",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads unlinked audit");
        assert_eq!(audit["account_login"], "acme-github");
        let response = request(
            &env.state,
            "DELETE",
            "/v1/github/installation",
            Some(&admin_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn linking_refuses_non_admin_spoofed_already_linked_and_wrong_user_state() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        fake.configure_linking();
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (_, admin_key) = make_user(&env, "admin@example.com", BuiltinRole::Admin, false).await;
        create_app(&env, &fake, &instance_key).await;

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "member", "installation_id": 7001, "state": state}),
        )
        .await;
        assert_refused(status, &response, "not_org_admin");

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "admin", "installation_id": 9999, "state": state}),
        )
        .await;
        assert_refused(status, &response, "installation_not_visible");

        let (_, state) = start_flow(&env, "/v1/github/install", &admin_key).await;
        let wrong_user_body = json!({"code": "admin", "installation_id": 7001, "state": state});
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&env.owner_key),
            &wrong_user_body,
        )
        .await;
        assert_refused(status, &response, "wrong_user");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_installations")
            .fetch_one(env.db.pool())
            .await
            .expect("counts installations");
        assert_eq!(count, 0);
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &wrong_user_body,
        )
        .await;
        assert_refused(status, &response, "state_used");

        let (_, state) = start_flow(&env, "/v1/github/link", &env.other_org_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&env.other_org_key),
            &json!({"code": "admin", "installation_id": 7001, "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {response}");
        assert_eq!(response["installation"]["installation_id"], 7001);

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "admin", "installation_id": 7001, "state": state}),
        )
        .await;
        assert_refused(status, &response, "already_linked");

        let refusals: Vec<String> = sqlx::query_scalar(
            "SELECT detail->>'reason' FROM audit_events
             WHERE action = 'github.link_refused'
             ORDER BY id",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads refusals");
        assert_eq!(
            refusals,
            vec![
                "not_org_admin",
                "installation_not_visible",
                "wrong_user",
                "state_used",
                "already_linked",
            ]
        );
    }

    #[tokio::test]
    async fn oauth_callback_refuses_state_started_in_another_org_and_consumes_wrong_user_state() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        fake.configure_linking();
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (admin_id, admin_key) =
            make_user(&env, "admin@example.com", BuiltinRole::Admin, false).await;
        create_app(&env, &fake, &instance_key).await;

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let body = json!({"code": "admin", "installation_id": 7001, "state": state});
        let (status, response) =
            send_callback(&env, "/v1/github/oauth/callback", None, &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {response}");
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&env.other_org_key),
            &body,
        )
        .await;
        assert_refused(status, &response, "wrong_user");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_installations")
            .fetch_one(env.db.pool())
            .await
            .expect("counts installations");
        assert_eq!(count, 0);
        let (status, response) =
            send_callback(&env, "/v1/github/oauth/callback", Some(&admin_key), &body).await;
        assert_refused(status, &response, "state_used");

        env.state
            .tenancy
            .bind_role(
                env.other_org,
                None,
                Principal::User(admin_id),
                BuiltinRole::Owner,
            )
            .await
            .expect("binds admin in other org");
        let (_, other_org_same_user_key) = ApiKeys::new(env.db.clone())
            .create(
                env.other_org,
                Principal::User(admin_id),
                "other-org-admin",
                None,
                None,
            )
            .await
            .expect("creates other org key");
        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&other_org_same_user_key),
            &json!({"code": "admin", "installation_id": 7001, "state": state}),
        )
        .await;
        assert_refused(status, &response, "wrong_user");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM github_installations")
            .fetch_one(env.db.pool())
            .await
            .expect("counts installations");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn linking_user_installation_checks_account_id_and_link_without_installation_id() {
        let Some(env) = test_env().await else { return };
        let fake = FakeServer::start().await;
        fake.configure_linking();
        fake.fake.add_user("tok-single", 1001, "octoadmin");
        fake.fake.set_token_installations("tok-single", vec![7003]);
        fake.fake.add_user("tok-none", 1001, "octoadmin");
        fake.fake.set_token_installations("tok-none", Vec::new());
        let (_, instance_key) =
            make_user(&env, "instance@example.com", BuiltinRole::Owner, true).await;
        let (_, admin_key) = make_user(&env, "admin@example.com", BuiltinRole::Admin, false).await;
        create_app(&env, &fake, &instance_key).await;

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "other", "installation_id": 7003, "state": state}),
        )
        .await;
        assert_refused(status, &response, "not_account_owner");

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "admin", "state": state}),
        )
        .await;
        assert_refused(status, &response, "multiple_installations");

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "none", "state": state}),
        )
        .await;
        assert_refused(status, &response, "no_installation");

        let (_, state) = start_flow(&env, "/v1/github/link", &admin_key).await;
        let (status, response) = send_callback(
            &env,
            "/v1/github/oauth/callback",
            Some(&admin_key),
            &json!({"code": "single", "state": state}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {response}");
        assert_eq!(
            response["installation"],
            json!({
                "installation_id": 7003,
                "account_login": "octoadmin",
                "account_kind": "user",
                "suspended": false,
            })
        );
        let (status, linked) =
            send_json(&env.state, "GET", "/v1/github", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(linked, response);
    }
}
