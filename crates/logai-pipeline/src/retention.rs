//! Periodic deletes of old logs and vectors (Full: only when
//! `STRATUM_RETENTION_DAYS` is set; Lite uses `SqliteStore::maintenance`).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use logai_store::{LogStore, StoreResult, VectorStore};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Deletes logs and vectors older than `cutoff` once. Returns both counts.
pub async fn retention_once(
    logs: &dyn LogStore,
    vectors: &dyn VectorStore,
    cutoff: DateTime<Utc>,
) -> (StoreResult<u64>, StoreResult<u64>) {
    let logs_deleted = logs.delete_older_than(cutoff).await;
    let vectors_deleted = vectors.delete_older_than(cutoff).await;
    (logs_deleted, vectors_deleted)
}

/// Runs [`retention_once`] right away and then every `every`, with the
/// cutoff `now - retention`, until `shutdown` is cancelled. Errors are
/// logged and retried on the next round.
pub async fn retention_loop(
    logs: Arc<dyn LogStore>,
    vectors: Arc<dyn VectorStore>,
    retention: chrono::Duration,
    every: Duration,
    shutdown: CancellationToken,
) {
    let mut tick = tokio::time::interval(every.max(Duration::from_millis(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        // A retention longer than the calendar can hold deletes nothing.
        let Some(cutoff) = Utc::now().checked_sub_signed(retention) else {
            continue;
        };
        let round = retention_once(logs.as_ref(), vectors.as_ref(), cutoff);
        let (logs_deleted, vectors_deleted) = tokio::select! {
            _ = shutdown.cancelled() => return,
            r = round => r,
        };
        match logs_deleted {
            Ok(0) => {}
            Ok(n) => info!(deleted = n, %cutoff, "Retention: deleted old logs"),
            Err(e) => warn!(error = %e, "Retention: deleting old logs failed; retrying next round"),
        }
        match vectors_deleted {
            Ok(0) => {}
            Ok(n) => info!(deleted = n, %cutoff, "Retention: deleted old vectors"),
            Err(e) => {
                warn!(error = %e, "Retention: deleting old vectors failed; retrying next round")
            }
        }
    }
}
