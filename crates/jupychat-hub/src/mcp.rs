use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use jupychat_wire::{
    clamp_wait, cli_tools, is_id, is_token, jupyter_tools, local_tools, normalize_content,
    truncate_utf8, JobError, RpcRequest, RpcResponse, RunnerProfile, ToolDefinition, INSTRUCTIONS,
    JOB_RESULT_CAP_MS, PROTOCOL_VERSION, SERVER_NAME, SERVER_TITLE, SERVER_VERSION,
};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::guard::chrono_now_ms;
use crate::handlers::AppState;
use crate::relay::{CallOutcome, Relay};

const OFFLINE_TEXT: &str = "Runner offline: no browser tab or CLI runner is connected to this pair. \
Ask the user to open the runner page and click Pair (or start `jupychat run`); nothing was executed.";

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub async fn handle_mcp_bearer(
    State(state): State<Arc<AppState>>,
    Path(pair_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or("");
    handle_mcp_inner(state, pair_id, token.to_string(), body).await
}

pub async fn handle_mcp_path(
    State(state): State<Arc<AppState>>,
    Path((pair_id, token)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    handle_mcp_inner(state, pair_id, token, body).await
}

async fn handle_mcp_inner(
    state: Arc<AppState>,
    pair_id: String,
    token: String,
    body: Bytes,
) -> Response {
    if !is_id(&pair_id) || !is_token(&token) {
        return unauthorized();
    }
    let ok = state
        .store
        .verify_mcp(&pair_id, &token)
        .await
        .unwrap_or(false);
    if !ok {
        state
            .metrics
            .auth_failed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return unauthorized();
    }

    let req: RpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::OK,
                Json(RpcResponse::err(None, -32700, "parse error")),
            )
                .into_response();
        }
    };

    match req.method.as_str() {
        "initialize" => (
            StatusCode::OK,
            Json(RpcResponse::ok(
                req.id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION,
                        "title": SERVER_TITLE,
                    },
                    "instructions": INSTRUCTIONS,
                }),
            )),
        )
            .into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "ping" => (StatusCode::OK, Json(RpcResponse::ok(req.id, json!({})))).into_response(),
        "tools/list" => {
            let tools = effective_tools(&state.relay, &pair_id);
            (
                StatusCode::OK,
                Json(RpcResponse::ok(req.id, json!({ "tools": tools }))),
            )
                .into_response()
        }
        "tools/call" => {
            let params = req.params.unwrap_or(jupychat_wire::RpcParams {
                name: String::new(),
                arguments: Map::new(),
            });
            let cancel_token = CancellationToken::new();
            let _drop_guard = CancelOnDrop(cancel_token.clone());
            let result = tools_call(&state, &pair_id, &params.name, params.arguments, cancel_token).await;
            (StatusCode::OK, Json(RpcResponse::ok(req.id, result))).into_response()
        }
        other => (
            StatusCode::OK,
            Json(RpcResponse::err(
                req.id,
                -32601,
                format!("method not found: {other}"),
            )),
        )
            .into_response(),
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer realm=\"jupy.chat\"")],
        "unauthorized",
    )
        .into_response()
}

fn effective_tools(relay: &Relay, pair_id: &str) -> Vec<ToolDefinition> {
    let status = relay.runner_status(pair_id);
    if status.online && status.profile != RunnerProfile::Jupyter {
        let mut out = local_tools();
        if !status.tools.is_empty() {
            out.extend(status.tools);
        } else if status.profile == RunnerProfile::Cli {
            out.extend(cli_tools(false));
        }
        return out;
    }
    jupyter_tools()
}

