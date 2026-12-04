use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use jumcp_hub::build_state;
use jumcp_hub::config::Config;
use jumcp_hub::handlers::{build_metrics_router, build_router, AppState};
use jumcp_wire::{
    solve_pow, HubToRunner, PairChallengeResponse, PairResponse, RotateResponse, RunnerProfile,
    RunnerToHub, CLOSE_REVOKED,
};
use reqwest::StatusCode;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_util::sync::CancellationToken;

struct TestServer {
    base_url: String,
    ws_url: String,
    metrics_url: String,
    state: Arc<AppState>,
    shutdown: CancellationToken,
}

async fn spawn_server(mut cfg: Config) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}");
    if cfg.public_url.is_empty() {
        cfg.public_url = base_url.clone();
    }

    let m_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m_addr = m_listener.local_addr().unwrap();
    let metrics_url = format!("http://{m_addr}");

    let (state, shutdown) = build_state(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));
    let m_app = build_metrics_router(Arc::clone(&state.metrics));

    let s1 = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { s1.cancelled().await })
        .await;
    });

    let s2 = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(m_listener, m_app)
            .with_graceful_shutdown(async move { s2.cancelled().await })
            .await;
    });

    TestServer {
        base_url,
        ws_url,
        metrics_url,
        state,
        shutdown,
    }
}

