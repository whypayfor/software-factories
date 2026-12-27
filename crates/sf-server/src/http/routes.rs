//! HTTP routes and handlers.

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post, put},
};
use serde::Serialize;
use sf_core::{authz::Principal, ids::OrgId};

use super::{
    AppState, api_keys, audit, auth::Auth, computers, error::ApiError, exec, files, github,
    goal_files, goals, inbox, invites, login, members, memories, minions, models, nodes,
    personal_nodes, projects, providers, secrets, service_accounts, sessions, setup, teams, voice,
};

#[path = "hooks.rs"]
mod hooks;

/// Builds the API router.
pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/hooks/{token}", post(hooks::receive))
        .route("/v1/auth/login", post(login::login))
        .route("/v1/auth/logout", post(login::logout))
        .route("/v1/whoami", get(whoami))
        .route("/v1/audit", get(audit::list))
        .route("/v1/audit/export", get(audit::export))
        .route("/v1/audit/verify", get(audit::verify))
        .route("/v1/audit/head", get(audit::head))
        .route("/v1/activity", get(audit::activity))
        .route("/v1/setup", get(setup::get))
        .route("/v1/models", get(models::list))
        .route("/v1/voice", get(voice::get))
        .route("/v1/instance/voice", put(voice::set_instance))
        .route(
            "/v1/instance/memories",
            put(memories::set_instance_settings),
        )
        .route(
            "/v1/instance/personal-nodes",
            get(personal_nodes::get_instance_setting).put(personal_nodes::set_instance_setting),
        )
        .route(
            "/v1/me/personal-node",
            get(personal_nodes::get_personal_node)
                .put(personal_nodes::set_preferred)
                .delete(personal_nodes::remove_personal_node),
        )
        .route(
            "/v1/me/personal-node/join-token",
            post(personal_nodes::create_join_token),
        )
        .route(
            "/v1/memories",
            get(memories::list_personal)
                .post(memories::create_personal)
                .delete(memories::delete_all_personal),
        )
        .route("/v1/memories/export", get(memories::export_personal))
        .route("/v1/memories/settings", get(memories::get_settings))
        .route(
            "/v1/memories/{id}",
            axum::routing::patch(memories::update_personal).delete(memories::delete_personal),
        )
        .route(
            "/v1/organisation/memories",
            get(memories::list_org)
                .post(memories::create_org)
                .delete(memories::delete_all_org),
        )
        .route(
            "/v1/organisation/memories/export",
            get(memories::export_org),
        )
        .route(
            "/v1/organisation/memories/settings",
            put(memories::set_org_settings),
        )
        .route(
            "/v1/organisation/memories/digest",
            get(memories::get_digest).put(memories::set_digest),
        )
        .route(
            "/v1/organisation/memories/digest/run",
            post(memories::run_digest),
        )
        .route(
            "/v1/organisation/memories/{id}",
            axum::routing::patch(memories::update_org).delete(memories::delete_org),
        )
        .route(
            "/v1/voice/model/{revision}/{file}",
            get(voice::model).head(voice::model_head),
        )
        .route("/v1/nodes", get(nodes::list))
        .route(
            "/v1/pools/{id}/join-tokens",
            get(nodes::list_join_tokens).post(nodes::create_join_token),
        )
        .route("/v1/providers", get(providers::list))
        .route(
            "/v1/instance/providers",
            get(providers::list_instance).post(providers::create_instance),
        )
        .route(
            "/v1/instance/providers/{id}",
            get(providers::get_instance)
                .patch(providers::update_instance)
                .delete(providers::delete_instance),
        )
        .route(
            "/v1/instance/providers/{id}/test",
            post(providers::test_instance),
        )
        .route(
            "/v1/instance/providers/{id}/access",
            get(providers::get_access).put(providers::set_access),
        )
        .route("/v1/github", get(github::status))
        .route("/v1/github/app", axum::routing::delete(github::remove_app))
        .route("/v1/github/app/manifest", post(github::create_app_manifest))
        .route("/v1/github/app/callback", post(github::app_callback))
        .route("/v1/github/install", post(github::install))
        .route("/v1/github/link", post(github::link))
        .route("/v1/github/oauth/callback", post(github::oauth_callback))
        .route("/v1/github/repositories", get(github::repositories))
        .route(
            "/v1/github/protected-paths",
            get(github::get_protected_paths)
                .put(github::set_protected_paths)
                .delete(github::reset_protected_paths),
        )
        .route(
            "/v1/github/installation",
            axum::routing::delete(github::unlink_installation),
        )
        .route("/v1/members", get(members::list))
        .route(
            "/v1/members/{user}",
            axum::routing::patch(members::update).delete(members::delete),
        )
        .route("/v1/members/{user}/access", get(members::access))
        .route("/v1/invites", get(invites::list).post(invites::create))
        .route("/v1/invites/accept", post(invites::accept))
        .route("/v1/invites/{id}", axum::routing::delete(invites::revoke))
        .route("/v1/teams", get(teams::list_teams).post(teams::create_team))
        .route(
            "/v1/teams/{id}",
            axum::routing::patch(teams::rename_team).delete(teams::delete_team),
        )
        .route(
            "/v1/teams/{id}/members/{user}",
            put(teams::add_team_member).delete(teams::remove_team_member),
        )
        .route(
            "/v1/role-bindings",
            get(teams::list_bindings)
                .put(teams::set_binding)
                .delete(teams::remove_binding),
        )
        .route(
            "/v1/service-accounts",
            get(service_accounts::list).post(service_accounts::create),
        )
        .route(
            "/v1/service-accounts/{id}",
            axum::routing::patch(service_accounts::update).delete(service_accounts::delete),
        )
        .route(
            "/v1/service-accounts/{id}/api-keys",
            get(service_accounts::list_keys).post(service_accounts::create_key),
        )
        .route(
            "/v1/service-accounts/{id}/api-keys/{key}",
            axum::routing::delete(service_accounts::revoke_key),
        )
        .route("/v1/minions", get(minions::list).post(minions::create))
        .route(
            "/v1/minions/{id}",
            get(minions::get)
                .patch(minions::update)
                .delete(minions::delete),
        )
        .route(
            "/v1/minions/{id}/access/{kind}/{subject}",
            put(minions::grant_access).delete(minions::revoke_access),
        )
        .route(
            "/v1/minions/{id}/editors/{user}",
            put(minions::add_editor).delete(minions::remove_editor),
        )
        .route("/v1/minions/{id}/candidates", get(minions::candidates))
        .route("/v1/api-keys", get(api_keys::list).post(api_keys::create))
        .route("/v1/api-keys/{id}", axum::routing::delete(api_keys::revoke))
        .route("/v1/projects", get(projects::list).post(projects::create))
        .route(
            "/v1/projects/{slug}",
            axum::routing::patch(projects::update),
        )
        .route("/v1/projects/{slug}/archive", post(projects::archive))
        .route("/v1/secrets", get(secrets::list).post(secrets::create))
        .route(
            "/v1/secrets/{id}",
            axum::routing::patch(secrets::update).delete(secrets::delete),
        )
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
            "/v1/projects/{project}/goals",
            get(goals::list).post(goals::create),
        )
        .route(
            "/v1/goals/{id}",
            get(goal_files::get_goal).patch(goal_files::update_goal),
        )
        .route(
            "/v1/goals/{id}/files",
            get(goal_files::list).delete(goal_files::delete),
        )
        .route(
            "/v1/goals/{id}/files/content",
            get(goal_files::content).put(goal_files::upload),
        )
        .route("/v1/goals/{id}/files/mkdir", post(goal_files::mkdir))
        .route("/v1/goals/{id}/files/rename", post(goal_files::rename))
        .merge(crate::nodes::goal_file_routes::router())
        .route(
            "/v1/goals/{id}/members",
            get(goals::list_members).post(goals::add_member),
        )
        .route(
            "/v1/goals/{id}/members/{user}",
            axum::routing::delete(goals::remove_member),
        )
        .route(
            "/v1/goals/{id}/tasks",
            get(goals::list_tasks).post(goals::create_task),
        )
        .route(
            "/v1/goals/{id}/tasks/{number}",
            axum::routing::patch(goals::update_task),
        )
        .route("/v1/goals/{id}/runs", get(goals::list_goal_runs))
        .route("/v1/goals/{id}/runs/{number}", get(goals::get_goal_run))
        .route(
            "/v1/goals/{id}/agents",
            get(goals::list_agents).post(goals::start_agent),
        )
        .route(
            "/v1/goals/{id}/pull-requests",
            get(goals::list_pull_requests).post(goals::open_pull_request),
        )
        .route(
            "/v1/goals/{id}/pull-requests/{pr}/refresh",
            post(goals::refresh_pull_request),
        )
        .route("/v1/goals/{id}/messages", post(goals::post_goal_message))
        .route("/v1/goals/{id}/thread", get(goals::get_thread))
        .route("/v1/goals/{id}/thread/cancel", post(goals::cancel_thread))
        .route(
            "/v1/goals/{id}/schedules",
            get(goals::list_schedules).post(goals::create_schedule),
        )
        .route(
            "/v1/goals/{id}/schedules/{schedule_id}",
            axum::routing::patch(goals::update_schedule).delete(goals::delete_schedule),
        )
        .route(
            "/v1/goals/{id}/schedules/{schedule_id}/run",
            post(goals::run_schedule),
        )
        .route(
            "/v1/goals/{id}/schedules/{schedule_id}/webhook/rotate",
            post(goals::rotate_schedule_webhook),
        )
        .route(
            "/v1/projects/{project}/sessions",
            get(sessions::list).post(sessions::create),
        )
        .route("/v1/sessions/{id}", get(sessions::get))
        .route("/v1/sessions/{id}/manifest", get(sessions::manifest))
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
struct WhoamiUser {
    email: String,
    name: Option<String>,
}

