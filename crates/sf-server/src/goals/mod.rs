//! Goal board tools over MCP, shared start path and wake-up delivery.

mod mcp;
pub(crate) mod models;
pub(crate) mod orchestrator;
mod schedules;
pub(crate) mod start;
#[cfg(test)]
mod tests;
mod tools;
mod wakeups;

use std::sync::Arc;

use axum::{Router, routing::post};
use sf_gateway::token::TokenSigner;

pub(crate) use orchestrator::{cancel_turn, post_message};
pub(crate) use start::{GoalRunIdentity, GoalStartRequest, start_goal_agent};

/// Standing instructions paragraph describing how agents use the goal file mount.
pub(crate) const GOAL_FILES_INSTRUCTIONS: &str = "A git checkout must not live in `/goal`: Git writes thousands of small files, rewrites `index` constantly, assumes single-machine lock files, and two computers on one tree would corrupt it. Code moves as pushed branches; `/goal` holds reports, data, artifacts, patches and tarballs.";
pub use schedules::{ScheduleRunner, ScheduleRunnerSource};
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
