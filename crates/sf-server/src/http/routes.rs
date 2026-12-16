//! HTTP routes and handlers.

use axum::{
    Json, Router,
    routing::{get, post},
};
use serde::Serialize;
use sf_core::{authz::Principal, ids::OrgId};

use super::{
    AppState, audit, auth::Auth, computers, error::ApiError, exec, files, inbox, login, models,
    projects, providers, sessions, setup,
};

/// Builds the API router.
pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/auth/login", post(login::login))
        .route("/v1/auth/logout", post(login::logout))
        .route("/v1/whoami", get(whoami))
        .route("/v1/audit", get(audit::list))
        .route("/v1/audit/export", get(audit::export))
        .route("/v1/setup", get(setup::get))
        .route("/v1/models", get(models::list))
        .route(
            "/v1/providers",
            get(providers::list).post(providers::create),
        )
        .route(
            "/v1/providers/{id}",
            axum::routing::patch(providers::update).delete(providers::delete),
        )
        .route("/v1/providers/{id}/test", post(providers::test))
        .route("/v1/projects", get(projects::list))
        .route(
            "/v1/projects/{project}/computers",
            get(computers::list).post(computers::create),
        )
        .route(
            "/v1/computers/{id}",
            get(computers::get).delete(computers::delete),
        )
        .route("/v1/computers/{id}/stop", post(computers::stop))
        .route("/v1/computers/{id}/start", post(computers::start))
        .route("/v1/computers/{id}/exec", get(exec::exec))
        .route(
            "/v1/computers/{id}/files",
            get(files::list).delete(files::delete),
        )
        .route(
            "/v1/computers/{id}/files/content",
            get(files::content).put(files::upload),
        )
        .route("/v1/projects/{project}/inbox", get(inbox::list))
        .route(
            "/v1/projects/{project}/sessions",
            get(sessions::list).post(sessions::create),
        )
        .route("/v1/sessions/{id}", get(sessions::get))
        .route("/v1/sessions/{id}/inbox/dismiss", post(inbox::dismiss))
        .route("/v1/sessions/{id}/events", get(sessions::events))
        .route(
            "/v1/sessions/{id}/events/stream",
            get(sessions::events_stream),
        )
        .route("/v1/sessions/{id}/prompts", post(sessions::prompt))
        .route("/v1/sessions/{id}/cancel", post(sessions::cancel))
        .route("/v1/sessions/{id}/approvals", get(sessions::list_approvals))
        .route(
            "/v1/sessions/{id}/approvals/{approval_id}",
            post(sessions::decide_approval),
        )
        .fallback(not_found)
        .with_state(state)
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
}

async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

#[derive(Serialize)]
struct WhoamiResponse {
    principal: Principal,
    org: Option<OrgId>,
    instance_admin: bool,
    permissions: Vec<&'static str>,
}

async fn whoami(auth: Auth) -> Json<WhoamiResponse> {
    let mut permissions: Vec<&'static str> = auth
        .0
        .org_permissions
        .iter()
        .map(|permission| permission.as_str())
        .collect();
    permissions.sort_unstable();
    Json(WhoamiResponse {
        principal: auth.0.principal,
        org: auth.0.org,
        instance_admin: auth.0.instance_admin,
        permissions,
    })
}

async fn not_found() -> ApiError {
    ApiError::NotFound
}
