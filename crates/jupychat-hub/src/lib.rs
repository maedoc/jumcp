pub mod config;
pub mod guard;
pub mod handlers;
pub mod mcp;
pub mod metrics;
pub mod relay;
pub mod store;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use config::Config;
use guard::PairGuard;
use handlers::AppState;
use metrics::Metrics;
use relay::Relay;
use store::CachedPairStore;

pub async fn build_state(cfg: Config) -> anyhow::Result<(Arc<AppState>, CancellationToken)> {
    let store = Arc::new(CachedPairStore::connect(&cfg.database_url).await?);
    let cfg = Arc::new(cfg);
    let guard = Arc::new(PairGuard::new());
    let metrics = Arc::new(Metrics::default());
    let shutdown = CancellationToken::new();
    let relay = Arc::new(Relay::new(
        Arc::clone(&cfg),
        Arc::clone(&metrics),
        shutdown.clone(),
    ));
    let state = Arc::new(AppState {
        cfg,
        guard,
        store,
        relay,
        metrics,
    });
    Ok((state, shutdown))
}
