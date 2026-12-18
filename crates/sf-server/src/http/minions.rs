//! Minion management HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Deserializer, Serialize};
use sf_core::compute::EgressPolicy;
use sf_core::{
    authz::{BuiltinRole, Permission, Principal},
    ids::{OrgId, ServiceAccountId, TeamId, UserId},
};
use sf_db::{
    AuditAction, AuditActor, MinionComputer, MinionId, MinionRecord, MinionResources,
    MinionSubject, NewMinion, UpdateMinion,
};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, computers::validate_minion_computer, error::ApiError};
use crate::goals::models;

#[derive(Serialize)]
struct MinionAccessResponse {
    subject_kind: &'static str,
    subject_id: String,
    display_name: String,
}

#[derive(Serialize)]
struct MinionEditorResponse {
    user: UserId,
    display_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct MinionComputerWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resources: Option<MinionResourcesWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    egress: Option<EgressPolicy>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct MinionResourcesWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vcpus: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_mib: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_gib: Option<i64>,
}

impl From<MinionComputer> for MinionComputerWire {
    fn from(computer: MinionComputer) -> Self {
        Self {
            image: computer.image,
            resources: computer.resources.map(|resources| MinionResourcesWire {
                vcpus: resources.vcpus,
                memory_mib: resources.memory_mib,
                disk_gib: resources.disk_gib,
            }),
            egress: computer.egress,
        }
    }
}

impl From<MinionComputerWire> for MinionComputer {
    fn from(computer: MinionComputerWire) -> Self {
        Self {
            image: computer.image,
            resources: computer.resources.map(|resources| MinionResources {
                vcpus: resources.vcpus,
                memory_mib: resources.memory_mib,
                disk_gib: resources.disk_gib,
            }),
            egress: computer.egress,
        }
    }
}

#[derive(Serialize)]
pub(super) struct MinionResponse {
    id: String,
    org_id: OrgId,
    service_account_id: ServiceAccountId,
    name: String,
    description: String,
    default_model: Option<String>,
    instructions: String,
    computer: MinionComputerWire,
    locked: bool,
    is_default: bool,
    created_by: Option<UserId>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    access: Vec<MinionAccessResponse>,
    editors: Vec<MinionEditorResponse>,
    can_edit: bool,
}

impl MinionResponse {
    fn from_record(record: MinionRecord, can_edit: bool) -> Self {
        Self {
            id: record.id.to_string(),
            org_id: record.org_id,
            service_account_id: record.service_account_id,
            name: record.name,
            description: record.description,
            default_model: record.default_model,
            instructions: record.instructions,
            computer: MinionComputerWire::from(record.computer),
            locked: record.locked,
            is_default: record.is_default,
            created_by: record.created_by,
            created_at: record.created_at,
            updated_at: record.updated_at,
            access: record
                .access
                .into_iter()
                .map(|entry| MinionAccessResponse {
                    subject_kind: entry.subject.kind(),
                    subject_id: entry.subject.id_string(),
                    display_name: entry.display_name,
                })
                .collect(),
            editors: record
                .editors
                .into_iter()
                .map(|editor| MinionEditorResponse {
                    user: editor.user,
                    display_name: editor.display_name,
                })
                .collect(),
            can_edit,
        }
    }
}

#[derive(Serialize)]
pub(super) struct MinionsResponse {
    minions: Vec<MinionResponse>,
}

#[derive(Serialize)]
pub(super) struct MinionCandidateMemberResponse {
    id: UserId,
    display_name: String,
    email: String,
}

#[derive(Serialize)]
pub(super) struct MinionCandidateTeamResponse {
    id: TeamId,
    name: String,
}

#[derive(Serialize)]
pub(super) struct MinionCandidatesResponse {
    members: Vec<MinionCandidateMemberResponse>,
    teams: Vec<MinionCandidateTeamResponse>,
}

#[derive(Deserialize)]
pub(super) struct CreateMinionRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
    default_model: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    computer: Option<MinionComputerWire>,
    #[serde(default)]
    locked: bool,
}

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Default)]
pub(super) struct UpdateMinionRequest {
    name: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    default_model: Option<Option<String>>,
    instructions: Option<String>,
    computer: Option<MinionComputerWire>,
    locked: Option<bool>,
}

pub(super) async fn deny(
    state: &AppState,
    auth: &Auth,
    action: AuditAction,
    target: &str,
    reason: &str,
) -> Result<(), ApiError> {
    crate::audit::record_denied(
        &state.audit,
        auth.0.org,
        AuditActor::from_principal(auth.0.principal),
        action,
        target,
        &auth.audit_context(None, None),
        reason,
    )
    .await?;
    Ok(())
}

pub(super) async fn caller_is_owner(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
) -> Result<bool, ApiError> {
    if auth.0.instance_admin {
        return Ok(true);
    }
    let role = state.minion_store().org_role(org, auth.0.principal).await?;
    Ok(role == Some(BuiltinRole::Owner))
}

fn caller_is_editor(minion: &MinionRecord, auth: &Auth) -> bool {
    let Principal::User(user) = auth.0.principal else {
        return false;
    };
    minion.editors.iter().any(|editor| editor.user == user)
}

