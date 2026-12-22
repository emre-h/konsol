//! Streamable-HTTP MCP server built on axum.
//!
//! The endpoint is a single `/mcp` route:
//! - `POST` accepts JSON-RPC requests and notifications (stateless, JSON
//!   responses, `202 Accepted` for notifications).
//! - `GET` returns `405 Method Not Allowed` (no server-initiated SSE stream).
//! - `DELETE` returns `204 No Content` (sessions are stateless).

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use konsol_core::{AppCommand, CommandBus};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::dispatch::{CallerContext, call_tool};
use crate::help::HELP_MD;
use crate::protocol::{
    ParsedMessage, RpcError, RpcRequest, negotiate_protocol_version, parse_message, raw_error,
    response_error, response_ok,
};
use crate::tools::{prompts_list, resources_list, tools_list};

/// Shared state of the HTTP server.
#[derive(Clone)]
pub struct McpState {
    pub bus: CommandBus,
    pub server_name: String,
    pub version: String,
    pub instructions: String,
    /// Session operator token for unscoped human/bridge MCP clients. `None`
    /// keeps legacy tokenless behavior (used by tests).
    pub operator_token: Option<String>,
}

impl McpState {
    pub fn new(bus: CommandBus, version: impl Into<String>) -> Self {
        Self {
            bus,
            server_name: "konsol".to_string(),
            version: version.into(),
            operator_token: None,
            instructions: "Konsol is a hybrid ACP+PTY terminal workspace with MCP-customisable sidebars. Call konsol_get_state first. Use ui_* tools to add widgets and action buttons to the left/right sidebars, action_invoke to press them, terminal_* and tab_* to drive terminals, and task_create/task_orchestrate/delegate_task/task_complete/task_verify/task_wait/worktree_*/worktree_merge/git_diff/permission_* to orchestrate structured coding-agent tasks (with roles, scopes, DAG depends_on, verification gates, ACP permissions and git worktrees). When connected via Konsol's per-task MCP URL (/mcp?task=<id>), your task/tab identity is resolved automatically. Read the konsol://help resource for the full guide.".to_string(),
        }
    }

    /// Require unscoped MCP HTTP callers to present this session's operator
    /// token (issued by `konsol mcp-bridge` / stored in `instance.json`).
    pub fn with_operator_token(mut self, token: Option<String>) -> Self {
        self.operator_token = token.filter(|t| !t.trim().is_empty());
        self
    }
}

/// Tool hooks carry whole tool results.
const HOOK_BODY_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
struct CallerQuery {
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    token: Option<String>,
    /// Hook endpoint: `none` asks for an empty 200 answer, because agents
    /// read a hook's response body as instructions.
    #[serde(default)]
    reply: Option<String>,
    /// Hook endpoint: event name for agents that do not send one.
    #[serde(default)]
    event: Option<String>,
}

fn extract_caller(
    query: &CallerQuery,
    headers: &HeaderMap,
    operator_token: Option<&str>,
) -> CallerContext {
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let task_id = query
        .task
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| header_str("x-konsol-task-id"));
    let tab_id = query
        .tab
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| header_str("x-konsol-tab-id"));
    let token = query
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| header_str("x-konsol-token"));
    let operator = if task_id.is_some() {
        false
    } else if let Some(expected) = operator_token {
        token.as_deref() == Some(expected)
    } else {
        // Legacy / unit-test mode: no operator token configured.
        token.is_none()
    };
    CallerContext {
        task_id,
        tab_id,
        token,
        operator,
    }
}

/// Build the axum router for the MCP and provider-hook endpoints.
pub fn router(state: McpState) -> Router {
    Router::new()
        .route(
            "/mcp",
            post(handle_post).get(handle_get).delete(handle_delete),
        )
        .route(
            "/hooks/event",
            post(handle_hook_event).layer(DefaultBodyLimit::max(HOOK_BODY_LIMIT)),
        )
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

/// Reject non-loopback browser origins (DNS rebinding protection).
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let lower = origin.to_ascii_lowercase();
    let Some((_, rest)) = lower.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let hostname = authority.split(':').next().unwrap_or("");
    matches!(hostname, "localhost" | "127.0.0.1" | "[::1]")
}

async fn handle_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
    )
        .into_response()
}

