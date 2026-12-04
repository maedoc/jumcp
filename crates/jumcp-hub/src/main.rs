use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;
use jumcp_hub::build_state;
use jumcp_hub::config::{CliArgs, Config};
use jumcp_hub::handlers::{build_metrics_router, build_router};
use tracing::{info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "jumcp_hub=info,tower_http=warn".into()),
        )
        .init();

    let args = CliArgs::parse();
    let cfg = Config::from_cli(args)?;
    let listen = cfg.listen;
    let metrics_listen = cfg.metrics_listen;
    let pow_bits = cfg.pow_bits;
    let pair_rate = cfg.pair_rate;

    let (state, shutdown) = build_state(cfg).await?;

    // Background sweeper task (nonces, rate windows, unclaimed/inactive pairs, job cache)
    let sweep_state = Arc::clone(&state);
    let sweep_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(sweep_state.cfg.sweep_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = sweep_shutdown.cancelled() => break,
                _ = tick.tick() => {
                    sweep_state.guard.sweep();
                    sweep_state.relay.prune();
                    sweep_state.store.flush_egress().await;
                    if let Err(err) = sweep_state
                        .store
                        .sweep(sweep_state.cfg.pair_ttl, sweep_state.cfg.claimed_ttl)
                        .await
                    {
                        warn!(error = %err, "pair store sweep failed");
                    }
                }
            }
        }
    });

    if let Some(m_addr) = metrics_listen {
        let metrics_app = build_metrics_router(Arc::clone(&state.metrics));
        let m_listener = tokio::net::TcpListener::bind(m_addr).await?;
        let m_shutdown = shutdown.clone();
        info!(addr = %m_addr, "metrics listener started");
        tokio::spawn(async move {
            let _ = axum::serve(m_listener, metrics_app)
                .with_graceful_shutdown(async move { m_shutdown.cancelled().await })
                .await;
        });
    }

    let app = build_router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind(listen).await?;
    info!(
        addr = %listen,
        pow_bits,
        pair_rate,
        "jumcp-hub listening"
    );

    let sig_shutdown = shutdown.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        info!("shutdown signal received");
        sig_shutdown.cancel();
    });

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { shutdown.cancelled().await })
    .await?;

    state.store.flush_egress().await;
    Ok(())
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
