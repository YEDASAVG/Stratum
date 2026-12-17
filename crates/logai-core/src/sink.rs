//! The `LogSink` trait: the one way parsed logs enter the ingest path.

use crate::LogEntry;
use async_trait::async_trait;
use std::time::Duration;

/// NATS subject the Full ingest worker publishes a small heartbeat on while
/// it is subscribed to `logs.ingest`. The Full API answers ingest with 503
/// when it has heard none for [`WORKER_HEARTBEAT_TIMEOUT`], because NATS
/// drops messages published while nobody is subscribed.
pub const WORKER_HEARTBEAT_SUBJECT: &str = "stratum.worker.heartbeat";
/// How often the worker sends its heartbeat.
pub const WORKER_HEARTBEAT_EVERY: Duration = Duration::from_secs(3);
/// How long the API accepts logs after the last heartbeat.
pub const WORKER_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a sink could not take a batch.
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    /// The in-process queue stayed full for the sink's wait time.
    #[error("ingest queue is full")]
    Full,
    /// Ingest is shutting down.
    #[error("ingest is shutting down")]
    Closed,
    /// More entries than the queue can ever hold at once.
    #[error("batch of {0} entries is larger than the queue")]
    TooLarge(usize),
    /// Network or remote failure. Retry later.
    #[error("sink unavailable: {0}")]
    Unavailable(String),
    /// The receiver refused the batch (HTTP 4xx). Do not retry.
    #[error("sink rejected the batch: {0}")]
    Rejected(String),
}

/// Hands parsed logs to the ingest path. Implementations: NatsSink (Full API),
/// ChannelSink (Lite), HttpSink (`stratum collect`).
#[async_trait]
pub trait LogSink: Send + Sync + 'static {
    /// Queue or deliver every entry in `entries`, all or nothing.
    ///
    /// The batch is consumed even when this returns an error. A caller that
    /// wants to retry (for example on `Full` or `Unavailable`) must keep its
    /// own copy, such as a clone made before the call.
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sink_errors_have_readable_messages() {
        assert_eq!(SinkError::Full.to_string(), "ingest queue is full");
        assert_eq!(SinkError::Closed.to_string(), "ingest is shutting down");
        assert_eq!(
            SinkError::TooLarge(20_000).to_string(),
            "batch of 20000 entries is larger than the queue"
        );
        assert_eq!(
            SinkError::Unavailable("timed out".into()).to_string(),
            "sink unavailable: timed out"
        );
        assert_eq!(
            SinkError::Rejected("HTTP 400".into()).to_string(),
            "sink rejected the batch: HTTP 400"
        );
    }

    #[test]
    fn log_sink_is_dyn_compatible() {
        fn takes(_: Option<std::sync::Arc<dyn LogSink>>) {}
        takes(None);
    }
}
