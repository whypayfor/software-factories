//! Invite management and acceptance HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sf_core::{
    authz::{BuiltinRole, Permission, Principal},
    ids::{OrgId, TeamId, UserId},
};
use sf_db::{AuditEntry, CreatedInvite, InviteId, InviteRecord};
use time::OffsetDateTime;

use super::{
    AppState,
    auth::{Auth, bearer_token},
    error::ApiError,
    members::TeamRefResponse,
};

#[derive(Serialize)]
pub(super) struct InviteResponse {
    id: String,
    email: String,
    role: BuiltinRole,
    teams: Vec<TeamRefResponse>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

impl From<InviteRecord> for InviteResponse {
    fn from(invite: InviteRecord) -> Self {
        Self {
            id: invite.id.to_string(),
            email: invite.email,
            role: invite.role,
            teams: invite
                .teams
                .into_iter()
                .map(TeamRefResponse::from)
                .collect(),
            created_at: invite.created_at,
            expires_at: invite.expires_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct CreatedInviteResponse {
    #[serde(flatten)]
    invite: InviteResponse,
    token: String,
    accept_url: String,
}

impl From<CreatedInvite> for CreatedInviteResponse {
    fn from(created: CreatedInvite) -> Self {
        Self {
            invite: InviteResponse::from(created.invite),
            token: created.token,
            accept_url: String::new(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct InvitesResponse {
    invites: Vec<InviteResponse>,
}

#[derive(Deserialize)]
pub(super) struct CreateInviteRequest {
    email: String,
    role: BuiltinRole,
    #[serde(default)]
    teams: Vec<TeamId>,
}

#[derive(Deserialize)]
pub(super) struct AcceptInviteRequest {
    token: String,
    display_name: Option<String>,
    password: Option<String>,
}

#[derive(Serialize)]
struct AcceptedUser {
    id: UserId,
    email: String,
    display_name: String,
}

#[derive(Serialize)]
pub(super) struct AcceptedInviteResponse {
    user: AcceptedUser,
    org: OrgId,
    role: BuiltinRole,
    teams: Vec<TeamRefResponse>,
}

/// Creates a pending invite and returns its one-time token and accept URL.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
    payload: Result<Json<CreateInviteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<CreatedInviteResponse>), ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let created = state
        .org_store()
        .create_invite(
            org,
            sf_db::Actor::new(auth.0.principal, auth.0.instance_admin),
            &request.email,
            request.role,
            &request.teams,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "member.invited",
            target: created.invite.id.to_string(),
            detail: json!({
                "email": created.invite.email,
                "role": created.invite.role,
            }),
        })
        .await?;
    let mut response = CreatedInviteResponse::from(created);
    response.accept_url = accept_url(&headers, &response.token);
    Ok((StatusCode::CREATED, Json(response)))
}

/// Lists pending invites in the caller's org without tokens.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<InvitesResponse>, ApiError> {
    auth.require(Permission::MembersView, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let invites = state
        .org_store()
        .list_invites(org)
        .await?
        .into_iter()
        .map(InviteResponse::from)
        .collect();
    Ok(Json(InvitesResponse { invites }))
}

/// Revokes a pending invite.
pub(super) async fn revoke(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    auth.require(Permission::MembersManage, None)?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let invite = raw_id
        .parse::<InviteId>()
        .map_err(|_| ApiError::BadRequest("invalid invite id".to_owned()))?;
    state.org_store().revoke_invite(org, invite).await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: org,
            actor: auth.0.principal,
            action: "member.invite_revoked",
            target: invite.to_string(),
            detail: json!({}),
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Accepts a single-use invite and applies its role and teams.
pub(super) async fn accept(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<AcceptInviteRequest>, JsonRejection>,
) -> Result<Json<AcceptedInviteResponse>, ApiError> {
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let signed_in_user = if headers.contains_key(header::AUTHORIZATION) {
        let token = bearer_token(&headers)?;
        match state.authenticator.authenticate(token).await? {
            Some(context) => match context.principal {
                Principal::User(id) => Some(id),
                Principal::ServiceAccount(_) => None,
            },
            None => return Err(ApiError::Unauthorized),
        }
    } else {
        None
    };
    let accepted = state
        .org_store()
        .accept_invite(
            &request.token,
            request.display_name.as_deref(),
            request.password.as_deref(),
            signed_in_user,
        )
        .await?;
    state
        .audit_log()
        .record(AuditEntry {
            org_id: accepted.org_id,
            actor: Principal::User(accepted.user),
            action: "member.joined",
            target: accepted.user.to_string(),
            detail: json!({
                "invite": accepted.invite_id.to_string(),
                "role": accepted.role,
            }),
        })
        .await?;
    Ok(Json(AcceptedInviteResponse {
        user: AcceptedUser {
            id: accepted.user,
            email: accepted.email,
            display_name: accepted.display_name,
        },
        org: accepted.org_id,
        role: accepted.role,
        teams: accepted
            .teams
            .into_iter()
            .map(TeamRefResponse::from)
            .collect(),
    }))
}

fn accept_url(headers: &HeaderMap, token: &str) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    format!("{scheme}://{host}/accept-invite?token={token}")
}
