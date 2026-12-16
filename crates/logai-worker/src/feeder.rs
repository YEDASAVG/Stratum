//! NATS subscription -> ingest queue.
//!
//! Decodes each `logs.ingest` message (the JSON `LogEntry` the API
//! publishes, unchanged since v0.2.0) and puts it on the `IngestWorker`
//! queue. When the queue is full the feeder waits, so a store outage slows
//! the subscription down instead of dropping logs here. (Core NATS still
//! drops messages if the client's own subscription buffer, 65,536 messages,
//! overflows; that is logged as a slow consumer, the same limit as v0.2.0.)

use std::time::Duration;

use futures::{FutureExt, Stream, StreamExt};
use logai_core::LogEntry;
use logai_pipeline::CancellationToken;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// After shutdown starts, how long messages already delivered to this
/// client are still passed on.
pub const FEEDER_DRAIN: Duration = Duration::from_secs(2);

/// How the feeder ended.
#[derive(Debug, PartialEq, Eq)]
pub enum FeedEnd {
    /// Shutdown was requested and the subscription was drained.
    Shutdown,
    /// The subscription stream ended on its own.
    SubscriptionEnded,
    /// The ingest queue was closed (the worker stopped).
    QueueClosed,
}

pub struct Feeder {
    tx: mpsc::Sender<LogEntry>,
    shutdown: CancellationToken,
    deadline: Option<Instant>,
    /// Messages that were not a log entry.
    pub skipped: u64,
    /// Entries lost: shutdown ran out of time while the queue was full (this
    /// includes every message still buffered in the subscription then), or
    /// the queue was closed.
    pub dropped: u64,
}

impl Feeder {
    pub fn new(tx: mpsc::Sender<LogEntry>, shutdown: CancellationToken) -> Self {
        Self {
            tx,
            shutdown,
            deadline: None,
            skipped: 0,
            dropped: 0,
        }
    }

    fn begin_drain(&mut self) {
        if self.deadline.is_none() {
            self.deadline = Some(Instant::now() + FEEDER_DRAIN);
        }
    }

    /// Decodes one message and queues it. `false` means stop feeding: the
    /// queue is closed, or shutdown's time ran out with the queue full.
    pub async fn forward(&mut self, payload: &[u8]) -> bool {
        let entry = match serde_json::from_slice::<LogEntry>(payload) {
            Ok(entry) => entry,
            Err(e) => {
                self.skipped += 1;
                warn!(error = %e, bytes = payload.len(), "Skipping a NATS message that is not a log entry");
                return true;
            }
        };
        debug!(id = %entry.id, level = ?entry.level, service = %entry.service, "Received log");
        loop {
            if let Some(deadline) = self.deadline {
                return match tokio::time::timeout_at(deadline, self.tx.reserve()).await {
                    Ok(Ok(permit)) => {
                        permit.send(entry);
                        true
                    }
                    Ok(Err(_)) => {
                        self.dropped += 1;
                        false
                    }
                    Err(_) => {
                        self.dropped += 1;
                        false
                    }
                };
            }
            let shutdown = self.shutdown.clone();
            tokio::select! {
                permit = self.tx.reserve() => {
                    return match permit {
                        Ok(permit) => {
                            permit.send(entry);
                            true
                        }
                        Err(_) => {
                            self.dropped += 1;
                            false
                        }
                    };
                }
                _ = shutdown.cancelled() => {}
            }
            self.begin_drain();
        }
    }

