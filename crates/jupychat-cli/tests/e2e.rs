use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use jupychat_cli::creds::Credentials;
use jupychat_cli::runner;
use jupychat_cli::sandbox::Workspace;
use jupychat_cli::tools::ToolExecutor;
use jupychat_hub::build_state;
use jupychat_hub::config::Config;
use jupychat_hub::handlers::build_router;
use jupychat_wire::{solve_pow, PairChallengeResponse, PairResponse};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn cli_runner_pairs_and_executes_tools_via_hub() {
    let mut cfg = Config::test_default("");
    cfg.pow_bits = 4;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    cfg.public_url = base_url.clone();

    let (state, shutdown) = build_state(cfg).await.unwrap();
    let app = build_router(Arc::clone(&state));
    let s1 = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { s1.cancelled().await })
        .await;
    });

    let http = reqwest::Client::new();
    let ch: PairChallengeResponse = http
        .post(format!("{base_url}/pair/challenge"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nonce = ch.nonce.unwrap();
    let sol = solve_pow(&nonce, ch.bits);
    let pair: PairResponse = http
        .post(format!("{base_url}/pair"))
        .json(&json!({ "label": "cli-e2e", "nonce": nonce, "solution": sol }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let tmp = std::env::temp_dir().join(format!("jupychat_cli_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let creds = Credentials {
        hub_url: base_url.clone(),
        pair_id: pair.pair_id.clone(),
        runner_token: pair.runner_token.clone(),
        mcp_token: pair.mcp_token.clone(),
        mcp_url: pair.mcp_url.clone(),
        mcp_url_bearer: pair.mcp_url_bearer.clone(),
        runner_ws: pair.runner_ws.clone(),
    };

    let executor = ToolExecutor {
        workspace: Workspace::new(&tmp).unwrap(),
        allow_exec: true,
        pass_env: vec![],
        exec_timeout: Duration::from_secs(5),
        max_output_bytes: 32_768,
    };

    let runner_shutdown = CancellationToken::new();
    let r_creds = creds.clone();
    let r_tok = runner_shutdown.clone();
    let r_task = tokio::spawn(async move {
        let _ = runner::run_once(&r_creds, &executor, "cli-e2e", r_tok).await;
    });

    // Wait until runner comes online
    let mcp_url = format!("{base_url}/mcp/{}/{}", pair.pair_id, pair.mcp_token);
    for _ in 0..40 {
        let si: Value = http
            .post(&mcp_url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "site_info", "arguments": {}}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if si["result"]["structuredContent"]["runner_online"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // tools/list should advertise CLI tools including grep, find, exec, bash
    let tl: Value = http
        .post(&mcp_url)
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = tl["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"grep"));
    assert!(names.contains(&"exec"));
    assert!(!names.contains(&"cell_run"));

    // file_write + grep + exec over the hub
    let w: Value = http
        .post(&mcp_url)
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "file_write", "arguments": {"path": "hello.txt", "content": "alpha\nbeta_needle\n"}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(w["result"]["structuredContent"]["ok"], true);

    let g: Value = http
        .post(&mcp_url)
        .json(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "grep", "arguments": {"pattern": "needle"}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(g["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello.txt:2: beta_needle"));

    let ex: Value = http
        .post(&mcp_url)
        .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "exec", "arguments": {"argv": ["cat", "hello.txt"]}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ex["result"]["content"][0]["text"], "alpha\nbeta_needle\n");

    runner_shutdown.cancel();
    let _ = r_task.await;
    shutdown.cancel();
    let _ = std::fs::remove_dir_all(&tmp);
}
