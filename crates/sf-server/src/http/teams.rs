//! Team and role-binding HTTP handlers.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{
    authz::{BuiltinRole, Permission},
    ids::{OrgId, ProjectId, ServiceAccountId, TeamId, UserId},
};
use sf_db::{AuditEntry, BindingScope, BindingSubject, RoleBindingRecord, TeamRecord};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

#[derive(Serialize)]
pub(super) struct TeamResponse {
    id: TeamId,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    members: Vec<UserId>,
}

impl From<TeamRecord> for TeamResponse {
    fn from(team: TeamRecord) -> Self {
        Self {
            id: team.id,
            name: team.name,
            created_at: team.created_at,
            members: team.members,
        }
    }
}

#[derive(Serialize)]
pub(super) struct TeamsResponse {
    teams: Vec<TeamResponse>,
}

#[derive(Deserialize)]
pub(super) struct TeamNameRequest {
    name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub(super) enum SubjectWire {
    User(UserId),
    Team(TeamId),
    ServiceAccount(ServiceAccountId),
}

impl From<SubjectWire> for BindingSubject {
    fn from(subject: SubjectWire) -> Self {
        match subject {
            SubjectWire::User(id) => Self::User(id),
            SubjectWire::Team(id) => Self::Team(id),
            SubjectWire::ServiceAccount(id) => Self::ServiceAccount(id),
        }
    }
}

impl From<BindingSubject> for SubjectWire {
    fn from(subject: BindingSubject) -> Self {
        match subject {
            BindingSubject::User(id) => Self::User(id),
            BindingSubject::Team(id) => Self::Team(id),
            BindingSubject::ServiceAccount(id) => Self::ServiceAccount(id),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub(super) enum ScopeWire {
    Org(OrgId),
    Project(ProjectId),
}

impl ScopeWire {
    fn into_db(self, org: OrgId) -> Result<BindingScope, ApiError> {
        match self {
            Self::Org(id) => {
                if id != org {
                    return Err(ApiError::NotFound);
                }
                Ok(BindingScope::Org)
            }
            Self::Project(id) => Ok(BindingScope::Project(id)),
        }
    }
}

#[derive(Serialize)]
pub(super) struct RoleBindingResponse {
    id: String,
    subject: SubjectWire,
    scope: ScopeWire,
    role: BuiltinRole,
}

impl RoleBindingResponse {
    fn from_record(org: OrgId, record: RoleBindingRecord) -> Self {
        Self {
            id: record.id.to_string(),
            subject: SubjectWire::from(record.subject),
            scope: match record.scope {
                BindingScope::Org => ScopeWire::Org(org),
                BindingScope::Project(id) => ScopeWire::Project(id),
            },
            role: record.role,
        }
    }
}

#[derive(Serialize)]
pub(super) struct RoleBindingsResponse {
    role_bindings: Vec<RoleBindingResponse>,
}

#[derive(Deserialize)]
pub(super) struct BindingRequest {
    subject: SubjectWire,
    scope: ScopeWire,
    role: BuiltinRole,
}

#[derive(Deserialize, Default)]
pub(super) struct BindingsQuery {
    project: Option<String>,
}

/// Lists teams in the caller's org.
pub(super) async fn list_teams(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<TeamsResponse>, ApiError> {
    auth.require(Permission::MembersView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let teams = state
        .org_store()
        .list_teams(org)
        .await?
        .into_iter()
        .map(TeamResponse::from)
        .collect();
    Ok(Json(TeamsResponse { teams }))
}

/// Creates a team in the caller's org.
pub(super) async fn create_team(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<TeamNameRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<TeamResponse>), ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let team = state.org_store().create_team(org, &request.name).await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "team.created",
            target: team.id.to_string(),
            detail: json!({"name": team.name}),
        })
        .await?;
    Ok((StatusCode::CREATED, Json(TeamResponse::from(team))))
}

/// Renames a team in the caller's org.
pub(super) async fn rename_team(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_team): Path<String>,
    payload: Result<Json<TeamNameRequest>, JsonRejection>,
) -> Result<Json<TeamResponse>, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let team_id = parse_team(&raw_team)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let team = state
        .org_store()
        .rename_team(org, team_id, &request.name)
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "team.renamed",
            target: team.id.to_string(),
            detail: json!({"name": team.name}),
        })
        .await?;
    Ok(Json(TeamResponse::from(team)))
}