async fn caller_team_ids(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
) -> Result<Option<Vec<TeamId>>, ApiError> {
    match auth.0.principal {
        Principal::User(user) => Ok(Some(state.minion_store().user_team_ids(org, user).await?)),
        Principal::ServiceAccount(_) => Ok(None),
    }
}

fn may_use_record(minion: &MinionRecord, auth: &Auth, team_ids: Option<&[TeamId]>) -> bool {
    if minion.is_default {
        return true;
    }
    let Some(teams) = team_ids else {
        return false;
    };
    let Principal::User(user) = auth.0.principal else {
        return false;
    };
    minion.access.iter().any(|entry| match entry.subject {
        MinionSubject::User(id) => id == user,
        MinionSubject::Team(id) => teams.contains(&id),
    })
}

pub(super) fn can_edit_value(auth: &Auth, minion: &MinionRecord, owner: bool) -> bool {
    let has_manage = auth.0.can(Permission::ServiceAccountsManage, None);
    let editor = caller_is_editor(minion, auth);
    if minion.locked {
        owner || editor
    } else {
        has_manage || editor
    }
}

pub(super) async fn can_edit_minion(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    minion: &MinionRecord,
) -> Result<bool, ApiError> {
    let owner = caller_is_owner(state, auth, org).await?;
    Ok(can_edit_value(auth, minion, owner))
}

pub(super) async fn authorize_use(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    id: MinionId,
    action: AuditAction,
    denial_target: &str,
) -> Result<MinionRecord, ApiError> {
    let minion = state
        .minion_store()
        .get(org, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    let teams = caller_team_ids(state, auth, org).await?;
    if !may_use_record(&minion, auth, teams.as_deref()) {
        deny(state, auth, action, denial_target, "minion.access").await?;
        return Err(ApiError::Forbidden);
    }
    Ok(minion)
}

async fn authorize_edit(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    minion: &MinionRecord,
    action: AuditAction,
    setting_locked: bool,
) -> Result<bool, ApiError> {
    let owner = caller_is_owner(state, auth, org).await?;
    let editor = caller_is_editor(minion, auth);
    let can_edit = can_edit_value(auth, minion, owner);
    if !can_edit {
        let reason = if minion.locked {
            "minion.locked"
        } else {
            "service_accounts.manage"
        };
        deny(state, auth, action, &minion.id.to_string(), reason).await?;
        return Err(ApiError::Forbidden);
    }
    if setting_locked && !(owner || editor) {
        deny(
            state,
            auth,
            action,
            &minion.id.to_string(),
            "minion.owner_or_editor",
        )
        .await?;
        return Err(ApiError::Forbidden);
    }
    Ok(owner)
}

/// Lists minions the caller may use, or all minions for managers.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<MinionsResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let can_manage = auth.0.can(Permission::ServiceAccountsManage, None);
    let owner = caller_is_owner(&state, &auth, org).await?;
    let team_ids = caller_team_ids(&state, &auth, org).await?;
    let minions = state
        .minion_store()
        .list(org)
        .await?
        .into_iter()
        .filter(|minion| can_manage || may_use_record(minion, &auth, team_ids.as_deref()))
        .map(|minion| {
            let can_edit = can_edit_value(&auth, &minion, owner);
            MinionResponse::from_record(minion, can_edit)
        })
        .collect();
    Ok(Json(MinionsResponse { minions }))
}

/// Creates a minion with its backing service account.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<CreateMinionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MinionResponse>), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ServiceAccountsManage,
        AuditAction::MinionCreated,
        &org.to_string(),
    )
    .await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let computer = match request.computer {
        Some(computer) => validate_minion_computer(&MinionComputer::from(computer))?,
        None => MinionComputer::default(),
    };
    let default_model = match request.default_model {
        Some(model) => {
            let available = models::available_models(&state, org).await?;
            Some(models::validate_model(&model, &available).map_err(ApiError::BadRequest)?)
        }
        None => None,
    };
    let created_by = match auth.0.principal {
        Principal::User(id) => Some(id),
        Principal::ServiceAccount(_) => None,
    };
    let record = state
        .minion_store()
        .create_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            created_by,
            NewMinion {
                name: request.name,
                description: request.description.unwrap_or_default(),
                default_model,
                instructions: request.instructions.unwrap_or_default(),
                computer,
                locked: request.locked,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    let owner = caller_is_owner(&state, &auth, org).await?;
    let can_edit = can_edit_value(&auth, &record, owner);
    Ok((
        StatusCode::CREATED,
        Json(MinionResponse::from_record(record, can_edit)),
    ))
}

async fn load_minion(
    state: &AppState,
    auth: &Auth,
    raw_id: &str,
) -> Result<(OrgId, MinionId, MinionRecord), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let id = parse_minion(raw_id)?;
    let record = state
        .minion_store()
        .get(org, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok((org, id, record))
}

