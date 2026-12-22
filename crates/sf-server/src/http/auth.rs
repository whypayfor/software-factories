//! Bearer-token authentication and authorization checks.

use std::{collections::BTreeSet, net::SocketAddr};

use async_trait::async_trait;
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, header, request::Parts},
};
use sf_core::{
    authz::{AuthContext, Permission},
    ids::ProjectId,
};
use sf_db::{ApiKeys, AuditAction, AuditActor, AuditContext, AuditCredential};

use super::{AppState, error::ApiError};

/// The result of resolving a bearer token.
#[derive(Debug, Clone)]
pub struct Authenticated {
    /// The authenticated request context.
    pub context: AuthContext,
    /// The credential kind and API key id, when one was used.
    pub credential: Option<AuditCredential>,
}

/// Resolves bearer tokens to authentication contexts.
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    /// Returns the context for `bearer_token`, or `None` when it is not valid.
    async fn authenticate(&self, bearer_token: &str) -> Result<Option<Authenticated>, ApiError>;
}

/// Client IP and user agent from an HTTP request.
#[derive(Debug, Clone, Default)]
pub struct RequestMeta {
    /// Client IP address, when available.
    pub ip: Option<String>,
    /// Client user agent, when present.
    pub user_agent: Option<String>,
}

impl RequestMeta {
    /// Extracts metadata from request parts.
    #[must_use]
    pub fn from_parts(parts: &Parts) -> Self {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|connect| connect.0.ip().to_string());
        let user_agent = parts
            .headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Self { ip, user_agent }
    }

    /// Converts this metadata into an audit context with no credential.
    #[must_use]
    pub fn audit_context(&self) -> AuditContext {
        AuditContext {
            credential: None,
            client_ip: self.ip.clone(),
            user_agent: self.user_agent.clone(),
            session_id: None,
            computer_id: None,
        }
    }
}

impl FromRequestParts<AppState> for RequestMeta {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::from_parts(parts))
    }
}

/// An extractor that authenticates the request's bearer token.
pub struct Auth(pub AuthContext, pub AuditContext);

impl FromRequestParts<AppState> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = bearer_token(&parts.headers)?;
        let authenticated = state
            .authenticator
            .authenticate(token)
            .await?
            .ok_or(ApiError::Unauthorized)?;
        let meta = RequestMeta::from_parts(parts);
        let context = AuditContext {
            credential: authenticated.credential,
            client_ip: meta.ip,
            user_agent: meta.user_agent,
            session_id: None,
            computer_id: None,
        };
        Ok(Self(authenticated.context, context))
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

    /// Returns the calling API key's scope restriction, or `None` when unrestricted.
    pub async fn key_scope_restriction(
        &self,
        state: &AppState,
    ) -> Result<Option<BTreeSet<Permission>>, ApiError> {
        let Some(AuditCredential::ApiKey { id }) = self.1.credential else {
            return Ok(None);
        };
        let org = self.0.org.ok_or(ApiError::NotFound)?;
        let record = ApiKeys::new(state.db.clone())
            .get_in_org(org, id)
            .await?
            .ok_or(ApiError::Unauthorized)?;
        Ok(record.scopes.map(|scopes| {
            scopes
                .iter()
                .filter_map(|scope| scope.parse::<Permission>().ok())
                .collect()
        }))
    }

    /// Checks an org-scoped permission and records a denial with `action`.
    pub async fn require_audited(
        &self,
        state: &AppState,
        permission: Permission,
        action: AuditAction,
        target: &str,
    ) -> Result<(), ApiError> {
        if self.0.can(permission, None) {
            return Ok(());
        }
        crate::audit::record_denied(
            &state.audit,
            self.0.org,
            AuditActor::from_principal(self.0.principal),
            action,
            target,
            &self.audit_context(None, None),
            permission.as_str(),
        )
        .await?;
        Err(ApiError::Forbidden)
    }

    /// Returns the audit context with session and computer links added.
    #[must_use]
    pub fn audit_context(
        &self,
        session_id: Option<sf_core::ids::SessionId>,
        computer_id: Option<sf_core::ids::ComputerId>,
    ) -> AuditContext {
        let mut context = self.1.clone();
        context.session_id = session_id;
        context.computer_id = computer_id;
        context
    }
}
