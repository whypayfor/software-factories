use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sf_core::{
    ids::{GoalId, GoalTaskId, SessionId},
    session::{EventBody, NewSessionEvent, SessionStatus, StopReason},
};
use sf_db::{Computers, GoalStore, Sessions, insert_test_node, insert_test_pool};
use sf_gateway::token::TokenSigner;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

use super::{GoalMcpState, WakeupDeliverer, router};
use crate::{
    control::{
        Reaper,
        ingest::ControlEvents,
        test_support::{create_computer, test_spec},
    },
    http::test_support::{RouteEnv, send_json, test_env},
    nodes::NodeEvents,
};

const TOKEN_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

fn signer() -> TokenSigner {
    TokenSigner::new(TOKEN_SECRET).expect("test secret is long enough")
}

fn valid_token(session: SessionId) -> String {
    signer().mint(session, OffsetDateTime::now_utc() + Duration::minutes(5))
}

fn expired_token(session: SessionId) -> String {
    signer().mint(session, OffsetDateTime::now_utc() - Duration::seconds(1))
}

fn mcp_state(env: &RouteEnv) -> GoalMcpState {
    GoalMcpState::new(env.state.clone(), Arc::new(signer()))
}

fn session_status_db(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Starting => "starting",
        SessionStatus::Running => "running",
        SessionStatus::Idle => "idle",
        SessionStatus::AwaitingApproval => "awaiting_approval",
        SessionStatus::Completed => "completed",
        SessionStatus::Cancelled => "cancelled",
        SessionStatus::Failed => "failed",
    }
}

async fn create_pool(env: &RouteEnv) {
    env.state
        .pools
        .create_pool(None, "default")
        .await
        .expect("creates pool");
}

async fn create_goal(env: &RouteEnv, body: Value) -> GoalId {
    let (status, goal) = send_json(
        &env.state,
        "POST",
        "/v1/projects/web/goals",
        Some(&env.owner_key),
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {goal}");
    goal["id"]
        .as_str()
        .expect("goal id")
        .parse()
        .expect("goal id parses")
}

async fn create_task(env: &RouteEnv, goal: GoalId, body: Value) -> Value {
    let (status, task) = send_json(
        &env.state,
        "POST",
        &format!("/v1/goals/{goal}/tasks"),
        Some(&env.owner_key),
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {task}");
    task
}

async fn task_id(env: &RouteEnv, goal: GoalId, number: i32) -> GoalTaskId {
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM goal_tasks WHERE goal_id = $1 AND number = $2")
            .bind(goal.as_uuid())
            .bind(number)
            .fetch_one(env.db.pool())
            .await
            .expect("reads task id");
    GoalTaskId::from_uuid(id)
}

async fn insert_goal_session(
    env: &RouteEnv,
    goal: GoalId,
    role: &str,
    status: SessionStatus,
    task: Option<GoalTaskId>,
) -> SessionId {
    let session = env
        .create_session(env.org, env.project, env.owner_user, "Goal session")
        .await;
    sqlx::query(
        "UPDATE sessions
         SET goal_id = $1, goal_role = $2, goal_task_id = $3, status = $4
         WHERE id = $5",
    )
    .bind(goal.as_uuid())
    .bind(role)
    .bind(task.map(|id| id.as_uuid()))
    .bind(session_status_db(status))
    .bind(session.id.as_uuid())
    .execute(env.db.pool())
    .await
    .expect("updates goal session");
    if let Some(task_id) = task {
        sqlx::query("UPDATE goal_tasks SET session_id = $2 WHERE id = $1")
            .bind(task_id.as_uuid())
            .bind(session.id.as_uuid())
            .execute(env.db.pool())
            .await
            .expect("assigns task session");
    }
    session.id
}

async fn mcp_request(
    state: &GoalMcpState,
    method: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Option<String>, Value) {
    let app = Router::new().nest("/gateway", router(state.clone()));
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("valid method"))
        .uri("/gateway/goal/mcp");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request_body = match body {
        Some(body) => {
            builder = builder
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let request = builder.body(request_body).expect("request builds");
    let response = app.oneshot(request).await.expect("router handles request");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("body is json")
    };
    (status, content_type, value)
}

async fn rpc(state: &GoalMcpState, token: &str, method: &str, params: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": method,
        "params": params,
    });
    let (status, content_type, value) = mcp_request(state, "POST", Some(token), Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "response was {value}");
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(value["jsonrpc"], "2.0");
    assert_eq!(value["id"], 7);
    value
}

