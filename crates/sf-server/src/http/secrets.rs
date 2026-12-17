//! Secret management HTTP handlers.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    ids::{OrgId, SecretId, ServiceAccountId},
};
use sf_db::{
    AuditAction, AuditActor, SecretOwner, SecretRow,
    secrets::{
        validate_secret, validate_secret_hosts, validate_secret_injection, validate_secret_value,
    },
};
use sf_proto::node::SecretInjection;
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

/// Query selecting which owner's secrets to list or create.
#[derive(Debug, Deserialize)]
pub(super) struct SecretOwnerQuery {
    owner: Option<String>,
}

/// Request body for creating a secret.
#[derive(Debug, Deserialize)]
pub(super) struct CreateSecretRequest {
    name: String,
    value: String,
    hosts: Vec<String>,
    injection: SecretInjection,
}

/// Request body for updating a secret.
#[derive(Debug, Default, Deserialize)]
pub(super) struct UpdateSecretRequest {
    value: Option<String>,
    hosts: Option<Vec<String>>,
    injection: Option<SecretInjection>,
}

/// A secret returned by the API, without its value.
#[derive(Debug, Serialize)]
pub(super) struct SecretResponse {
    id: SecretId,
    org_id: OrgId,
    owner_kind: &'static str,
    owner_id: String,
    name: String,
    hosts: Vec<String>,
    injection: SecretInjection,
    created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
}

impl SecretResponse {
    fn from_row(row: SecretRow) -> Self {
        Self {
            id: row.id,
            org_id: row.org_id,
            owner_kind: row.owner.kind().as_str(),
            owner_id: row.owner.id_string(),
            name: row.name,
            hosts: row.hosts,
            injection: row.injection,
            created_by: row.created_by,
            created_at: row.created_at,
            updated_at: row.updated_at,
            last_used_at: row.last_used_at,
        }
    }
}

/// The secret list response.
#[derive(Debug, Serialize)]
pub(super) struct SecretsResponse {
    secrets: Vec<SecretResponse>,
}

enum RequestedOwner {
    Me,
    Org,
    ServiceAccount(ServiceAccountId),
}

fn parse_owner(query: &SecretOwnerQuery) -> Result<RequestedOwner, ApiError> {
    let raw = query
        .owner
        .as_deref()
        .ok_or_else(|| ApiError::BadRequest("owner is required".to_owned()))?;
    match raw {
        "me" => Ok(RequestedOwner::Me),
        "org" => Ok(RequestedOwner::Org),
        other => match other.strip_prefix("service_account:") {
            Some(id) => id
                .parse::<ServiceAccountId>()
                .map(RequestedOwner::ServiceAccount)
                .map_err(|_| ApiError::BadRequest("invalid owner".to_owned())),
            None => Err(ApiError::BadRequest("invalid owner".to_owned())),
        },
    }
}

async fn deny_secrets_manage(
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

async fn require_secrets_manage(
    state: &AppState,
    auth: &Auth,
    denial: Option<(AuditAction, String)>,
) -> Result<(), ApiError> {
    if auth.0.can(Permission::SecretsManage, None) {
        return Ok(());
    }
    if let Some((action, target)) = denial {
        deny_secrets_manage(state, auth, action, &target, "secrets.manage").await?;
    }
    Err(ApiError::Forbidden)
}

async fn authorize_service_account_owner(
    state: &AppState,
    auth: &Auth,
    org: OrgId,
    service_account_id: ServiceAccountId,
    denial: Option<(AuditAction, String)>,
) -> Result<(), ApiError> {
    if !state
        .org_store()
        .service_account_in_org(org, service_account_id)
        .await?
    {
        return Err(ApiError::NotFound);
    }
    let minion = state
        .minion_store()
        .get_by_service_account(org, service_account_id)
        .await?;
    let locked = minion.as_ref().is_some_and(|minion| minion.locked);
    if !locked && auth.0.can(Permission::SecretsManage, None) {
        return Ok(());
    }
    if let Some(minion) = &minion
        && super::minions::can_edit_minion(state, auth, org, minion).await?
    {
        return Ok(());
    }
    if let Some((action, target)) = denial {
        let reason = match &minion {
            Some(minion) if minion.locked => "minion.locked",
            Some(_) => "service_accounts.manage",
            None => "secrets.manage",
        };
        deny_secrets_manage(state, auth, action, &target, reason).await?;
    }
    Err(ApiError::Forbidden)
}

async fn resolve_owner(
    state: &AppState,
    auth: &Auth,
    query: &SecretOwnerQuery,
    denial: Option<(AuditAction, String)>,
) -> Result<(OrgId, SecretOwner), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    match parse_owner(query)? {
        RequestedOwner::Me => match auth.0.principal {
            Principal::User(id) => Ok((org, SecretOwner::User(id))),
            Principal::ServiceAccount(id) => {
                require_secrets_manage(state, auth, denial).await?;
                Ok((org, SecretOwner::ServiceAccount(id)))
            }
        },
        RequestedOwner::Org => {
            require_secrets_manage(state, auth, denial).await?;
            Ok((org, SecretOwner::Org(org)))
        }
        RequestedOwner::ServiceAccount(id) => {
            authorize_service_account_owner(state, auth, org, id, denial).await?;
            Ok((org, SecretOwner::ServiceAccount(id)))
        }
    }
}

async fn load_secret(state: &AppState, auth: &Auth, raw_id: &str) -> Result<SecretRow, ApiError> {
    let id = raw_id
        .parse::<SecretId>()
        .map_err(|_| ApiError::BadRequest("invalid secret id".to_owned()))?;
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    state.secrets.get(org, id).await?.ok_or(ApiError::NotFound)
}