async fn tools_call(
    state: &AppState,
    pair_id: &str,
    name: &str,
    args: Map<String, Value>,
    cancel_token: CancellationToken,
) -> Value {
    match name {
        "site_info" => return site_info(state, pair_id, cancel_token).await,
        "job_result" => return present(job_result(state, pair_id, &args, cancel_token).await),
        "job_cancel" => return job_cancel(state, pair_id, &args),
        _ => {}
    }

    let tools = effective_tools(&state.relay, pair_id);
    let Some(spec) = tools.into_iter().find(|t| t.name == name) else {
        return error_result("invalid_argument", &format!("unknown tool: {name}"), None);
    };

    let default_wait = if spec.run_wait || name == "cell_run" || name == "notebook_run_all" {
        state.cfg.run_wait_ms
    } else {
        state.cfg.default_wait_ms
    };
    let wait_ms = match args.get("wait_ms").and_then(Value::as_f64) {
        Some(v) => clamp_wait(v, default_wait, state.cfg.max_wait_ms),
        None => default_wait,
    };

    let idem_key = args
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut forward = Map::new();
    for (k, v) in args {
        if k == "idempotency_key" || k == "wait_ms" {
            continue;
        }
        forward.insert(k, v);
    }

    let outcome = state
        .relay
        .call(pair_id, name, forward, wait_ms, &idem_key, cancel_token)
        .await;
    present(outcome)
}

async fn site_info(state: &AppState, pair_id: &str, cancel_token: CancellationToken) -> Value {
    let status = state.relay.runner_status(pair_id);
    let pending = state.relay.pending_count(pair_id);
    let runner_page = if state.cfg.runner_url.is_empty() {
        Value::Null
    } else {
        Value::String(state.cfg.runner_url.clone())
    };
    let runner_label = if status.label.is_empty() {
        Value::Null
    } else {
        Value::String(status.label.clone())
    };

    let mut structured = Map::new();
    structured.insert("ok".into(), Value::Bool(true));
    structured.insert("runner_online".into(), Value::Bool(status.online));
    structured.insert("runner".into(), runner_label);
    structured.insert("runner_page".into(), runner_page);
    structured.insert("pair_id".into(), Value::String(pair_id.to_string()));
    structured.insert("pending_jobs".into(), json!(pending));
    structured.insert("profile".into(), json!(status.profile));

    let mut lines = vec![format!("runner_online: {}", status.online)];
    if !status.label.is_empty() {
        lines.push(format!("runner: {}", status.label));
    }
    if !state.cfg.runner_url.is_empty() {
        lines.push(format!("runner_page: {}", state.cfg.runner_url));
    }
    lines.push(format!("pair_id: {pair_id}"));
    if let Some(last_seen) = status.last_seen_ms {
        let ago = (chrono_now_ms() - last_seen).max(0);
        lines.push(format!("runner_last_seen_ms_ago: {ago}"));
    }
    lines.push(format!("runners: {}", status.count));

    if status.online {
        let r = state
            .relay
            .call(pair_id, "site_info", Map::new(), 2_500, "", cancel_token)
            .await;
        if r.status == "ok" {
            if let Some(r_struct) = r.structured {
                for key in [
                    "default_kernel",
                    "kernels",
                    "notebook",
                    "cells",
                    "kernel",
                    "kernel_status",
                    "workspace",
                    "allow_exec",
                ] {
                    if let Some(v) = r_struct.get(key) {
                        structured.insert(key.to_string(), v.clone());
                    }
                }
                if let Some(dk) = r_struct.get("default_kernel").and_then(Value::as_str) {
                    if !dk.is_empty() {
                        lines.push(format!("default_kernel: {dk}"));
                    }
                }
                if let Some(nb) = r_struct.get("notebook").and_then(Value::as_str) {
                    if !nb.is_empty() {
                        lines.push(format!("notebook: {nb}"));
                    } else {
                        lines.push("notebook: (none open)".into());
                    }
                } else if let Some(ws) = r_struct.get("workspace").and_then(Value::as_str) {
                    lines.push(format!("workspace: {ws}"));
                }
            }
        }
    } else {
        lines.push(String::new());
        lines.push(OFFLINE_TEXT.to_string());
    }

    json!({
        "content": [{ "type": "text", "text": lines.join("\n") }],
        "structuredContent": structured,
        "isError": false,
    })
}