/// Deletes a team in the caller's org.
pub(super) async fn delete_team(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_team): Path<String>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let team_id = parse_team(&raw_team)?;
    state
        .org_store()
        .delete_team(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            team_id,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "team.deleted",
            target: team_id.to_string(),
            detail: json!({}),
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Adds a user to a team.
pub(super) async fn add_team_member(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_team, raw_user)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let team_id = parse_team(&raw_team)?;
    let user = parse_user(&raw_user)?;
    let inserted = state
        .org_store()
        .add_team_member(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            team_id,
            user,
        )
        .await?;
    if inserted {
        state
            .audit_log()
            .record(AuditEntry {
                org_id: org,
                actor: auth.0.principal,
                action: "team.member_added",
                target: team_id.to_string(),
                detail: json!({"user": user}),
            })
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Removes a user from a team.
pub(super) async fn remove_team_member(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_team, raw_user)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let team_id = parse_team(&raw_team)?;
    let user = parse_user(&raw_user)?;
    state
        .org_store()
        .remove_team_member(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            team_id,
            user,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "team.member_removed",
            target: team_id.to_string(),
            detail: json!({"user": user}),
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Lists role bindings in the caller's org, optionally filtered by project.
pub(super) async fn list_bindings(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<BindingsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<RoleBindingsResponse>, ApiError> {
    auth.require(Permission::MembersView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let project = match query.project {
        Some(value) => {
            let project = if let Ok(id) = value.parse::<ProjectId>() {
                state.tenancy.get_project(org, id).await?
            } else {
                state.tenancy.get_project_by_slug(org, &value).await?
            };
            Some(project.ok_or(ApiError::NotFound)?.id)
        }
        None => None,
    };
    let bindings = state
        .org_store()
        .list_role_bindings(org, project)
        .await?
        .into_iter()
        .map(|record| RoleBindingResponse::from_record(org, record))
        .collect();
    Ok(Json(RoleBindingsResponse {
        role_bindings: bindings,
    }))
}

/// Creates or updates a role binding.
pub(super) async fn set_binding(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<BindingRequest>, JsonRejection>,
) -> Result<Json<RoleBindingResponse>, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let subject = BindingSubject::from(request.subject.clone());
    let scope = request.scope.clone().into_db(org)?;
    let record = state
        .org_store()
        .set_role_binding(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            subject,
            scope,
            request.role,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "role_binding.set",
            target: record.id.to_string(),
            detail: json!({
                "subject": request.subject,
                "scope": request.scope,
                "role": request.role,
            }),
        })
        .await?;
    Ok(Json(RoleBindingResponse::from_record(org, record)))
}

/// Deletes a role binding.
pub(super) async fn remove_binding(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<BindingRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let subject = BindingSubject::from(request.subject.clone());
    let scope = request.scope.clone().into_db(org)?;
    let record = state
        .org_store()
        .remove_role_binding(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            subject,
            scope,
            Some(request.role),
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "role_binding.removed",
            target: record.id.to_string(),
            detail: json!({
                "subject": request.subject,
                "scope": request.scope,
                "role": request.role,
            }),
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_team(raw: &str) -> Result<TeamId, ApiError> {
    raw.parse::<TeamId>()
        .map_err(|_| ApiError::BadRequest("invalid team id".to_owned()))
}

fn parse_user(raw: &str) -> Result<UserId, ApiError> {
    raw.parse::<UserId>()
        .map_err(|_| ApiError::BadRequest("invalid user id".to_owned()))
}