async fn authorize_existing(
    state: &AppState,
    auth: &Auth,
    secret: &SecretRow,
    action: AuditAction,
) -> Result<(), ApiError> {
    match secret.owner {
        SecretOwner::User(id) => {
            if auth.0.principal == Principal::User(id) {
                Ok(())
            } else {
                Err(ApiError::NotFound)
            }
        }
        SecretOwner::Org(_) => {
            require_secrets_manage(state, auth, Some((action, secret.id.to_string()))).await
        }
        SecretOwner::ServiceAccount(id) => {
            authorize_service_account_owner(
                state,
                auth,
                secret.org_id,
                id,
                Some((action, secret.id.to_string())),
            )
            .await
        }
    }
}

async fn deliver_change(state: &AppState, org: OrgId, owner: SecretOwner) {
    if let Err(error) = state
        .secret_delivery
        .deliver_secret_change(org, owner)
        .await
    {
        tracing::warn!(
            org_id = %org,
            error = %error,
            "failed to deliver secrets after a secret change"
        );
    }
}

/// Lists the caller's secrets for the requested owner.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<SecretOwnerQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<SecretsResponse>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let (org, owner) = resolve_owner(&state, &auth, &query, None).await?;
    let rows = state.secrets.list_for_owner(org, owner).await?;
    Ok(Json(SecretsResponse {
        secrets: rows.into_iter().map(SecretResponse::from_row).collect(),
    }))
}

/// Creates a secret for the requested owner and delivers it to running computers.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    query: Result<Query<SecretOwnerQuery>, axum::extract::rejection::QueryRejection>,
    payload: Result<Json<CreateSecretRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let denial_target = auth
        .0
        .org
        .map_or_else(|| "org".to_owned(), |org| org.to_string());
    let (org, owner) = resolve_owner(
        &state,
        &auth,
        &query,
        Some((AuditAction::SecretCreated, denial_target)),
    )
    .await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    validate_secret(
        &request.name,
        &request.value,
        &request.hosts,
        &request.injection,
    )
    .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    let row = state
        .secrets
        .create_audited(
            org,
            owner,
            &request.name,
            request.hosts,
            request.injection,
            &request.value,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    deliver_change(&state, org, owner).await;
    Ok((StatusCode::CREATED, Json(SecretResponse::from_row(row))))
}