async fn job_result(
    state: &AppState,
    pair_id: &str,
    args: &Map<String, Value>,
    cancel_token: CancellationToken,
) -> CallOutcome {
    let id = args.get("job_id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return CallOutcome::error("invalid_argument", "missing job_id");
    }
    let Some(job) = state.relay.get_job(pair_id, id) else {
        return CallOutcome::error("job_unknown", format!("unknown job_id: {id}"));
    };
    let wait_ms = match args.get("wait_ms").and_then(Value::as_f64) {
        Some(v) => clamp_wait(v, 15_000, JOB_RESULT_CAP_MS),
        None => 15_000,
    };
    state.relay.await_job(job, wait_ms, cancel_token).await
}

fn job_cancel(state: &AppState, pair_id: &str, args: &Map<String, Value>) -> Value {
    let id = args.get("job_id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return error_result("invalid_argument", "missing job_id", None);
    }
    if !state.relay.cancel_job(pair_id, id) {
        return error_result("job_unknown", &format!("unknown job_id: {id}"), None);
    }
    json!({
        "content": [{ "type": "text", "text": format!("job {id} cancelled") }],
        "structuredContent": { "ok": true, "job_id": id },
        "isError": false,
    })
}

fn present(o: CallOutcome) -> Value {
    match o.status.as_str() {
        "offline" => error_result(
            "runner_offline",
            OFFLINE_TEXT,
            Some("Open the runner page and click Pair (or start `jupychat run`)."),
        ),
        "running" => json!({
            "content": [{
                "type": "text",
                "text": format!("Still running (job_id {}). Call job_result with this id; do not re-run the cell.", o.job_id)
            }],
            "structuredContent": { "ok": true, "status": "running", "job_id": o.job_id },
            "isError": false,
        }),
        "error" | "cancelled" => {
            let err = o.err.unwrap_or_else(|| JobError::new("error", "error"));
            let mut content = normalize_content(o.content.as_deref());
            let has_non_empty_text = content.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("text")
                    && item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(|s| !s.trim().is_empty() && s != "(no output)")
                        .unwrap_or(false)
            });
            if !has_non_empty_text {
                let text = match &err.hint {
                    Some(h) if !h.is_empty() => format!("{}\n{}", err.message, h),
                    _ => err.message.clone(),
                };
                if content.len() == 1
                    && content[0].get("text").and_then(Value::as_str) == Some("(no output)")
                {
                    content[0] = json!({ "type": "text", "text": truncate_utf8(&text, 32_000) });
                } else {
                    content.insert(0, json!({ "type": "text", "text": truncate_utf8(&text, 32_000) }));
                }
            }
            json!({
                "content": content,
                "structuredContent": { "ok": false, "error": err },
                "isError": true,
            })
        }
        _ => {
            let mut structured = Map::new();
            structured.insert("ok".into(), Value::Bool(true));
            structured.insert("job_id".into(), Value::String(o.job_id));
            if let Some(extra) = o.structured {
                for (k, v) in extra {
                    structured.insert(k, v);
                }
            }
            json!({
                "content": normalize_content(o.content.as_deref()),
                "structuredContent": structured,
                "isError": false,
            })
        }
    }
}

fn error_result(code: &str, message: &str, hint: Option<&str>) -> Value {
    let text = match hint {
        Some(h) if !h.is_empty() => format!("{message}\n{h}"),
        _ => message.to_string(),
    };
    let mut err = Map::new();
    err.insert("code".into(), Value::String(code.into()));
    err.insert("message".into(), Value::String(message.into()));
    if let Some(h) = hint.filter(|h| !h.is_empty()) {
        err.insert("hint".into(), Value::String(h.into()));
    }
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "ok": false, "error": err },
        "isError": true,
    })
}