async fn handle_delete() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_hook_event(
    State(state): State<McpState>,
    Query(query): Query<CallerQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "forbidden origin").into_response();
    }
    let mut caller = extract_caller(&query, &headers, state.operator_token.as_deref());
    // Hook endpoint is provider-only; unscoped hook events are harmless status
    // updates, so allow legacy hook callers without an operator token.
    if caller.task_id.is_none() && caller.token.is_none() {
        caller.operator = true;
    }
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "error": format!("invalid hook json: {err}") }),
                );
            }
        }
    };
    let event = payload
        .get("event")
        .or_else(|| payload.get("hook_event_name"))
        .or_else(|| payload.get("hookEventName"))
        .or_else(|| payload.get("type"))
        .and_then(Value::as_str)
        .or(query.event.as_deref())
        .unwrap_or("notification")
        .to_string();
    let task = payload
        .get("task")
        .or_else(|| payload.get("task_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| caller.task_id.clone());
    let tab = payload
        .get("tab")
        .or_else(|| payload.get("tab_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| caller.tab_id.clone());
    let message = payload
        .get("message")
        .or_else(|| payload.get("notification"))
        .or_else(|| payload.get("reason"))
        .or_else(|| payload.get("last_assistant_message"))
        .or_else(|| payload.get("last-assistant-message"))
        .or_else(|| payload.get("tool_name"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let result = state
        .bus
        .call_as(
            caller,
            AppCommand::HookEvent {
                task,
                tab,
                event,
                message,
                payload: Some(payload),
            },
        )
        .await;
    if query.reply.as_deref() == Some("none") {
        if let Err(err) = &result {
            tracing::debug!("hook event not applied: {err}");
        }
        return StatusCode::OK.into_response();
    }
    match result {
        Ok(val) => json_response(StatusCode::OK, val),
        Err(err) => json_response(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": err.to_string() }),
        ),
    }
}

async fn handle_post(
    State(state): State<McpState>,
    Query(query): Query<CallerQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "forbidden origin").into_response();
    }
    let caller = extract_caller(&query, &headers, state.operator_token.as_deref());
    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                raw_error(Value::Null, -32700, format!("parse error: {err}")),
            );
        }
    };
    if value.is_array() {
        return json_response(
            StatusCode::BAD_REQUEST,
            raw_error(Value::Null, -32600, "batch requests are not supported"),
        );
    }
    match parse_message(value) {
        Ok(ParsedMessage::Request(req)) => {
            match handle_request(&state, req.clone(), &caller).await {
                Ok(result) => json_response(StatusCode::OK, response_ok(req.id, result)),
                Err(err) => json_response(StatusCode::OK, response_error(req.id, &err)),
            }
        }
        Ok(ParsedMessage::Notification { .. }) | Ok(ParsedMessage::Response(_)) => {
            StatusCode::ACCEPTED.into_response()
        }
        Err(err) => {
            let status = match err {
                RpcError::Parse(_) | RpcError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            json_response(status, response_error(Value::Null, &err))
        }
    }
}

async fn handle_request(
    state: &McpState,
    req: RpcRequest,
    caller: &CallerContext,
) -> Result<Value, RpcError> {
    match req.method.as_str() {
        "initialize" => {
            let requested = req.params.get("protocolVersion").and_then(Value::as_str);
            let version = negotiate_protocol_version(requested);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {
                    "tools": {"listChanged": false},
                    "resources": {"subscribe": false, "listChanged": false},
                    "prompts": {"listChanged": false}
                },
                "serverInfo": {"name": state.server_name, "version": state.version},
                "instructions": state.instructions
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::InvalidParams("tools/call requires params.name".into()))?;
            let args = req.params.get("arguments").cloned().unwrap_or(Value::Null);
            let result = call_tool(&state.bus, name, args, caller).await?;
            Ok(result.to_value())
        }
        "resources/list" => Ok(resources_list()),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "resources/read" => {
            let uri = req
                .params
                .get("uri")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::InvalidParams("resources/read requires params.uri".into())
                })?;
            read_resource(&state.bus, uri, caller).await
        }
        "prompts/list" => Ok(prompts_list()),
        "prompts/get" => Err(RpcError::InvalidParams("unknown prompt".into())),
        "logging/setLevel" => Ok(json!({})),
        other => Err(RpcError::MethodNotFound(format!(
            "unknown method '{other}'"
        ))),
    }
}

