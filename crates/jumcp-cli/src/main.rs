mod creds;
mod runner;
mod sandbox;
mod tools;

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use jumcp_wire::{
    solve_pow, PairChallengeResponse, PairResponse, RotateResponse, RpcResponse,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::creds::{default_config_path, load, save, Credentials};
use crate::sandbox::Workspace;
use crate::tools::ToolExecutor;

#[derive(Parser)]
#[command(name = "jumcp", about = "jumcp.xyz CLI client and opt-in local runner")]
struct Cli {
    /// Path to credentials file (defaults to ~/.config/jumcp/credentials.json).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Pair with a jumcp.xyz hub and save credentials locally (mode 0600).
    Pair {
        #[arg(long, default_value = "https://jumcp.xyz")]
        hub: String,
        #[arg(long, default_value = "jumcp-cli")]
        label: String,
    },
    /// Show hub health and current pair status (site_info).
    Status,
    /// Invoke a single MCP tool against the paired hub.
    Call {
        tool: String,
        #[arg(default_value = "{}")]
        json_args: String,
    },
    /// Rotate the MCP client token without disconnecting runners.
    Rotate,
    /// Revoke the active pair on the hub.
    Revoke,
    /// Run a persistent workspace runner on /run.
    Run {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        #[arg(long, default_value_t = false)]
        allow_exec: bool,
        #[arg(long = "pass-env")]
        pass_env: Vec<String>,
        #[arg(long, default_value_t = 120)]
        exec_timeout: u64,
        #[arg(long, default_value_t = 1_048_576)]
        max_output_bytes: usize,
        #[arg(long, default_value = "jumcp-cli")]
        label: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "jumcp=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg_path = match cli.config {
        Some(p) => p,
        None => default_config_path()?,
    };
    let http = reqwest::Client::new();

    match cli.cmd {
        Commands::Pair { hub, label } => {
            let base = hub.trim_end_matches('/').to_string();
            let ch_res = http
                .post(format!("{base}/pair/challenge"))
                .json(&json!({}))
                .send()
                .await?;
            let (nonce, solution) = if ch_res.status().is_success() {
                let ch: PairChallengeResponse = ch_res.json().await?;
                if let Some(n) = ch.nonce {
                    let sol = solve_pow(&n, ch.bits);
                    (Some(n), Some(sol))
                } else {
                    (None, None)
                }
            } else if ch_res.status() == reqwest::StatusCode::NOT_FOUND {
                (None, None)
            } else {
                anyhow::bail!(
                    "pair challenge failed: {} {}",
                    ch_res.status(),
                    ch_res.text().await.unwrap_or_default()
                );
            };

            let mut body = json!({ "label": label });
            if let (Some(n), Some(s)) = (nonce, solution) {
                body["nonce"] = json!(n);
                body["solution"] = json!(s);
            }
            let res = http.post(format!("{base}/pair")).json(&body).send().await?;
            if !res.status().is_success() {
                anyhow::bail!("pair failed: {} {}", res.status(), res.text().await?);
            }
            let pair: PairResponse = res.json().await?;
            let creds = Credentials {
                hub_url: base,
                pair_id: pair.pair_id.clone(),
                runner_token: pair.runner_token,
                mcp_token: pair.mcp_token,
                mcp_url: pair.mcp_url.clone(),
                mcp_url_bearer: pair.mcp_url_bearer,
                runner_ws: pair.runner_ws,
            };
            save(&cfg_path, &creds)?;
            println!("Paired {} -> saved credentials to {}", creds.pair_id, cfg_path.display());
            println!("MCP URL (secret): {}", creds.mcp_url);
        }
        Commands::Status => {
            let creds = load(&cfg_path)?;
            let health: serde_json::Value = http
                .get(format!("{}/health", creds.hub_url.trim_end_matches('/')))
                .send()
                .await?
                .json()
                .await?;
            let mcp = call_mcp(&http, &creds, "site_info", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&json!({ "health": health, "site_info": mcp }))?);
        }
        Commands::Call { tool, json_args } => {
            let creds = load(&cfg_path)?;
            let args: serde_json::Value = serde_json::from_str(&json_args)?;
            let out = call_mcp(&http, &creds, &tool, args).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Commands::Rotate => {
            let mut creds = load(&cfg_path)?;
            let res = http
                .post(format!("{}/pair/rotate", creds.hub_url.trim_end_matches('/')))
                .bearer_auth(&creds.runner_token)
                .json(&json!({ "pair_id": creds.pair_id }))
                .send()
                .await?;
            if !res.status().is_success() {
                anyhow::bail!("rotate failed: {}", res.status());
            }
            let rot: RotateResponse = res.json().await?;
            creds.mcp_token = rot.mcp_token;
            creds.mcp_url = rot.mcp_url.clone();
            creds.mcp_url_bearer = rot.mcp_url_bearer;
            save(&cfg_path, &creds)?;
            println!("Rotated MCP URL: {}", creds.mcp_url);
        }
        Commands::Revoke => {
            let creds = load(&cfg_path)?;
            let res = http
                .post(format!("{}/pair/revoke", creds.hub_url.trim_end_matches('/')))
                .bearer_auth(&creds.runner_token)
                .json(&json!({ "pair_id": creds.pair_id }))
                .send()
                .await?;
            if !res.status().is_success() {
                anyhow::bail!("revoke failed: {}", res.status());
            }
            println!("Revoked pair {}", creds.pair_id);
        }
        Commands::Run {
            dir,
            allow_exec,
            pass_env,
            exec_timeout,
            max_output_bytes,
            label,
        } => {
            let creds = load(&cfg_path)?;
            let ws = Workspace::new(&dir)?;
            let executor = ToolExecutor {
                workspace: ws,
                allow_exec,
                pass_env,
                exec_timeout: Duration::from_secs(exec_timeout),
                max_output_bytes,
            };
            let shutdown = CancellationToken::new();
            let sig = shutdown.clone();
            tokio::spawn(async move {
                shutdown_signal().await;
                sig.cancel();
            });
            runner::run_forever(creds, executor, label, shutdown).await?;
        }
    }

    Ok(())
}

async fn call_mcp(
    http: &reqwest::Client,
    creds: &Credentials,
    name: &str,
    arguments: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let url = format!(
        "{}/mcp/{}",
        creds.hub_url.trim_end_matches('/'),
        creds.pair_id
    );
    let res = http
        .post(url)
        .bearer_auth(&creds.mcp_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        }))
        .send()
        .await?;
    if !res.status().is_success() {
        anyhow::bail!("mcp call failed: {} {}", res.status(), res.text().await?);
    }
    let rpc: RpcResponse = res.json().await?;
    if let Some(err) = rpc.error {
        anyhow::bail!("rpc error {}: {}", err.code, err.message);
    }
    Ok(rpc.result.unwrap_or(serde_json::Value::Null))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
