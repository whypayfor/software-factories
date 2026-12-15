//! HTTP API state, router and extractors.

pub mod auth;
pub mod error;
mod routes;

use std::sync::Arc;

use axum::Router;

use self::auth::Authenticator;

/// Shared state available to HTTP handlers.
#[derive(Clone)]
pub struct AppState {
    /// Resolves bearer tokens to authentication contexts.
    pub authenticator: Arc<dyn Authenticator>,
}

/// Builds the HTTP API router.
pub fn router(state: AppState) -> Router {
    routes::router(state)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use async_trait::async_trait;
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
        response::IntoResponse,
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{AuthContext, Permission, Principal},
        ids::{OrgId, ProjectId, UserId},
        store::StoreError,
    };
    use tower::ServiceExt;

    use super::{
        AppState,
        auth::{Auth, Authenticator},
        error::ApiError,
        router,
    };

    const VALID_TOKEN: &str = "test-token";

    struct FixedAuthenticator {
        context: AuthContext,
    }

    #[async_trait]
    impl Authenticator for FixedAuthenticator {
        async fn authenticate(&self, bearer_token: &str) -> Result<Option<AuthContext>, ApiError> {
            if bearer_token == VALID_TOKEN {
                Ok(Some(self.context.clone()))
            } else {
                Ok(None)
            }
        }
    }

    fn context() -> AuthContext {
        AuthContext {
            principal: Principal::User(UserId::new()),
            org: Some(OrgId::new()),
            instance_admin: false,
            org_permissions: BTreeSet::from([
                Permission::SessionsCreate,
                Permission::MembersView,
                Permission::ApiKeysManageOwn,
            ]),
            project_permissions: Vec::new(),
        }
    }

    fn state(context: AuthContext) -> AppState {
        AppState {
            authenticator: std::sync::Arc::new(FixedAuthenticator { context }),
        }
    }

    async fn send(state: AppState, request: Request<Body>) -> (StatusCode, Value, String) {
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
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf-8");
        let value = serde_json::from_str(&text).expect("body is json");
        (status, value, text)
    }

    fn get(path: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(path)
            .body(Body::empty())
            .expect("request builds")
    }

    fn get_with_auth(path: &str, authorization: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(path)
            .header(header::AUTHORIZATION, authorization)
            .body(Body::empty())
            .expect("request builds")
    }

    #[tokio::test]
    async fn healthz_returns_ok_without_authentication() {
        let (status, body, _) = send(state(context()), get("/healthz")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"status": "ok"}));
    }

    #[tokio::test]
    async fn whoami_returns_full_context_for_valid_token() {
        let ctx = context();
        let (status, body, _) = send(
            state(ctx.clone()),
            get_with_auth("/v1/whoami", &format!("Bearer {VALID_TOKEN}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let principal = serde_json::to_value(ctx.principal).expect("principal serializes");
        assert_eq!(
            body,
            json!({
                "principal": principal,
                "org": ctx.org.map(|org| org.to_string()),
                "instance_admin": false,
                "permissions": ["api_keys.manage_own", "members.view", "sessions.create"],
            })
        );
    }

    #[tokio::test]
    async fn whoami_rejects_missing_authorization_header() {
        let (status, body, _) = send(state(context()), get("/v1/whoami")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn whoami_rejects_non_bearer_scheme() {
        let (status, body, _) = send(
            state(context()),
            get_with_auth("/v1/whoami", &format!("Basic {VALID_TOKEN}")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn whoami_rejects_unknown_token() {
        let (status, body, _) = send(
            state(context()),
            get_with_auth("/v1/whoami", "Bearer wrong-token"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn unknown_path_returns_not_found_error() {
        let (status, body, _) = send(state(context()), get("/v1/unknown")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"error": {"code": "not_found", "message": "not found"}})
        );
    }

    #[tokio::test]
    async fn require_returns_forbidden_for_missing_permission() {
        let auth = Auth(context());
        let error = auth
            .require(Permission::InstanceManage, Some(ProjectId::new()))
            .expect_err("permission is not granted");
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("body is json");
        assert_eq!(
            body,
            json!({"error": {"code": "forbidden", "message": "forbidden"}})
        );
    }

    #[tokio::test]
    async fn internal_error_does_not_leak_its_cause() {
        let error = ApiError::Internal(Box::new(std::io::Error::other("secret database password")));
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("body is utf-8");
        assert!(!text.contains("secret"));
        let body: Value = serde_json::from_str(&text).expect("body is json");
        assert_eq!(
            body,
            json!({"error": {"code": "internal", "message": "internal error"}})
        );
    }

    #[test]
    fn store_errors_map_to_api_errors() {
        assert!(matches!(
            ApiError::from(StoreError::NotFound),
            ApiError::NotFound
        ));
        assert!(matches!(
            ApiError::from(StoreError::Conflict("already exists".to_owned())),
            ApiError::Conflict(message) if message == "already exists"
        ));
        assert!(matches!(
            ApiError::from(StoreError::Backend(Box::new(std::io::Error::other(
                "connection refused"
            )))),
            ApiError::Internal(_)
        ));
    }
}
