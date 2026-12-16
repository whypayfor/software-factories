//! Member management and effective-access HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{
    authz::{BuiltinRole, Permission},
    ids::{ProjectId, TeamId, UserId},
};
use sf_db::{AccessSource, AuditEntry, MemberRecord, TeamRef};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

#[derive(Serialize)]
pub(super) struct TeamRefResponse {
    id: TeamId,
    name: String,
}

impl From<TeamRef> for TeamRefResponse {
    fn from(team: TeamRef) -> Self {
        Self {
            id: team.id,
            name: team.name,
        }
    }
}

#[derive(Serialize)]
pub(super) struct MemberResponse {
    user: UserId,
    email: String,
    display_name: String,
    org_role: Option<BuiltinRole>,
    teams: Vec<TeamRefResponse>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_active: Option<OffsetDateTime>,
    status: &'static str,
}

impl From<MemberRecord> for MemberResponse {
    fn from(member: MemberRecord) -> Self {
        Self {
            user: member.user,
            email: member.email,
            display_name: member.display_name,
            org_role: member.org_role,
            teams: member
                .teams
                .into_iter()
                .map(TeamRefResponse::from)
                .collect(),
            last_active: member.last_active,
            status: "active",
        }
    }
}

#[derive(Serialize)]
pub(super) struct MembersResponse {
    members: Vec<MemberResponse>,
}

#[derive(Deserialize)]
pub(super) struct UpdateMemberRequest {
    role: BuiltinRole,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AccessSourceResponse {
    OrgRole,
    ProjectBinding,
    Team { team_id: TeamId, team_name: String },
}

impl From<AccessSource> for AccessSourceResponse {
    fn from(source: AccessSource) -> Self {
        match source {
            AccessSource::OrgRole => Self::OrgRole,
            AccessSource::ProjectBinding => Self::ProjectBinding,
            AccessSource::Team { id, name } => Self::Team {
                team_id: id,
                team_name: name,
            },
        }
    }
}

#[derive(Serialize)]
struct ProjectAccessResponse {
    project_id: ProjectId,
    slug: String,
    name: String,
    role: Option<BuiltinRole>,
    source: Option<AccessSourceResponse>,
}

#[derive(Serialize)]
pub(super) struct EffectiveAccessResponse {
    user: UserId,
    org_role: Option<BuiltinRole>,
    projects: Vec<ProjectAccessResponse>,
}

/// Lists members of the caller's org.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<MembersResponse>, ApiError> {
    auth.require(Permission::MembersView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let members = state
        .org_store()
        .list_members(org)
        .await?
        .into_iter()
        .map(MemberResponse::from)
        .collect();
    Ok(Json(MembersResponse { members }))
}

/// Changes one member's organisation role.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_user): Path<String>,
    payload: Result<Json<UpdateMemberRequest>, JsonRejection>,
) -> Result<Json<MemberResponse>, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let user = parse_user(&raw_user)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let change = state
        .org_store()
        .set_member_role(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            user,
            request.role,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "member.role_changed",
            target: user.to_string(),
            detail: json!({
                "previous": change.previous,
                "role": change.role,
            }),
        })
        .await?;
    let member = state.org_store().get_member(org, user).await?;
    Ok(Json(MemberResponse::from(member)))
}

/// Removes one member from the caller's org.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_user): Path<String>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let user = parse_user(&raw_user)?;
    state
        .org_store()
        .remove_member(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            user,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "member.removed",
            target: user.to_string(),
            detail: json!({}),
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Returns effective access for one member across the org's projects.
pub(super) async fn access(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_user): Path<String>,
) -> Result<Json<EffectiveAccessResponse>, ApiError> {
    auth.require(Permission::MembersView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let user = parse_user(&raw_user)?;
    let access = state.org_store().effective_access(org, user).await?;
    Ok(Json(EffectiveAccessResponse {
        user: access.user,
        org_role: access.org_role,
        projects: access
            .projects
            .into_iter()
            .map(|project| ProjectAccessResponse {
                project_id: project.project_id,
                slug: project.slug,
                name: project.name,
                role: project.role,
                source: project.source.map(AccessSourceResponse::from),
            })
            .collect(),
    }))
}

fn parse_user(raw: &str) -> Result<UserId, ApiError> {
    raw.parse::<UserId>()
        .map_err(|_| ApiError::BadRequest("invalid user id".to_owned()))
}
