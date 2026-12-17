//! Delivery of queued goal wake-ups to the orchestrator session.

use std::time::Duration;

use sf_db::{AuditActor, Db, GoalError, GoalId, GoalStore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::http::AppState;

const DELIVERY_INTERVAL: Duration = Duration::from_millis(500);

/// Delivers queued wake-ups to idle goal orchestrators.
#[derive(Clone)]
pub struct WakeupDeliverer {
    goals: GoalStore,
}

impl WakeupDeliverer {
    /// Creates a deliverer backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            goals: GoalStore::new(db),
        }
    }

    /// Delivers every eligible goal's wake-ups and returns how many goals were delivered.
    pub async fn run_once(&self) -> Result<usize, GoalError> {
        let goals = self.goals.goals_with_undelivered_wakeups().await?;
        let mut delivered = 0;
        for goal in goals {
            if self.goals.deliver_goal_wakeups(goal).await? {
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Attempts to deliver the wake-ups of one goal.
    pub async fn deliver_goal(&self, goal: GoalId) -> Result<bool, GoalError> {
        self.goals.deliver_goal_wakeups(goal).await
    }

    /// Delivers wake-ups every 500 ms until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(_) => {}
                Err(error) => warn!(error = %error, "wake-up delivery pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(DELIVERY_INTERVAL) => {}
            }
        }
    }
}

/// Returns a display name for an audit actor to use in wake-up text.
pub(crate) async fn actor_display_name(state: &AppState, actor: AuditActor) -> String {
    match actor {
        AuditActor::User(id) => {
            let name: Option<String> =
                sqlx::query_scalar("SELECT display_name FROM users WHERE id = $1")
                    .bind(id.as_uuid())
                    .fetch_optional(state.db.pool())
                    .await
                    .unwrap_or(None);
            name.unwrap_or_else(|| id.to_string())
        }
        AuditActor::ServiceAccount(id) => {
            let name: Option<String> =
                sqlx::query_scalar("SELECT name FROM service_accounts WHERE id = $1")
                    .bind(id.as_uuid())
                    .fetch_optional(state.db.pool())
                    .await
                    .unwrap_or(None);
            name.unwrap_or_else(|| id.to_string())
        }
        AuditActor::Agent(id) => format!("agent {id}"),
        AuditActor::System => "system".to_owned(),
        AuditActor::Cli => "cli".to_owned(),
    }
}
