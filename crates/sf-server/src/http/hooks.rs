//! Unauthenticated webhook endpoint for goal schedules.

use axum::{
    Json,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use sf_db::{GoalScheduleStore, goal_schedules::ScheduleFireAttempt};

use crate::{
    goals::ScheduleRunner,
    http::{AppState, error::ApiError},
};

/// Largest accepted webhook request body in bytes.
const MAX_WEBHOOK_BODY_BYTES: usize = 16 * 1024;

/// Fires the schedule whose webhook token was posted to this URL.
pub(super) async fn receive(
    State(state): State<AppState>,
    Path(token): Path<String>,
    request: Request,
) -> Result<Response, ApiError> {
    let store = GoalScheduleStore::new(state.db.clone());
    let Some(schedule) = store.webhook_schedule(&token).await? else {
        return Err(ApiError::NotFound);
    };
    if !schedule.enabled {
        return Ok(disabled_response());
    }
    let body = to_bytes(request.into_body(), MAX_WEBHOOK_BODY_BYTES)
        .await
        .map_err(|_| ApiError::PayloadTooLarge)?;
    let runner = ScheduleRunner::new(state);
    match runner
        .run_webhook(
            schedule.org_id,
            schedule.goal_id,
            schedule.schedule_id,
            &body,
        )
        .await?
    {
        ScheduleFireAttempt::Fired(fire) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({"outcome": fire.run.outcome.as_str()})),
        )
            .into_response()),
        ScheduleFireAttempt::Disabled => Ok(disabled_response()),
        ScheduleFireAttempt::RateLimited {
            retry_after_seconds,
        } => {
            let retry_after = HeaderValue::from_str(&retry_after_seconds.to_string())
                .map_err(|error| ApiError::Internal(Box::new(error)))?;
            Ok((
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, retry_after)],
                Json(json!({"error": "rate_limited"})),
            )
                .into_response())
        }
        ScheduleFireAttempt::NotFound | ScheduleFireAttempt::NotDue => Err(ApiError::NotFound),
    }
}

fn disabled_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": "schedule_disabled"})),
    )
        .into_response()
}
