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
use tracing::{debug, error, info, warn};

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

/// `last_error` of sink problems starts with this, so it can be cleared once
/// the sink works again without touching Docker errors.
const SINK_ERROR_PREFIX: &str = "log sink: ";

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    /// Accepted, or refused for good (and dropped on purpose).
    Done,
    /// Not delivered and not retried any more (shutdown or sink closed).
    GaveUp,
}

pub(crate) struct Batcher {
    pub sink: Arc<dyn LogSink>,
    pub checkpoints: Arc<Checkpoints>,
    pub status: StatusHandle,
    pub batch_max: usize,
    pub linger: Duration,
    /// Cancelled on shutdown: failed sends are then given up (not retried);
    /// their checkpoints are not moved, so the lines are read again next time.
    /// Once one batch is given up, later batches are not sent either, so no
    /// checkpoint can move past the undelivered lines.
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
        let mut gave_up = false;
        let mut skipped = 0usize;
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
                if gave_up {
                    skipped += batch.len();
                } else {
                    gave_up = self.deliver(batch).await == Delivery::GaveUp;
                }
            }
            if flush {
                self.save_now.notify_one();
            }
        }
        if skipped > 0 {
            warn!(
                entries = skipped,
                "shutdown: later lines were not sent after a failed batch; they will be read again next start"
            );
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
    /// collector stops (then `GaveUp`: its checkpoints did not move).
    async fn deliver(&self, batch: Pending) -> Delivery {
        // Halves of a batch the sink called too large are queued here.
        let mut queue = vec![batch];
        while let Some(batch) = queue.pop() {
            let mut backoff = RETRY_INITIAL;
            let mut failures = 0u32;
            loop {
                let entries: Vec<LogEntry> = batch.iter().map(|(e, _)| e.clone()).collect();
                match self.sink.send(entries).await {
                    Ok(()) => {
                        if failures > 0 {
                            info!("log sink accepts batches again");
                            self.status.clear_error_starting_with(SINK_ERROR_PREFIX);
                        }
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
                        return Delivery::GaveUp;
                    }
                    Err(e @ (SinkError::Full | SinkError::Unavailable(_))) => {
                        if self.stop.is_cancelled() {
                            warn!(entries = batch.len(), error = %e, "shutting down with an undelivered batch; it will be read again next start");
                            return Delivery::GaveUp;
                        }
                        if failures == 0 {
                            warn!(error = %e, "log sink cannot take logs; holding them and retrying");
                        } else {
                            debug!(error = %e, ?backoff, "log sink still unavailable, retrying");
                        }
                        failures += 1;
                        self.status.set_error(format!("{SINK_ERROR_PREFIX}{e}"));
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            _ = self.stop.cancelled() => {}
                        }
                        backoff = (backoff * 2).min(RETRY_MAX);
                    }
                }
            }
        }
        Delivery::Done
    }

    fn apply_checkpoints(&self, batch: &Pending) {
        for (_, checkpoint) in batch {
            if let Some((id, ts)) = checkpoint {
                self.checkpoints.advance(id, *ts);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Answers sends from a script; Ok once the script is empty.
    struct ScriptedSink {
        script: Mutex<VecDeque<Result<(), SinkError>>>,
        sent: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl LogSink for ScriptedSink {
        async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
            let next = self.script.lock().unwrap().pop_front().unwrap_or(Ok(()));
            if next.is_ok() {
                self.sent
                    .lock()
                    .unwrap()
                    .push(entries.into_iter().map(|e| e.message).collect());
            }
            next
        }
    }

    fn line(id: &Arc<str>, ts: i64) -> BatchMsg {
        let entry = LogEntry::from_raw(logai_core::RawLogEntry {
            message: format!("line {ts}"),
            timestamp: None,
            service: None,
            level: None,
            trace_id: None,
            fields: Default::default(),
        });
        BatchMsg::Line {
            entry,
            checkpoint: Some((id.clone(), ts)),
        }
    }

    fn batcher(
        sink: Arc<ScriptedSink>,
        dir: &tempfile::TempDir,
        stop: CancellationToken,
    ) -> (Batcher, Arc<Checkpoints>, StatusHandle) {
        let checkpoints = Arc::new(Checkpoints::load(dir.path().join("state.json")));
        let status = StatusHandle::new();
        let b = Batcher {
            sink,
            checkpoints: checkpoints.clone(),
            status: status.clone(),
            batch_max: 100,
            linger: Duration::from_millis(5),
            stop,
            sink_closed: Arc::new(AtomicBool::new(false)),
            save_now: Arc::new(Notify::new()),
        };
        (b, checkpoints, status)
    }

    #[tokio::test]
    async fn shutdown_never_moves_a_checkpoint_past_a_failed_batch() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(ScriptedSink {
            script: Mutex::new(VecDeque::from([Err(SinkError::Unavailable("down".into()))])),
            sent: Mutex::new(Vec::new()),
        });
        let stop = CancellationToken::new();
        stop.cancel(); // shutting down: failed batches are given up
        let (b, checkpoints, _) = batcher(sink.clone(), &dir, stop);
        let id: Arc<str> = Arc::from("c1");
        let (tx, rx) = mpsc::channel(16);
        // Batch N (fails), then batch N+1 (the sink would accept it).
        tx.send(line(&id, 1)).await.unwrap();
        tx.send(BatchMsg::Flush).await.unwrap();
        tx.send(line(&id, 2)).await.unwrap();
        tx.send(BatchMsg::Flush).await.unwrap();
        drop(tx);
        b.run(rx).await;
        assert!(sink.sent.lock().unwrap().is_empty(), "N+1 was not sent");
        assert_eq!(checkpoints.resume_point("c1"), None);
    }

    #[tokio::test]
    async fn unavailable_holds_the_batch_and_shows_then_clears_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(ScriptedSink {
            script: Mutex::new(VecDeque::from([Err(SinkError::Unavailable(
                "the API refused the API key; check LOGAI_API_KEY (HTTP 401: )".into(),
            ))])),
            sent: Mutex::new(Vec::new()),
        });
        let (b, checkpoints, status) = batcher(sink.clone(), &dir, CancellationToken::new());
        let id: Arc<str> = Arc::from("c1");
        let (tx, rx) = mpsc::channel(16);
        let task = tokio::spawn(b.run(rx));
        tx.send(line(&id, 7)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // First attempt failed: position kept, error visible.
        assert_eq!(checkpoints.resume_point("c1"), None);
        let err = status.snapshot().last_error.unwrap();
        assert!(err.contains("LOGAI_API_KEY"), "{err}");
        // The retry (after 500 ms) succeeds: same batch, error cleared.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(*sink.sent.lock().unwrap(), vec![vec!["line 7".to_string()]]);
        assert_eq!(checkpoints.resume_point("c1"), Some(7));
        assert_eq!(status.snapshot().last_error, None);
        drop(tx);
        task.await.unwrap();
    }
}