/// Returns one minion.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<MinionResponse>, ApiError> {
    let (org, _id, minion) = load_minion(&state, &auth, &raw_id).await?;
    let can_manage = auth.0.can(Permission::ServiceAccountsManage, None);
    let owner = caller_is_owner(&state, &auth, org).await?;
    let can_edit = can_edit_value(&auth, &minion, owner);
    let team_ids = caller_team_ids(&state, &auth, org).await?;
    if !can_manage && !can_edit && !may_use_record(&minion, &auth, team_ids.as_deref()) {
        return Err(ApiError::Forbidden);
    }
    Ok(Json(MinionResponse::from_record(minion, can_edit)))
}

/// Lists members and teams that may be picked for a minion's access and editors.
pub(super) async fn candidates(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<MinionCandidatesResponse>, ApiError> {
    let (org, _id, minion) = load_minion(&state, &auth, &raw_id).await?;
    if !can_edit_minion(&state, &auth, org, &minion).await? {
        return Err(ApiError::Forbidden);
    }
    let members = state
        .org_store()
        .list_members(org)
        .await?
        .into_iter()
        .map(|member| MinionCandidateMemberResponse {
            id: member.user,
            display_name: member.display_name,
            email: member.email,
        })
        .collect();
    let teams = state
        .org_store()
        .list_teams(org)
        .await?
        .into_iter()
        .map(|team| MinionCandidateTeamResponse {
            id: team.id,
            name: team.name,
        })
        .collect();
    Ok(Json(MinionCandidatesResponse { members, teams }))
}

/// Updates the provided fields of one minion.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateMinionRequest>, JsonRejection>,
) -> Result<Json<MinionResponse>, ApiError> {
    let (org, id, minion) = load_minion(&state, &auth, &raw_id).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.name.is_none()
        && request.description.is_none()
        && request.default_model.is_none()
        && request.instructions.is_none()
        && request.computer.is_none()
        && request.locked.is_none()
    {
        return Err(ApiError::BadRequest(
            "at least one field is required".to_owned(),
        ));
    }
    let owner = authorize_edit(
        &state,
        &auth,
        org,
        &minion,
        AuditAction::MinionUpdated,
        request.locked.is_some(),
    )
    .await?;
    let computer = match request.computer {
        Some(computer) => Some(validate_minion_computer(&MinionComputer::from(computer))?),
        None => None,
    };
    let default_model = match request.default_model {
        Some(Some(model)) => {
            let available = models::available_models(&state, org).await?;
            Some(Some(
                models::validate_model(&model, &available).map_err(ApiError::BadRequest)?,
            ))
        }
        other => other,
    };
    let record = state
        .minion_store()
        .update_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            UpdateMinion {
                name: request.name,
                description: request.description,
                default_model,
                instructions: request.instructions,
                computer,
                locked: request.locked,
            },
            &auth.audit_context(None, None),
        )
        .await?;
    let can_edit = can_edit_value(&auth, &record, owner);
    Ok(Json(MinionResponse::from_record(record, can_edit)))
}

/// Deletes one minion and its backing service account.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ServiceAccountsManage,
        AuditAction::MinionDeleted,
        &raw_id,
    )
    .await?;
    let id = parse_minion(&raw_id)?;
    let minion = state
        .minion_store()
        .get(org, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if minion.locked {
        let owner = caller_is_owner(&state, &auth, org).await?;
        let editor = caller_is_editor(&minion, &auth);
        if !(owner || editor) {
            deny(
                &state,
                &auth,
                AuditAction::MinionDeleted,
                &id.to_string(),
                "minion.locked",
            )
            .await?;
            return Err(ApiError::Forbidden);
        }
    }
    state
        .minion_store()
        .delete_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_subject(raw_kind: &str, raw_id: &str) -> Result<MinionSubject, ApiError> {
    match raw_kind {
        "user" => raw_id
            .parse::<UserId>()
            .map(MinionSubject::User)
            .map_err(|_| ApiError::BadRequest("invalid user id".to_owned())),
        "team" => raw_id
            .parse::<TeamId>()
            .map(MinionSubject::Team)
            .map_err(|_| ApiError::BadRequest("invalid team id".to_owned())),
        _ => Err(ApiError::BadRequest("invalid subject kind".to_owned())),
    }
}

/// Grants a user or team access to a minion.
pub(super) async fn grant_access(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_minion, raw_kind, raw_subject)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, id, minion) = load_minion(&state, &auth, &raw_minion).await?;
    authorize_edit(
        &state,
        &auth,
        org,
        &minion,
        AuditAction::MinionAccessGranted,
        false,
    )
    .await?;
    let subject = parse_subject(&raw_kind, &raw_subject)?;
    state
        .minion_store()
        .grant_access_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            subject,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Revokes a user or team's access to a minion.
pub(super) async fn revoke_access(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_minion, raw_kind, raw_subject)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, id, minion) = load_minion(&state, &auth, &raw_minion).await?;
    authorize_edit(
        &state,
        &auth,
        org,
        &minion,
        AuditAction::MinionAccessRevoked,
        false,
    )
    .await?;
    let subject = parse_subject(&raw_kind, &raw_subject)?;
    state
        .minion_store()
        .revoke_access_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            subject,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Adds a member as an editor of a minion.
