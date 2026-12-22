//! Personal API key HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    ids::{ApiKeyId, OrgId, UserId},
};
use sf_db::{ApiKeyRecord, ApiKeys, AuditAction, AuditActor};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

/// Request body for creating a personal API key.
#[derive(Debug, Deserialize)]
pub(super) struct CreateOwnApiKeyRequest {
    name: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
}

/// A personal API key returned by the API, without its secret except on creation.
#[derive(Debug, Serialize)]
pub(super) struct OwnApiKeyResponse {
    id: ApiKeyId,
    name: String,
    prefix: String,
    scopes: Option<Vec<String>>,
    #[serde(with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_used_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl OwnApiKeyResponse {
    fn from_record(record: ApiKeyRecord, current: bool) -> Self {
        Self {
            id: record.id,
            name: record.name,
            prefix: record.prefix,
            scopes: record.scopes,
            expires_at: record.expires_at,
            last_used_at: record.last_used_at,
            created_at: record.created_at,
            current,
            key: None,
        }
    }
}

/// The personal API key list response.
#[derive(Debug, Serialize)]
pub(super) struct OwnApiKeysResponse {
    api_keys: Vec<OwnApiKeyResponse>,
}

fn own_scope(auth: &Auth) -> Result<(OrgId, UserId), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    match auth.0.principal {
        Principal::User(user) => Ok((org, user)),
        Principal::ServiceAccount(_) => Err(ApiError::Forbidden),
    }
}

/// Lists the caller's own active API keys without their secrets.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
) -> Result<Json<OwnApiKeysResponse>, ApiError> {
    auth.require(Permission::ApiKeysManageOwn, None)?;
    let (org, user) = own_scope(&auth)?;
    let current = auth.1.credential.and_then(|cred| cred.api_key_id());
    let api_keys = ApiKeys::new(state.db.clone())
        .list_for_user(org, user)
        .await?
        .into_iter()
        .map(|record| {
            let is_current = current == Some(record.id);
            OwnApiKeyResponse::from_record(record, is_current)
        })
        .collect();
    Ok(Json(OwnApiKeysResponse { api_keys }))
}

/// Creates a personal API key and returns the key once.
pub(super) async fn create(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<CreateOwnApiKeyRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<OwnApiKeyResponse>), ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ApiKeysManageOwn,
        AuditAction::ApiKeyCreated,
        &org.to_string(),
    )
    .await?;
    let Principal::User(user) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let name = request.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest(
            "key name must not be empty".to_owned(),
        ));
    }
    if name.len() > 200 {
        return Err(ApiError::BadRequest("key name is too long".to_owned()));
    }
    let scopes = auth
        .key_scope_restriction(&state)
        .await?
        .map(|scopes| scopes.into_iter().collect());
    let created = ApiKeys::new(state.db.clone())
        .create_user_key_audited(
            org,
            user,
            name,
            scopes,
            request.expires_at,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    let mut response = OwnApiKeyResponse::from_record(created.record, false);
    response.key = Some(created.key);
    Ok((StatusCode::CREATED, Json(response)))
}

