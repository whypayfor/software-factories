//! Inbox HTTP handlers.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    ids::{ApprovalId, SessionId},
};
use sf_db::{InboxItem, InboxKind};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError};

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum InboxItemKind {
    Approval,
    Failed,
    Done,
}

#[derive(Serialize)]
struct InboxItemResponse {
    kind: InboxItemKind,
    session_id: SessionId,
    title: String,
    summary: String,
    seq: u64,
    #[serde(with = "time::serde::rfc3339")]
    ts: OffsetDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_id: Option<ApprovalId>,
}

impl From<InboxItem> for InboxItemResponse {
    fn from(item: InboxItem) -> Self {
        let kind = match item.kind {
            InboxKind::Approval => InboxItemKind::Approval,
            InboxKind::Failed => InboxItemKind::Failed,
            InboxKind::Done => InboxItemKind::Done,
        };
        Self {
            kind,
            session_id: item.session_id,
            title: item.title,
            summary: item.summary,
            seq: item.seq,
            ts: item.ts,
            approval_id: item.approval_id,
        }
    }
}

#[derive(Serialize)]
pub(super) struct InboxResponse {
    blocking: usize,
    items: Vec<InboxItemResponse>,
}

#[derive(Deserialize)]
pub(super) struct DismissRequest {
    upto_seq: u64,
}

/// Lists inbox items for the caller in the project.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
) -> Result<Json<InboxResponse>, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    let project = state
        .tenancy
        .get_project_by_slug(org, &project_slug)
        .await?
        .ok_or(ApiError::NotFound)?;
    let view_all = auth.0.can(Permission::SessionsViewAll, Some(project.id));
    if !view_all {
        auth.require(Permission::SessionsViewOwn, Some(project.id))?;
    }
    let Principal::User(user_id) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let listing = state.sessions.inbox(project.id, user_id).await?;
    Ok(Json(InboxResponse {
        blocking: listing.blocking,
        items: listing
            .items
            .into_iter()
            .map(InboxItemResponse::from)
            .collect(),
    }))
}