pub(super) async fn add_editor(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_minion, raw_user)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, id, minion) = load_minion(&state, &auth, &raw_minion).await?;
    authorize_edit(
        &state,
        &auth,
        org,
        &minion,
        AuditAction::MinionEditorAdded,
        false,
    )
    .await?;
    let user = raw_user
        .parse::<UserId>()
        .map_err(|_| ApiError::BadRequest("invalid user id".to_owned()))?;
    state
        .minion_store()
        .add_editor_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            user,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes an editor from a minion.
pub(super) async fn remove_editor(
    State(state): State<AppState>,
    auth: Auth,
    Path((raw_minion, raw_user)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let (org, id, minion) = load_minion(&state, &auth, &raw_minion).await?;
    authorize_edit(
        &state,
        &auth,
        org,
        &minion,
        AuditAction::MinionEditorRemoved,
        false,
    )
    .await?;
    let user = raw_user
        .parse::<UserId>()
        .map_err(|_| ApiError::BadRequest("invalid user id".to_owned()))?;
    state
        .minion_store()
        .remove_editor_audited(
            org,
            AuditActor::from_principal(auth.0.principal),
            id,
            user,
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn parse_minion_id(raw: &str) -> Result<MinionId, ApiError> {
    raw.parse::<MinionId>()
        .map_err(|_| ApiError::BadRequest("invalid minion id".to_owned()))
}

fn parse_minion(raw: &str) -> Result<MinionId, ApiError> {
    parse_minion_id(raw)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;
    use sf_core::{
        authz::{BuiltinRole, Principal},
        compute::{BootSource, EgressDefault},
        ids::{ComputerId, ServiceAccountId, SessionId, TeamId},
        session::SessionStatus,
    };
    use sf_db::{ApiKeys, MinionId, ModelPriceRow, ProviderKind};

    use crate::http::test_support::{RouteEnv, request, send_json, test_env};

    const INSTRUCTION_MARKER: &str = "MARKER-standing-instruction-text-9f2c";

    async fn create_pool(env: &RouteEnv) {
        env.state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
    }

    async fn seed_test_models(env: &RouteEnv) {
        if env
            .state
            .providers
            .list(env.org)
            .await
            .expect("lists providers")
            .iter()
            .any(|provider| provider.name == "test")
        {
            return;
        }
        let id = env
            .state
            .providers
            .create(
                Some(env.org),
                "test",
                ProviderKind::OpenAiCompatible,
                Some("http://example.test/v1"),
                "secret",
            )
            .await
            .expect("creates test provider");
        let price = ModelPriceRow {
            input_micros_per_mtok: 1_000_000,
            cached_input_micros_per_mtok: 0,
            output_micros_per_mtok: 2_000_000,
        };
        env.state
            .providers
            .replace_provider_prices(
                id,
                ProviderKind::OpenAiCompatible,
                &[("model".to_owned(), price), ("other".to_owned(), price)],
            )
            .await
            .expect("stores test prices");
    }

    async fn create_user_with_role(
        env: &RouteEnv,
        email: &str,
        display_name: &str,
        role: BuiltinRole,
    ) -> (sf_core::ids::UserId, String) {
        let user = env
            .state
            .tenancy
            .create_user(email, display_name, false)
            .await
            .expect("creates user");
        env.state
            .tenancy
            .bind_role(env.org, None, Principal::User(user.id), role)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(env.org, Principal::User(user.id), "test-key", None, None)
            .await
            .expect("creates key");
        (user.id, key)
    }

    async fn create_minion(env: &RouteEnv, body: &serde_json::Value) -> MinionId {
        seed_test_models(env).await;
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        created["id"]
            .as_str()
            .expect("minion id")
            .parse()
            .expect("minion id parses")
    }

    async fn grant_access(
        env: &RouteEnv,
        minion: MinionId,
        kind: &str,
        subject: &str,
    ) -> StatusCode {
        send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{minion}/access/{kind}/{subject}"),
            Some(&env.owner_key),
            None,
        )
        .await
        .0
    }

    #[tokio::test]
    async fn default_minion_exists_and_refuses_rename_delete_and_access_changes() {
        let Some(env) = test_env().await else { return };
        let (status, listed) =
            send_json(&env.state, "GET", "/v1/minions", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        let minions = listed["minions"].as_array().expect("minions array");
        assert_eq!(minions.len(), 1);
        let default = &minions[0];
        assert_eq!(default["name"], "Default");
        assert_eq!(default["is_default"], true);
        assert_eq!(default["locked"], false);
        assert_eq!(default["can_edit"], true);
        assert!(default["id"].as_str().expect("id").starts_with("mnn_"));
        assert!(
            default["service_account_id"]
                .as_str()
                .expect("service account")
                .starts_with("sa_")
        );
        let default_id: MinionId = default["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("default id parses");

        let (status, member_list) = send_json(
            &env.state,
            "GET",
            "/v1/minions",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            member_list["minions"].as_array().expect("array").len(),
            1,
            "the default minion is available to every member"
        );
        let (status, other_list) = send_json(
            &env.state,
            "GET",
            "/v1/minions",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(
            other_list["minions"].as_array().expect("array")[0]["id"],
            default["id"]
        );

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{default_id}"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{default_id}"),
            Some(&env.other_org_key),
            Some(&json!({"description": "hacked"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, renamed) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{default_id}"),
            Some(&env.owner_key),
            Some(&json!({"name": "Renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {renamed}");
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{default_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let (status, granted) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{default_id}/access/user/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {granted}");
        let (status, revoked) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{default_id}/access/user/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {revoked}");

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{default_id}"),
            Some(&env.owner_key),
            Some(&json!({"description": "Default org minion"})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "default fields stay editable: {updated}"
        );
        assert_eq!(updated["description"], "Default org minion");
        assert_eq!(updated["is_default"], true);
    }

    #[tokio::test]
    async fn create_update_validate_and_audit_minions() {
        let Some(env) = test_env().await else { return };
        for body in [
            json!({"name": ""}),
            json!({"name": "a".repeat(65)}),
            json!({"name": "bad-instructions", "instructions": "a".repeat(20_001)}),
            json!({"name": "bad-model", "default_model": "no-slash"}),
            json!({"name": "bad-model-2", "default_model": "/model"}),
            json!({"name": "bad-image", "computer": {"image": "Bad Image"}}),
            json!({"name": "bad-vcpus", "computer": {"resources": {"vcpus": 0}}}),
            json!({"name": "bad-memory", "computer": {"resources": {"memory_mib": 1}}}),
            json!({"name": "bad-egress", "computer": {"egress": {"default": "allow", "allow_hosts": ["bad host"]}}}),
        ] {
            let (status, response) = send_json(
                &env.state,
                "POST",
                "/v1/minions",
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
        }
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.member_key),
            Some(&json!({"name": "denied-create"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'minion.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied audit");
        assert_eq!(denied["outcome"], "denied");

        let body = json!({
            "name": "builder",
            "description": "builds things",
            "default_model": "test/model",
            "instructions": INSTRUCTION_MARKER,
            "computer": {
                "image": "ghcr.io/acme/dev:1",
                "resources": {"vcpus": 4, "memory_mib": 1024, "disk_gib": 5},
                "egress": {"default": "deny", "allow_hosts": ["example.com"], "deny_hosts": []}
            },
            "locked": false
        });
        let id = create_minion(&env, &body).await;
        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["name"], "builder");
        assert_eq!(fetched["description"], "builds things");
        assert_eq!(fetched["default_model"], "test/model");
        assert_eq!(fetched["instructions"], INSTRUCTION_MARKER);
        assert_eq!(fetched["is_default"], false);
        assert_eq!(fetched["can_edit"], true);
        assert_eq!(fetched["computer"]["image"], "ghcr.io/acme/dev:1");
        assert_eq!(fetched["computer"]["resources"]["vcpus"], 4);
        let service_account: ServiceAccountId = fetched["service_account_id"]
            .as_str()
            .expect("service account id")
            .parse()
            .expect("parses");
        let account_row: (String,) =
            sqlx::query_as("SELECT name FROM service_accounts WHERE id = $1 AND org_id = $2")
                .bind(service_account.as_uuid())
                .bind(env.org.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("backing service account exists");
        assert_eq!(account_row.0, "builder");

        let (status, duplicate) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&json!({"name": "BUILDER"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {duplicate}");

        let created_detail: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'minion.created' AND target = $1",
        )
        .bind(id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads create audit");
        assert!(!created_detail.to_string().contains(INSTRUCTION_MARKER));

        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({
                "name": "builder-2",
                "default_model": "test/other",
                "instructions": "changed instructions",
                "locked": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["name"], "builder-2");
        assert_eq!(updated["default_model"], "test/other");
        assert_eq!(updated["locked"], true);
        assert_eq!(updated["instructions"], "changed instructions");
        let renamed_account: (String,) =
            sqlx::query_as("SELECT name FROM service_accounts WHERE id = $1")
                .bind(service_account.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads renamed service account");
        assert_eq!(renamed_account.0, "builder-2");

        let update_detail: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'minion.updated' AND target = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads update audit");
        assert_eq!(
            update_detail["changed"],
            json!(["name", "default_model", "instructions", "locked"])
        );
        assert_eq!(update_detail["before"]["name"], "builder");
        assert_eq!(update_detail["after"]["name"], "builder-2");
        assert_eq!(update_detail["before"]["default_model"], "test/model");
        assert_eq!(update_detail["after"]["default_model"], "test/other");
        assert_eq!(update_detail["before"]["locked"], false);
        assert_eq!(update_detail["after"]["locked"], true);
        assert!(!update_detail.to_string().contains("changed instructions"));

        let (status, cleared) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({"default_model": null})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {cleared}");
        assert!(cleared["default_model"].is_null());

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/minions/not-an-id",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn edit_permissions_honour_editors_locks_and_owners() {
        let Some(env) = test_env().await else { return };
        let (admin, admin_key) =
            create_user_with_role(&env, "admin@example.com", "Admin", BuiltinRole::Admin).await;
        let id = create_minion(&env, &json!({"name": "team-minion"})).await;

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            Some(&json!({"description": "member without edit"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'minion.updated' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied audit");
        assert_eq!(denied["outcome"], "denied");

        let (status, admin_edit) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&admin_key),
            Some(&json!({"description": "admin edit"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "admin edit failed: {admin_edit}");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&admin_key),
            Some(&json!({"locked": true})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "response was {body}");
        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "editor can view: {listed}");
        assert_eq!(listed["can_edit"], true);
        assert_eq!(listed["editors"][0]["display_name"], "Member");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            Some(&json!({"description": "editor edit"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({"locked": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {locked}");
        assert_eq!(locked["locked"], true);
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&admin_key),
            Some(&json!({"description": "blocked admin"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, editor_locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            Some(&json!({"description": "editor while locked"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {editor_locked}");
        let (status, owner_locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({"description": "owner while locked"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {owner_locked}");

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.other_org_key),
            Some(&json!({"description": "other org"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}"),
            Some(&env.other_org_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let (status, removed) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "response was {removed}");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            Some(&json!({"description": "former editor"})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let _ = admin;
    }

    #[tokio::test]
    async fn minion_candidates_lists_only_active_members_and_teams_for_editors() {
        let Some(env) = test_env().await else { return };
        let id = create_minion(&env, &json!({"name": "candidate-minion"})).await;
        let (status, team) = send_json(
            &env.state,
            "POST",
            "/v1/teams",
            Some(&env.owner_key),
            Some(&json!({"name": "Platform"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {team}");
        let team_id: TeamId = team["id"]
            .as_str()
            .expect("team id")
            .parse()
            .expect("team id parses");

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}/candidates"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
            "non-editor member got {status}"
        );
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}/candidates"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, candidates) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}/candidates"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {candidates}");
        let members = candidates["members"].as_array().expect("members array");
        let member = members
            .iter()
            .find(|entry| entry["id"] == env.member_user.to_string())
            .expect("member candidate present");
        let mut member_keys: Vec<&str> = member
            .as_object()
            .expect("member object")
            .keys()
            .map(String::as_str)
            .collect();
        member_keys.sort_unstable();
        assert_eq!(member_keys, vec!["display_name", "email", "id"]);
        assert_eq!(member["display_name"], "Member");
        assert_eq!(member["email"], "member@example.com");
        let teams = candidates["teams"].as_array().expect("teams array");
        let team_entry = teams
            .iter()
            .find(|entry| entry["id"] == team_id.to_string())
            .expect("team candidate present");
        let mut team_keys: Vec<&str> = team_entry
            .as_object()
            .expect("team object")
            .keys()
            .map(String::as_str)
            .collect();
        team_keys.sort_unstable();
        assert_eq!(team_keys, vec!["id", "name"]);
        assert_eq!(team_entry["name"], "Platform");

        let (status, locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            Some(&json!({"locked": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {locked}");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}/candidates"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}/candidates"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
            "removed editor got {status}"
        );
    }

    #[tokio::test]
    async fn use_access_direct_and_through_a_team_is_enforced() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;
        let id = create_minion(
            &env,
            &json!({"name": "shared-minion", "default_model": "test/model"}),
        )
        .await;

        let (status, denied) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {denied}");
        let denial: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'session.created' AND detail->>'outcome' = 'denied' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denial detail");
        assert_eq!(denial["reason"], "minion.access");
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.member_key),
            Some(&json!({"minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        assert_eq!(
            grant_access(&env, id, "user", &env.member_user.to_string()).await,
            StatusCode::NO_CONTENT
        );
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let _ = created;

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}/access/user/{}", env.member_user),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, team) = send_json(
            &env.state,
            "POST",
            "/v1/teams",
            Some(&env.owner_key),
            Some(&json!({"name": "minion-team"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {team}");
        let team_id: TeamId = team["id"]
            .as_str()
            .expect("team id")
            .parse()
            .expect("parses");
        let (status, _) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/teams/{team_id}/members/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            grant_access(&env, id, "team", &team_id.to_string()).await,
            StatusCode::NO_CONTENT
        );
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let (status, shown) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shown["access"][0]["subject_kind"], "team");
        assert_eq!(shown["access"][0]["display_name"], "minion-team");
        assert!(shown["can_edit"].is_boolean());

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}/access/team/{team_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let (status, _) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.other_org_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn minion_session_uses_service_account_model_instructions_and_secrets() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;
        let id = create_minion(
            &env,
            &json!({
                "name": "runner",
                "default_model": "test/model",
                "instructions": INSTRUCTION_MARKER,
                "computer": {
                    "image": "ghcr.io/acme/dev:1",
                    "resources": {"vcpus": 4, "memory_mib": 1024, "disk_gib": 5},
                    "egress": {"default": "deny", "allow_hosts": ["example.com"], "deny_hosts": []}
                }
            }),
        )
        .await;
        let (status, shown) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let service_account: ServiceAccountId = shown["service_account_id"]
            .as_str()
            .expect("service account")
            .parse()
            .expect("parses");
        assert_eq!(
            grant_access(&env, id, "user", &env.member_user.to_string()).await,
            StatusCode::NO_CONTENT
        );

        let (status, org_secret) = send_json(
            &env.state,
            "POST",
            "/v1/secrets?owner=org",
            Some(&env.owner_key),
            Some(&json!({
                "name": "ORG_TOKEN",
                "value": "org-secret",
                "hosts": ["api.example.com"],
                "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {org_secret}");
        let (status, minion_secret) = send_json(
            &env.state,
            "POST",
            &format!("/v1/secrets?owner=service_account:{service_account}"),
            Some(&env.owner_key),
            Some(&json!({
                "name": "MINION_TOKEN",
                "value": "minion-secret",
                "hosts": ["api.example.com"],
                "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {minion_secret}");
        let (status, personal_secret) = send_json(
            &env.state,
            "POST",
            "/v1/secrets?owner=me",
            Some(&env.member_key),
            Some(&json!({
                "name": "PERSONAL_TOKEN",
                "value": "personal-secret",
                "hosts": ["api.example.com"],
                "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}
            })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "response was {personal_secret}"
        );

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"minion": id.to_string(), "prompt": "build it"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert_eq!(
            created["created_by"],
            json!({"kind": "service_account", "id": service_account.to_string()})
        );
        assert_eq!(created["requested_by_user_id"], env.member_user.to_string());
        assert_eq!(created["model"], "test/model");
        assert_eq!(created["instructions"], INSTRUCTION_MARKER);
        let session_id: SessionId = created["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("parses");
        let computer_id: ComputerId = created["computer_id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("parses");
        let computer = env
            .state
            .computers
            .get(computer_id)
            .await
            .expect("gets computer")
            .expect("computer exists");
        assert_eq!(
            computer.created_by,
            Principal::ServiceAccount(service_account)
        );
        assert_eq!(computer.requested_by, Some(env.member_user));
        assert_eq!(computer.spec.resources.vcpus, 4);
        assert_eq!(computer.spec.resources.memory_mib, 1024);
        assert_eq!(computer.spec.resources.disk_gib, 5);
        assert_eq!(
            computer.spec.boot,
            BootSource::Oci {
                reference: "ghcr.io/acme/dev:1".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(computer.spec.egress.default, EgressDefault::Deny);
        assert_eq!(
            computer.spec.egress.allow_hosts,
            vec!["example.com".to_owned()]
        );

        let stored: (Option<uuid::Uuid>, String) =
            sqlx::query_as("SELECT requested_by_user_id, instructions FROM sessions WHERE id = $1")
                .bind(session_id.as_uuid())
                .fetch_one(env.db.pool())
                .await
                .expect("reads session extras");
        assert_eq!(stored.0, Some(env.member_user.as_uuid()));
        assert_eq!(stored.1, INSTRUCTION_MARKER);

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], session_id.to_string());
        assert_eq!(
            fetched["created_by"],
            json!({"kind": "service_account", "id": service_account.to_string()})
        );
        assert_eq!(fetched["requested_by_user_id"], env.member_user.to_string());
        assert_eq!(fetched["instructions"], INSTRUCTION_MARKER);

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            listed
                .as_array()
                .expect("array")
                .iter()
                .any(|session| session["id"] == session_id.to_string())
        );
        let (status, prompt) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(&env.member_key),
            Some(&json!({"text": "ready?"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "response was {prompt}");

        let secrets = env
            .state
            .secrets
            .resolve_for_principal(env.org, computer.created_by)
            .await
            .expect("resolves secrets");
        let names: Vec<&str> = secrets.iter().map(|secret| secret.name.as_str()).collect();
        assert!(names.contains(&"ORG_TOKEN"));
        assert!(names.contains(&"MINION_TOKEN"));
        assert!(!names.contains(&"PERSONAL_TOKEN"));

        let audit: (
            String,
            serde_json::Value,
            Option<uuid::Uuid>,
            Option<uuid::Uuid>,
        ) = sqlx::query_as(
            "SELECT actor_kind, detail, actor_service_account_id, actor_user_id
                 FROM audit_events
                 WHERE action = 'session.created' AND target = $1",
        )
        .bind(session_id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads session audit");
        assert_eq!(audit.0, "service_account");
        assert_eq!(audit.2, Some(service_account.as_uuid()));
        assert_eq!(audit.3, None);
        assert_eq!(audit.1["requested_by"], env.member_user.to_string());
        assert!(!audit.1.to_string().contains(INSTRUCTION_MARKER));

        let (status, override_denied) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/other", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "response was {override_denied}"
        );
        let (status, same_model) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "naming the minion's own default is not an override: {same_model}"
        );
        let (status, _) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{id}/access/user/{}", env.owner_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, owner_override) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            Some(&json!({"model": "test/other", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "an editor may override the model: {owner_override}"
        );
        assert_eq!(owner_override["model"], "test/other");

        let (status, _) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, editor_override) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/other", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "a member editor may override the model: {editor_override}"
        );
        assert_eq!(editor_override["model"], "test/other");
    }

    #[tokio::test]
    async fn minion_computer_defaults_apply_and_requests_override_them() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;
        let id = create_minion(
            &env,
            &json!({
                "name": "computer-defaults",
                "default_model": "test/model",
                "computer": {
                    "image": "ghcr.io/acme/dev:1",
                    "resources": {"vcpus": 4, "memory_mib": 1024, "disk_gib": 5},
                    "egress": {"default": "deny", "allow_hosts": ["example.com"], "deny_hosts": []}
                }
            }),
        )
        .await;
        assert_eq!(
            grant_access(&env, id, "user", &env.member_user.to_string()).await,
            StatusCode::NO_CONTENT
        );
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.member_key),
            Some(&json!({"minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let computer_id: ComputerId = created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("parses");
        let row = env
            .state
            .computers
            .get(computer_id)
            .await
            .expect("gets computer")
            .expect("exists");
        assert_eq!(row.spec.resources.vcpus, 4);
        assert_eq!(row.spec.resources.memory_mib, 1024);
        assert_eq!(row.spec.resources.disk_gib, 5);
        assert_eq!(
            row.spec.boot,
            BootSource::Oci {
                reference: "ghcr.io/acme/dev:1".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(row.spec.egress.allow_hosts, vec!["example.com".to_owned()]);
        let expected_account: ServiceAccountId = sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT service_account_id FROM minions WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_one(env.db.pool())
        .await
        .map(ServiceAccountId::from_uuid)
        .expect("service account id");
        assert_eq!(row.created_by, Principal::ServiceAccount(expected_account));
        assert_eq!(row.requested_by, Some(env.member_user));

        let (status, overridden) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.member_key),
            Some(&json!({
                "minion": id.to_string(),
                "resources": {"vcpus": 2},
                "image": "ghcr.io/acme/other:2",
                "egress": {"default": "allow", "allow_hosts": ["other.example.com"], "deny_hosts": []}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {overridden}");
        let overridden_id: ComputerId = overridden["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("parses");
        let row = env
            .state
            .computers
            .get(overridden_id)
            .await
            .expect("gets computer")
            .expect("exists");
        assert_eq!(row.spec.resources.vcpus, 2);
        assert_eq!(row.spec.resources.memory_mib, 1024);
        assert_eq!(row.spec.resources.disk_gib, 5);
        assert_eq!(
            row.spec.boot,
            BootSource::Oci {
                reference: "ghcr.io/acme/other:2".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(row.spec.egress.default, EgressDefault::Allow);
        assert_eq!(
            row.spec.egress.allow_hosts,
            vec!["other.example.com".to_owned()]
        );

        let (status, session) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {session}");
        let session_computer: ComputerId = session["computer_id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("parses");
        let row = env
            .state
            .computers
            .get(session_computer)
            .await
            .expect("gets computer")
            .expect("exists");
        assert_eq!(row.spec.resources.vcpus, 4);
        assert_eq!(row.spec.resources.memory_mib, 1024);
        assert_eq!(row.spec.resources.disk_gib, 5);
        assert_eq!(
            row.spec.boot,
            BootSource::Oci {
                reference: "ghcr.io/acme/dev:1".to_owned(),
                digest: String::new(),
            }
        );
        assert_eq!(row.spec.egress.default, EgressDefault::Deny);
        let audit: (String, serde_json::Value) = sqlx::query_as(
            "SELECT actor_kind, detail FROM audit_events
             WHERE action = 'computer.created' AND target = $1
             ORDER BY id ASC LIMIT 1",
        )
        .bind(computer_id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("reads computer audit");
        assert_eq!(audit.0, "service_account");
        assert_eq!(audit.1["requested_by"], env.member_user.to_string());
    }

    #[tokio::test]
    async fn deleting_a_minion_revokes_keys_and_is_refused_while_sessions_run() {
        let Some(env) = test_env().await else { return };
        create_pool(&env).await;
        seed_test_models(&env).await;
        let id = create_minion(
            &env,
            &json!({"name": "deletable", "default_model": "test/model"}),
        )
        .await;
        let (status, shown) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let service_account: ServiceAccountId = shown["service_account_id"]
            .as_str()
            .expect("service account")
            .parse()
            .expect("parses");
        let (status, key_body) = send_json(
            &env.state,
            "POST",
            &format!("/v1/service-accounts/{service_account}/api-keys"),
            Some(&env.owner_key),
            Some(&json!({"name": "minion-key"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {key_body}");
        let key = key_body["key"].as_str().expect("key").to_owned();
        let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
        assert_eq!(status, StatusCode::OK);

        assert_eq!(
            grant_access(&env, id, "user", &env.member_user.to_string()).await,
            StatusCode::NO_CONTENT
        );
        let (status, session) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            Some(&json!({"model": "test/model", "minion": id.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {session}");
        let session_id: SessionId = session["id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("parses");
        let (status, refused) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {refused}");
        env.state
            .sessions
            .set_status(session_id, SessionStatus::Completed)
            .await
            .expect("completes session");
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, _) = send_json(&env.state, "GET", "/v1/whoami", Some(&key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/minions/{id}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/service-accounts/{service_account}/api-keys"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