async fn tool_call(
    state: &GoalMcpState,
    token: &str,
    name: &str,
    arguments: Value,
) -> (bool, String) {
    let response = rpc(
        state,
        token,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    let result = &response["result"];
    let is_error = result["isError"].as_bool().expect("isError bool");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("text content")
        .to_owned();
    (is_error, text)
}

async fn audit_actor(env: &RouteEnv, action: &str, target: &str) -> (String, Option<Uuid>) {
    sqlx::query_as(
        "SELECT actor_kind, actor_session_id
         FROM audit_events
         WHERE action = $1 AND target = $2
         ORDER BY id DESC
         LIMIT 1",
    )
    .bind(action)
    .bind(target)
    .fetch_one(env.db.pool())
    .await
    .expect("reads audit event")
}

async fn wakeup_texts(env: &RouteEnv, goal: GoalId, kind: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT text
         FROM goal_wakeups
         WHERE goal_id = $1 AND kind = $2
         ORDER BY id ASC",
    )
    .bind(goal.as_uuid())
    .bind(kind)
    .fetch_all(env.db.pool())
    .await
    .expect("reads wakeups")
}

#[tokio::test]
async fn endpoint_refuses_bad_tokens_and_lists_role_tools_after_initialize() {
    let Some(env) = test_env().await else { return };
    let goal = create_goal(&env, json!({"name": "Tools", "visibility": "private"})).await;
    let orchestrator =
        insert_goal_session(&env, goal, "orchestrator", SessionStatus::Idle, None).await;
    let agent = insert_goal_session(&env, goal, "agent", SessionStatus::Idle, None).await;
    let non_goal = env
        .create_session(env.org, env.project, env.owner_user, "Ordinary")
        .await;
    let state = mcp_state(&env);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1.0"},
        },
    });
    let (status, content_type, body) = mcp_request(&state, "POST", None, Some(&initialize)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert!(body["error"]["message"].is_string());

    let token = valid_token(orchestrator);
    let (status, _, body) =
        mcp_request(&state, "POST", Some("not-a-token"), Some(&initialize)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {body}");

    let expired = expired_token(orchestrator);
    let (status, _, body) = mcp_request(&state, "POST", Some(&expired), Some(&initialize)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "response was {body}");

    let non_goal_token = valid_token(non_goal.id);
    let (status, _, body) =
        mcp_request(&state, "POST", Some(&non_goal_token), Some(&initialize)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");

    let (status, content_type, body) =
        mcp_request(&state, "POST", Some(&token), Some(&initialize)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
    assert!(body["result"]["capabilities"]["tools"].is_object());
    assert_eq!(body["result"]["serverInfo"]["name"], "software-factories");

    let unsupported = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": {"protocolVersion": "1.0.0", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}},
    });
    let (status, _, body) = mcp_request(&state, "POST", Some(&token), Some(&unsupported)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["protocolVersion"], "2025-11-25");

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    });
    let (status, _, body) = mcp_request(&state, "POST", Some(&token), Some(&initialized)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, Value::Null);

    let pong = rpc(&state, &token, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));

    let listed = rpc(&state, &token, "tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "board_read",
            "task_create",
            "task_update",
            "agent_start",
            "agent_message",
            "agent_stop",
        ]
    );

    let agent_token = valid_token(agent);
    let listed = rpc(&state, &agent_token, "tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["board_read", "task_report", "ask_orchestrator"]);

    let (status, _, _) = mcp_request(&state, "GET", Some(&token), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/goals/{goal}"),
        Some(&env.owner_key),
        Some(&json!({"status": "archived"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = mcp_request(&state, "POST", Some(&token), Some(&pong.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "response was {body}");
}

#[tokio::test]
async fn board_tools_change_state_and_record_agent_actors() {
    let Some(env) = test_env().await else { return };
    let goal = create_goal(
        &env,
        json!({"name": "Board", "visibility": "private", "max_agents": 5}),
    )
    .await;
    let orchestrator =
        insert_goal_session(&env, goal, "orchestrator", SessionStatus::Idle, None).await;
    let agent_session = insert_goal_session(&env, goal, "agent", SessionStatus::Idle, None).await;
    let state = mcp_state(&env);
    let orchestrator_token = valid_token(orchestrator);
    let agent_token = valid_token(agent_session);

    let (is_error, text) = tool_call(
        &state,
        &orchestrator_token,
        "task_create",
        json!({"title": "Add retry", "description": "with backoff"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    assert!(text.contains("T-1"), "text was {text}");
    let (actor_kind, actor_session) =
        audit_actor(&env, "goal.task_created", &goal.to_string()).await;
    assert_eq!(actor_kind, "agent");
    assert_eq!(actor_session, Some(orchestrator.as_uuid()));

    let (is_error, text) = tool_call(
        &state,
        &orchestrator_token,
        "task_update",
        json!({"task": 1, "status": "in_review", "result": "ready"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let (actor_kind, actor_session) =
        audit_actor(&env, "goal.task_updated", &goal.to_string()).await;
    assert_eq!(actor_kind, "agent");
    assert_eq!(actor_session, Some(orchestrator.as_uuid()));

    let (is_error, text) = tool_call(
        &state,
        &agent_token,
        "task_create",
        json!({"title": "Not allowed"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("only the orchestrator"), "text was {text}");

    let task = task_id(&env, goal, 1).await;
    let reporting_agent =
        insert_goal_session(&env, goal, "agent", SessionStatus::Idle, Some(task)).await;
    let reporting_token = valid_token(reporting_agent);
    let long_result = "x".repeat(3000);
    let (is_error, text) = tool_call(
        &state,
        &reporting_token,
        "task_report",
        json!({"status": "blocked", "result": long_result}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let (status, task): (String, String) =
        sqlx::query_as("SELECT status, result FROM goal_tasks WHERE goal_id = $1 AND number = 1")
            .bind(goal.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads task");
    assert_eq!(status, "blocked");
    assert_eq!(task, "x".repeat(3000));
    let (actor_kind, actor_session) =
        audit_actor(&env, "goal.task_updated", &goal.to_string()).await;
    assert_eq!(actor_kind, "agent");
    assert_eq!(actor_session, Some(reporting_agent.as_uuid()));

    let reported = wakeup_texts(&env, goal, "task_report").await;
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("board_read"));
    assert!(!reported[0].contains(&"x".repeat(2001)));

    let no_task_agent = insert_goal_session(&env, goal, "agent", SessionStatus::Idle, None).await;
    let (is_error, text) = tool_call(
        &state,
        &valid_token(no_task_agent),
        "task_report",
        json!({"status": "done", "result": "ok"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("no task"), "text was {text}");

    let (is_error, text) = tool_call(
        &state,
        &orchestrator_token,
        "task_report",
        json!({"status": "done", "result": "ok"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("only a goal agent"), "text was {text}");

    let (is_error, text) = tool_call(
        &state,
        &reporting_token,
        "ask_orchestrator",
        json!({"text": "should I retry?"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let questions = wakeup_texts(&env, goal, "question").await;
    assert_eq!(questions.len(), 1);
    assert!(questions[0].contains("should I retry?"));

    let (is_error, text) = tool_call(&state, &reporting_token, "board_read", json!({})).await;
    assert!(!is_error, "error was {text}");
    let board: Value = serde_json::from_str(&text).expect("board is json");
    assert_eq!(board["goal"]["name"], "Board");
    assert_eq!(board["goal"]["max_agents"], 5);
    assert_eq!(board["tasks"][0]["number"], 1);
    assert_eq!(board["tasks"][0]["status"], "blocked");
    assert_eq!(board["tasks"][0]["title"], "Add retry");
    assert_eq!(board["tasks"][0]["agent"], reporting_agent.to_string());
    assert_eq!(board["agents"][0]["id"], orchestrator.to_string());
}

#[tokio::test]
async fn agent_start_message_and_stop_follow_limits_and_lifetime() {
    let Some(env) = test_env().await else { return };
    create_pool(&env).await;
    let goal = create_goal(
        &env,
        json!({"name": "Agents", "visibility": "private", "max_agents": 1}),
    )
    .await;
    let orchestrator =
        insert_goal_session(&env, goal, "orchestrator", SessionStatus::Idle, None).await;
    create_task(&env, goal, json!({"title": "Do it"})).await;
    let state = mcp_state(&env);
    let token = valid_token(orchestrator);

    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_start",
        json!({"task": 1, "prompt": "do it", "model": "test/model"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let first_agent: SessionId = text.parse().expect("agent id");
    let row: (Option<Uuid>, Option<String>, bool, String) = sqlx::query_as(
        "SELECT goal_id, goal_role, end_when_idle, status
         FROM sessions WHERE id = $1",
    )
    .bind(first_agent.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("reads agent session");
    assert_eq!(row.0, Some(goal.as_uuid()));
    assert_eq!(row.1.as_deref(), Some("agent"));
    assert!(!row.2);
    assert_eq!(row.3, "starting");
    let (actor_kind, actor_session) =
        audit_actor(&env, "goal.agent_started", &goal.to_string()).await;
    assert_eq!(actor_kind, "agent");
    assert_eq!(actor_session, Some(orchestrator.as_uuid()));

    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_start",
        json!({"prompt": "too many", "model": "test/model"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("max_agents limit reached"), "text was {text}");

    env.state
        .sessions
        .set_status(first_agent, SessionStatus::Idle)
        .await
        .expect("sets idle");
    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_start",
        json!({"prompt": "still too many", "model": "test/model"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("max_agents limit reached"), "text was {text}");

    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_stop",
        json!({"agent": first_agent.to_string()}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let (status, task_status): (String, String) = sqlx::query_as(
        "SELECT s.status, t.status
         FROM sessions s
         JOIN goal_tasks t ON t.goal_id = s.goal_id AND t.number = 1
         WHERE s.id = $1",
    )
    .bind(first_agent.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("reads stopped agent");
    assert_eq!(status, "cancelled");
    assert_eq!(task_status, "blocked");
    let (actor_kind, actor_session) =
        audit_actor(&env, "session.cancelled", &first_agent.to_string()).await;
    assert_eq!(actor_kind, "agent");
    assert_eq!(actor_session, Some(orchestrator.as_uuid()));

    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_stop",
        json!({"agent": first_agent.to_string()}),
    )
    .await;
    assert!(!is_error, "idempotent stop failed: {text}");

    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_start",
        json!({"prompt": "now fits", "model": "test/model"}),
    )
    .await;
    assert!(!is_error, "slot was not freed: {text}");
    let second_agent: SessionId = text.parse().expect("agent id");
    env.state
        .sessions
        .set_status(second_agent, SessionStatus::Running)
        .await
        .expect("sets running");
    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_message",
        json!({"agent": second_agent.to_string(), "text": "hello"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("running a turn"), "text was {text}");

    env.state
        .sessions
        .set_status(second_agent, SessionStatus::Idle)
        .await
        .expect("sets idle");
    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_message",
        json!({"agent": second_agent.to_string(), "text": "hello"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs
         WHERE queue = 'session_prompt'
           AND payload->>'session_id' = $1
           AND payload->>'text' = 'hello'",
    )
    .bind(second_agent.to_string())
    .fetch_one(env.db.pool())
    .await
    .expect("counts jobs");
    assert_eq!(count, 1);

    env.state
        .sessions
        .set_status(second_agent, SessionStatus::Completed)
        .await
        .expect("completes agent");
    let (is_error, text) = tool_call(
        &state,
        &token,
        "agent_message",
        json!({"agent": second_agent.to_string(), "text": "hello again"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("has ended"), "text was {text}");

    let cost_goal = create_goal(
        &env,
        json!({
            "name": "Cost",
            "visibility": "private",
            "max_agents": 5,
            "max_cost_micros": 1000,
        }),
    )
    .await;
    let cost_orchestrator =
        insert_goal_session(&env, cost_goal, "orchestrator", SessionStatus::Idle, None).await;
    let spent = insert_goal_session(&env, cost_goal, "agent", SessionStatus::Completed, None).await;
    sqlx::query("UPDATE sessions SET cost_micros = 1000 WHERE id = $1")
        .bind(spent.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("sets cost");
    let (is_error, text) = tool_call(
        &state,
        &valid_token(cost_orchestrator),
        "agent_start",
        json!({"prompt": "spend", "model": "test/model"}),
    )
    .await;
    assert!(is_error);
    assert!(
        text.contains("max_cost_micros limit reached"),
        "text was {text}"
    );

    let paused_goal = create_goal(&env, json!({"name": "Paused", "visibility": "private"})).await;
    let paused_orchestrator =
        insert_goal_session(&env, paused_goal, "orchestrator", SessionStatus::Idle, None).await;
    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/goals/{paused_goal}"),
        Some(&env.owner_key),
        Some(&json!({"status": "paused"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (is_error, text) = tool_call(
        &state,
        &valid_token(paused_orchestrator),
        "agent_start",
        json!({"prompt": "paused", "model": "test/model"}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("goal is not active"), "text was {text}");
}

#[tokio::test]
async fn idle_and_end_triggers_queue_wakeups_and_http_changes_queue_them_too() {
    let Some(env) = test_env().await else { return };
    let goal = create_goal(&env, json!({"name": "Wakeups", "visibility": "private"})).await;
    create_task(&env, goal, json!({"title": "First"})).await;
    create_task(&env, goal, json!({"title": "Second"})).await;
    create_task(&env, goal, json!({"title": "Third"})).await;
    let state = mcp_state(&env);

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/goals/{goal}/tasks/1"),
        Some(&env.owner_key),
        Some(&json!({"status": "cancelled"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let task_changed = wakeup_texts(&env, goal, "task_changed").await;
    assert_eq!(
        task_changed,
        vec!["Owner changed T-1 to cancelled.".to_owned()]
    );

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/goals/{goal}"),
        Some(&env.owner_key),
        Some(&json!({"max_agents": 8, "status": "paused"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let goal_changed = wakeup_texts(&env, goal, "goal_changed").await;
    assert_eq!(goal_changed.len(), 1);
    assert!(goal_changed[0].contains("Owner changed the goal status to paused"));
    assert!(goal_changed[0].contains("max_agents from 5 to 8"));

    let (status, _) = send_json(
        &env.state,
        "PATCH",
        &format!("/v1/goals/{goal}"),
        Some(&env.owner_key),
        Some(&json!({"status": "active"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let second_task = task_id(&env, goal, 2).await;
    let reporting =
        insert_goal_session(&env, goal, "agent", SessionStatus::Idle, Some(second_task)).await;
    let (is_error, text) = tool_call(
        &state,
        &valid_token(reporting),
        "task_report",
        json!({"status": "in_review", "result": "saved"}),
    )
    .await;
    assert!(!is_error, "error was {text}");
    let reported = wakeup_texts(&env, goal, "task_report").await;
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("reported in_review"));
    assert!(reported[0].contains("Result: saved"));

    let third_task = task_id(&env, goal, 3).await;
    sqlx::query(
        "UPDATE goal_tasks
         SET status = 'in_progress', result = 'did it'
         WHERE id = $1",
    )
    .bind(third_task.as_uuid())
    .execute(env.db.pool())
    .await
    .expect("seeds task");
    let idle_agent = insert_goal_session(
        &env,
        goal,
        "agent",
        SessionStatus::Running,
        Some(third_task),
    )
    .await;
    let pool = insert_test_pool(&env.db, Some(env.org)).await;
    let node = insert_test_node(&env.db, pool).await;
    let computer = create_computer(
        &env.db,
        pool,
        env.org,
        env.project,
        env.owner_user,
        test_spec(),
    )
    .await;
    assert!(
        env.state
            .computers
            .assign_node(computer.id, node)
            .await
            .expect("assigns node")
    );
    assert!(
        env.state
            .sessions
            .attach_computer(idle_agent, computer.id)
            .await
            .expect("attaches computer")
    );
    let events = ControlEvents::new(
        Computers::new(env.db.clone()),
        Sessions::new(env.db.clone()),
        Arc::clone(&env.state.events),
        Arc::clone(&env.state.bus),
        std::time::Duration::from_millis(200),
    );
    let ack = events
        .session_events(
            node,
            idle_agent,
            1,
            vec![NewSessionEvent {
                run_id: None,
                ts: OffsetDateTime::now_utc(),
                body: EventBody::RunCompleted {
                    stop_reason: StopReason::EndTurn,
                },
            }],
        )
        .await;
    assert_eq!(ack, Some(1));
    let idle = wakeup_texts(&env, goal, "agent_idle").await;
    assert_eq!(idle.len(), 1);
    assert!(idle[0].contains("finished a turn and is idle"));
    assert!(idle[0].contains("Task status: in_progress"));
    assert!(idle[0].contains("Result: did it"));

    env.state
        .sessions
        .set_status_ended(reporting, SessionStatus::Failed, Some("boom"))
        .await
        .expect("ends agent");
    let ended = wakeup_texts(&env, goal, "agent_ended").await;
    assert_eq!(ended.len(), 1);
    assert!(ended[0].contains("ended: failed (boom)"));
    assert!(ended[0].contains("Task status: in_review"));
}

#[tokio::test]
async fn wakeup_deliverer_waits_until_idle_active_and_delivers_once() {
    let Some(env) = test_env().await else { return };
    let goal = create_goal(&env, json!({"name": "Delivery", "visibility": "private"})).await;
    let orchestrator =
        insert_goal_session(&env, goal, "orchestrator", SessionStatus::Idle, None).await;
    let store = GoalStore::new(env.db.clone());
    store
        .enqueue_wakeup(
            goal,
            sf_db::WakeupKind::TaskChanged,
            None,
            None,
            "first line",
        )
        .await
        .expect("queues first");
    store
        .enqueue_wakeup(
            goal,
            sf_db::WakeupKind::TaskChanged,
            None,
            None,
            "second line",
        )
        .await
        .expect("queues second");
    let deliverer = WakeupDeliverer::new(env.db.clone());

    sqlx::query("UPDATE goals SET status = 'paused' WHERE id = $1")
        .bind(goal.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("pauses goal");
    assert_eq!(deliverer.run_once().await.expect("runs"), 0);
    sqlx::query("UPDATE goals SET status = 'active' WHERE id = $1")
        .bind(goal.as_uuid())
        .execute(env.db.pool())
        .await
        .expect("activates goal");

    env.state
        .sessions
        .set_status(orchestrator, SessionStatus::Running)
        .await
        .expect("sets running");
    assert_eq!(deliverer.run_once().await.expect("runs"), 0);
    env.state
        .sessions
        .set_status(orchestrator, SessionStatus::Idle)
        .await
        .expect("sets idle");

    assert_eq!(deliverer.run_once().await.expect("runs"), 1);
    let jobs: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM jobs
         WHERE queue = 'session_prompt'
           AND payload->>'session_id' = $1
         ORDER BY id ASC",
    )
    .bind(orchestrator.to_string())
    .fetch_all(env.db.pool())
    .await
    .expect("reads jobs");
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0]["text"],
        "[board update]\n- first line\n- second line"
    );
    let undelivered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM goal_wakeups
         WHERE goal_id = $1 AND delivered_at IS NULL",
    )
    .bind(goal.as_uuid())
    .fetch_one(env.db.pool())
    .await
    .expect("counts undelivered");
    assert_eq!(undelivered, 0);
    assert_eq!(deliverer.run_once().await.expect("runs"), 0);

    let empty_goal = create_goal(
        &env,
        json!({"name": "No orchestrator", "visibility": "private"}),
    )
    .await;
    store
        .enqueue_wakeup(
            empty_goal,
            sf_db::WakeupKind::TaskChanged,
            None,
            None,
            "waiting",
        )
        .await
        .expect("queues wakeup");
    assert_eq!(deliverer.run_once().await.expect("runs"), 0);

    let race_goal = create_goal(&env, json!({"name": "Race", "visibility": "private"})).await;
    let race_orchestrator =
        insert_goal_session(&env, race_goal, "orchestrator", SessionStatus::Idle, None).await;
    for index in 0..3 {
        store
            .enqueue_wakeup(
                race_goal,
                sf_db::WakeupKind::TaskChanged,
                None,
                None,
                &format!("race {index}"),
            )
            .await
            .expect("queues race wakeup");
    }
    let first = WakeupDeliverer::new(env.db.clone());
    let second = WakeupDeliverer::new(env.db.clone());
    let (left, right) = tokio::join!(first.run_once(), second.run_once());
    let delivered = left.expect("first runs") + right.expect("second runs");
    assert_eq!(delivered, 1);
    let race_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs
         WHERE queue = 'session_prompt'
           AND payload->>'session_id' = $1",
    )
    .bind(race_orchestrator.to_string())
    .fetch_one(env.db.pool())
    .await
    .expect("counts race jobs");
    assert_eq!(race_jobs, 1);
}

#[tokio::test]
async fn opencode_acp_connects_to_goal_endpoint_without_model_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::middleware::Next;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn count_tools_list(
        axum::extract::State(counter): axum::extract::State<Arc<AtomicUsize>>,
        request: axum::extract::Request,
        next: Next,
    ) -> axum::response::Response {
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, 1024 * 1024)
            .await
            .unwrap_or_default();
        if String::from_utf8_lossy(&bytes).contains("tools/list") {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        next.run(axum::extract::Request::from_parts(parts, Body::from(bytes)))
            .await
    }

    let Some(env) = test_env().await else { return };
    let Some(opencode) = find_on_path("opencode") else {
        return;
    };
    let goal = create_goal(&env, json!({"name": "OpenCode", "visibility": "private"})).await;
    let orchestrator =
        insert_goal_session(&env, goal, "orchestrator", SessionStatus::Idle, None).await;
    let token = valid_token(orchestrator);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds test listener");
    let addr = listener.local_addr().expect("listener address");
    let counter = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .nest("/gateway", router(mcp_state(&env)))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&counter),
            count_tools_list,
        ));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let dir = std::env::temp_dir().join(format!(
        "sf-goal-mcp-opencode-{}-{}",
        std::process::id(),
        Uuid::now_v7().simple()
    ));
    std::fs::create_dir_all(&dir).expect("creates temp dir");
    let command = sf_guest::launch::agent_command_with_goal_tools(
        "opencode",
        "test/model",
        &format!("http://{addr}/gateway"),
        &token,
        sf_proto::GatewayApi::OpenAiChat,
        None,
        true,
    )
    .expect("opencode command builds");
    let mut child = tokio::process::Command::new(&opencode)
        .args(&command.args)
        .envs(&command.env)
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawns opencode acp");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    stdin
        .write_all(
            format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": {"readTextFile": false, "writeTextFile": false},
                            "terminal": false,
                        },
                        "clientInfo": {"name": "sf-test", "version": "1.0"},
                    },
                })
            )
            .as_bytes(),
        )
        .await
        .expect("writes initialize");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(15), lines.next_line())
        .await
        .expect("initialize responds")
        .expect("initialize reads");
    stdin
        .write_all(
            format!(
                "{}\n",
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": {"cwd": dir.to_string_lossy(), "mcpServers": []},
                })
            )
            .as_bytes(),
        )
        .await
        .expect("writes session/new");
    let response = tokio::time::timeout(std::time::Duration::from_secs(15), lines.next_line())
        .await
        .expect("session/new responds")
        .expect("session/new reads");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while counter.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let _ = child.kill().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        counter.load(Ordering::SeqCst) > 0,
        "opencode did not call tools/list; session/new response was {response:?}"
    );
}

fn find_on_path(program: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[tokio::test]
async fn idle_limit_ends_agent_completed_and_reaps_fresh_computer() {
    let Some(env) = test_env().await else { return };
    create_pool(&env).await;
    let goal = create_goal(&env, json!({"name": "Idle", "visibility": "private"})).await;
    create_task(&env, goal, json!({"title": "Wait"})).await;
    let (status, agent) = send_json(
        &env.state,
        "POST",
        &format!("/v1/goals/{goal}/agents"),
        Some(&env.owner_key),
        Some(&json!({"task": 1, "model": "test/model"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "response was {agent}");
    let session: SessionId = agent["id"].as_str().expect("id").parse().expect("parses");
    let computer: Uuid = agent["computer_id"]
        .as_str()
        .expect("computer")
        .parse::<sf_core::ids::ComputerId>()
        .expect("computer parses")
        .as_uuid();
    env.state
        .sessions
        .set_status(session, SessionStatus::Idle)
        .await
        .expect("sets idle");
    let recent = OffsetDateTime::now_utc() - Duration::minutes(29);
    sqlx::query("UPDATE sessions SET idle_since = $2 WHERE id = $1")
        .bind(session.as_uuid())
        .bind(recent)
        .execute(env.db.pool())
        .await
        .expect("sets idle_since");
    let reaper = Reaper::new(
        Computers::new(env.db.clone()),
        Sessions::new(env.db.clone()),
        Arc::clone(&env.state.events),
        Arc::clone(&env.state.bus),
        env.state.hub.clone(),
    );
    assert_eq!(reaper.run_once().await.expect("reaps"), 0);
    assert_eq!(
        env.state
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .status,
        SessionStatus::Idle
    );

    let expired = OffsetDateTime::now_utc() - Duration::minutes(31);
    sqlx::query("UPDATE sessions SET idle_since = $2 WHERE id = $1")
        .bind(session.as_uuid())
        .bind(expired)
        .execute(env.db.pool())
        .await
        .expect("sets expired idle_since");
    assert_eq!(reaper.run_once().await.expect("reaps"), 1);
    assert_eq!(
        env.state
            .sessions
            .get(session)
            .await
            .expect("gets session")
            .expect("session exists")
            .status,
        SessionStatus::Completed
    );
    let task_status: String =
        sqlx::query_scalar("SELECT status FROM goal_tasks WHERE goal_id = $1 AND number = 1")
            .bind(goal.as_uuid())
            .fetch_one(env.db.pool())
            .await
            .expect("reads task status");
    assert_eq!(task_status, "in_review");
    let ended = wakeup_texts(&env, goal, "agent_ended").await;
    assert_eq!(ended.len(), 1);
    assert!(ended[0].contains("ended: completed"));
    let computer_state: String = sqlx::query_scalar("SELECT state FROM computers WHERE id = $1")
        .bind(computer)
        .fetch_one(env.db.pool())
        .await
        .expect("reads computer state");
    assert_eq!(computer_state, "destroyed");
}
