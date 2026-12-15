//! HTTP routes and handlers.

use axum::{Json, Router, routing::get};
use serde::Serialize;
use sf_core::{authz::Principal, ids::OrgId};

use super::{AppState, auth::Auth, error::ApiError};

/// Builds the API router.
pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/whoami", get(whoami))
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
