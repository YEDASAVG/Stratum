//! The bounded in-process queue and its `LogSink` (lite.md section 5.2).

use std::time::Duration;

use async_trait::async_trait;
use logai_core::{LogEntry, LogSink, SinkError};
use tokio::sync::mpsc;

/// Default queue size in entries (`STRATUM_QUEUE_CAPACITY`).
pub const DEFAULT_QUEUE_CAPACITY: usize = 10_000;

/// How long HTTP ingest waits for room before answering 503.
pub const HTTP_SINK_WAIT: Duration = Duration::from_secs(2);

/// The ingest queue. One slot holds one `LogEntry`. A capacity of 0 is
/// raised to 1 (tokio does not allow empty channels).
pub fn ingest_channel(capacity: usize) -> (mpsc::Sender<LogEntry>, mpsc::Receiver<LogEntry>) {
    mpsc::channel(capacity.max(1))
}

/// `LogSink` that puts entries on the in-process queue.
///
/// A batch reserves all its slots first, so it is either fully queued or
/// not queued at all.
#[derive(Debug, Clone)]
pub struct ChannelSink {
    tx: mpsc::Sender<LogEntry>,
    wait: Option<Duration>,
}

impl ChannelSink {
    /// `wait = None`: wait for room as long as needed (collector).
    /// `wait = Some(d)`: give up after `d` with `SinkError::Full` (HTTP
    /// ingest, which then answers 503 with `Retry-After`).
    pub fn new(tx: mpsc::Sender<LogEntry>, wait: Option<Duration>) -> Self {
        Self { tx, wait }
    }

    /// Entries waiting in the queue right now.
    pub fn queued(&self) -> usize {
        self.tx.max_capacity() - self.tx.capacity()
    }

    /// Size of the queue in entries.
    pub fn capacity(&self) -> usize {
        self.tx.max_capacity()
    }
}

#[async_trait]
impl LogSink for ChannelSink {
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        let n = entries.len();
        if n == 0 {
            return Ok(());
        }
        if n > self.tx.max_capacity() {
            return Err(SinkError::TooLarge(n));
        }
        if self.tx.is_closed() {
            return Err(SinkError::Closed);
        }
        let reserve = self.tx.reserve_many(n);
        let permits = match self.wait {
            None => reserve.await.map_err(|_| SinkError::Closed)?,
            Some(wait) => match tokio::time::timeout(wait, reserve).await {
                Ok(Ok(permits)) => permits,
                Ok(Err(_)) => return Err(SinkError::Closed),
                Err(_) if self.tx.is_closed() => return Err(SinkError::Closed),
                Err(_) => return Err(SinkError::Full),
            },
        };
        for (permit, entry) in permits.zip(entries) {
            permit.send(entry);
        }
        Ok(())
    }
}
