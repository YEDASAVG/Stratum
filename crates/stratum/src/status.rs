//! `GET /api/status` (lite.md section 6.6): what the one Lite process is
//! doing right now. Behind the same auth as every other route.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Json;
use axum::extract::State;
use logai_collector::StatusHandle;
use logai_embed::Embedder;
use logai_pipeline::{ChannelSink, IngestMetrics};
use logai_store::VectorStore;
use logai_store_lite::SqliteStore;
use serde::Serialize;

/// Background tasks that ended while Stratum kept running. The ingest
/// worker is not here: when it ends early `serve` stops with an error.
#[derive(Debug, Default)]
pub struct TaskHealth {
    anomaly: Mutex<Option<String>>,
    collector: Mutex<Option<String>>,
}

/// A task [`TaskHealth`] watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchedTask {
    Anomaly,
    Collector,
}

impl TaskHealth {
    fn slot(&self, task: WatchedTask) -> &Mutex<Option<String>> {
        match task {
            WatchedTask::Anomaly => &self.anomaly,
            WatchedTask::Collector => &self.collector,
        }
    }

    /// Records that `task` ended (`why`: its error or panic).
    pub fn mark_ended(&self, task: WatchedTask, why: String) {
        *self.slot(task).lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    }

    /// Why `task` ended, if it did.
    pub fn ended(&self, task: WatchedTask) -> Option<String> {
        self.slot(task)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Live handles the status answer is built from.
pub struct StatusState {
    pub started: Instant,
    pub embedder: Arc<Embedder>,
    /// The HTTP sink; shares the queue with the collector's sink.
    pub queue: ChannelSink,
    pub metrics: Arc<IngestMetrics>,
    /// `None` when the collector is off.
    pub collector: Option<StatusHandle>,
    /// `None` only when tests swap in another store.
    pub sqlite: Option<Arc<SqliteStore>>,
    pub vectors: Arc<dyn VectorStore>,
    pub retention_days: u32,
    pub vector_cap: u64,
    /// Anomaly runner and collector tasks that ended early.
    pub tasks: Arc<TaskHealth>,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub mode: &'static str,
    pub version: &'static str,
    pub uptime_secs: u64,
    pub embedding: EmbeddingStatus,
    pub queue: QueueStatus,
    pub ingest: IngestStatus,
    pub collector: CollectorStatusJson,
    pub anomaly: AnomalyStatus,
    pub storage: StorageStatus,
}

#[derive(Debug, Serialize)]
pub struct AnomalyStatus {
    /// `running`, or `stopped` when the runner ended (an error or a panic)
    /// while Stratum kept running.
    pub state: &'static str,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct EmbeddingStatus {
    /// `loading`, `ready` or `failed`.
    pub state: &'static str,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct QueueStatus {
    pub capacity: usize,
    pub depth: usize,
}

#[derive(Debug, Serialize)]
pub struct IngestStatus {
    pub received: u64,
    pub stored: u64,
    pub store_errors: u64,
    pub store_dropped: u64,
    pub store_held: u64,
    pub embedded: u64,
    pub embed_skipped_duplicate: u64,
    pub embed_dropped: u64,
}

#[derive(Debug, Serialize)]
pub struct CollectorStatusJson {
    /// `off`, `starting`, `running`, `unavailable` or `stopped` (also when
    /// the collector task ended with an error or a panic).
    pub state: &'static str,
    pub containers: usize,
    pub lines_sent: u64,
    pub lines_dropped_rate_limit: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct StorageStatus {
    pub db_bytes: u64,
    pub retention_days: u32,
    pub vectors: u64,
    pub vector_cap: u64,
}

impl StatusState {
    pub async fn snapshot(&self) -> StatusResponse {
        let embed_state = self.embedder.state();
        let m = self.metrics.snapshot();
        let mut collector = match &self.collector {
            None => CollectorStatusJson {
                state: "off",
                containers: 0,
                lines_sent: 0,
                lines_dropped_rate_limit: 0,
                last_error: None,
            },
            Some(handle) => {
                let s = handle.snapshot();
                CollectorStatusJson {
                    state: s.state.as_str(),
                    containers: s.containers,
                    lines_sent: s.lines_sent,
                    lines_dropped_rate_limit: s.lines_dropped_rate_limit,
                    last_error: s.last_error,
                }
            }
        };
        if self.collector.is_some()
            && let Some(why) = self.tasks.ended(WatchedTask::Collector)
        {
            collector.state = "stopped";
            collector.last_error = Some(why);
        }
        let anomaly_error = self.tasks.ended(WatchedTask::Anomaly);
        let vectors = self.vectors.count().await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "Vector count failed");
            0
        });
        StatusResponse {
            mode: "lite",
            version: env!("CARGO_PKG_VERSION"),
            uptime_secs: self.started.elapsed().as_secs(),
            embedding: EmbeddingStatus {
                state: embed_state.as_str(),
                error: embed_state.error().map(str::to_string),
            },
            queue: QueueStatus {
                capacity: self.queue.capacity(),
                depth: self.queue.queued(),
            },
            ingest: IngestStatus {
                received: m.received,
                stored: m.stored,
                store_errors: m.store_errors,
                store_dropped: m.store_dropped,
                store_held: m.store_held,
                embedded: m.embedded,
                embed_skipped_duplicate: m.embed_skipped_duplicate,
                embed_dropped: m.embed_dropped,
            },
            collector,
            anomaly: AnomalyStatus {
                state: if anomaly_error.is_some() {
                    "stopped"
                } else {
                    "running"
                },
                error: anomaly_error,
            },
            storage: StorageStatus {
                db_bytes: self.sqlite.as_ref().map(|s| s.db_bytes()).unwrap_or(0),
                retention_days: self.retention_days,
                vectors,
                vector_cap: self.vector_cap,
            },
        }
    }
}

pub async fn get_status(State(state): State<Arc<StatusState>>) -> Json<StatusResponse> {
    Json(state.snapshot().await)
}
