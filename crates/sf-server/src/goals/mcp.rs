//! Minimal MCP over Streamable HTTP for the goal board.

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use sf_db::GoalStatus;
use time::OffsetDateTime;
use tracing::error;

use super::{
    GoalMcpState,
    tools::{self, ToolCaller, ToolError},
};

const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
const HEADER_PROTOCOL_VERSIONS: [&str; 4] =
    ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

fn json_response(status: StatusCode, value: &Value) -> Response {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn rpc_error(status: StatusCode, code: i64, message: &str) -> Response {
    json_response(
        status,
        &json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": code, "message": message},
        }),
    )
}

fn rpc_result(id: Value, result: Value) -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
}

fn rpc_error_with_id(id: Value, code: i64, message: &str) -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }),
    )
}

fn accepted() -> Response {
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut pieces = value.split_whitespace();
    let scheme = pieces.next()?;
    let token = pieces.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") || pieces.next().is_some() {
        return None;
    }
    Some(token)
}

async fn authenticate(state: &GoalMcpState, headers: &HeaderMap) -> Result<ToolCaller, Response> {
    let Some(token) = bearer_token(headers) else {
        return Err(rpc_error(
            StatusCode::UNAUTHORIZED,
            -32001,
            "missing session token",
        ));
    };
    let session_id = match state.signer.verify(token, OffsetDateTime::now_utc()) {
        Ok(session_id) => session_id,
        Err(_) => {
            return Err(rpc_error(
                StatusCode::UNAUTHORIZED,
                -32001,
                "invalid or expired session token",
            ));
        }
    };
    let session = match state.state.sessions.get(session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return Err(rpc_error(
                StatusCode::UNAUTHORIZED,
                -32001,
                "unknown session",
            ));
        }
        Err(error) => {
            error!(session_id = %session_id, error = %error, "failed to load session for goal tools");
            return Err(rpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                -32603,
                "internal error",
            ));
        }
    };
    if session.status.is_terminal() {
        return Err(rpc_error(
            StatusCode::FORBIDDEN,
            -32003,
            "session has ended",
        ));
    }
    let extras = match state.state.sessions.extras(session_id).await {
        Ok(extras) => extras.unwrap_or_default(),
        Err(error) => {
            error!(session_id = %session_id, error = %error, "failed to load session extras for goal tools");
            return Err(rpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                -32603,
                "internal error",
            ));
        }
    };
    let (Some(goal_id), Some(role)) = (extras.goal_id, extras.goal_role) else {
        return Err(rpc_error(
            StatusCode::FORBIDDEN,
            -32003,
            "session does not belong to a goal",
        ));
    };
    let goal = match state.state.goal_store().get(session.org_id, goal_id).await {
        Ok(Some(goal)) => goal,
        Ok(None) => {
            return Err(rpc_error(StatusCode::NOT_FOUND, -32004, "goal not found"));
        }
        Err(error) => {
            error!(goal_id = %goal_id, error = %error, "failed to load goal for goal tools");
            return Err(rpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                -32603,
                "internal error",
            ));
        }
    };
    if goal.status == GoalStatus::Archived {
        return Err(rpc_error(StatusCode::FORBIDDEN, -32003, "goal is archived"));
    }
    Ok(ToolCaller {
        session_id,
        role,
        org: session.org_id,
        goal,
        requested_by: extras.requested_by,
        task_number: extras.goal_task_number,
        task_id: extras.goal_task_id,
        model: session.model,
        computer_id: session.computer_id,
        created_by: session.created_by,
    })
}

fn protocol_version(params: &Value) -> Result<String, Response> {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            rpc_error(
                StatusCode::BAD_REQUEST,
                -32602,
                "protocolVersion is required",
            )
        })?;
    if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        Ok(requested.to_owned())
    } else {
        Ok(LATEST_PROTOCOL_VERSION.to_owned())
    }
}

fn initialize_result(version: String) -> Value {
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": {},
        },
        "serverInfo": {
            "name": "software-factories",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "Read the goal board with board_read before changing it.",
    })
}

/// Handles one JSON-RPC POST to the MCP endpoint.
pub(crate) async fn post(
    State(state): State<GoalMcpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let caller = match authenticate(&state, &headers).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Some(value) = headers.get("mcp-protocol-version") {
        let valid = value
            .to_str()
            .ok()
            .is_some_and(|version| HEADER_PROTOCOL_VERSIONS.contains(&version));
        if !valid {
            return rpc_error(
                StatusCode::BAD_REQUEST,
                -32600,
                "unsupported protocol version",
            );
        }
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return rpc_error(StatusCode::BAD_REQUEST, -32700, "parse error");
        }
    };
    let Some(object) = request.as_object() else {
        return rpc_error(StatusCode::BAD_REQUEST, -32600, "invalid request");
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return rpc_error(StatusCode::BAD_REQUEST, -32600, "invalid request");
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return rpc_error(StatusCode::BAD_REQUEST, -32600, "invalid request");
    };
    let id = object.get("id").cloned();
    if id.is_none() || id.as_ref().is_some_and(Value::is_null) {
        if method == "notifications/initialized" || method.starts_with("notifications/") {
            return accepted();
        }
        return rpc_error(StatusCode::BAD_REQUEST, -32600, "invalid request");
    }
    let id = id.unwrap_or(Value::Null);
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => match protocol_version(&params) {
            Ok(version) => rpc_result(id, initialize_result(version)),
            Err(response) => response,
        },
        "ping" => rpc_result(id, json!({})),
        "notifications/initialized" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools": tools::definitions(caller.role)})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str);
            let Some(name) = name else {
                return rpc_error_with_id(id, -32602, "tool name is required");
            };
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            match tools::call(&state.state, &caller, name, arguments).await {
                Ok(text) => rpc_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": text}],
                        "isError": false,
                    }),
                ),
                Err(ToolError::Unknown(name)) => {
                    rpc_error_with_id(id, -32602, &format!("unknown tool: {name}"))
                }
                Err(ToolError::Failed(message)) => rpc_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": message}],
                        "isError": true,
                    }),
                ),
            }
        }
        _ => rpc_error_with_id(id, -32601, "method not found"),
    }
}

/// Answers GET with 405 because this endpoint does not open an SSE stream.
pub(crate) async fn get(State(state): State<GoalMcpState>, headers: HeaderMap) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    rpc_error(StatusCode::METHOD_NOT_ALLOWED, -32600, "method not allowed")
}

/// Answers DELETE with 405 because this endpoint has no session to terminate.
pub(crate) async fn delete(State(state): State<GoalMcpState>, headers: HeaderMap) -> Response {
    if let Err(response) = authenticate(&state, &headers).await {
        return response;
    }
    rpc_error(StatusCode::METHOD_NOT_ALLOWED, -32600, "method not allowed")
}
