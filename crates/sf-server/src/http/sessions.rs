//! Session and session event HTTP handlers.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::HeaderMap,
    response::Response,
};
use serde::{Deserialize, Serialize};
use sf_core::{
    authz::{Permission, Principal},
    ids::{ComputerId, ProjectId, SessionId},
    session::{Session, SessionStatus},
};
use time::OffsetDateTime;

use super::{AppState, auth::Auth, error::ApiError, sse};

const LIST_LIMIT: u32 = 100;
const DEFAULT_EVENT_LIMIT: u32 = 200;
const MAX_EVENT_LIMIT: u32 = 1000;

#[derive(Serialize)]
pub(super) struct SessionResponse {
    id: SessionId,
    org_id: sf_core::ids::OrgId,
    project_id: ProjectId,
    created_by: Principal,
    computer_id: Option<ComputerId>,
    agent: String,
    model: String,
    status: SessionStatus,
    title: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl SessionResponse {
    fn from_session(session: Session) -> Self {
        Self {
            id: session.id,
            org_id: session.org_id,
            project_id: session.project_id,
            created_by: session.created_by,
            computer_id: session.computer_id,
            agent: session.agent,
            model: session.model,
            status: session.status,
            title: session.title,
            created_at: session.created_at,
        }
    }
}

#[derive(Deserialize, Default)]
pub(super) struct EventsQuery {
    after_seq: Option<u64>,
    limit: Option<u32>,
}

#[derive(Deserialize, Default)]
pub(super) struct StreamQuery {
    after_seq: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct EventsResponse {
    events: Vec<sf_core::session::SessionEvent>,
    last_seq: u64,
}

async fn resolve_project(
    state: &AppState,
    auth: &Auth,
    slug: &str,
) -> Result<sf_db::Project, ApiError> {
    let org = auth.0.org.ok_or(ApiError::NotFound)?;
    state
        .tenancy
        .get_project_by_slug(org, slug)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn load_session(state: &AppState, auth: &Auth, raw_id: &str) -> Result<Session, ApiError> {
    let id = raw_id
        .parse::<SessionId>()
        .map_err(|_| ApiError::BadRequest("invalid session id".to_owned()))?;
    let session = state.sessions.get(id).await?.ok_or(ApiError::NotFound)?;
    if Some(session.org_id) != auth.0.org {
        return Err(ApiError::NotFound);
    }
    if auth
        .0
        .can(Permission::SessionsViewAll, Some(session.project_id))
    {
        return Ok(session);
    }
    auth.require(Permission::SessionsViewOwn, Some(session.project_id))?;
    if session.created_by != auth.0.principal {
        return Err(ApiError::NotFound);
    }
    Ok(session)
}

/// Lists up to 100 sessions in the project, newest first.
pub(super) async fn list(
    State(state): State<AppState>,
    auth: Auth,
    Path(project_slug): Path<String>,
) -> Result<Json<Vec<SessionResponse>>, ApiError> {
    let project = resolve_project(&state, &auth, &project_slug).await?;
    let view_all = auth.0.can(Permission::SessionsViewAll, Some(project.id));
    if !view_all {
        auth.require(Permission::SessionsViewOwn, Some(project.id))?;
    }
    let sessions = state
        .sessions
        .list_for_project(project.id, LIST_LIMIT)
        .await?;
    let visible = if view_all {
        sessions
    } else {
        sessions
            .into_iter()
            .filter(|session| session.created_by == auth.0.principal)
            .collect()
    };
    Ok(Json(
        visible
            .into_iter()
            .map(SessionResponse::from_session)
            .collect(),
    ))
}

/// Returns one session visible to the caller.
pub(super) async fn get(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
) -> Result<Json<SessionResponse>, ApiError> {
    let session = load_session(&state, &auth, &raw_id).await?;
    Ok(Json(SessionResponse::from_session(session)))
}

/// Returns stored events for a session after `after_seq`.
pub(super) async fn events(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsResponse>, ApiError> {
    let session = load_session(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let after_seq = query.after_seq.unwrap_or(0);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EVENT_LIMIT)
        .min(MAX_EVENT_LIMIT);
    let events = state.events.read(session.id, after_seq, limit).await?;
    let last_seq = state.events.last_seq(session.id).await?;
    Ok(Json(EventsResponse { events, last_seq }))
}

/// Streams session events over Server-Sent Events.
pub(super) async fn events_stream(
    State(state): State<AppState>,
    auth: Auth,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<StreamQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let session = load_session(&state, &auth, &raw_id).await?;
    let Query(query) =
        query.map_err(|_| ApiError::BadRequest("invalid query parameters".to_owned()))?;
    let header_after_seq = match headers.get("last-event-id") {
        Some(value) => {
            let text = value
                .to_str()
                .map_err(|_| ApiError::BadRequest("invalid last-event-id".to_owned()))?;
            Some(
                text.parse::<u64>()
                    .map_err(|_| ApiError::BadRequest("invalid last-event-id".to_owned()))?,
            )
        }
        None => None,
    };
    let after_seq = header_after_seq.or(query.after_seq).unwrap_or(0);
    sse::stream_response(&state, session.id, after_seq).await
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;
    use sf_core::{
        ids::SessionId,
        session::{EventBody, NewSessionEvent},
    };
    use time::OffsetDateTime;

    use crate::http::test_support::{RouteEnv, send_json, test_env};

    fn event(body: EventBody) -> NewSessionEvent {
        NewSessionEvent {
            run_id: None,
            ts: OffsetDateTime::UNIX_EPOCH,
            body,
        }
    }

    async fn append_events(env: &RouteEnv, session: SessionId, count: usize) {
        let events = (0..count)
            .map(|index| {
                event(EventBody::MessageCompleted {
                    role: sf_core::session::Role::Assistant,
                    channel: sf_core::session::Channel::Text,
                    text: format!("message {index}"),
                })
            })
            .collect();
        env.state
            .events
            .append(session, events)
            .await
            .expect("appends events");
    }

    async fn set_created_at(env: &RouteEnv, id: SessionId, at: OffsetDateTime) {
        sqlx::query("UPDATE sessions SET created_at = $2 WHERE id = $1")
            .bind(id.as_uuid())
            .bind(at)
            .execute(env.db.pool())
            .await
            .expect("sets created_at");
    }

    #[tokio::test]
    async fn list_and_get_sessions_omit_policy_and_are_newest_first() {
        let Some(env) = test_env().await else { return };
        let first = env
            .create_session(env.org, env.project, env.owner_user, "First")
            .await;
        let second = env
            .create_session(env.org, env.project, env.owner_user, "Second")
            .await;
        let _other_project = env
            .create_session(
                env.other_org,
                env.other_project,
                env.other_user,
                "Elsewhere",
            )
            .await;
        let base = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1_700_000_000);
        set_created_at(&env, first.id, base).await;
        set_created_at(&env, second.id, base + time::Duration::seconds(10)).await;

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["id"], second.id.to_string());
        assert_eq!(listed[1]["id"], first.id.to_string());
        assert!(listed[0].get("policy").is_none());
        assert_eq!(listed[0]["title"], "Second");
        assert_eq!(listed[0]["agent"], "opencode");
        assert_eq!(listed[0]["model"], "anthropic/claude");
        assert_eq!(listed[0]["status"], "starting");
        assert_eq!(listed[0]["org_id"], env.org.to_string());
        assert_eq!(listed[0]["project_id"], env.project.to_string());
        assert_eq!(
            listed[0]["created_by"],
            json!({"kind": "user", "id": env.owner_user.to_string()})
        );
        assert!(listed[0]["computer_id"].is_null());
        assert!(listed[0]["created_at"].is_string());

        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", first.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], first.id.to_string());
        assert_eq!(fetched["title"], "First");
        assert!(fetched.get("policy").is_none());
    }

    #[tokio::test]
    async fn member_without_view_all_sees_only_own_sessions() {
        let Some(env) = test_env().await else { return };
        let own = env
            .create_session(env.org, env.project, env.member_user, "Mine")
            .await;
        let other = env
            .create_session(env.org, env.project, env.owner_user, "Theirs")
            .await;

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = listed.as_array().expect("list is array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], own.id.to_string());

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", other.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", other.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, fetched) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", own.id),
            Some(&env.member_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["id"], own.id.to_string());

        let (status, listed) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.viewer_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed.as_array().expect("array").len(), 2);
    }

    #[tokio::test]
    async fn key_from_another_org_gets_not_found_for_session_and_project() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Private")
            .await;

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            "/v1/projects/web/sessions",
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events/stream", session.id),
            Some(&env.other_org_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn events_endpoint_pages_with_after_seq_limit_and_last_seq() {
        let Some(env) = test_env().await else { return };
        let session = env
            .create_session(env.org, env.project, env.owner_user, "Events")
            .await;
        append_events(&env, session.id, 5).await;

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events is array");
        assert_eq!(events.len(), 5);
        assert_eq!(events[0]["seq"], 1);
        assert_eq!(events[4]["seq"], 5);
        assert_eq!(events[0]["type"], "message.completed");
        assert_eq!(body["last_seq"], 5);

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=2&limit=2", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let events = body["events"].as_array().expect("events is array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["seq"], 3);
        assert_eq!(events[1]["seq"], 4);
        assert_eq!(body["last_seq"], 5);

        let (status, body) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=0&limit=1001", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["events"].as_array().expect("array").len(), 5);

        let (status, _) = send_json(
            &env.state,
            "GET",
            &format!("/v1/sessions/{}/events?after_seq=abc", session.id),
            Some(&env.owner_key),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