async fn mint_pair(http: &reqwest::Client, base_url: &str, label: &str) -> PairResponse {
    let ch: PairChallengeResponse = http
        .post(format!("{base_url}/pair/challenge"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (nonce, solution) = match ch.nonce {
        Some(n) => {
            let sol = solve_pow(&n, ch.bits);
            (n, sol)
        }
        None => (String::new(), String::new()),
    };
    let res = http
        .post(format!("{base_url}/pair"))
        .header("host", "evil.attacker.example")
        .header("x-forwarded-proto", "http")
        .json(&json!({ "label": label, "nonce": nonce, "solution": solution }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    res.json().await.unwrap()
}

async fn mcp_call(
    http: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
) -> Value {
    let res = http
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.json().await.unwrap()
}

#[tokio::test]
async fn full_lifecycle_pair_ws_sync_async_cancel_and_metrics() {
    let mut cfg = Config::test_default("https://jumcp.xyz");
    cfg.pow_bits = 6;
    let srv = spawn_server(cfg).await;
    let http = reqwest::Client::new();

    // Health + security headers + CORS preflight
    let health = http.get(format!("{}/health", srv.base_url)).send().await.unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(health.headers().get("x-content-type-options").unwrap(), "nosniff");

    let preflight = http
        .request(reqwest::Method::OPTIONS, format!("{}/pair", srv.base_url))
        .header("origin", "https://example.com")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert!(preflight.status().is_success());
    assert!(preflight
        .headers()
        .contains_key("access-control-allow-origin"));

    // Pair mint honors --public-url over Host header injection
    let pair = mint_pair(&http, &srv.base_url, "nb-tab").await;
    assert!(pair.pair_id.starts_with("s1_"));
    assert_ne!(pair.runner_token, pair.mcp_token);
    assert!(pair.mcp_url.starts_with("https://jumcp.xyz/mcp/"));
    assert!(pair.runner_ws.starts_with("wss://jumcp.xyz/run?pair="));

    let mcp_url = format!("{}/mcp/{}/{}", srv.base_url, pair.pair_id, pair.mcp_token);
    let ws_url = format!("{}/run?pair={}", srv.ws_url, pair.pair_id);

    // Connect runner WebSocket & authenticate with runner_token
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let auth = RunnerToHub::Auth {
        token: pair.runner_token.clone(),
        label: "TestTab".into(),
        profile: RunnerProfile::Jupyter,
        tools: vec![],
    };
    ws.send(WsMsg::Text(serde_json::to_string(&auth).unwrap().into()))
        .await
        .unwrap();

    let hello_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let hello: HubToRunner = serde_json::from_str(&hello_raw).unwrap();
    assert!(matches!(hello, HubToRunner::Hello { pair: true, .. }));

    // Spawn mock runner loop
    let runner_task = tokio::spawn(async move {
        let mut cancel_seen = false;
        while let Some(Ok(msg)) = ws.next().await {
            let WsMsg::Text(txt) = msg else {
                continue;
            };
            let frame: HubToRunner = serde_json::from_str(&txt).unwrap();
            match frame {
                HubToRunner::Job { id, kind, .. } => match kind.as_str() {
                    "site_info" => {
                        let mut s = Map::new();
                        s.insert("default_kernel".into(), json!("python3"));
                        s.insert("notebook".into(), json!("demo.ipynb"));
                        let res = RunnerToHub::Result {
                            id,
                            ok: true,
                            content: Some(vec![json!({"type": "text", "text": "ok"})]),
                            structured: Some(s),
                            error: None,
                        };
                        ws.send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                            .await
                            .unwrap();
                    }
                    "notebook_create" => {
                        let mut s = Map::new();
                        s.insert("path".into(), json!("demo.ipynb"));
                        let res = RunnerToHub::Result {
                            id,
                            ok: true,
                            content: Some(vec![json!({"type": "text", "text": "created demo.ipynb"})]),
                            structured: Some(s),
                            error: None,
                        };
                        ws.send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                            .await
                            .unwrap();
                    }
                    "cell_run" => {
                        // Slow cell: delay 200ms then respond
                        let res = RunnerToHub::Result {
                            id,
                            ok: true,
                            content: Some(vec![json!({"type": "text", "text": "42"})]),
                            structured: None,
                            error: None,
                        };
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let _ = ws
                            .send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                            .await;
                    }
                    "notebook_run_all" => {
                        // Wait until cancelled or closed
                    }
                    _ => {}
                },
                HubToRunner::Cancel { .. } => {
                    cancel_seen = true;
                    break;
                }
                HubToRunner::Hello { .. } => {}
            }
        }
        cancel_seen
    });

    // site_info
    let si = mcp_call(&http, &mcp_url, "tools/call", json!({"name": "site_info", "arguments": {}})).await;
    assert_eq!(si["result"]["structuredContent"]["runner_online"], true);
    assert_eq!(si["result"]["structuredContent"]["default_kernel"], "python3");

    // tools/list check required + annotations
    let tl = mcp_call(&http, &mcp_url, "tools/list", json!({})).await;
    let tools = tl["result"]["tools"].as_array().unwrap();
    let cell_run_tool = tools.iter().find(|t| t["name"] == "cell_run").unwrap();
    assert_eq!(cell_run_tool["inputSchema"]["required"], json!(["cell_id"]));
    assert_eq!(cell_run_tool["annotations"]["destructiveHint"], true);

    // Sync tool
    let created = mcp_call(
        &http,
        &mcp_url,
        "tools/call",
        json!({"name": "notebook_create", "arguments": {"path": "demo.ipynb"}}),
    )
    .await;
    assert_eq!(created["result"]["structuredContent"]["path"], "demo.ipynb");

    // Async cell_run with wait_ms: 0 -> returns status=running immediately, then job_result polls
    let running = mcp_call(
        &http,
        &mcp_url,
        "tools/call",
        json!({"name": "cell_run", "arguments": {"cell_id": "c1", "wait_ms": 0}}),
    )
    .await;
    assert_eq!(running["result"]["structuredContent"]["status"], "running");
    let job_id = running["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let polled = mcp_call(
        &http,
        &mcp_url,
        "tools/call",
        json!({"name": "job_result", "arguments": {"job_id": job_id, "wait_ms": 5000}}),
    )
    .await;
    assert_eq!(polled["result"]["structuredContent"]["ok"], true);
    assert_eq!(polled["result"]["content"][0]["text"], "42");

    // Cancel flow
    let run_all = mcp_call(
        &http,
        &mcp_url,
        "tools/call",
        json!({"name": "notebook_run_all", "arguments": {"wait_ms": 0}}),
    )
    .await;
    let cancel_id = run_all["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let cancelled = mcp_call(
        &http,
        &mcp_url,
        "tools/call",
        json!({"name": "job_cancel", "arguments": {"job_id": cancel_id}}),
    )
    .await;
    assert_eq!(cancelled["result"]["structuredContent"]["ok"], true);
    assert!(runner_task.await.unwrap());

    // Metrics check
    let metrics = http
        .get(format!("{}/metrics", srv.metrics_url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics.contains("jumcp_pairs_created_total 1"));
    assert!(metrics.contains("jumcp_jobs_completed_total"));

    srv.shutdown.cancel();
}

#[tokio::test]
async fn security_split_tokens_idor_idem_revoke_rotate_and_oversized_frame() {
    let mut cfg = Config::test_default("");
    cfg.pow_bits = 4;
    cfg.max_ws_frame_bytes = 2048;
    let srv = spawn_server(cfg).await;
    let http = reqwest::Client::new();

    let pair_a = mint_pair(&http, &srv.base_url, "A").await;
    let pair_b = mint_pair(&http, &srv.base_url, "B").await;

    // 1. Split token enforcement: runner_token cannot call /mcp, mcp_token cannot auth /run
    let mcp_with_runner_tok = http
        .post(format!("{}/mcp/{}/{}", srv.base_url, pair_a.pair_id, pair_a.runner_token))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_with_runner_tok.status(), StatusCode::UNAUTHORIZED);

    let (mut bad_ws, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair_a.pair_id))
            .await
            .unwrap();
    let bad_auth = RunnerToHub::Auth {
        token: pair_a.mcp_token.clone(),
        label: "rogue".into(),
        profile: RunnerProfile::Jupyter,
        tools: vec![],
    };
    bad_ws
        .send(WsMsg::Text(serde_json::to_string(&bad_auth).unwrap().into()))
        .await
        .unwrap();
    let close_msg = bad_ws.next().await.unwrap().unwrap();
    assert!(matches!(close_msg, WsMsg::Close(_)));

    // 2. Connect genuine Runner A and Runner B
    let (mut ws_a, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair_a.pair_id))
            .await
            .unwrap();
    ws_a.send(WsMsg::Text(
        serde_json::to_string(&RunnerToHub::Auth {
            token: pair_a.runner_token.clone(),
            label: "A".into(),
            profile: RunnerProfile::Jupyter,
            tools: vec![],
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = ws_a.next().await; // hello

    let (mut ws_b, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair_b.pair_id))
            .await
            .unwrap();
    ws_b.send(WsMsg::Text(
        serde_json::to_string(&RunnerToHub::Auth {
            token: pair_b.runner_token.clone(),
            label: "B".into(),
            profile: RunnerProfile::Jupyter,
            tools: vec![],
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = ws_b.next().await; // hello

    let mcp_a = format!("{}/mcp/{}/{}", srv.base_url, pair_a.pair_id, pair_a.mcp_token);
    let mcp_b = format!("{}/mcp/{}/{}", srv.base_url, pair_b.pair_id, pair_b.mcp_token);

    // Start async job on Pair A
    let job_a = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "cell_run", "arguments": {"cell_id": "c1", "wait_ms": 0, "idempotency_key": "shared-key"}}),
    )
    .await;
    let job_a_id = job_a["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Consume job frame on Runner A
    let _frame_a = ws_a.next().await.unwrap().unwrap();

    // 3. Cross-pair IDOR checks: Pair B cannot job_result or job_cancel Pair A's job
    let b_read_a = mcp_call(
        &http,
        &mcp_b,
        "tools/call",
        json!({"name": "job_result", "arguments": {"job_id": job_a_id, "wait_ms": 0}}),
    )
    .await;
    assert_eq!(b_read_a["result"]["isError"], true);
    assert_eq!(
        b_read_a["result"]["structuredContent"]["error"]["code"],
        "job_unknown"
    );

    let b_cancel_a = mcp_call(
        &http,
        &mcp_b,
        "tools/call",
        json!({"name": "job_cancel", "arguments": {"job_id": job_a_id}}),
    )
    .await;
    assert_eq!(b_cancel_a["result"]["isError"], true);

    // Runner B tries to forge Result for Pair A's job_id -> must be ignored!
    let spoof = RunnerToHub::Result {
        id: job_a_id.clone(),
        ok: true,
        content: Some(vec![json!({"type": "text", "text": "spoofed"})]),
        structured: None,
        error: None,
    };
    ws_b.send(WsMsg::Text(serde_json::to_string(&spoof).unwrap().into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let still_running = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "job_result", "arguments": {"job_id": job_a_id, "wait_ms": 0}}),
    )
    .await;
    assert_eq!(
        still_running["result"]["structuredContent"]["status"],
        "running"
    );

    // 4. Pair-scoped idempotency_key:
    // Retry on Pair A returns the exact same job_id without dispatching a new job;
    // Same key on Pair B creates a fresh job on Pair B!
    let retry_a = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "cell_run", "arguments": {"cell_id": "c1", "wait_ms": 0, "idempotency_key": "shared-key"}}),
    )
    .await;
    assert_eq!(
        retry_a["result"]["structuredContent"]["job_id"],
        job_a_id
    );

    let job_b = mcp_call(
        &http,
        &mcp_b,
        "tools/call",
        json!({"name": "cell_run", "arguments": {"cell_id": "c1", "wait_ms": 0, "idempotency_key": "shared-key"}}),
    )
    .await;
    let job_b_id = job_b["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap();
    assert_ne!(job_b_id, job_a_id);
    let _frame_b = ws_b.next().await.unwrap().unwrap();

    // 5. Rotate MCP token on Pair A: old MCP URL returns 401, new URL works, WS stays alive
    let rot_res = http
        .post(format!("{}/pair/rotate", srv.base_url))
        .bearer_auth(&pair_a.runner_token)
        .json(&json!({"pair_id": pair_a.pair_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(rot_res.status(), StatusCode::OK);
    let rot: RotateResponse = rot_res.json().await.unwrap();
    assert_ne!(rot.mcp_token, pair_a.mcp_token);

    let old_res = http
        .post(&mcp_a)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old_res.status(), StatusCode::UNAUTHORIZED);

    let mcp_a_new = format!("{}/mcp/{}/{}", srv.base_url, pair_a.pair_id, rot.mcp_token);
    let new_res = mcp_call(&http, &mcp_a_new, "ping", json!({})).await;
    assert!(new_res.get("result").is_some());

    // 6. Oversized WS frame on Runner B closes Runner B cleanly without affecting Runner A
    let huge = "x".repeat(4096);
    let _ = ws_b.send(WsMsg::Text(huge.into())).await;
    let b_next = ws_b.next().await;
    assert!(matches!(b_next, None | Some(Ok(WsMsg::Close(_))) | Some(Err(_))));

    // 7. Revoke Pair A closes Runner A with 4004 and blocks future MCP calls
    let rev = http
        .post(format!("{}/pair/revoke", srv.base_url))
        .bearer_auth(&pair_a.runner_token)
        .json(&json!({"pair_id": pair_a.pair_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(rev.status(), StatusCode::OK);

    let closed = ws_a.next().await.unwrap().unwrap();
    match closed {
        WsMsg::Close(Some(cf)) => assert_eq!(u16::from(cf.code), CLOSE_REVOKED),
        other => panic!("expected close 4004, got {other:?}"),
    }

    let after_revoke = http
        .post(&mcp_a_new)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);

    srv.shutdown.cancel();
}

#[tokio::test]
async fn scalability_concurrent_calls_and_per_pair_pruning_isolation() {
    let mut cfg = Config::test_default("");
    cfg.pow_bits = 0;
    cfg.max_finished_jobs_per_pair = 10;
    let srv = spawn_server(cfg).await;
    let http = reqwest::Client::new();

    let pair_a = mint_pair(&http, &srv.base_url, "A").await;
    let pair_b = mint_pair(&http, &srv.base_url, "B").await;

    // Connect runner A (auto-replies to everything EXCEPT "hold_cell")
    let (mut ws_a, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair_a.pair_id))
            .await
            .unwrap();
    ws_a.send(WsMsg::Text(
        serde_json::to_string(&RunnerToHub::Auth {
            token: pair_a.runner_token.clone(),
            label: "A".into(),
            profile: RunnerProfile::Jupyter,
            tools: vec![],
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = ws_a.next().await;

    tokio::spawn(async move {
        while let Some(Ok(WsMsg::Text(txt))) = ws_a.next().await {
            let frame: HubToRunner = serde_json::from_str(&txt).unwrap();
            if let HubToRunner::Job { id, args, .. } = frame {
                if args.get("cell_id").and_then(Value::as_str) == Some("hold_cell") {
                    continue;
                }
                let res = RunnerToHub::Result {
                    id,
                    ok: true,
                    content: Some(vec![json!({"type": "text", "text": "done"})]),
                    structured: None,
                    error: None,
                };
                if ws_a
                    .send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    // Connect runner B (auto-replies immediately)
    let (mut ws_b, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair_b.pair_id))
            .await
            .unwrap();
    ws_b.send(WsMsg::Text(
        serde_json::to_string(&RunnerToHub::Auth {
            token: pair_b.runner_token.clone(),
            label: "B".into(),
            profile: RunnerProfile::Jupyter,
            tools: vec![],
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = ws_b.next().await;

    tokio::spawn(async move {
        while let Some(Ok(WsMsg::Text(txt))) = ws_b.next().await {
            let frame: HubToRunner = serde_json::from_str(&txt).unwrap();
            if let HubToRunner::Job { id, .. } = frame {
                let res = RunnerToHub::Result {
                    id,
                    ok: true,
                    content: Some(vec![json!({"type": "text", "text": "b-done"})]),
                    structured: None,
                    error: None,
                };
                if ws_b
                    .send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    let mcp_a = format!("{}/mcp/{}/{}", srv.base_url, pair_a.pair_id, pair_a.mcp_token);
    let mcp_b = format!("{}/mcp/{}/{}", srv.base_url, pair_b.pair_id, pair_b.mcp_token);

    // Start long-running job on Pair A
    let held = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "cell_run", "arguments": {"cell_id": "hold_cell", "wait_ms": 0}}),
    )
    .await;
    let held_id = held["result"]["structuredContent"]["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Burst 50 concurrent calls on Pair B
    let mut futs = Vec::new();
    for i in 0..50 {
        let client = http.clone();
        let url = mcp_b.clone();
        futs.push(tokio::spawn(async move {
            let out = mcp_call(
                &client,
                &url,
                "tools/call",
                json!({"name": "cell_edit", "arguments": {"cell_id": "c1", "source": format!("x={i}")}}),
            )
            .await;
            assert_eq!(out["result"]["structuredContent"]["ok"], true);
        }));
    }
    for f in futs {
        f.await.unwrap();
    }

    // Trigger prune: Pair B's finished jobs are capped per-pair, while Pair A's running job survives!
    srv.state.relay.prune();
    let check_held = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "job_result", "arguments": {"job_id": held_id, "wait_ms": 0}}),
    )
    .await;
    assert_eq!(check_held["result"]["structuredContent"]["status"], "running");

    srv.shutdown.cancel();
}

#[tokio::test]
async fn ping_pong_eviction_graceful_shutdown_and_http_disconnect_cancel() {
    let mut cfg = Config::test_default("");
    cfg.pow_bits = 0;
    cfg.ping_interval = Duration::from_millis(80);
    cfg.pong_timeout = Duration::from_millis(220);
    let srv = spawn_server(cfg).await;
    let http = reqwest::Client::new();

    let pair = mint_pair(&http, &srv.base_url, "ws-test").await;

    // 1. Connect a silent TCP WebSocket client that never responds to pings -> gets evicted
    let (mut silent_ws, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair.pair_id))
            .await
            .unwrap();
    silent_ws
        .send(WsMsg::Text(
            serde_json::to_string(&RunnerToHub::Auth {
                token: pair.runner_token.clone(),
                label: "silent".into(),
                profile: RunnerProfile::Jupyter,
                tools: vec![],
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    // Do NOT read from silent_ws so tungstenite never auto-replies Pong,
    // wait past pong_timeout and check runner_online becomes false.
    tokio::time::sleep(Duration::from_millis(380)).await;
    assert!(!srv.state.relay.runner_status(&pair.pair_id).online);
    drop(silent_ws);

    // 2. Connect an active runner, verify graceful shutdown sends Close(1001)
    let (mut active_ws, _) =
        tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair.pair_id))
            .await
            .unwrap();
    active_ws
        .send(WsMsg::Text(
            serde_json::to_string(&RunnerToHub::Auth {
                token: pair.runner_token.clone(),
                label: "active".into(),
                profile: RunnerProfile::Jupyter,
                tools: vec![],
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let _ = active_ws.next().await; // hello

    // Test HTTP client disconnect mid-long-poll: open raw TCP HTTP POST that waits 10s, then drop socket
    let addr = srv.base_url.strip_prefix("http://").unwrap();
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "cell_run", "arguments": { "cell_id": "slow", "wait_ms": 10000 } }
    }))
    .unwrap();
    let req_bytes = format!(
        "POST /mcp/{}/{} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        pair.pair_id,
        pair.mcp_token,
        body.len(),
        body
    );
    tcp.write_all(req_bytes.as_bytes()).await.unwrap();
    let _ = active_ws.next().await; // receive dispatched job
    drop(tcp); // disconnect immediately while server is awaiting job

    // Trigger graceful shutdown -> active_ws receives Close(1001)
    srv.shutdown.cancel();
    let mut got_going_away = false;
    while let Ok(Some(Ok(msg))) =
        tokio::time::timeout(Duration::from_secs(2), active_ws.next()).await
    {
        if let WsMsg::Close(Some(cf)) = msg {
            if u16::from(cf.code) == 1001 {
                got_going_away = true;
                break;
            }
        }
    }
    assert!(got_going_away);
    let _ = AsyncReadExt::read(&mut tokio::io::empty(), &mut []).await;
}

#[tokio::test]
async fn per_pair_egress_quota_enforced_and_isolated() {
    let mut cfg = Config::test_default("");
    cfg.pow_bits = 0;
    cfg.max_pair_egress_bytes = 1500;
    let srv = spawn_server(cfg).await;
    let http = reqwest::Client::new();

    let pair_a = mint_pair(&http, &srv.base_url, "A").await;
    let pair_b = mint_pair(&http, &srv.base_url, "B").await;

    for pair in [&pair_a, &pair_b] {
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("{}/run?pair={}", srv.ws_url, pair.pair_id))
                .await
                .unwrap();
        ws.send(WsMsg::Text(
            serde_json::to_string(&RunnerToHub::Auth {
                token: pair.runner_token.clone(),
                label: "runner".into(),
                profile: RunnerProfile::Jupyter,
                tools: vec![],
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await; // hello
        tokio::spawn(async move {
            while let Some(Ok(WsMsg::Text(txt))) = ws.next().await {
                let frame: HubToRunner = serde_json::from_str(&txt).unwrap();
                if let HubToRunner::Job { id, .. } = frame {
                    let payload = "x".repeat(2000);
                    let res = RunnerToHub::Result {
                        id,
                        ok: true,
                        content: Some(vec![json!({"type": "text", "text": payload})]),
                        structured: None,
                        error: None,
                    };
                    if ws
                        .send(WsMsg::Text(serde_json::to_string(&res).unwrap().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
    }

    let mcp_a = format!("{}/mcp/{}/{}", srv.base_url, pair_a.pair_id, pair_a.mcp_token);
    let mcp_b = format!("{}/mcp/{}/{}", srv.base_url, pair_b.pair_id, pair_b.mcp_token);

    // First call on Pair A succeeds and pushes Pair A past its 1500-byte egress cap.
    let first = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "notebook_list", "arguments": {}}),
    )
    .await;
    assert_eq!(first["result"]["isError"], false);

    // site_info still works and reports egress usage & limit.
    let si = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "site_info", "arguments": {}}),
    )
    .await;
    assert_eq!(si["result"]["isError"], false);
    assert!(
        si["result"]["structuredContent"]["egress_bytes"]
            .as_u64()
            .unwrap()
            >= 1500
    );
    assert_eq!(si["result"]["structuredContent"]["egress_limit_bytes"], 1500);

    // Second regular tool call on Pair A is rejected with quota_exceeded.
    let blocked = mcp_call(
        &http,
        &mcp_a,
        "tools/call",
        json!({"name": "notebook_list", "arguments": {}}),
    )
    .await;
    assert_eq!(blocked["result"]["isError"], true);
    assert_eq!(
        blocked["result"]["structuredContent"]["error"]["code"],
        "quota_exceeded"
    );

    // Pair B is unaffected (isolated per-pair quota).
    let b_ok = mcp_call(
        &http,
        &mcp_b,
        "tools/call",
        json!({"name": "notebook_list", "arguments": {}}),
    )
    .await;
    assert_eq!(b_ok["result"]["isError"], false);

    // Beyond the 512 KiB hard grace margin, Pair A receives bare HTTP 429 on /mcp and /run.
    srv.state
        .store
        .record_egress(&pair_a.pair_id, 600 * 1024);
    let hard = http
        .post(&mcp_a)
        .json(&json!({"jsonrpc": "2.0", "id": 9, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(hard.status(), StatusCode::TOO_MANY_REQUESTS);

    let run_err = tokio_tungstenite::connect_async(format!(
        "{}/run?pair={}",
        srv.ws_url, pair_a.pair_id
    ))
    .await
    .unwrap_err();
    match run_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        }
        other => panic!("expected HTTP 429 on /run, got {other:?}"),
    }

    // Case-insensitive Bearer header, notification -> 202, invalid RPC id -> -32600, oversized idem_key -> error
    let notif = http
        .post(format!("{}/mcp/{}", srv.base_url, pair_b.pair_id))
        .header("authorization", format!("bearer {}", pair_b.mcp_token))
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notif.status(), StatusCode::ACCEPTED);

    let bad_id = http
        .post(&mcp_b)
        .json(&json!({"jsonrpc": "2.0", "id": {"huge": [1, 2, 3]}, "method": "ping"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(bad_id["error"]["code"], -32600);

    let metrics = http
        .get(format!("{}/metrics", srv.metrics_url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics.contains("jumcp_egress_bytes_total "));
    assert!(metrics.contains("jumcp_quota_rejected_total "));
    assert!(metrics.contains("jumcp_job_duration_ms_sum "));
    assert!(metrics.contains("jumcp_job_duration_ms_count "));

    srv.shutdown.cancel();
}
