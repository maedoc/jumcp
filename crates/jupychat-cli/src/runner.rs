use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use jupychat_wire::{
    cli_tools, HubToRunner, RunnerProfile, RunnerToHub, CLOSE_BAD_TOKEN, CLOSE_REVOKED,
};
use rand::Rng;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::creds::Credentials;
use crate::tools::ToolExecutor;

pub async fn run_forever(
    creds: Credentials,
    executor: ToolExecutor,
    label: String,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let mut backoff_ms = 1_000u64;
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        match run_once(&creds, &executor, &label, shutdown.clone()).await {
            Ok(RunExit::Clean) => break,
            Ok(RunExit::Fatal(reason)) => {
                anyhow::bail!("hub rejected runner: {reason}");
            }
            Ok(RunExit::Disconnected) => {
                backoff_ms = 1_000;
            }
            Err(err) => {
                warn!(error = %err, "runner connection error");
            }
        }
        let jitter: u64 = rand::thread_rng().gen_range(0..=(backoff_ms / 3).max(100));
        let wait = Duration::from_millis(backoff_ms + jitter);
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
        backoff_ms = (backoff_ms * 2).min(30_000);
    }
    Ok(())
}

pub enum RunExit {
    Clean,
    Disconnected,
    Fatal(String),
}

pub async fn run_once(
    creds: &Credentials,
    executor: &ToolExecutor,
    label: &str,
    shutdown: CancellationToken,
) -> anyhow::Result<RunExit> {
    let ws_url = if !creds.runner_ws.is_empty() {
        creds.runner_ws.clone()
    } else {
        let base = creds
            .hub_url
            .trim_end_matches('/')
            .replacen("http", "ws", 1);
        format!("{base}/run?pair={}", creds.pair_id)
    };

    let (ws, _) = tokio_tungstenite::connect_async(&ws_url).await?;
    let (mut sink, mut stream) = ws.split();

    let auth = RunnerToHub::Auth {
        token: creds.runner_token.clone(),
        label: label.to_string(),
        profile: RunnerProfile::Cli,
        tools: cli_tools(executor.allow_exec),
    };
    sink.send(Message::Text(serde_json::to_string(&auth)?.into()))
        .await?;

    let (tx, mut rx) = mpsc::channel::<RunnerToHub>(128);
    let jobs: Arc<DashMap<String, CancellationToken>> = Arc::new(DashMap::new());
    let writer_shutdown = shutdown.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_shutdown.cancelled() => {
                    let _ = sink.close().await;
                    break;
                }
                maybe_msg = rx.recv() => {
                    let Some(frame) = maybe_msg else {
                        let _ = sink.close().await;
                        break;
                    };
                    if let Ok(json) = serde_json::to_string(&frame) {
                        if sink.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let mut exit = RunExit::Disconnected;
    loop {
        let msg = tokio::select! {
            _ = shutdown.cancelled() => {
                exit = RunExit::Clean;
                break;
            }
            m = stream.next() => m,
        };
        let Some(Ok(frame)) = msg else {
            break;
        };
        match frame {
            Message::Text(txt) => {
                let Ok(inbound) = serde_json::from_str::<HubToRunner>(&txt) else {
                    continue;
                };
                match inbound {
                    HubToRunner::Hello { pair_id, .. } => {
                        info!(pair_id = %pair_id, allow_exec = executor.allow_exec, "cli runner authenticated");
                    }
                    HubToRunner::Cancel { id } => {
                        if let Some((_, tok)) = jobs.remove(&id) {
                            tok.cancel();
                        }
                    }
                    HubToRunner::Job { id, kind, args } => {
                        let tok = CancellationToken::new();
                        jobs.insert(id.clone(), tok.clone());
                        let exec = executor.clone();
                        let tx_out = tx.clone();
                        let jobs_map = Arc::clone(&jobs);
                        tokio::spawn(async move {
                            let res = exec
                                .execute(&id, &kind, &args, Some(tx_out.clone()), tok)
                                .await;
                            jobs_map.remove(&id);
                            let frame = RunnerToHub::Result {
                                id,
                                ok: res.ok,
                                content: Some(res.content),
                                structured: res.structured,
                                error: res.error,
                            };
                            if tx_out.send(frame).await.is_err() {
                                error!("failed to enqueue runner result frame");
                            }
                        });
                    }
                }
            }
            Message::Close(Some(cf)) => {
                let code = u16::from(cf.code);
                if code == CLOSE_BAD_TOKEN || code == CLOSE_REVOKED {
                    exit = RunExit::Fatal(format!("close code {code}: {}", cf.reason));
                }
                break;
            }
            Message::Close(None) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
        }
    }

    for entry in jobs.iter() {
        entry.value().cancel();
    }
    drop(tx);
    let _ = writer.await;
    Ok(exit)
}
