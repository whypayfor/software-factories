//! Goal board tools over MCP, shared start path and wake-up delivery.

mod mcp;
pub(crate) mod start;
#[cfg(test)]
mod tests;
mod tools;
mod wakeups;

use std::sync::Arc;

use axum::{Router, routing::post};
use sf_gateway::token::TokenSigner;

pub(crate) use start::{GoalRunIdentity, GoalStartRequest, start_goal_agent};
pub use wakeups::WakeupDeliverer;
pub(crate) use wakeups::actor_display_name;

use crate::http::AppState;

/// Shared state for the goal MCP endpoint.
#[derive(Clone)]
pub struct GoalMcpState {
    pub(crate) state: AppState,
    pub(crate) signer: Arc<TokenSigner>,
}

impl GoalMcpState {
    /// Creates a goal MCP state from the API state and session token signer.
    #[must_use]
    pub fn new(state: AppState, signer: Arc<TokenSigner>) -> Self {
        Self { state, signer }
    }
}

/// Builds the goal MCP router mounted under the gateway prefix.
pub fn router(state: GoalMcpState) -> Router {
    Router::new()
        .route(
            "/goal/mcp",
            post(mcp::post).get(mcp::get).delete(mcp::delete),
        )
        .with_state(state)
}