/// Replaces a secret's value, hosts or injection and delivers the new rules.
pub(super) async fn update(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<UpdateSecretRequest>, JsonRejection>,
) -> Result<Json<SecretResponse>, ApiError> {
    let secret = load_secret(&state, &auth, &raw_id).await?;
    authorize_existing(&state, &auth, &secret, AuditAction::SecretUpdated).await?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if request.value.is_none() && request.hosts.is_none() && request.injection.is_none() {
        return Err(ApiError::BadRequest(
            "at least one of value, hosts or injection is required".to_owned(),
        ));
    }
    if let Some(value) = &request.value {
        validate_secret_value(value).map_err(|error| ApiError::BadRequest(error.to_string()))?;
    }
    if let Some(hosts) = &request.hosts {
        validate_secret_hosts(hosts).map_err(|error| ApiError::BadRequest(error.to_string()))?;
    }
    if let Some(injection) = &request.injection {
        validate_secret_injection(injection)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    }
    let org = secret.org_id;
    let row = state
        .secrets
        .update_audited(
            org,
            secret.id,
            request.value.as_deref(),
            request.hosts,
            request.injection,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    deliver_change(&state, org, row.owner).await;
    Ok(Json(SecretResponse::from_row(row)))
}

/// Deletes a secret and removes it from running computers.
pub(super) async fn delete(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let secret = load_secret(&state, &auth, &raw_id).await?;
    authorize_existing(&state, &auth, &secret, AuditAction::SecretDeleted).await?;
    let deleted = state
        .secrets
        .delete_audited(
            secret.org_id,
            secret.id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    deliver_change(&state, deleted.org_id, deleted.owner).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fmt,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::http::StatusCode;
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use sf_compute::fake::FakeBackend;
    use sf_core::{
        compute::{ComputerState, IsolationLevel},
        ids::{ComputerId, NodeId, PoolId, SecretId, ServiceAccountId},
    };
    use sf_db::{Computers, insert_test_node};
    use sf_proto::{
        PROTOCOL_VERSION,
        node::{
            Capacity, Command, CommandOutcome, ComputerReport, ControlMessage, NodeAuth,
            NodeMessage, SecretUse,
        },
    };
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message as WsMessage};

    use crate::{
        control::{
            scheduler::Scheduler,
            test_support::{WAIT_TIMEOUT, wait_until},
        },
        http::test_support::{RouteEnv, request, send_json, test_env},
        nodes::{NodeRegistry, router as node_router},
    };

    const MARKER: &str = "MARKER-secret-value-7f3a9c2e";

    fn bearer_body(name: &str, value: &str, hosts: &[&str]) -> Value {
        json!({
            "name": name,
            "value": value,
            "hosts": hosts,
            "injection": {
                "kind": "header",
                "header": "authorization",
                "prefix": "Bearer ",
            },
        })
    }

    async fn create_secret(
        env: &RouteEnv,
        key: &str,
        owner: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        send_json(
            &env.state,
            "POST",
            &format!("/v1/secrets?owner={owner}"),
            Some(key),
            Some(body),
        )
        .await
    }

    fn response_text(value: &Value) -> String {
        value.to_string()
    }

    #[tokio::test]
    async fn secret_routes_validate_authorize_isolate_and_never_return_values() {
        let Some(env) = test_env().await else { return };
        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");

        let (status, _) =
            send_json(&env.state, "GET", "/v1/secrets", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=elsewhere",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, member_secret) = create_secret(
            &env,
            &env.member_key,
            "me",
            &bearer_body("MEMBER_KEY", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {member_secret}");
        assert!(member_secret.get("value").is_none());
        assert!(member_secret["last_used_at"].is_null());
        assert_eq!(member_secret["owner_kind"], "user");
        assert_eq!(member_secret["owner_id"], env.member_user.to_string());
        assert_eq!(
            member_secret["injection"],
            json!({"kind": "header", "header": "authorization", "prefix": "Bearer "})
        );
        assert!(!response_text(&member_secret).contains(MARKER));
        let member_secret_id: SecretId = member_secret["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=me",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["secrets"].as_array().expect("secrets").len(), 1);
        assert!(!response_text(&listed).contains(MARKER));

        let (status, owner_list) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=me",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(owner_list, json!({"secrets": []}));
        for (method, body) in [
            ("PATCH", Some(json!({"hosts": ["other.example.com"]}))),
            ("DELETE", None),
        ] {
            let (status, _) = send_json(
                &env.state,
                method,
                &format!("/v1/secrets/{member_secret_id}"),
                Some(&env.owner_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} member secret");
        }

        let (status, denied) = create_secret(
            &env,
            &env.member_key,
            "org",
            &bearer_body("ORG_KEY", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {denied}");
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied detail");
        assert_eq!(denied_detail["outcome"], "denied");
        assert_eq!(denied_detail["reason"], "secrets.manage");

        let (status, org_secret) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("ORG_KEY", MARKER, &["api.example.com", "*.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {org_secret}");
        assert_eq!(org_secret["owner_kind"], "org");
        assert_eq!(org_secret["owner_id"], env.org.to_string());
        assert!(!response_text(&org_secret).contains(MARKER));
        let org_secret_id: SecretId = org_secret["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        for (method, body) in [
            ("PATCH", Some(json!({"hosts": ["other.example.com"]}))),
            ("DELETE", None),
        ] {
            let (status, _) = send_json(
                &env.state,
                method,
                &format!("/v1/secrets/{org_secret_id}"),
                Some(&env.member_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} org secret");
        }
        for (method, body) in [
            ("PATCH", Some(json!({"hosts": ["other.example.com"]}))),
            ("DELETE", None),
        ] {
            let (status, _) = send_json(
                &env.state,
                method,
                &format!("/v1/secrets/{org_secret_id}"),
                Some(&env.other_org_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} cross-org");
        }
        let (status, other_list) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(other_list, json!({"secrets": []}));

        let (status, sa_secret) = create_secret(
            &env,
            &env.owner_key,
            &format!("service_account:{service_account}"),
            &bearer_body("BOT_KEY", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {sa_secret}");
        assert_eq!(sa_secret["owner_kind"], "service_account");
        assert_eq!(sa_secret["owner_id"], service_account.to_string());
        let (status, _) = create_secret(
            &env,
            &env.member_key,
            &format!("service_account:{service_account}"),
            &bearer_body("BOT_KEY_2", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = create_secret(
            &env,
            &env.other_org_key,
            &format!("service_account:{service_account}"),
            &bearer_body("BOT_KEY_3", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let missing_service_account = ServiceAccountId::new();
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner=service_account:{missing_service_account}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = create_secret(
            &env,
            &env.owner_key,
            &format!("service_account:{missing_service_account}"),
            &bearer_body("MISSING_BOT_KEY", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, basic) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &json!({
                "name": "GIT_TOKEN",
                "value": MARKER,
                "hosts": ["github.com"],
                "injection": {"kind": "basic_auth", "username": "git"},
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {basic}");
        assert_eq!(
            basic["injection"],
            json!({"kind": "basic_auth", "username": "git"})
        );

        let long_value = "x".repeat(10_001);
        let too_many_hosts: Vec<String> =
            (0..33).map(|index| format!("h{index}.example")).collect();
        let invalid_bodies = vec![
            json!({"name": "bad", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}}),
            json!({"name": "1BAD", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}}),
            json!({"name": "A".repeat(129), "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}}),
            bearer_body("EMPTY_VALUE", "", &["example.com"]),
            json!({"name": "LONG_VALUE", "value": long_value, "hosts": ["example.com"], "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}}),
            bearer_body("NO_HOSTS", MARKER, &[]),
            json!({"name": "MANY_HOSTS", "value": MARKER, "hosts": too_many_hosts, "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer "}}),
            bearer_body("BAD_HOST_STAR", MARKER, &["*"]),
            bearer_body("BAD_HOST_SUFFIX", MARKER, &["*.com"]),
            bearer_body("BAD_HOST_UPPER", MARKER, &["Example.com"]),
            bearer_body("BAD_HOST_SCHEME", MARKER, &["https://example.com"]),
            bearer_body("BAD_HOST_PORT", MARKER, &["example.com:443"]),
            bearer_body("BAD_HOST_PATH", MARKER, &["example.com/path"]),
            bearer_body("BAD_HOST_IP", MARKER, &["10.0.0.1"]),
            json!({"name": "BAD_HEADER", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "Authorization", "prefix": "Bearer "}}),
            json!({"name": "BAD_HEADER_2", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "host", "prefix": ""}}),
            json!({"name": "BAD_HEADER_3", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "content-length", "prefix": ""}}),
            json!({"name": "BAD_HEADER_4", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "transfer-encoding", "prefix": ""}}),
            json!({"name": "BAD_HEADER_5", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "connection", "prefix": ""}}),
            json!({"name": "BAD_PREFIX", "value": MARKER, "hosts": ["example.com"], "injection": {"kind": "header", "header": "authorization", "prefix": "Bearer\r\nX: 1"}}),
        ];
        for body in invalid_bodies {
            let (status, response) = create_secret(&env, &env.owner_key, "me", &body).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert!(
                !response_text(&response).contains(MARKER),
                "error leaked value: {response}"
            );
            assert!(!response_text(&response).contains(&long_value));
        }

        let duplicate = bearer_body("ORG_KEY", MARKER, &["api.example.com"]);
        let (status, response) = create_secret(&env, &env.owner_key, "org", &duplicate).await;
        assert_eq!(status, StatusCode::CONFLICT, "response was {response}");
        assert!(!response_text(&response).contains(MARKER));

        for body in [
            json!({"value": ""}),
            json!({"hosts": []}),
            json!({"hosts": ["*.com"]}),
            json!({"injection": {"kind": "header", "header": "connection", "prefix": ""}}),
            json!({}),
        ] {
            let (status, response) = send_json(
                &env.state,
                "PATCH",
                &format!("/v1/secrets/{org_secret_id}"),
                Some(&env.owner_key),
                Some(&body),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "body {body} gave {response}"
            );
            assert!(!response_text(&response).contains(MARKER));
        }
        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{org_secret_id}"),
            Some(&env.owner_key),
            Some(&json!({
                "value": MARKER,
                "hosts": ["updated.example.com"],
                "injection": {"kind": "header", "header": "x-api-key", "prefix": ""},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["hosts"], json!(["updated.example.com"]));
        assert_eq!(
            updated["injection"],
            json!({"kind": "header", "header": "x-api-key", "prefix": ""})
        );
        assert!(!response_text(&updated).contains(MARKER));

        let (status, _) = send_json(
            &env.state,
            "PATCH",
            "/v1/secrets/not-an-id",
            Some(&env.owner_key),
            Some(&json!({"value": MARKER})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let missing = SecretId::new();
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{missing}"),
            Some(&env.owner_key),
            Some(&json!({"value": MARKER})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{missing}"),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{org_secret_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = listed["secrets"]
            .as_array()
            .expect("secrets array")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["GIT_TOKEN"]);

        let rows: Vec<String> = sqlx::query_scalar("SELECT row_to_json(s)::text FROM secrets s")
            .fetch_all(env.db.pool())
            .await
            .expect("reads secret rows");
        let audit_rows: Vec<String> =
            sqlx::query_scalar("SELECT row_to_json(a)::text FROM audit_events a")
                .fetch_all(env.db.pool())
                .await
                .expect("reads audit rows");
        for row in rows.iter().chain(audit_rows.iter()) {
            assert!(!row.contains(MARKER), "row leaked marker: {row}");
        }
    }

    #[tokio::test]
    async fn minion_editors_manage_their_minion_secrets_while_others_cannot() {
        let Some(env) = test_env().await else { return };
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&json!({"name": "secret-minion"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let minion_id = created["id"].as_str().expect("minion id").to_owned();
        let service_account: ServiceAccountId = created["service_account_id"]
            .as_str()
            .expect("service account id")
            .parse()
            .expect("service account id parses");
        let (status, other) = send_json(
            &env.state,
            "POST",
            "/v1/minions",
            Some(&env.owner_key),
            Some(&json!({"name": "other-secret-minion"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {other}");
        let other_service_account: ServiceAccountId = other["service_account_id"]
            .as_str()
            .expect("other service account id")
            .parse()
            .expect("other service account id parses");
        let non_minion_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(non_minion_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("plain-bot")
            .execute(env.db.pool())
            .await
            .expect("inserts non-minion service account");

        let (status, org_secret) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("ORG_MARKER", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {org_secret}");
        let (status, other_secret) = create_secret(
            &env,
            &env.owner_key,
            &format!("service_account:{other_service_account}"),
            &bearer_body("OTHER_KEY", "MARKER-other-minion", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {other_secret}");
        let other_secret_id: SecretId = other_secret["id"]
            .as_str()
            .expect("other secret id")
            .parse()
            .expect("other secret id parses");

        let owner = format!("service_account:{service_account}");
        let other_owner = format!("service_account:{other_service_account}");
        let non_minion_owner = format!("service_account:{non_minion_account}");
        let minion_body = bearer_body("MINION_KEY", MARKER, &["api.example.com"]);

        let (status, denied) = create_secret(&env, &env.member_key, &owner, &minion_body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "response was {denied}");
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied detail");
        assert_eq!(denied_detail["outcome"], "denied");
        assert_eq!(denied_detail["reason"], "service_accounts.manage");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={owner}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = create_secret(
            &env,
            &env.member_key,
            &other_owner,
            &bearer_body("OTHER_DENIED", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads other minion denied detail");
        assert_eq!(denied_detail["outcome"], "denied");
        let (status, _) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{other_secret_id}"),
            Some(&env.member_key),
            Some(&json!({"hosts": ["other.example.com"]})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.updated' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied update detail");
        assert_eq!(denied_detail["outcome"], "denied");
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{other_secret_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.deleted' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads denied delete detail");
        assert_eq!(denied_detail["outcome"], "denied");

        let (status, _) = create_secret(
            &env,
            &env.member_key,
            &non_minion_owner,
            &bearer_body("NON_MINION_DENIED", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads non-minion denied detail");
        assert_eq!(denied_detail["outcome"], "denied");
        assert_eq!(denied_detail["reason"], "secrets.manage");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={non_minion_owner}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={owner}"),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/members",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = send_json(
            &env.state,
            "PUT",
            &format!("/v1/minions/{minion_id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, empty) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={owner}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {empty}");
        assert_eq!(empty, json!({"secrets": []}));

        let (status, minion_secret) =
            create_secret(&env, &env.member_key, &owner, &minion_body).await;
        assert_eq!(status, StatusCode::CREATED, "response was {minion_secret}");
        assert_eq!(minion_secret["owner_kind"], "service_account");
        assert_eq!(minion_secret["owner_id"], service_account.to_string());
        assert!(!response_text(&minion_secret).contains(MARKER));
        let secret_id: SecretId = minion_secret["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");
        let (status, listed) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={owner}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            listed["secrets"].as_array().expect("secrets array").len(),
            1
        );
        assert_eq!(listed["secrets"][0]["name"], "MINION_KEY");
        assert!(!response_text(&listed).contains(MARKER));

        let updated_marker = "MARKER-updated-minion-secret";
        let (status, updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{secret_id}"),
            Some(&env.member_key),
            Some(&json!({
                "value": updated_marker,
                "hosts": ["updated.example.com"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {updated}");
        assert_eq!(updated["hosts"], json!(["updated.example.com"]));
        assert!(!response_text(&updated).contains(updated_marker));
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{secret_id}"),
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let (status, locked) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/minions/{minion_id}"),
            Some(&env.owner_key),
            Some(&json!({"locked": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {locked}");
        let locked_marker = "MARKER-locked-minion-secret";
        let (status, locked_secret) = create_secret(
            &env,
            &env.member_key,
            &owner,
            &bearer_body("LOCKED_KEY", locked_marker, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {locked_secret}");
        assert!(!response_text(&locked_secret).contains(locked_marker));
        let locked_secret_id: SecretId = locked_secret["id"]
            .as_str()
            .expect("locked secret id")
            .parse()
            .expect("locked secret id parses");
        let (status, locked_updated) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{locked_secret_id}"),
            Some(&env.member_key),
            Some(&json!({"hosts": ["locked.example.com"]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {locked_updated}");
        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{locked_secret_id}"),
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/minions/{minion_id}/editors/{}", env.member_user),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = create_secret(
            &env,
            &env.member_key,
            &owner,
            &bearer_body("LOCKED_DENIED", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let denied_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.created' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads locked denied detail");
        assert_eq!(denied_detail["outcome"], "denied");
        assert_eq!(denied_detail["reason"], "minion.locked");
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/secrets?owner={owner}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, owner_secret) = create_secret(
            &env,
            &env.owner_key,
            &owner,
            &bearer_body("OWNER_KEY", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {owner_secret}");
        let owner_secret_id: SecretId = owner_secret["id"]
            .as_str()
            .expect("owner secret id")
            .parse()
            .expect("owner secret id parses");
        for (method, body) in [
            ("PATCH", Some(json!({"hosts": ["cross.example.com"]}))),
            ("DELETE", None),
        ] {
            let (status, _) = send_json(
                &env.state,
                method,
                &format!("/v1/secrets/{owner_secret_id}"),
                Some(&env.other_org_key),
                body.as_ref(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} cross-org");
        }
    }

    #[derive(Clone)]
    struct CapturedLogs(Arc<Mutex<Vec<String>>>);

    struct LogVisitor(String);

    impl tracing::field::Visit for LogVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            self.0.push_str(&format!("{}={value:?} ", field.name()));
        }
    }

    impl tracing::Subscriber for CapturedLogs {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = LogVisitor(format!("{} ", event.metadata().target()));
            event.record(&mut visitor);
            self.0.lock().expect("logs lock").push(visitor.0);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn secret_values_never_reach_logs_events_errors_or_stored_rows() {
        let Some(env) = test_env().await else { return };
        let logs = Arc::new(Mutex::new(Vec::new()));
        let _guard = tracing::subscriber::set_default(CapturedLogs(Arc::clone(&logs)));
        let pool = env
            .state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let node = insert_test_node(&env.db, pool).await;
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let computer: ComputerId = created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses");
        assert!(
            env.state
                .computers
                .assign_node(computer, node)
                .await
                .expect("assigns node")
        );
        env.state
            .computers
            .set_state(computer, &ComputerState::Running)
            .await
            .expect("sets running");

        let (status, error) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("bad name", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!response_text(&error).contains(MARKER));

        let (status, created_secret) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("LEAK_CHECK", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created_secret}");
        assert!(!response_text(&created_secret).contains(MARKER));
        let secret_id: SecretId = created_secret["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");

        let (status, duplicate) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("LEAK_CHECK", MARKER, &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(!response_text(&duplicate).contains(MARKER));

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!response_text(&listed).contains(MARKER));

        let (status, patched) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{secret_id}"),
            Some(&env.owner_key),
            Some(&json!({"value": MARKER, "hosts": ["other.example.com"]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {patched}");
        assert!(!response_text(&patched).contains(MARKER));

        let tables = [
            "SELECT row_to_json(s)::text FROM secrets s",
            "SELECT row_to_json(a)::text FROM audit_events a",
            "SELECT row_to_json(c)::text FROM computers c",
            "SELECT row_to_json(s)::text FROM sessions s",
            "SELECT row_to_json(e)::text FROM session_events e",
        ];
        for query in tables {
            let rows: Vec<String> = sqlx::query_scalar(query)
                .fetch_all(env.db.pool())
                .await
                .expect("reads table rows");
            for row in rows {
                assert!(!row.contains(MARKER), "row leaked marker: {row}");
            }
        }
        let captured = logs.lock().expect("logs lock").join("\n");
        assert!(
            captured.contains("node is not connected"),
            "expected delivery log, got {captured:?}"
        );
        assert!(!captured.contains(MARKER), "logs leaked marker: {captured}");
    }

    type NodeClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

    struct NodeServer {
        url: String,
        task: JoinHandle<()>,
    }

    impl Drop for NodeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl NodeServer {
        async fn start(env: &RouteEnv) -> Self {
            let app = node_router(env.state.hub.clone());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds node listener");
            let addr = listener.local_addr().expect("node listener address");
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                url: format!("ws://{addr}/v1/node/connect"),
                task,
            }
        }
    }

    fn capacity() -> Capacity {
        Capacity {
            vcpus_total: 8,
            vcpus_free: 8,
            memory_mib_total: 16384,
            memory_mib_free: 16384,
            disk_gib_total: 100,
            disk_gib_free: 100,
        }
    }

    fn hello(auth: NodeAuth) -> NodeMessage {
        let mut capabilities = FakeBackend::default_capabilities();
        capabilities.isolation = IsolationLevel::MicroVm;
        NodeMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "test".to_owned(),
            auth,
            capabilities,
            capacity: capacity(),
            labels: BTreeMap::new(),
            computers: Vec::new(),
            goal_files: true,
        }
    }

    async fn send_node(client: &mut NodeClient, message: &NodeMessage) {
        let text = serde_json::to_string(message).expect("node message serializes");
        client
            .send(WsMessage::Text(text.into()))
            .await
            .expect("node message sends");
    }

    async fn recv_control_timeout(
        client: &mut NodeClient,
        timeout: Duration,
    ) -> Option<ControlMessage> {
        let result = tokio::time::timeout(timeout, async {
            loop {
                let message = client.next().await?.ok()?;
                match message {
                    WsMessage::Text(text) => {
                        return serde_json::from_str(text.as_str()).ok();
                    }
                    WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                    _ => return None,
                }
            }
        })
        .await;
        result.ok().flatten()
    }

    async fn recv_control(client: &mut NodeClient) -> ControlMessage {
        recv_control_timeout(client, Duration::from_secs(2))
            .await
            .expect("control message arrives")
    }

    async fn expect_no_control(client: &mut NodeClient) {
        assert!(
            recv_control_timeout(client, Duration::from_millis(200))
                .await
                .is_none(),
            "unexpected control message"
        );
    }

    async fn join_node(server: &NodeServer, token: &str) -> (NodeClient, NodeId, String) {
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url)
            .await
            .expect("websocket connects");
        send_node(
            &mut client,
            &hello(NodeAuth::JoinToken {
                token: token.to_owned(),
            }),
        )
        .await;
        match recv_control(&mut client).await {
            ControlMessage::Welcome {
                node_id,
                secret: Some(secret),
                ..
            } => (client, node_id, secret),
            other => panic!("expected welcome with secret, got {other:?}"),
        }
    }

    async fn reconnect_node(server: &NodeServer, node_id: NodeId, secret: &str) -> NodeClient {
        let (mut client, _) = tokio_tungstenite::connect_async(&server.url)
            .await
            .expect("websocket connects");
        send_node(
            &mut client,
            &hello(NodeAuth::Credential {
                node_id,
                secret: secret.to_owned(),
            }),
        )
        .await;
        match recv_control(&mut client).await {
            ControlMessage::Welcome {
                node_id: welcomed,
                secret: None,
                ..
            } => assert_eq!(welcomed, node_id),
            other => panic!("expected welcome without secret, got {other:?}"),
        }
        client
    }

    async fn join_token(env: &RouteEnv, pool: PoolId) -> String {
        env.state
            .pools
            .create_join_token(pool, time::Duration::minutes(5))
            .await
            .expect("creates join token")
    }

    async fn create_running_computer_on(
        env: &RouteEnv,
        node: NodeId,
        creator_key: &str,
    ) -> ComputerId {
        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(creator_key),
            Some(&json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let id: ComputerId = created["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses");
        assert!(
            env.state
                .computers
                .assign_node(id, node)
                .await
                .expect("assigns node")
        );
        env.state
            .computers
            .set_state(id, &ComputerState::Running)
            .await
            .expect("sets running");
        id
    }

    fn rules_by_name(rules: &[sf_proto::node::SecretRule]) -> BTreeMap<String, Value> {
        rules
            .iter()
            .map(|rule| {
                (
                    rule.name.clone(),
                    json!({
                        "hosts": rule.hosts,
                        "inject": rule.inject,
                        "value": rule.value,
                    }),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn secrets_are_delivered_on_create_change_delete_and_node_reconnect() {
        let Some(env) = test_env().await else { return };
        let server = NodeServer::start(&env).await;
        let pool = env
            .state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let token = join_token(&env, pool).await;
        let (mut node, node_id, secret) = join_node(&server, &token).await;
        wait_until(
            || async {
                env.state
                    .pools
                    .list()
                    .await
                    .expect("lists nodes")
                    .iter()
                    .any(|node| node.node_id == node_id && node.online)
            },
            WAIT_TIMEOUT,
        )
        .await;

        let service_account = ServiceAccountId::new();
        sqlx::query("INSERT INTO service_accounts (id, org_id, name) VALUES ($1, $2, $3)")
            .bind(service_account.as_uuid())
            .bind(env.org.as_uuid())
            .bind("bot")
            .execute(env.db.pool())
            .await
            .expect("inserts service account");

        let (status, user_shared) = create_secret(
            &env,
            &env.owner_key,
            "me",
            &bearer_body("SHARED", "MARKER-user-shared", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {user_shared}");
        let user_shared_id: SecretId = user_shared["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");
        let (status, org_shared) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("SHARED", "MARKER-org-shared", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {org_shared}");
        let (status, org_only) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("ORG_ONLY", "MARKER-org-only", &["org.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {org_only}");
        let org_only_id: SecretId = org_only["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");

        let (status, computer) = send_json(
            &env.state,
            "POST",
            "/v1/projects/web/computers",
            Some(&env.owner_key),
            Some(&json!({"resources": {"vcpus": 1, "memory_mib": 512, "disk_gib": 1}})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {computer}");
        let computer_id: ComputerId = computer["id"]
            .as_str()
            .expect("computer id")
            .parse()
            .expect("computer id parses");
        let registry: Arc<dyn NodeRegistry> = env.state.pools.clone();
        let scheduler = Scheduler::new(
            Computers::new(env.db.clone()),
            registry,
            env.state.hub.clone(),
        )
        .with_secret_delivery(Arc::clone(&env.state.secret_delivery));
        assert_eq!(scheduler.run_once().await.expect("scheduler runs"), 1);
        let command = recv_control(&mut node).await;
        let command_id = match command {
            ControlMessage::Command {
                command_id,
                command:
                    Command::CreateComputer {
                        computer_id: created,
                        ..
                    },
            } => {
                assert_eq!(created, computer_id);
                command_id
            }
            other => panic!("expected create command, got {other:?}"),
        };
        send_node(
            &mut node,
            &NodeMessage::CommandResult {
                command_id,
                result: CommandOutcome::Ok,
            },
        )
        .await;
        let delivered = recv_control(&mut node).await;
        let rules = match delivered {
            ControlMessage::SetComputerSecrets {
                computer_id: delivered_id,
                rules,
            } => {
                assert_eq!(delivered_id, computer_id);
                rules
            }
            other => panic!("expected secrets delivery, got {other:?}"),
        };
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 2);
        assert_eq!(map["SHARED"]["value"], "MARKER-user-shared");
        assert_eq!(map["ORG_ONLY"]["value"], "MARKER-org-only");
        assert_eq!(map["ORG_ONLY"]["hosts"], json!(["org.example.com"]));
        assert_eq!(
            map["ORG_ONLY"]["inject"],
            json!({"kind": "header", "header": "authorization", "prefix": "Bearer "})
        );

        send_node(
            &mut node,
            &NodeMessage::ComputerState(ComputerReport {
                computer_id,
                state: ComputerState::Running,
            }),
        )
        .await;
        wait_until(
            || async {
                env.state
                    .computers
                    .get(computer_id)
                    .await
                    .expect("gets computer")
                    .is_some_and(|row| row.state == ComputerState::Running)
            },
            WAIT_TIMEOUT,
        )
        .await;

        let (status, patched) = send_json(
            &env.state,
            "PATCH",
            &format!("/v1/secrets/{user_shared_id}"),
            Some(&env.owner_key),
            Some(&json!({"value": "MARKER-user-updated"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {patched}");
        let delivered = recv_control(&mut node).await;
        let rules = match delivered {
            ControlMessage::SetComputerSecrets {
                computer_id: delivered_id,
                rules,
            } => {
                assert_eq!(delivered_id, computer_id);
                rules
            }
            other => panic!("expected secrets delivery, got {other:?}"),
        };
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 2);
        assert_eq!(map["SHARED"]["value"], "MARKER-user-updated");
        assert_eq!(map["ORG_ONLY"]["value"], "MARKER-org-only");

        let (status, _) = create_secret(
            &env,
            &env.member_key,
            "me",
            &bearer_body("MEMBER_ONLY", "MARKER-member", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        expect_no_control(&mut node).await;

        let (status, _) = create_secret(
            &env,
            &env.other_org_key,
            "org",
            &bearer_body("OTHER_ORG", "MARKER-other-org", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        expect_no_control(&mut node).await;

        let (status, _) = create_secret(
            &env,
            &env.owner_key,
            &format!("service_account:{service_account}"),
            &bearer_body("SA_ONLY", "MARKER-sa", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        expect_no_control(&mut node).await;

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{org_only_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let delivered = recv_control(&mut node).await;
        let rules = match delivered {
            ControlMessage::SetComputerSecrets {
                computer_id: delivered_id,
                rules,
            } => {
                assert_eq!(delivered_id, computer_id);
                rules
            }
            other => panic!("expected secrets delivery, got {other:?}"),
        };
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 1);
        assert_eq!(map["SHARED"]["value"], "MARKER-user-updated");

        let delivered_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'secret.delivered' AND target = $1",
        )
        .bind(computer_id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts deliveries");
        assert_eq!(delivered_count, 3);

        drop(node);
        let mut node = reconnect_node(&server, node_id, &secret).await;
        let delivered = recv_control(&mut node).await;
        let rules = match delivered {
            ControlMessage::SetComputerSecrets {
                computer_id: delivered_id,
                rules,
            } => {
                assert_eq!(delivered_id, computer_id);
                rules
            }
            other => panic!("expected secrets delivery after reconnect, got {other:?}"),
        };
        let map = rules_by_name(&rules);
        assert_eq!(map.len(), 1);
        assert_eq!(map["SHARED"]["value"], "MARKER-user-updated");
        let delivered_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'secret.delivered' AND target = $1",
        )
        .bind(computer_id.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts deliveries");
        assert_eq!(delivered_count, 4);
    }

    #[tokio::test]
    async fn empty_secret_list_is_delivered_without_recording_delivery() {
        let Some(env) = test_env().await else { return };
        let server = NodeServer::start(&env).await;
        let pool = env
            .state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let token = join_token(&env, pool).await;
        let (mut node, node_id, _secret) = join_node(&server, &token).await;
        wait_until(
            || async {
                env.state
                    .pools
                    .list()
                    .await
                    .expect("lists nodes")
                    .iter()
                    .any(|node| node.node_id == node_id && node.online)
            },
            WAIT_TIMEOUT,
        )
        .await;
        let computer = create_running_computer_on(&env, node_id, &env.owner_key).await;

        let (status, created) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("ONLY_KEY", "MARKER-only", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let secret_id: SecretId = created["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");
        let mut non_empty_deliveries: i64 = 0;
        loop {
            match recv_control(&mut node).await {
                ControlMessage::SetComputerSecrets {
                    computer_id: delivered_id,
                    rules,
                } => {
                    assert_eq!(delivered_id, computer);
                    if !rules.is_empty() {
                        assert_eq!(rules.len(), 1);
                        non_empty_deliveries += 1;
                        break;
                    }
                }
                other => panic!("expected secrets delivery, got {other:?}"),
            }
        }

        let response = request(
            &env.state,
            "DELETE",
            &format!("/v1/secrets/{secret_id}"),
            Some(&env.owner_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        loop {
            match recv_control(&mut node).await {
                ControlMessage::SetComputerSecrets {
                    computer_id: delivered_id,
                    rules,
                } => {
                    assert_eq!(delivered_id, computer);
                    if rules.is_empty() {
                        break;
                    }
                    non_empty_deliveries += 1;
                }
                other => panic!("expected empty secrets delivery, got {other:?}"),
            }
        }
        let db = env.db.clone();
        wait_until(
            || {
                let db = db.clone();
                async move {
                    let recorded: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM audit_events
                         WHERE action = 'secret.delivered' AND target = $1",
                    )
                    .bind(computer.to_string())
                    .fetch_one(db.pool())
                    .await
                    .expect("counts deliveries");
                    recorded == non_empty_deliveries
                }
            },
            WAIT_TIMEOUT,
        )
        .await;
        let recorded: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'secret.delivered' AND target = $1",
        )
        .bind(computer.to_string())
        .fetch_one(env.db.pool())
        .await
        .expect("counts deliveries");
        assert_eq!(recorded, non_empty_deliveries);
    }

    #[tokio::test]
    async fn secret_use_from_wrong_node_is_ignored_and_hosting_node_records_it() {
        let Some(env) = test_env().await else { return };
        let server = NodeServer::start(&env).await;
        let pool = env
            .state
            .pools
            .create_pool(None, "default")
            .await
            .expect("creates pool");
        let token_a = join_token(&env, pool).await;
        let token_b = join_token(&env, pool).await;
        let (mut node_a, node_a_id, _secret_a) = join_node(&server, &token_a).await;
        let (mut node_b, _node_b_id, _secret_b) = join_node(&server, &token_b).await;

        let (status, secret) = create_secret(
            &env,
            &env.owner_key,
            "org",
            &bearer_body("USED_KEY", "MARKER-used", &["api.example.com"]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {secret}");
        let secret_id: SecretId = secret["id"]
            .as_str()
            .expect("secret id")
            .parse()
            .expect("secret id parses");
        let computer = create_running_computer_on(&env, node_a_id, &env.owner_key).await;
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Secret use")
            .await;
        assert!(
            env.state
                .sessions
                .attach_computer(session.id, computer)
                .await
                .expect("attaches session")
        );

        let uses = vec![SecretUse {
            name: "USED_KEY".to_owned(),
            host: "api.example.com".to_owned(),
            count: 3,
        }];
        send_node(
            &mut node_b,
            &NodeMessage::SecretsUsed {
                computer_id: computer,
                uses: uses.clone(),
            },
        )
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'secret.used'")
                .fetch_one(env.db.pool())
                .await
                .expect("counts uses");
        assert_eq!(count, 0);
        let stored = env
            .state
            .secrets
            .get(env.org, secret_id)
            .await
            .expect("gets secret")
            .expect("secret exists");
        assert_eq!(stored.last_used_at, None);

        send_node(
            &mut node_a,
            &NodeMessage::SecretsUsed {
                computer_id: computer,
                uses,
            },
        )
        .await;
        wait_until(
            || async {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM audit_events WHERE action = 'secret.used'",
                )
                .fetch_one(env.db.pool())
                .await
                .expect("counts uses");
                count == 1
            },
            WAIT_TIMEOUT,
        )
        .await;
        let stored = env
            .state
            .secrets
            .get(env.org, secret_id)
            .await
            .expect("gets secret")
            .expect("secret exists");
        assert!(stored.last_used_at.is_some());
        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/secrets?owner=org",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed["secrets"][0]["last_used_at"].is_string());

        let detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'secret.used' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(env.db.pool())
        .await
        .expect("reads use audit detail");
        assert_eq!(
            detail,
            json!({
                "computer_id": computer.to_string(),
                "session_id": session.id.to_string(),
                "name": "USED_KEY",
                "host": "api.example.com",
                "count": 3,
            })
        );
    }
}
