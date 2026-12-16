//! Postgres-backed bearer-token authentication.

use async_trait::async_trait;
use sf_db::{ApiKeys, AuditCredential, Db, LoginTokens};

use crate::http::{
    auth::{Authenticated, Authenticator},
    error::ApiError,
};

const LOGIN_TOKEN_PREFIX: &str = "sfl_";

/// An [`Authenticator`] that resolves API keys and login tokens from Postgres.
pub struct PgAuthenticator {
    keys: ApiKeys,
    login_tokens: LoginTokens,
}

impl PgAuthenticator {
    /// Creates an authenticator backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            keys: ApiKeys::new(db.clone()),
            login_tokens: LoginTokens::new(db),
        }
    }
}

#[async_trait]
impl Authenticator for PgAuthenticator {
    async fn authenticate(&self, bearer_token: &str) -> Result<Option<Authenticated>, ApiError> {
        if bearer_token.starts_with(LOGIN_TOKEN_PREFIX) {
            Ok(self
                .login_tokens
                .resolve(bearer_token)
                .await
                .map_err(ApiError::from)?
                .map(|context| Authenticated {
                    context,
                    credential: Some(AuditCredential::LoginToken),
                }))
        } else {
            Ok(self
                .keys
                .resolve_with_id(bearer_token)
                .await
                .map_err(ApiError::from)?
                .map(|(context, key_id)| Authenticated {
                    context,
                    credential: Some(AuditCredential::ApiKey { id: key_id }),
                }))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::authz::Principal;
    use sf_db::{Tenancy, test_db};
    use tower::ServiceExt;

    use super::*;
    use crate::http::{AppState, router};

    async fn get_whoami(state: AppState, authorization: &str) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("GET")
            .uri("/v1/whoami")
            .header(header::AUTHORIZATION, authorization)
            .body(Body::empty())
            .expect("request builds");
        let response = router(state)
            .oneshot(request)
            .await
            .expect("request succeeds");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).expect("body is json");
        (status, body)
    }

    #[tokio::test]
    async fn whoami_accepts_valid_key_and_rejects_revoked_and_malformed_keys() {
        let Some(db) = test_db().await else { return };
        let tenancy = Tenancy::new(db.clone());
        let keys = ApiKeys::new(db.clone());
        let bootstrap = tenancy
            .bootstrap("admin@example.com", "acme", "web")
            .await
            .expect("bootstraps");
        let (key_id, key) = keys
            .create(
                bootstrap.org.id,
                Principal::User(bootstrap.user.id),
                "ci",
                None,
                None,
            )
            .await
            .expect("creates key");
        let state =
            crate::http::test_support::state_with(db.clone(), Arc::new(PgAuthenticator::new(db)));

        let (status, body) = get_whoami(state.clone(), &format!("Bearer {key}")).await;
        assert_eq!(status, StatusCode::OK);
        let principal =
            serde_json::to_value(Principal::User(bootstrap.user.id)).expect("principal serializes");
        assert_eq!(body["principal"], principal);

        keys.revoke(key_id).await.expect("revokes key");
        let (status, body) = get_whoami(state.clone(), &format!("Bearer {key}")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );

        let (status, _) = get_whoami(state, "Bearer not-a-key").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