    /// After the subscription's drain started: passes on what NATS already
    /// delivered until the drain deadline. Once the deadline passes (or the
    /// queue closes), every message still buffered is counted in `dropped`
    /// instead of being discarded uncounted. Returns how many were passed on.
    async fn drain_delivered<S, B>(&mut self, stream: &mut S) -> u64
    where
        S: Stream<Item = B> + Unpin,
        B: AsRef<[u8]>,
    {
        let deadline = self.deadline.unwrap_or_else(Instant::now);
        let mut passed = 0u64;
        loop {
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(payload)) => {
                    if !self.forward(payload.as_ref()).await {
                        break;
                    }
                    passed += 1;
                }
                Ok(None) => return passed,
                Err(_) => break,
            }
        }
        while let Some(Some(_)) = stream.next().now_or_never() {
            self.dropped += 1;
        }
        passed
    }

    /// Feeds until shutdown, then drains what NATS already delivered (for
    /// up to [`FEEDER_DRAIN`]).
    pub async fn run(mut self, mut sub: async_nats::Subscriber) -> FeedEnd {
        let end = loop {
            let shutdown = self.shutdown.clone();
            let message = tokio::select! {
                _ = shutdown.cancelled() => break FeedEnd::Shutdown,
                m = sub.next() => m,
            };
            let Some(message) = message else {
                break FeedEnd::SubscriptionEnded;
            };
            if !self.forward(&message.payload).await {
                break if self.deadline.is_some() {
                    FeedEnd::Shutdown
                } else {
                    FeedEnd::QueueClosed
                };
            }
        };
        if end == FeedEnd::Shutdown {
            self.begin_drain();
            // Stops new deliveries; messages already sent to us still arrive.
            match sub.drain().await {
                Ok(()) => {
                    let mut payloads = (&mut sub).map(|m| m.payload);
                    let passed = self.drain_delivered(&mut payloads).await;
                    info!(passed, "NATS subscription drained");
                }
                Err(e) => warn!(error = %e, "Could not drain the NATS subscription"),
            }
        }
        if self.dropped > 0 {
            warn!(
                dropped = self.dropped,
                "Shutdown: these logs from NATS could not be queued in time and are lost"
            );
        }
        if self.skipped > 0 {
            info!(
                skipped = self.skipped,
                "NATS messages skipped (not a log entry)"
            );
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logai_core::{LogLevel, RawLogEntry};

    fn payload(message: &str) -> Vec<u8> {
        let entry = LogEntry::from_raw(RawLogEntry {
            message: message.into(),
            timestamp: None,
            service: Some("svc".into()),
            level: Some(LogLevel::Error),
            trace_id: None,
            fields: Default::default(),
        });
        serde_json::to_vec(&entry).unwrap()
    }

    #[tokio::test]
    async fn forwards_log_entries_and_skips_other_messages() {
        let (tx, mut rx) = mpsc::channel(10);
        let mut feeder = Feeder::new(tx, CancellationToken::new());
        assert!(feeder.forward(&payload("one")).await);
        assert!(feeder.forward(b"not json").await);
        assert!(
            feeder
                .forward(br#"{"message":"raw entry, not parsed"}"#)
                .await
        );
        assert!(feeder.forward(&payload("two")).await);
        assert_eq!(feeder.skipped, 2);
        assert_eq!(rx.recv().await.unwrap().message, "one");
        assert_eq!(rx.recv().await.unwrap().message, "two");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn v0_2_0_payload_still_decodes() {
        // What the v0.2.0 API published (serde_json of LogEntry).
        let json = br#"{"id":"67e55044-10b1-426f-9247-bb680e5fe0c8","timestamp":"2026-01-02T03:04:05.678Z","level":"error","service":"api","message":"boom","raw":"{}","trace_id":null,"span_id":null,"error_category":null,"fields":{},"ingested_at":"2026-01-02T03:04:05.700Z"}"#;
        let (tx, mut rx) = mpsc::channel(1);
        let mut feeder = Feeder::new(tx, CancellationToken::new());
        assert!(feeder.forward(json).await);
        let entry = rx.recv().await.unwrap();
        assert_eq!(entry.service, "api");
        assert_eq!(entry.level, LogLevel::Error);
        assert_eq!(feeder.skipped, 0);
    }

    #[tokio::test]
    async fn waits_while_the_queue_is_full_and_gives_up_after_shutdown_drain() {
        let (tx, mut rx) = mpsc::channel(1);
        let token = CancellationToken::new();
        let mut feeder = Feeder::new(tx, token.clone());
        assert!(feeder.forward(&payload("fills the queue")).await);

        // Full queue: the feeder waits; room appears, it goes through.
        let task = tokio::spawn(async move {
            let ok = feeder.forward(&payload("waits")).await;
            (ok, feeder)
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished());
        assert_eq!(rx.recv().await.unwrap().message, "fills the queue");
        let (ok, mut feeder) = task.await.unwrap();
        assert!(ok);

        // Queue full again and shutdown: gives up after FEEDER_DRAIN.
        token.cancel();
        let started = Instant::now();
        assert!(!feeder.forward(&payload("too late")).await);
        assert!(started.elapsed() >= FEEDER_DRAIN - Duration::from_millis(50));
        assert_eq!(feeder.dropped, 1);
        assert_eq!(rx.recv().await.unwrap().message, "waits");
    }

    #[tokio::test]
    async fn closed_queue_stops_the_feeder() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let mut feeder = Feeder::new(tx, CancellationToken::new());
        assert!(!feeder.forward(&payload("x")).await);
        assert_eq!(feeder.dropped, 1);
    }

    fn buffered(n: usize) -> impl Stream<Item = Vec<u8>> + Unpin {
        futures::stream::iter((0..n).map(|i| payload(&format!("buffered {i}"))))
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_counts_every_buffered_message_it_could_not_queue() {
        // Store down, queue full, 50 messages already delivered by NATS.
        let (tx, _rx) = mpsc::channel(1);
        let token = CancellationToken::new();
        let mut feeder = Feeder::new(tx, token.clone());
        assert!(feeder.forward(&payload("fills the queue")).await);
        token.cancel();
        feeder.begin_drain();
        let passed = feeder.drain_delivered(&mut buffered(50)).await;
        assert_eq!(passed, 0);
        assert_eq!(feeder.dropped, 50, "every lost message is counted");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drain_queues_what_fits_and_counts_the_rest() {
        let (tx, mut rx) = mpsc::channel(5);
        let token = CancellationToken::new();
        let mut feeder = Feeder::new(tx, token.clone());
        token.cancel();
        feeder.begin_drain();
        let passed = feeder.drain_delivered(&mut buffered(20)).await;
        assert_eq!(passed, 5);
        assert_eq!(feeder.dropped, 15);
        assert_eq!(rx.recv().await.unwrap().message, "buffered 0");
    }

    #[tokio::test]
    async fn shutdown_drain_passes_everything_when_there_is_room() {
        let (tx, _rx) = mpsc::channel(100);
        let token = CancellationToken::new();
        let mut feeder = Feeder::new(tx, token.clone());
        token.cancel();
        feeder.begin_drain();
        let passed = feeder.drain_delivered(&mut buffered(30)).await;
        assert_eq!(passed, 30);
        assert_eq!(feeder.dropped, 0);
    }
}
