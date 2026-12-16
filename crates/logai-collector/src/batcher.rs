//! One batcher for all containers: collects entries from the followers,
//! sends them to the sink in batches and moves checkpoints forward only for
//! what the sink accepted.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use logai_core::{LogEntry, LogSink, SinkError};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::checkpoint::Checkpoints;
use crate::status::StatusHandle;

/// Shortest and longest wait between attempts when the sink is unavailable.
const RETRY_INITIAL: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(30);

// Almost every message is a Line; boxing it would only add an allocation.
#[allow(clippy::large_enum_variant)]
pub(crate) enum BatchMsg {
    /// One entry. `checkpoint` is (container id, Docker timestamp in ns) of
    /// the newest line this entry accounts for.
    Line {
        entry: LogEntry,
        checkpoint: Option<(Arc<str>, i64)>,
    },
    /// Send what is pending now and save checkpoints (a follower stopped).
    Flush,
}

type Pending = Vec<(LogEntry, Option<(Arc<str>, i64)>)>;

pub(crate) struct Batcher {
    pub sink: Arc<dyn LogSink>,
    pub checkpoints: Arc<Checkpoints>,
    pub status: StatusHandle,
    pub batch_max: usize,
    pub linger: Duration,
    /// Cancelled on shutdown: failed sends are then given up (not retried);
    /// their checkpoints are not moved, so the lines are read again next time.
    pub stop: CancellationToken,
    /// Set when the sink answered `Closed`; `stop` is cancelled too.
    pub sink_closed: Arc<AtomicBool>,
    /// Wakes the checkpoint saver.
    pub save_now: Arc<Notify>,
}

impl Batcher {
    pub async fn run(self, mut rx: mpsc::Receiver<BatchMsg>) {
        let batch_max = self.batch_max.max(1);
        let mut pending: Pending = Vec::with_capacity(batch_max);
        while let Some(first) = rx.recv().await {
            let mut flush = self.take(first, &mut pending);
            let deadline = Instant::now() + self.linger;
            while !flush && pending.len() < batch_max {
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(msg) => flush = self.take(msg, &mut pending),
                        None => break,
                    },
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
            if !pending.is_empty() {
                let batch = std::mem::take(&mut pending);
                self.deliver(batch).await;
            }
            if flush {
                self.save_now.notify_one();
            }
        }
        self.save_now.notify_one();
    }

    /// Adds a message; true when it asks for a flush.
    fn take(&self, msg: BatchMsg, pending: &mut Pending) -> bool {
        match msg {
            BatchMsg::Line { entry, checkpoint } => {
                pending.push((entry, checkpoint));
                false
            }
            BatchMsg::Flush => true,
        }
    }

    /// Sends one batch, retrying until it is accepted, rejected, or the
    /// collector stops.
    async fn deliver(&self, batch: Pending) {
        // Halves of a batch the sink called too large are queued here.
        let mut queue = vec![batch];
        while let Some(batch) = queue.pop() {
            let mut backoff = RETRY_INITIAL;
            loop {
                let entries: Vec<LogEntry> = batch.iter().map(|(e, _)| e.clone()).collect();
                match self.sink.send(entries).await {
                    Ok(()) => {
                        self.status.add_sent(batch.len() as u64);
                        self.apply_checkpoints(&batch);
                        break;
                    }
                    Err(SinkError::Rejected(msg)) => {
                        error!(entries = batch.len(), error = %msg, "log sink rejected a batch; it is dropped");
                        self.status
                            .set_error(format!("sink rejected a batch: {msg}"));
                        self.apply_checkpoints(&batch);
                        break;
                    }
                    Err(SinkError::TooLarge(_)) if batch.len() > 1 => {
                        // Second half pushed first so the first half goes out first.
                        let mut first = batch;
                        let second = first.split_off(first.len() / 2);
                        queue.push(second);
                        queue.push(first);
                        break;
                    }
                    Err(SinkError::TooLarge(n)) => {
                        error!(
                            entries = n,
                            "log sink cannot take even one entry; it is dropped"
                        );
                        self.apply_checkpoints(&batch);
                        break;
                    }
                    Err(SinkError::Closed) => {
                        warn!("log sink is closed; the collector stops");
                        self.sink_closed.store(true, Ordering::SeqCst);
                        self.stop.cancel();
                        return;
                    }
                    Err(e @ (SinkError::Full | SinkError::Unavailable(_))) => {
                        if self.stop.is_cancelled() {
                            warn!(entries = batch.len(), error = %e, "shutting down with an undelivered batch; it will be read again next start");
                            return;
                        }
                        debug!(error = %e, ?backoff, "log sink busy, retrying");
                        self.status.set_error(format!("log sink: {e}"));
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = self.stop.cancelled() => {}
                        }
                        backoff = (backoff * 2).min(RETRY_MAX);
                    }
                }
            }
        }
    }

    fn apply_checkpoints(&self, batch: &Pending) {
        for (_, checkpoint) in batch {
            if let Some((id, ts)) = checkpoint {
                self.checkpoints.advance(id, *ts);
            }
        }
    }
}
