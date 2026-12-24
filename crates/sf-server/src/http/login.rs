//! Email and password sign-in HTTP handlers.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use sf_core::{authz::Principal, ids::OrgId};
use sf_db::{AuditAction, AuditActor, AuditContext, AuditCredential, LoginOutcome};
use time::OffsetDateTime;

use super::{
    AppState,
    auth::{Auth, RequestMeta, bearer_token},
    error::ApiError,
};

const LOGIN_TOKEN_TTL: time::Duration = time::Duration::days(30);
const MAX_FAILED_ATTEMPTS: usize = 10;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(15 * 60);

#[derive(Deserialize)]
pub(super) struct LoginRequest {
    email: String,
    password: String,
    org: Option<String>,
}

#[derive(Serialize)]
pub(super) struct LoginResponse {
    token: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    org: OrgResponse,
}

#[derive(Serialize)]
pub(super) struct OrgResponse {
    id: OrgId,
    slug: String,
    name: String,
}

/// In-memory sliding-window limiter for failed sign-in attempts per email.
#[derive(Clone, Default)]
pub(crate) struct LoginLimiter {
    failures: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
}

impl LoginLimiter {
    /// Returns whether `email` has reached the failed-attempt limit.
    pub(crate) fn is_locked(&self, email: &str) -> bool {
        let mut guard = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(attempts) = guard.get_mut(email) else {
            return false;
        };
        prune(attempts);
        if attempts.is_empty() {
            guard.remove(email);
            return false;
        }
        attempts.len() >= MAX_FAILED_ATTEMPTS
    }

    /// Records one failed attempt for `email`.
    pub(crate) fn record_failure(&self, email: &str) {
        let mut guard = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let attempts = guard.entry(email.to_owned()).or_default();
        prune(attempts);
        attempts.push_back(Instant::now());
    }
}

fn prune(attempts: &mut VecDeque<Instant>) {
    while attempts
        .front()
        .is_some_and(|attempt| attempt.elapsed() >= ATTEMPT_WINDOW)
    {
        attempts.pop_front();
    }
}

