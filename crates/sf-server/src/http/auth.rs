//! Bearer-token authentication and authorization checks.

use async_trait::async_trait;
use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, header, request::Parts},
};
use sf_core::{
    authz::{AuthContext, Permission},
    ids::ProjectId,
};

use super::{AppState, error::ApiError};

/// Resolves bearer tokens to authentication contexts.
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    /// Returns the context for `bearer_token`, or `None` when it is not valid.
    async fn authenticate(&self, bearer_token: &str) -> Result<Option<AuthContext>, ApiError>;
}

/// An extractor that authenticates the request's bearer token.
pub struct Auth(pub AuthContext);

impl FromRequestParts<AppState> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = bearer_token(&parts.headers)?;
        let context = state
            .authenticator
            .authenticate(token)
            .await?
            .ok_or(ApiError::Unauthorized)?;
        Ok(Self(context))
    }
}

/// Extracts the bearer token from an authorization header.
pub(crate) fn bearer_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Unauthorized)?;
    let mut pieces = header.split_whitespace();
    let scheme = pieces.next().ok_or(ApiError::Unauthorized)?;
    let token = pieces.next().ok_or(ApiError::Unauthorized)?;
    if !scheme.eq_ignore_ascii_case("bearer") || pieces.next().is_some() {
        return Err(ApiError::Unauthorized);
    }
    Ok(token)
}

impl Auth {
    /// Checks that the principal may perform `permission`.
    pub fn require(
        &self,
        permission: Permission,
        project: Option<ProjectId>,
    ) -> Result<(), ApiError> {
        if self.0.can(permission, project) {
            Ok(())
        } else {
            Err(ApiError::Forbidden)
        }
    }
}
