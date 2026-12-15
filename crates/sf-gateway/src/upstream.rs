//! Upstream provider descriptions and the backend trait used by the proxy.

use std::fmt;

use async_trait::async_trait;
use sf_core::{ids::SessionId, policy::Policy, session::TokenUsage};

use crate::pricing::ModelPrice;

/// The wire API an upstream provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions API.
    OpenAi,
    /// Any endpoint compatible with the OpenAI Chat Completions API.
    OpenAiCompatible,
}

/// A resolved provider, credential, model and price for one request.
#[derive(Clone)]
pub struct Upstream {
    /// Wire API the provider speaks.
    pub kind: ProviderKind,
    /// Base URL of the provider, without a trailing API path.
    pub base_url: String,
    /// Provider credential. Never logged or returned to the caller.
    pub api_key: String,
    /// Provider's own model name.
    pub model: String,
    /// Price used to meter the call.
    pub price: ModelPrice,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("price", &self.price)
            .finish()
    }
}

/// The session's frozen policy and identity.
#[derive(Debug, Clone)]
pub struct SessionGrant {
    /// Session the grant is for.
    pub session_id: SessionId,
    /// Policy frozen on the session at start.
    pub policy: Policy,
}

/// An opaque failure reported by a [`GatewayBackend`].
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct GatewayError(#[from] Box<dyn std::error::Error + Send + Sync>);

impl GatewayError {
    /// Wraps a backend error.
    pub fn new(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(error.into())
    }
}

/// Storage and policy lookups the proxy depends on.
#[async_trait]
pub trait GatewayBackend: Send + Sync + 'static {
    /// Returns the grant for `session`, or `None` when it is unknown or ended.
    async fn grant(&self, session: SessionId) -> Result<Option<SessionGrant>, GatewayError>;

    /// Resolves `model` (as `provider/model`) for `session`, or `None` when it is unknown.
    async fn resolve(
        &self,
        session: SessionId,
        model: &str,
    ) -> Result<Option<Upstream>, GatewayError>;

    /// Returns whether `session` still has budget left.
    async fn check_budget(&self, session: SessionId) -> Result<bool, GatewayError>;

    /// Records token usage for one model call.
    async fn record(
        &self,
        session: SessionId,
        model: &str,
        usage: TokenUsage,
    ) -> Result<(), GatewayError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_debug_redacts_the_api_key() {
        let upstream = Upstream {
            kind: ProviderKind::Anthropic,
            base_url: "https://api.example".to_owned(),
            api_key: "sk-secret-value".to_owned(),
            model: "claude-sonnet".to_owned(),
            price: ModelPrice::default(),
        };
        let debug = format!("{upstream:?}");
        assert!(debug.contains("\"<redacted>\""));
        assert!(!debug.contains("sk-secret-value"));
    }
}