/// Signs a user in with email and password and returns a login token.
pub(super) async fn login(
    State(state): State<AppState>,
    meta: RequestMeta,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Json<LoginResponse>, ApiError> {
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    let email_key = state.login_tokens.normalize_email(&request.email).await?;
    let context = meta.audit_context();
    if state.login_limiter.is_locked(&email_key) {
        record_login_failed(
            &state,
            None,
            None,
            &email_key,
            &context,
            "too_many_attempts",
        )
        .await?;
        return Err(ApiError::TooManyAttempts);
    }
    match state
        .login_tokens
        .login_audited(
            &request.email,
            &request.password,
            request.org.as_deref(),
            LOGIN_TOKEN_TTL,
            &context,
        )
        .await?
    {
        LoginOutcome::Success(session) => Ok(Json(LoginResponse {
            token: session.token,
            expires_at: session.expires_at,
            org: OrgResponse {
                id: session.org.id,
                slug: session.org.slug,
                name: session.org.name,
            },
        })),
        LoginOutcome::InvalidCredentials { user_id, org_id } => {
            state.login_limiter.record_failure(&email_key);
            record_login_failed(
                &state,
                org_id,
                user_id,
                &email_key,
                &context,
                "invalid_credentials",
            )
            .await?;
            Err(ApiError::InvalidCredentials)
        }
        LoginOutcome::OrgRequired { user_id } => {
            record_login_failed(
                &state,
                None,
                Some(user_id),
                &email_key,
                &context,
                "org_required",
            )
            .await?;
            Err(ApiError::OrgRequired)
        }
    }
}

async fn record_login_failed(
    state: &AppState,
    org: Option<OrgId>,
    user_id: Option<sf_core::ids::UserId>,
    email: &str,
    context: &AuditContext,
    reason: &str,
) -> Result<(), ApiError> {
    let actor = user_id.map_or(AuditActor::System, AuditActor::User);
    let target = user_id.map_or_else(|| email.to_owned(), |id| id.to_string());
    crate::audit::record_now(
        &state.audit,
        org,
        actor,
        AuditAction::AuthLoginFailed,
        &target,
        serde_json::json!({"outcome": "failed", "reason": reason}),
        context,
    )
    .await?;
    Ok(())
}

/// Revokes the login token presented in the authorization header.
pub(super) async fn logout(
    State(state): State<AppState>,
    auth: Auth,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let token = bearer_token(&headers)?;
    let (target, actor) = match auth.0.principal {
        Principal::User(id) => (id.to_string(), AuditActor::User(id)),
        Principal::ServiceAccount(id) => (id.to_string(), AuditActor::ServiceAccount(id)),
    };
    let mut context = auth.audit_context(None, None);
    if context.credential.is_none() {
        context.credential = Some(AuditCredential::LoginToken);
    }
    if token.starts_with("sfl_") {
        state
            .login_tokens
            .revoke_audited(token, actor, &context)
            .await?;
    } else {
        crate::audit::record_now(
            &state.audit,
            auth.0.org,
            actor,
            AuditAction::AuthLogout,
            &target,
            serde_json::json!({}),
            &context,
        )
        .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::authz::{BuiltinRole, Principal};
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    use crate::http::test_support::{RouteEnv, send_json, test_env};

    const PASSWORD: &str = "correct-horse-battery";
    /// Argon2id PHC string for `PASSWORD` with low test cost (m=8, t=1, p=1).
    const LOW_COST_HASH: &str = "$argon2id$v=19$m=8,t=1,p=1$36ItautKwq+f1EWbZYUyVg$9Q59iKd0eL/ClJ6qRO7jz2vHnNC3oS5pUquI5AyRU5Q";

    async fn set_test_password(env: &RouteEnv, email: &str) {
        sqlx::query("UPDATE users SET password_hash = $1 WHERE lower(email) = lower($2)")
            .bind(LOW_COST_HASH)
            .bind(email)
            .execute(env.db.pool())
            .await
            .expect("sets test password");
    }

    fn sorted_permissions(role: BuiltinRole) -> Vec<&'static str> {
        let mut permissions: Vec<&'static str> = role
            .permissions()
            .into_iter()
            .map(|permission| permission.as_str())
            .collect();
        permissions.sort_unstable();
        permissions
    }

    async fn login(env: &RouteEnv, body: Value) -> (StatusCode, Value) {
        send_json(&env.state, "POST", "/v1/auth/login", None, Some(&body)).await
    }

    #[tokio::test]
    async fn successful_login_token_authenticates_whoami() {
        let Some(env) = test_env().await else { return };
        env.state
            .tenancy
            .set_password("owner@example.com", PASSWORD)
            .await
            .expect("sets password");

        let (status, body) = login(
            &env,
            json!({"email": "Owner@Example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = body["token"]
            .as_str()
            .expect("token is a string")
            .to_owned();
        assert!(token.starts_with("sfl_"));
        assert_eq!(token.len(), 4 + 64);
        assert_eq!(
            body["org"],
            json!({
                "id": env.org.to_string(),
                "slug": "acme",
                "name": "Acme",
            })
        );
        let expires_at = body["expires_at"].as_str().expect("expires_at is a string");
        let expires_at =
            OffsetDateTime::parse(expires_at, &Rfc3339).expect("expires_at is rfc3339");
        let now = OffsetDateTime::now_utc();
        assert!(expires_at > now + time::Duration::days(29));
        assert!(expires_at <= now + time::Duration::days(31));

        let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            whoami,
            json!({
                "principal": {"kind": "user", "id": env.owner_user.to_string()},
                "org": env.org.to_string(),
                "org_name": "Acme",
                "user": {"email": "owner@example.com", "name": "Owner"},
                "instance_admin": false,
                "permissions": sorted_permissions(BuiltinRole::Owner),
            })
        );
    }

    #[tokio::test]
    async fn failed_logins_all_return_the_same_invalid_credentials_body() {
        let Some(env) = test_env().await else { return };
        set_test_password(&env, "owner@example.com").await;
        let expected = json!({
            "error": {
                "code": "invalid_credentials",
                "message": "invalid credentials",
            }
        });
        let cases = [
            json!({"email": "nobody@example.com", "password": PASSWORD}),
            json!({"email": "owner@example.com", "password": "wrong-password"}),
            json!({"email": "member@example.com", "password": PASSWORD}),
            json!({
                "email": "owner@example.com",
                "password": PASSWORD,
                "org": "globex",
            }),
        ];
        for body in cases {
            let (status, response) = login(&env, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "body was {body}");
            assert_eq!(response, expected, "body was {body}");
        }
    }

    #[tokio::test]
    async fn ten_failed_attempts_lock_out_only_that_email() {
        let Some(env) = test_env().await else { return };
        set_test_password(&env, "owner@example.com").await;
        set_test_password(&env, "member@example.com").await;

        for attempt in 0..10 {
            let email = if attempt % 2 == 0 {
                "OWNER@example.com"
            } else {
                "owner@example.com"
            };
            let (status, body) =
                login(&env, json!({"email": email, "password": "wrong-password"})).await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "attempt {attempt} was {body}"
            );
        }
        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body,
            json!({
                "error": {
                    "code": "too_many_attempts",
                    "message": "too many attempts",
                }
            })
        );

        let (status, body) = login(
            &env,
            json!({"email": "member@example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body was {body}");
    }

    #[tokio::test]
    async fn unicode_email_variant_cannot_bypass_lockout() {
        let Some(env) = test_env().await else { return };
        set_test_password(&env, "viewer@example.com").await;
        let database_folds_variant: bool = sqlx::query_scalar("SELECT lower('vİewer') = 'viewer'")
            .fetch_one(env.db.pool())
            .await
            .expect("reads database case folding");

        for attempt in 0..10 {
            let (status, body) = login(
                &env,
                json!({"email": "vİewer@example.com", "password": "wrong-password"}),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "attempt {attempt} was {body}"
            );
        }
        let (status, body) = login(
            &env,
            json!({"email": "viewer@example.com", "password": PASSWORD}),
        )
        .await;
        if !database_folds_variant {
            assert_eq!(status, StatusCode::OK, "body was {body}");
            return;
        }
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body was {body}");
        assert_eq!(
            body,
            json!({
                "error": {
                    "code": "too_many_attempts",
                    "message": "too many attempts",
                }
            })
        );
    }

    #[tokio::test]
    async fn logout_revokes_the_login_token_but_not_api_keys() {
        let Some(env) = test_env().await else { return };
        set_test_password(&env, "owner@example.com").await;
        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = body["token"].as_str().expect("token").to_owned();

        let (status, _) =
            send_json(&env.state, "POST", "/v1/auth/logout", Some(&token), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body) = send_json(&env.state, "GET", "/v1/whoami", Some(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );

        let (status, _) =
            send_json(&env.state, "GET", "/v1/whoami", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn expired_login_token_is_unauthorized() {
        let Some(env) = test_env().await else { return };
        set_test_password(&env, "owner@example.com").await;
        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = body["token"].as_str().expect("token").to_owned();

        sqlx::query(
            "UPDATE login_tokens
             SET expires_at = now() - interval '1 hour'
             WHERE user_id = $1",
        )
        .bind(env.owner_user.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("expires token");

        let (status, body) = send_json(&env.state, "GET", "/v1/whoami", Some(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            json!({"error": {"code": "unauthorized", "message": "unauthorized"}})
        );
    }

    #[tokio::test]
    async fn user_in_two_orgs_must_pass_org() {
        let Some(env) = test_env().await else { return };
        env.state
            .tenancy
            .bind_role(
                env.other_org,
                None,
                Principal::User(env.owner_user),
                BuiltinRole::Member,
            )
            .await
            .expect("binds second org");
        set_test_password(&env, "owner@example.com").await;

        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({
                "error": {
                    "code": "org_required",
                    "message": "pass org to choose an org",
                }
            })
        );

        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD, "org": "globex"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["org"],
            json!({
                "id": env.other_org.to_string(),
                "slug": "globex",
                "name": "Globex",
            })
        );
        let token = body["token"].as_str().expect("token").to_owned();
        let (status, whoami) = send_json(&env.state, "GET", "/v1/whoami", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            whoami,
            json!({
                "principal": {"kind": "user", "id": env.owner_user.to_string()},
                "org": env.other_org.to_string(),
                "org_name": "Globex",
                "user": {"email": "owner@example.com", "name": "Owner"},
                "instance_admin": false,
                "permissions": sorted_permissions(BuiltinRole::Member),
            })
        );

        let (status, body) = login(
            &env,
            json!({"email": "owner@example.com", "password": PASSWORD, "org": "acme"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["org"]["id"], env.org.to_string());
    }
}