/// Revokes one of the caller's own API keys.
pub(super) async fn revoke(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    auth.require_audited(
        &state,
        Permission::ApiKeysManageOwn,
        AuditAction::ApiKeyRevoked,
        &raw_id,
    )
    .await?;
    let Principal::User(user) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let id = raw_id
        .parse::<ApiKeyId>()
        .map_err(|_| ApiError::BadRequest("invalid api key id".to_owned()))?;
    ApiKeys::new(state.db.clone())
        .revoke_owned_audited(
            org,
            user,
            id,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::authz::{Permission, Principal};
    use sf_db::ApiKeys;

    use crate::http::test_support::{send_json, test_env};

    #[tokio::test]
    async fn own_api_key_routes_list_create_revoke_and_isolate() {
        let Some(env) = test_env().await else { return };

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/api-keys",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {listed}");
        let member_keys = listed["api_keys"].as_array().expect("api_keys array");
        assert_eq!(member_keys.len(), 1);
        assert_eq!(member_keys[0]["name"], "member");
        assert_eq!(member_keys[0]["current"], true);
        assert!(member_keys[0].get("key").is_none());
        let member_key_id = member_keys[0]["id"]
            .as_str()
            .expect("member key id")
            .to_owned();

        let (status, owner_listed) = send_json(
            &env.state,
            "GET",
            "/v1/api-keys",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let owner_keys = owner_listed["api_keys"]
            .as_array()
            .expect("owner api_keys array");
        assert_eq!(owner_keys.len(), 1);
        assert_eq!(owner_keys[0]["name"], "owner");
        assert_ne!(owner_keys[0]["id"], member_key_id.as_str());

        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/api-keys",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/api-keys",
            Some(&env.member_key),
            Some(&json!({
                "name": "ci-deploy",
                "expires_at": "2030-01-01T00:00:00Z",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        let created_id = created["id"].as_str().expect("created key id").to_owned();
        let created_key = created["key"]
            .as_str()
            .expect("created key secret")
            .to_owned();
        assert!(created_key.starts_with("sf_"));
        assert_eq!(created["name"], "ci-deploy");
        assert_eq!(created["current"], false);
        assert!(created["expires_at"].is_string());
        assert!(created["last_used_at"].is_null());
        assert_eq!(created.to_string().matches(&created_key).count(), 1);

        let (status, whoami) =
            send_json(&env.state, "GET", "/v1/whoami", Some(&created_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {whoami}");
        assert_eq!(whoami["org"], env.org.to_string());

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/api-keys",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed_keys = listed["api_keys"].as_array().expect("api_keys array");
        assert_eq!(listed_keys.len(), 2);
        assert!(!listed.to_string().contains(&created_key));
        for key in listed_keys {
            assert!(key.get("key").is_none());
            let expected_current = key["id"] == member_key_id.as_str();
            assert_eq!(key["current"], expected_current);
        }
        let created_row = listed_keys
            .iter()
            .find(|key| key["id"] == created_id.as_str())
            .expect("created key is listed");
        assert!(created_row["last_used_at"].is_string());

        let (_, owner_listed) = send_json(
            &env.state,
            "GET",
            "/v1/api-keys",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert!(
            owner_listed["api_keys"]
                .as_array()
                .expect("owner api_keys array")
                .iter()
                .all(|key| key["id"] != created_id.as_str())
        );
        assert!(!owner_listed.to_string().contains(&created_key));

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/api-keys/{created_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) =
            send_json(&env.state, "GET", "/v1/whoami", Some(&created_key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/api-keys/{created_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let created_audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'api_key.created' AND target = $1",
        )
        .bind(&created_id)
        .fetch_one(env.db.pool())
        .await
        .expect("counts created audit rows");
        assert_eq!(created_audit, 1);
        let revoked_audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'api_key.revoked' AND target = $1",
        )
        .bind(&created_id)
        .fetch_one(env.db.pool())
        .await
        .expect("counts revoked audit rows");
        assert_eq!(revoked_audit, 1);
        let created_detail: Value = sqlx::query_scalar(
            "SELECT detail FROM audit_events WHERE action = 'api_key.created' AND target = $1",
        )
        .bind(&created_id)
        .fetch_one(env.db.pool())
        .await
        .expect("reads created audit detail");
        assert_eq!(created_detail["name"], "ci-deploy");
        assert_eq!(created_detail["owner_kind"], "user");
        assert_eq!(created_detail["owner_id"], env.member_user.to_string());

        let (status, owner_created) = send_json(
            &env.state,
            "POST",
            "/v1/api-keys",
            Some(&env.owner_key),
            Some(&json!({"name": "owner-new"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {owner_created}");
        let owner_new_id = owner_created["id"]
            .as_str()
            .expect("owner new key id")
            .to_owned();
        let owner_new_key = owner_created["key"]
            .as_str()
            .expect("owner new key secret")
            .to_owned();
        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/api-keys/{owner_new_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) =
            send_json(&env.state, "GET", "/v1/whoami", Some(&owner_new_key), None).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send_json(
            &env.state,
            "DELETE",
            &format!("/v1/api-keys/{member_key_id}"),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) =
            send_json(&env.state, "GET", "/v1/whoami", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn personal_key_creation_inherits_caller_key_scopes() {
        let Some(env) = test_env().await else { return };
        let (_, scoped) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(env.member_user),
                "narrow",
                Some(vec![Permission::ApiKeysManageOwn]),
                None,
            )
            .await
            .expect("creates scoped key");

        let (status, created) = send_json(
            &env.state,
            "POST",
            "/v1/api-keys",
            Some(&scoped),
            Some(&json!({"name": "narrow-child"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "response was {created}");
        assert_eq!(created["scopes"], json!(["api_keys.manage_own"]));
        let child = created["key"].as_str().expect("child key").to_owned();

        let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&child), None).await;
        assert_eq!(status, StatusCode::OK, "response was {whoami}");
        assert_eq!(whoami["permissions"], json!(["api_keys.manage_own"]));
    }
}
