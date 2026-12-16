//! Stratum ingest pipeline, shared by Lite (`stratum serve`) and the Full
//! worker (`logai-worker`).
//!
//! - [`ingest_channel`] and [`ChannelSink`]: the bounded in-process queue of
//!   `LogEntry` and the `LogSink` that feeds it (lite.md section 5.2).
//! - [`IngestWorker`]: takes entries off the queue, stores them in a
//!   `LogStore` and, in a separate stage, embeds them into a `VectorStore`
//!   (lite.md section 5.3). Lite feeds it from `ChannelSink`; Full feeds it
//!   from a NATS subscription.
//! - [`retention_loop`]: periodic deletes of old logs and vectors.
//! - [`shutdown_signal`]: Ctrl+C or SIGTERM, for every binary.
//! - [`LogThrottle`]: rate limit for warnings that could fire once per log.

mod embed;
mod retention;
mod shutdown;
mod sink;
mod throttle;
mod worker;

pub use retention::{retention_loop, retention_once};
pub use shutdown::{cancel_on_shutdown_signal, shutdown_signal};
pub use sink::{ChannelSink, DEFAULT_QUEUE_CAPACITY, HTTP_SINK_WAIT, ingest_channel};
pub use throttle::LogThrottle;
pub use worker::{IngestConfig, IngestMetrics, IngestWorker, MetricsSnapshot, PipelineError};

pub use tokio_util::sync::CancellationToken;