async fn read_resource(
    bus: &CommandBus,
    uri: &str,
    caller: &CallerContext,
) -> Result<Value, RpcError> {
    match uri {
        "konsol://state" => {
            let value = bus
                .call_as(caller.clone(), AppCommand::Snapshot)
                .await
                .map_err(|e| RpcError::Internal(e.to_string()))?;
            let text = serde_json::to_string_pretty(&value).unwrap_or_default();
            Ok(json!({
                "contents": [{"uri": uri, "mimeType": "application/json", "text": text}]
            }))
        }
        "konsol://help" => Ok(json!({
            "contents": [{"uri": uri, "mimeType": "text/markdown", "text": HELP_MD}]
        })),
        other => Err(RpcError::ResourceNotFound(other.to_string())),
    }
}

/// A running HTTP server bound to an ephemeral or configured port.
pub struct RunningServer {
    pub url: String,
    pub port: u16,
    pub task: tokio::task::JoinHandle<()>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl RunningServer {
    /// Gracefully stop the HTTP server and release its listening socket.
    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let mut handle = self.task;
        if tokio::time::timeout(std::time::Duration::from_secs(1), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
    }
}

/// Start the MCP server. If the preferred port is taken, the next 20 ports
/// are tried, then an OS-assigned port is used.
pub async fn serve(
    state: McpState,
    host: &str,
    preferred_port: u16,
) -> anyhow::Result<RunningServer> {
    let mut listener: Option<TcpListener> = None;
    let mut last_err: Option<std::io::Error> = None;
    for offset in 0..=20u16 {
        let port = preferred_port.saturating_add(offset);
        match TcpListener::bind((host, port)).await {
            Ok(l) => {
                listener = Some(l);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                last_err = Some(err);
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }
    let listener = match listener {
        Some(l) => l,
        None => TcpListener::bind((host, 0)).await.map_err(|e| {
            anyhow::anyhow!(
                "failed to bind MCP server on {host}: {e} (previous error: {:?})",
                last_err
            )
        })?,
    };
    let port = listener.local_addr()?.port();
    let url_host = match host {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" => "[::1]".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    let url = format!("http://{url_host}:{port}/mcp");
    let app = router(state);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        if let Err(err) = server.await {
            tracing::error!("MCP server stopped: {err}");
        }
    });
    Ok(RunningServer {
        url,
        port,
        task,
        shutdown: Some(shutdown_tx),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use konsol_core::CommandError;
    use tower::ServiceExt;

    fn mock_bus() -> CommandBus {
        let (bus, mut rx) = CommandBus::channel(16);
        tokio::spawn(async move {
            while let Some(env) = rx.recv().await {
                let res = match env.command {
                    AppCommand::Snapshot => Ok(json!({"tabs": [{"id": "tab-1"}], "tasks": []})),
                    AppCommand::Notify { message, .. } => Ok(json!({"notified": message})),
                    AppCommand::TabClose { tab } => {
                        Err(CommandError::new(format!("cannot close {tab}")))
                    }
                    AppCommand::TaskComplete { task, summary, .. } => {
                        Ok(json!({"task": task, "summary": summary}))
                    }
                    AppCommand::HookEvent {
                        task,
                        event,
                        message,
                        ..
                    } => Ok(json!({"ok": true, "task": task, "event": event, "message": message})),
                    _ => Err(CommandError::new("unsupported in mock")),
                };
                let _ = env.reply.send(res);
            }
        });
        bus
    }

    fn test_app() -> Router {
        router(McpState::new(mock_bus(), "0.0.0-test"))
    }

    async fn post(app: Router, body: Value) -> (StatusCode, Value) {
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    #[tokio::test]
    async fn initialize_negotiates_and_advertises_capabilities() {
        let (status, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(body["result"]["serverInfo"]["name"], "konsol");
        assert!(body["result"]["capabilities"]["tools"].is_object());
        assert!(
            body["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("konsol_get_state")
        );
    }

    #[tokio::test]
    async fn notification_gets_202_without_body() {
        let (status, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(body.is_null());
    }

    #[tokio::test]
    async fn tools_list_matches_definition_count() {
        let (status, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tools = body["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), crate::tools::all_tools().len());
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for expected in [
            "konsol_get_state",
            "ui_add_widget",
            "action_invoke",
            "terminal_wait",
            "task_orchestrate",
            "worktree_create",
            "git_diff",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
    }

    #[tokio::test]
    async fn tools_call_returns_structured_content_and_tool_errors() {
        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"konsol_get_state","arguments":{}}}),
        )
        .await;
        assert_eq!(body["result"]["isError"], json!(false));
        assert_eq!(
            body["result"]["structuredContent"]["tabs"][0]["id"],
            "tab-1"
        );

        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"notify","arguments":{"message":"hi"}}}),
        )
        .await;
        assert_eq!(body["result"]["structuredContent"]["notified"], "hi");

        // Runtime failure -> in-band tool error.
        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"tab_close","arguments":{"tab":"tab-9"}}}),
        )
        .await;
        assert_eq!(body["result"]["isError"], json!(true));
        assert!(
            body["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cannot close tab-9")
        );

