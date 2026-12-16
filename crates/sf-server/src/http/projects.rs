//! Project HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{authz::Permission, ids::ProjectId};
use sf_db::{AuditEntry, Project};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

#[derive(Serialize)]
pub(super) struct ProjectResponse {
    id: ProjectId,
    slug: String,
    name: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    archived_at: Option<OffsetDateTime>,
}

impl From<Project> for ProjectResponse {
    fn from(project: Project) -> Self {
        Self {
            id: project.id,
            slug: project.slug,
            name: project.name,
            archived_at: project.archived_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct ProjectsResponse {
    projects: Vec<ProjectResponse>,
}

#[derive(Deserialize)]
pub(super) struct CreateProjectRequest {
    slug: String,
    name: String,
}

#[derive(Deserialize)]
pub(super) struct RenameProjectRequest {
    name: String,
}

/// Lists active projects in the caller's org the caller may view sessions in.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<ProjectsResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let projects = state.tenancy.list_projects(org).await?;
    let projects = projects
        .into_iter()
        .filter(|project| project.archived_at.is_none())
        .filter(|project| {
            auth.0.can(Permission::SessionsViewOwn, Some(project.id))
                || auth.0.can(Permission::SessionsViewAll, Some(project.id))
        })
        .map(ProjectResponse::from)
        .collect();
    Ok(Json(ProjectsResponse { projects }))
}

/// Creates a project in the caller's org.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<CreateProjectRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ProjectResponse>), ApiError> {
    auth.require(Permission::ProjectsCreate, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let project = state
        .org_store()
        .create_project(org, &request.slug, &request.name)
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "project.created",
            target: project.id.to_string(),
            detail: json!({"slug": project.slug, "name": project.name}),
        })
        .await?;
    Ok((StatusCode::CREATED, Json(ProjectResponse::from(project))))
}

/// Renames a project in the caller's org.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(slug): Path<String>,
    payload: Result<Json<RenameProjectRequest>, JsonRejection>,
) -> Result<Json<ProjectResponse>, ApiError> {
    auth.require(Permission::ProjectsManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let project = state
        .org_store()
        .rename_project(org, &slug, &request.name)
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "project.renamed",
            target: project.id.to_string(),
            detail: json!({"slug": project.slug, "name": project.name}),
        })
        .await?;
    Ok(Json(ProjectResponse::from(project)))
}

/// Archives a project in the caller's org.
pub(super) async fn archive(
    State(state): State<AppState>,
    auth: Auth,
    Path(slug): Path<String>,
) -> Result<Json<ProjectResponse>, ApiError> {
    auth.require(Permission::ProjectsManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let result = state.org_store().archive_project(org, &slug).await?;
    if result.changed {
        state
            .audit_log()
            .record(AuditEntry {
                org_id: org,
                actor: auth.0.principal,
                action: "project.archived",
                target: result.project.id.to_string(),
                detail: json!({"slug": result.project.slug}),
            })
            .await?;
    }
    Ok(Json(ProjectResponse::from(result.project)))
}
#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;
    use sf_core::authz::{BuiltinRole, Principal};
    use sf_db::ApiKeys;

    use crate::http::test_support::{send_json, test_env};

    #[tokio::test]
    async fn list_projects_returns_permitted_projects_ordered_by_slug() {
        let Some(env) = test_env().await else { return };
        let api = env
            .state
            .tenancy
            .create_project(env.org, "api", "API")
            .await
            .expect("creates api project");

        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/projects",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "projects": [
                    {"id": api.id.to_string(), "slug": "api", "name": "API"},
                    {"id": env.project.to_string(), "slug": "web", "name": "Web"},
                ]
            })
        );
    }

    #[tokio::test]
    async fn list_projects_requires_auth_and_filters_by_project_permission() {
        let Some(env) = test_env().await else { return };
        env.state
            .tenancy
            .create_project(env.org, "api", "API")
            .await
            .expect("creates api project");
        let limited = env
            .state
            .tenancy
            .create_user("limited@example.com", "Limited", false)
            .await
            .expect("creates limited user");
        env.state
            .tenancy
            .bind_role(
                env.org,
                Some(env.project),
                Principal::User(limited.id),
                BuiltinRole::Member,
            )
            .await
            .expect("binds project role");
        let (_, limited_key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(limited.id), "limited", None, None)
            .await
            .expect("creates limited key");

        let (status, _) = send_json(&env.state, "GET", "/v1/projects", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) =
            send_json(&env.state, "GET", "/v1/projects", Some(&limited_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "projects": [
                    {"id": env.project.to_string(), "slug": "web", "name": "Web"},
                ]
            })
        );

        let (status, body) = send_json(
            &env.state,
            "GET",
            "/v1/projects",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "projects": [
                    {"id": env.other_project.to_string(), "slug": "secret", "name": "Secret"},
                ]
            })
        );
    }

    #[tokio::test]
    async fn list_projects_excludes_projects_without_session_view_permission() {
        let Some(env) = test_env().await else { return };
        let no_sessions = env
            .state
            .tenancy
            .create_user("nosessions@example.com", "No Sessions", false)
            .await
            .expect("creates user");
        env.state
            .tenancy
            .bind_role(
                env.org,
                None,
                Principal::User(no_sessions.id),
                BuiltinRole::Owner,
            )
            .await
            .expect("binds owner");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(no_sessions.id),
                "members-only",
                Some(vec![sf_core::authz::Permission::MembersView]),
                None,
            )
            .await
            .expect("creates scoped key");

        let (status, body) = send_json(&env.state, "GET", "/v1/projects", Some(&key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"projects": []}));
    }
}