#[derive(Serialize)]
struct WhoamiResponse {
    principal: Principal,
    org: Option<OrgId>,
    org_name: Option<String>,
    user: Option<WhoamiUser>,
    instance_admin: bool,
    permissions: Vec<&'static str>,
}

async fn whoami(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<WhoamiResponse>, ApiError> {
    let org_name = match auth.0.org {
        Some(org) => sqlx::query_scalar("SELECT name FROM orgs WHERE id = $1")
            .bind(org.as_uuid())
            .fetch_optional(state.db.pool())
            .await
            .map_err(|error| ApiError::Internal(Box::new(error)))?,
        None => None,
    };
    let user = match auth.0.principal {
        Principal::User(user_id) => sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT email, display_name FROM users WHERE id = $1",
        )
        .bind(user_id.as_uuid())
        .fetch_optional(state.db.pool())
        .await
        .map_err(|error| ApiError::Internal(Box::new(error)))?
        .map(|(email, name)| WhoamiUser { email, name }),
        Principal::ServiceAccount(_) => None,
    };
    let mut permissions: Vec<&'static str> = auth
        .0
        .org_permissions
        .iter()
        .map(|permission| permission.as_str())
        .collect();
    permissions.sort_unstable();
    Ok(Json(WhoamiResponse {
        principal: auth.0.principal,
        org: auth.0.org,
        org_name,
        user,
        instance_admin: auth.0.instance_admin,
        permissions,
    }))
}

async fn not_found() -> ApiError {
    ApiError::NotFound
}