        // Bad arguments -> JSON-RPC invalid params.
        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"notify","arguments":{}}}),
        )
        .await;
        assert_eq!(body["error"]["code"], json!(-32602));

        // Unknown tool -> JSON-RPC invalid params.
        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"nope","arguments":{}}}),
        )
        .await;
        assert_eq!(body["error"]["code"], json!(-32602));
    }

    #[tokio::test]
    async fn resources_and_unknown_methods() {
        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"konsol://help"}}),
        )
        .await;
        assert!(
            body["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Sidebar widgets")
        );

        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"konsol://missing"}}),
        )
        .await;
        assert_eq!(body["error"]["code"], json!(-32002));

        let (_, body) = post(
            test_app(),
            json!({"jsonrpc":"2.0","id":10,"method":"does/not/exist"}),
        )
        .await;
        assert_eq!(body["error"]["code"], json!(-32601));
    }

    #[tokio::test]
    async fn http_edge_cases() {
        let app = test_app();
        let res = app
            .clone()
            .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("origin", "http://evil.example")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from("{not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn caller_identity_and_hooks_endpoint_work() {
        let app = test_app();
        // Calling task_complete without `task` fills it from `?task=task-7`.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp?task=task-7&tab=tab-2")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 11,
                            "method": "tools/call",
                            "params": {
                                "name": "task_complete",
                                "arguments": { "summary": "implemented feature" }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["result"]["structuredContent"]["task"], "task-7");
        assert_eq!(
            body["result"]["structuredContent"]["summary"],
            "implemented feature"
        );

        // Provider hook endpoint routes Claude/Codex hook events.
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/hooks/event?task=task-7")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "hook_event_name": "Stop", "message": "turn finished" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["task"], "task-7");
        assert_eq!(body["event"], "Stop");
    }
    #[test]
    fn operator_token_required_for_unscoped_mcp_callers() {
        let headers = HeaderMap::new();
        let anonymous = extract_caller(&CallerQuery::default(), &headers, Some("secret-token"));
        assert!(
            !anonymous.operator,
            "unscoped request without token is not admin"
        );
        assert_eq!(anonymous.token, None);

        let operator = extract_caller(
            &CallerQuery {
                token: Some("secret-token".into()),
                ..Default::default()
            },
            &headers,
            Some("secret-token"),
        );
        assert!(operator.operator);

        let wrong = extract_caller(
            &CallerQuery {
                token: Some("wrong".into()),
                ..Default::default()
            },
            &headers,
            Some("secret-token"),
        );
        assert!(!wrong.operator);
        assert_eq!(wrong.token.as_deref(), Some("wrong"));

        // A per-task token never grants operator privileges even if it equals
        // the operator token string; task identity always wins.
        let task = extract_caller(
            &CallerQuery {
                task: Some("task-1".into()),
                token: Some("secret-token".into()),
                ..Default::default()
            },
            &headers,
            Some("secret-token"),
        );
        assert!(!task.operator);
        assert_eq!(task.task_id.as_deref(), Some("task-1"));

        // Legacy/test mode without a configured operator token.
        let legacy = extract_caller(&CallerQuery::default(), &headers, None);
        assert!(legacy.operator);
    }
}
