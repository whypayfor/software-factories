//! Goal thread messages, orchestrator startup and its standing brief.

use sf_core::{
    ids::{GoalId, OrgId, UserId},
    store::JobQueue,
};
use sf_db::{
    AuditActor, AuditContext, GoalError, GoalRecord, MinionRecord, PgJobQueue, PostedGoalMessage,
};

use super::start::{GoalStartError, build_orchestrator_start, ensure_shared_computer_running};
use crate::http::AppState;

/// Standing instructions written by the server for every goal orchestrator.
pub(crate) const ORCHESTRATOR_BRIEF: &str = "You are the orchestrator of a goal. You coordinate the work and do not do the work itself; the board is the source of truth. Call board_read before planning and again after every [board update]. Break the outcome into tasks with task_create before starting agents. Start one agent per task with agent_start and a self-contained prompt, because the agent sees nothing of this thread. Leave `model` out of `agent_start` unless there is a reason to choose another. Wait for the `[board update]` after starting or messaging an agent instead of checking on it. Choose fresh placement for isolated or risky work and shared placement for small or related work. Agents and spend are limited; a refused tool call says why. Stop idle agents you no longer need with agent_stop. Mark tasks done only after checking the result. Ask the people in the thread when a decision is theirs, and otherwise keep going. Messages from people arrive prefixed with their name. When you restart you have no memory of the earlier thread and must rebuild your picture from the board. Agents push a branch and call pull_request_open to open a pull request. A task whose work is a code change is done when its pull request is merged or the people in the thread say so.";

const NO_MODEL_REASON: &str =
    "no model could be resolved for the orchestrator; set an orchestrator model on the goal";

async fn resolve_model(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    minion: Option<&MinionRecord>,
) -> Result<String, GoalStartError> {
    let available = super::models::available_models(state, org)
        .await
        .map_err(|error| GoalStartError::from(GoalError::from(error)))?;
    if let Some(model) = goal
        .orchestrator_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return super::models::validate_model(model, &available).map_err(GoalStartError::Conflict);
    }
    if let Some(minion) = minion {
        let model = minion
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| GoalStartError::Conflict(NO_MODEL_REASON.to_owned()))?;
        return super::models::validate_model(model, &available).map_err(GoalStartError::Conflict);
    }
    available
        .into_iter()
        .next()
        .ok_or_else(|| GoalStartError::Conflict(NO_MODEL_REASON.to_owned()))
}

/// Posts a message to the goal thread, starting the orchestrator when needed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_message(
    state: &AppState,
    org: OrgId,
    goal: &GoalRecord,
    minion: Option<&MinionRecord>,
    author: UserId,
    actor: AuditActor,
    text: &str,
    context: &AuditContext,
) -> Result<PostedGoalMessage, GoalStartError> {
    let store = state.goal_store();
    let start = match store.live_orchestrator_id(org, goal.id).await? {
        Some(_) => None,
        None => {
            let model = resolve_model(state, org, goal, minion).await?;
            Some(
                build_orchestrator_start(state, org, goal, minion, model, author, actor, context)
                    .await?,
            )
        }
    };
    let posted = store
        .post_message_audited(org, actor, goal.id, Some(author), text, start, context)
        .await?;
    if let Some(started) = &posted.orchestrator {
        ensure_shared_computer_running(state, org, started.computer_id, actor, context).await?;
        let jobs = PgJobQueue::new(state.db.clone());
        jobs.enqueue(
            "session_start",
            serde_json::json!({
                "session_id": started.session.id,
                "cwd": "/workspace/orchestrator",
            }),
            None,
        )
        .await?;
        tracing::info!(
            goal_id = %goal.id,
            session_id = %started.session.id,
            model = %started.session.model,
            "goal orchestrator started"
        );
    }
    Ok(posted)
}

/// Cancels the current turn of the goal's orchestrator without ending it.
pub(crate) async fn cancel_turn(
    state: &AppState,
    org: OrgId,
    goal_id: GoalId,
    actor: AuditActor,
    context: &AuditContext,
) -> Result<(), GoalStartError> {
    let id = state
        .goal_store()
        .live_orchestrator_id(org, goal_id)
        .await?
        .ok_or_else(|| GoalStartError::Conflict("no orchestrator is running".to_owned()))?;
    state
        .orchestrator
        .cancel_audited(id, actor, context)
        .await
        .map_err(|error| match error {
            crate::control::OrchestratorError::NotFound => GoalStartError::NotFound,
            crate::control::OrchestratorError::ModelNotAllowed => {
                GoalStartError::Conflict(error.to_string())
            }
            crate::control::OrchestratorError::NoPool => {
                GoalStartError::Conflict(error.to_string())
            }
            crate::control::OrchestratorError::SessionEnded => {
                GoalStartError::Conflict("session has ended".to_owned())
            }
            crate::control::OrchestratorError::NotRunning => {
                GoalStartError::Conflict("session is not running".to_owned())
            }
            crate::control::OrchestratorError::Store(error) => GoalStartError::from(error),
            other => GoalStartError::Conflict(other.to_string()),
        })
}

#[cfg(test)]
mod tests {
    use super::ORCHESTRATOR_BRIEF;

    #[test]
    fn brief_pins_the_key_orchestrator_rules() {
        for statement in [
            "You coordinate the work and do not do the work itself",
            "the board is the source of truth",
            "Call board_read before planning and again after every [board update]",
            "Break the outcome into tasks with task_create before starting agents",
            "Start one agent per task with agent_start and a self-contained prompt",
            "the agent sees nothing of this thread",
            "Leave `model` out of `agent_start` unless there is a reason to choose another",
            "Wait for the `[board update]` after starting or messaging an agent instead of checking on it",
            "Choose fresh placement for isolated or risky work and shared placement for small or related work",
            "Agents and spend are limited; a refused tool call says why",
            "Stop idle agents you no longer need with agent_stop",
            "Mark tasks done only after checking the result",
            "Ask the people in the thread when a decision is theirs, and otherwise keep going",
            "Messages from people arrive prefixed with their name",
            "When you restart you have no memory of the earlier thread and must rebuild your picture from the board",
            "Agents push a branch and call pull_request_open to open a pull request",
            "A task whose work is a code change is done when its pull request is merged or the people in the thread say so",
        ] {
            assert!(
                ORCHESTRATOR_BRIEF.contains(statement),
                "brief is missing: {statement}"
            );
        }
    }
}
