//! `stratum collect`: the Docker collector alone, sending to a Stratum API
//! (Full or Lite, on this host or another) with `POST /api/logs/batch`
//! (lite.md section 8.3).

use std::sync::Arc;

use logai_collector::{Collector, HttpSink};
use logai_pipeline::CancellationToken;
use tracing::info;

use crate::BoxError;
use crate::config::CollectConfig;

/// Runs until `shutdown` is cancelled. Checkpoints go to
/// `<data_dir>/collector-state.json`.
pub async fn collect(cfg: CollectConfig, shutdown: CancellationToken) -> Result<(), BoxError> {
    std::fs::create_dir_all(&cfg.data_dir).map_err(|e| {
        format!(
            "cannot create the data directory {}: {e}",
            cfg.data_dir.display()
        )
    })?;
    let sink = HttpSink::new(&cfg.api_url, cfg.api_key.clone());
    info!(
        endpoint = %sink.endpoint(),
        api_key = cfg.api_key.is_some(),
        state_dir = %cfg.data_dir.display(),
        "Collector sends to a Stratum API"
    );
    let collector = Collector::new(
        cfg.collector.collector_config(&cfg.data_dir),
        Arc::new(sink),
    );
    collector.run(shutdown).await?;
    info!("Collector stopped");
    Ok(())
}