/// Records an inbox dismissal for the caller on a session.
pub(super) async fn dismiss(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    payload: Result<Json<DismissRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let id = raw_id
        .parse::<SessionId>()
        .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?;
    let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(session.org_id) != auth.0.org || session.created_by != auth.0.principal {
        return Err(ApiError::NotFound);
    }
    let Principal::User(user_id) = auth.0.principal else {
        return Err(ApiError::Forbidden);
    };
    let view_all = auth
        .0
        .can(Permission::SessionsViewAll, Some(session.project_id));
    if !view_all {
        auth.require(Permission::SessionsViewOwn, Some(session.project_id))?;
    }
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    if i64::try_from(request.upto_seq).is_err() {
        return Err(ApiError::BadRequest("upto_seq is out of range".to_owned()));
    }
    state
        .sessions
        .dismiss_inbox(user_id, session.id, request.upto_seq)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use sf_core::{
        ids::{ApprovalId, SessionId},
        session::{Channel, EventBody, NewSessionEvent, Role, SessionStatus, StopReason},
    };
    use time::OffsetDateTime;

    use crate::http::test_support::{RouteEnv, send_json, test_env};

    fn base() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000)
    }

    fn event(ts: OffsetDateTime, body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts,
            body,
        }
    }

    async fn append(env: &RouteEnv, session: SessionId, events: Vec<NewSessionEvent>) {
        env.state
            .events
            .append(session, events)
            .await
            .expect("appends events");
    }

    async fn inbox(env: &RouteEnv, token: &str) -> (StatusCode, Value) {
        send_json(
            &env.state,
            "GET",
            "/v1/projects/web/inbox",
            Some(token),
            None,
        )
        .await
    }

    async fn dismiss(env: &RouteEnv, token: &str, session: SessionId, upto_seq: u64) -> StatusCode {
        let (status, _) = send_json(
            &env.state,
            "POST",
            &format!("/v1/sessions/{session}/inbox/dismiss"),
            Some(token),
            Some(&json!({"upto_seq": upto_seq})),
        )
        .await;
        status
    }

    #[tokio::test]
    async fn pending_approval_is_listed_and_gone_after_decision() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Fix bug")
            .await;
        let approval = ApprovalId::new();
        append(
            &env,
            session.id,
            vec![event(
                base(),
                EventBody::ApprovalRequested {
                    approval_id: approval,
                    summary: "push to main".to_owned(),
                },
            )],
        )
        .await;

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 1,
                "items": [{
                    "kind": "approval",
                    "session_id": session.id.to_string(),
                    "title": "Fix bug",
                    "summary": "push to main",
                    "seq": 1,
                    "ts": "2023-11-14T22:13:20Z",
                    "approval_id": approval.to_string(),
                }],
            })
        );

        assert!(
            env.state
                .sessions
                .decide_approval(approval, true, env.owner_user)
                .await
                .expect("decides approval")
        );
        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"blocking": 0, "items": []}));
    }

    #[tokio::test]
    async fn failed_run_is_listed_until_dismissed_and_again_after_newer_failure() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Build")
            .await;
        let long = "x".repeat(250);
        append(
            &env,
            session.id,
            vec![
                event(
                    base(),
                    EventBody::MessageCompleted {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text: "working\nstill working".to_owned(),
                    },
                ),
                event(
                    base() + time::Duration::seconds(1),
                    EventBody::RunFailed {
                        error: format!("{long}\nmore detail"),
                    },
                ),
            ],
        )
        .await;

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 1,
                "items": [{
                    "kind": "failed",
                    "session_id": session.id.to_string(),
                    "title": "Build",
                    "summary": "x".repeat(200),
                    "seq": 2,
                    "ts": "2023-11-14T22:13:21Z",
                }],
            })
        );

        assert_eq!(
            dismiss(&env, &env.owner_key, session.id, 2).await,
            StatusCode::NO_CONTENT
        );
        let (_, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(body, json!({"blocking": 0, "items": []}));

        assert_eq!(
            dismiss(&env, &env.owner_key, session.id, 1).await,
            StatusCode::NO_CONTENT
        );
        let (_, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(body, json!({"blocking": 0, "items": []}));

        append(
            &env,
            session.id,
            vec![event(
                base() + time::Duration::seconds(2),
                EventBody::RunFailed {
                    error: "second failure\ndetails".to_owned(),
                },
            )],
        )
        .await;
        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 1,
                "items": [{
                    "kind": "failed",
                    "session_id": session.id.to_string(),
                    "title": "Build",
                    "summary": "second failure",
                    "seq": 3,
                    "ts": "2023-11-14T22:13:22Z",
                }],
            })
        );
    }

    #[tokio::test]
    async fn budget_exhausted_run_is_listed_as_failed() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Spend")
            .await;
        append(
            &env,
            session.id,
            vec![
                event(
                    base(),
                    EventBody::MessageCompleted {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text: "partial answer".to_owned(),
                    },
                ),
                event(
                    base() + time::Duration::seconds(1),
                    EventBody::RunCompleted {
                        stop_reason: StopReason::BudgetExhausted,
                    },
                ),
            ],
        )
        .await;

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 1,
                "items": [{
                    "kind": "failed",
                    "session_id": session.id.to_string(),
                    "title": "Spend",
                    "summary": "budget exhausted",
                    "seq": 2,
                    "ts": "2023-11-14T22:13:21Z",
                }],
            })
        );
    }

    #[tokio::test]
    async fn completed_run_is_listed_as_done_and_hidden_after_dismissal() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Report")
            .await;
        append(
            &env,
            session.id,
            vec![
                event(
                    base(),
                    EventBody::MessageCompleted {
                        role: Role::Assistant,
                        channel: Channel::Text,
                        text: "All done\nmore detail".to_owned(),
                    },
                ),
                event(
                    base() + time::Duration::seconds(1),
                    EventBody::RunCompleted {
                        stop_reason: StopReason::EndTurn,
                    },
                ),
            ],
        )
        .await;

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 0,
                "items": [{
                    "kind": "done",
                    "session_id": session.id.to_string(),
                    "title": "Report",
                    "summary": "All done",
                    "seq": 2,
                    "ts": "2023-11-14T22:13:21Z",
                }],
            })
        );

        assert_eq!(
            dismiss(&env, &env.owner_key, session.id, 2).await,
            StatusCode::NO_CONTENT
        );
        let (_, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(body, json!({"blocking": 0, "items": []}));

        let ended = env
            .create_session(env.org, env.project, env.owner_user, "Ended")
            .await;
        append(
            &env,
            ended.id,
            vec![event(
                base() + time::Duration::seconds(3),
                EventBody::SessionEnded {
                    status: SessionStatus::Completed,
                    reason: None,
                },
            )],
        )
        .await;
        let (_, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(
            body,
            json!({
                "blocking": 0,
                "items": [{
                    "kind": "done",
                    "session_id": ended.id.to_string(),
                    "title": "Ended",
                    "summary": "",
                    "seq": 1,
                    "ts": "2023-11-14T22:13:23Z",
                }],
            })
        );
    }

    #[tokio::test]
    async fn another_users_sessions_are_never_listed() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Mine")
            .await;
        append(
            &env,
            session.id,
            vec![event(
                base(),
                EventBody::RunFailed {
                    error: "boom".to_owned(),
                },
            )],
        )
        .await;

        let (status, body) = inbox(&env, &env.member_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"blocking": 0, "items": []}));

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"].as_array().expect("items").len(), 1);
    }

    #[tokio::test]
    async fn blocking_items_come_first_then_newest_first() {
        let Some(env) = test_env().await else { return };
        let approval_session = env
            .create_session(env.org, env.project, env.owner_user, "Approval")
            .await;
        let failed_session = env
            .create_session(env.org, env.project, env.owner_user, "Failed")
            .await;
        let done_new = env
            .create_session(env.org, env.project, env.owner_user, "Done new")
            .await;
        let done_old = env
            .create_session(env.org, env.project, env.owner_user, "Done old")
            .await;
        let approval = ApprovalId::new();
        append(
            &env,
            approval_session.id,
            vec![event(
                base() + time::Duration::seconds(4),
                EventBody::ApprovalRequested {
                    approval_id: approval,
                    summary: "deploy".to_owned(),
                },
            )],
        )
        .await;
        append(
            &env,
            failed_session.id,
            vec![event(
                base() + time::Duration::seconds(3),
                EventBody::RunFailed {
                    error: "boom".to_owned(),
                },
            )],
        )
        .await;
        append(
            &env,
            done_new.id,
            vec![event(
                base() + time::Duration::seconds(5),
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                },
            )],
        )
        .await;
        append(
            &env,
            done_old.id,
            vec![event(
                base() + time::Duration::seconds(2),
                EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                },
            )],
        )
        .await;

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "blocking": 2,
                "items": [
                    {
                        "kind": "approval",
                        "session_id": approval_session.id.to_string(),
                        "title": "Approval",
                        "summary": "deploy",
                        "seq": 1,
                        "ts": "2023-11-14T22:13:24Z",
                        "approval_id": approval.to_string(),
                    },
                    {
                        "kind": "failed",
                        "session_id": failed_session.id.to_string(),
                        "title": "Failed",
                        "summary": "boom",
                        "seq": 1,
                        "ts": "2023-11-14T22:13:23Z",
                    },
                    {
                        "kind": "done",
                        "session_id": done_new.id.to_string(),
                        "title": "Done new",
                        "summary": "",
                        "seq": 1,
                        "ts": "2023-11-14T22:13:25Z",
                    },
                    {
                        "kind": "done",
                        "session_id": done_old.id.to_string(),
                        "title": "Done old",
                        "summary": "",
                        "seq": 1,
                        "ts": "2023-11-14T22:13:22Z",
                    },
                ],
            })
        );
    }

    #[tokio::test]
    async fn inbox_returns_at_most_100_items() {
        let Some(env) = test_env().await else { return };
        let mut newest = None;
        let mut hundredth = None;
        for index in 0..105 {
            let session = env
                .create_session(
                    env.org,
                    env.project,
                    env.owner_user,
                    &format!("Session {index}"),
                )
                .await;
            append(
                &env,
                session.id,
                vec![event(
                    base() + time::Duration::seconds(index),
                    EventBody::RunCompleted {
                        stop_reason: StopReason::EndTurn,
                    },
                )],
            )
            .await;
            if index == 104 {
                newest = Some(session.id);
            }
            if index == 5 {
                hundredth = Some(session.id);
            }
        }

        let (status, body) = inbox(&env, &env.owner_key).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["blocking"], 0);
        let items = body["items"].as_array().expect("items is array");
        assert_eq!(items.len(), 100);
        assert_eq!(items[0]["session_id"], newest.expect("newest").to_string());
        assert_eq!(
            items[99]["session_id"],
            hundredth.expect("hundredth").to_string()
        );
    }
}
