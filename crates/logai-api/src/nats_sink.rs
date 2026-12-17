//! `LogSink` for Full: publishes each entry as JSON on the NATS subject the
//! worker subscribes to (`logs.ingest`), one message per entry, the same
//! wire format as v0.2.0.
//!
//! NATS drops a message when nobody is subscribed, so the API must not
//! answer 200 while no worker runs (after a host reboot Docker starts every
//! container at once, ignoring `depends_on`; or only the worker restarts).
//! The worker publishes a heartbeat on [`WORKER_HEARTBEAT_SUBJECT`] every
//! 3 s while it is subscribed; [`NatsSink::watch_worker_heartbeat`] listens
//! for it, and `send` answers `SinkError::Unavailable` (HTTP 503 with
//! `Retry-After`) when no heartbeat came in the last 10 s. Clients and the
//! collector retry 503 without losing their place.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_nats::client::PublishErrorKind;
use async_trait::async_trait;
use futures_util::StreamExt;
use logai_core::{
    LogEntry, LogSink, SinkError, WORKER_HEARTBEAT_SUBJECT, WORKER_HEARTBEAT_TIMEOUT,
};
use tracing::{debug, info, warn};

/// Subject the worker reads.
pub const INGEST_SUBJECT: &str = "logs.ingest";

/// How long a batch may wait for room in the client's send buffer (it fills
/// while NATS is down) before the API answers 503. The buffer holds about
/// 2,048 messages (async-nats default), so with NATS down roughly two full
/// 1,000-entry batches are still accepted and held in memory before 503s
/// start; v0.2.0 behaved the same.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(2);

/// When the API last heard an ingest worker's heartbeat.
#[derive(Debug)]
pub struct WorkerPresence {
    base: Instant,
    /// Nanoseconds after `base` of the last heartbeat, plus one; 0: none.
    last: AtomicU64,
    timeout: Duration,
}

impl WorkerPresence {
    pub fn new(timeout: Duration) -> Self {
        Self {
            base: Instant::now(),
            last: AtomicU64::new(0),
            timeout,
        }
    }

    /// Records a heartbeat received at `at`.
    pub fn beat_at(&self, at: Instant) {
        let ns = at.saturating_duration_since(self.base).as_nanos() as u64 + 1;
        self.last.fetch_max(ns, Ordering::Relaxed);
    }

    /// True when a heartbeat arrived within the timeout before `now`.
    pub fn alive_at(&self, now: Instant) -> bool {
        match self.last.load(Ordering::Relaxed) {
            0 => false,
            ns => {
                let beat = self.base + Duration::from_nanos(ns - 1);
                now.saturating_duration_since(beat) <= self.timeout
            }
        }
    }

    /// The ingest gate: `Unavailable` when no worker was heard from.
    pub fn check_at(&self, now: Instant) -> Result<(), SinkError> {
        if self.alive_at(now) {
            Ok(())
        } else {
            Err(SinkError::Unavailable(format!(
                "no ingest worker is running (no heartbeat on {WORKER_HEARTBEAT_SUBJECT} in the last {} s), retry later",
                self.timeout.as_secs()
            )))
        }
    }
}

pub struct NatsSink {
    client: async_nats::Client,
    wait: Duration,
    /// `None`: no gate (tests and tools that publish without a worker).
    worker: Option<Arc<WorkerPresence>>,
}

impl NatsSink {
    /// A sink without the worker gate; see [`watch_worker_heartbeat`](Self::watch_worker_heartbeat).
    pub fn new(client: async_nats::Client) -> Self {
        Self {
            client,
            wait: DEFAULT_WAIT,
            worker: None,
        }
    }

    /// Turns on the worker gate: subscribes to the worker heartbeat (in a
    /// background task that resubscribes if the subscription ends) and
    /// refuses ingest while no heartbeat came within
    /// [`WORKER_HEARTBEAT_TIMEOUT`].
    pub async fn watch_worker_heartbeat(mut self) -> Result<Self, async_nats::SubscribeError> {
        let presence = Arc::new(WorkerPresence::new(WORKER_HEARTBEAT_TIMEOUT));
        let mut sub = self.client.subscribe(WORKER_HEARTBEAT_SUBJECT).await?;
        let client = self.client.clone();
        let seen = presence.clone();
        tokio::spawn(async move {
            let mut was_alive = false;
            loop {
                while let Some(_beat) = sub.next().await {
                    seen.beat_at(Instant::now());
                    if !was_alive {
                        info!("Ingest worker heartbeat received; accepting logs");
                        was_alive = true;
                    }
                }
                warn!("Worker heartbeat subscription ended; subscribing again");
                was_alive = false;
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    match client.subscribe(WORKER_HEARTBEAT_SUBJECT).await {
                        Ok(s) => {
                            sub = s;
                            break;
                        }
                        Err(e) => debug!(error = %e, "Heartbeat subscribe failed, retrying"),
                    }
                }
            }
        });
        self.worker = Some(presence);
        Ok(self)
    }

    /// The gate's state, when the gate is on.
    pub fn worker_presence(&self) -> Option<Arc<WorkerPresence>> {
        self.worker.clone()
    }

    pub async fn connect(url: &str) -> Result<Self, async_nats::ConnectError> {
        Ok(Self::new(async_nats::connect(url).await?))
    }

    /// Changes how long `send` waits for room in the send buffer.
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }
}

#[async_trait]
impl LogSink for NatsSink {
    /// All entries are checked (serialized, size limit) before the first is
    /// published, so a rejected batch publishes nothing. A batch that times
    /// out waiting for buffer room may be partly published; callers retry,
    /// which is the at-least-once delivery the storage contract allows.
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        if entries.is_empty() {
            return Ok(());
        }
        if let Some(worker) = &self.worker {
            worker.check_at(Instant::now())?;
        }
        let max_payload = self.client.server_info().max_payload;
        let mut payloads = Vec::with_capacity(entries.len());
        for entry in &entries {
            let payload = serde_json::to_vec(entry)
                .map_err(|e| SinkError::Rejected(format!("cannot encode log entry: {e}")))?;
            if max_payload > 0 && payload.len() > max_payload {
                return Err(SinkError::Rejected(format!(
                    "log entry {} is {} bytes, NATS accepts at most {max_payload}",
                    entry.id,
                    payload.len()
                )));
            }
            payloads.push(payload);
        }

        let publish_all = async {
            for (entry, payload) in entries.iter().zip(payloads) {
                self.client
                    .publish(INGEST_SUBJECT, payload.into())
                    .await
                    .map_err(|e| match e.kind() {
                        PublishErrorKind::MaxPayloadExceeded | PublishErrorKind::BadSubject => {
                            SinkError::Rejected(e.to_string())
                        }
                        PublishErrorKind::Send => SinkError::Unavailable(e.to_string()),
                    })?;
                debug!(id = %entry.id, level = ?entry.level, service = %entry.service, "Log published to NATS");
            }
            Ok(())
        };
        match tokio::time::timeout(self.wait, publish_all).await {
            Ok(result) => result,
            Err(_) => Err(SinkError::Full),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_opens_on_a_heartbeat_and_closes_after_the_timeout() {
        let p = WorkerPresence::new(Duration::from_secs(10));
        let t0 = Instant::now();
        // Never heard from: refused (a fresh API before the worker runs).
        assert!(!p.alive_at(t0));
        assert!(matches!(p.check_at(t0), Err(SinkError::Unavailable(_))));
        p.beat_at(t0);
        assert!(p.check_at(t0).is_ok());
        assert!(p.alive_at(t0 + Duration::from_secs(10)));
        // The worker stopped: refused once 10 s pass without a heartbeat.
        let late = t0 + Duration::from_millis(10_001);
        match p.check_at(late) {
            Err(SinkError::Unavailable(m)) => {
                assert!(m.contains("no ingest worker"), "{m}");
            }
            other => panic!("want Unavailable, got {other:?}"),
        }
        // It came back.
        p.beat_at(late);
        assert!(p.check_at(late + Duration::from_secs(3)).is_ok());
        // An older heartbeat delivered late does not move the time back.
        p.beat_at(t0);
        assert!(p.alive_at(late + Duration::from_secs(9)));
    }

    #[test]
    fn the_gate_answers_503_with_retry_after() {
        let p = WorkerPresence::new(Duration::from_secs(10));
        let err = p.check_at(Instant::now()).unwrap_err();
        let response = crate::handlers::sink_error_response(err);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(
            response
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER)
        );
    }

    /// Live NATS only (`STRATUM_TEST_NATS_URL`); skipped when unset.
    #[tokio::test]
    async fn ingest_waits_for_a_worker_heartbeat() {
        let Some(url) = std::env::var("STRATUM_TEST_NATS_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("skipped (STRATUM_TEST_NATS_URL not set)");
            return;
        };
        let client = async_nats::connect(&url).await.unwrap();
        let sink = NatsSink::new(client.clone())
            .watch_worker_heartbeat()
            .await
            .unwrap();
        client.flush().await.unwrap();
        let entry = || {
            LogEntry::from_raw(logai_core::RawLogEntry {
                message: "gate".into(),
                timestamp: None,
                service: Some("gate".into()),
                level: None,
                trace_id: None,
                fields: Default::default(),
            })
        };
        assert!(matches!(
            sink.send(vec![entry()]).await,
            Err(SinkError::Unavailable(_))
        ));
        let worker = async_nats::connect(&url).await.unwrap();
        worker
            .publish(WORKER_HEARTBEAT_SUBJECT, "alive".into())
            .await
            .unwrap();
        worker.flush().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match sink.send(vec![entry()]).await {
                Ok(()) => break,
                Err(SinkError::Unavailable(_)) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                other => panic!("the heartbeat did not open the gate: {other:?}"),
            }
        }
    }

    /// Live NATS only (`STRATUM_TEST_NATS_URL`, for example
    /// `nats://127.0.0.1:4222`); skipped when unset.
    #[tokio::test]
    async fn publishes_one_message_per_entry_on_logs_ingest() {
        let Some(url) = std::env::var("STRATUM_TEST_NATS_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("skipped (STRATUM_TEST_NATS_URL not set)");
            return;
        };
        let client = async_nats::connect(&url).await.unwrap();
        let mut sub = client.subscribe(INGEST_SUBJECT).await.unwrap();
        client.flush().await.unwrap();
        let sink = NatsSink::new(client.clone());

        let entries: Vec<LogEntry> = (0..3)
            .map(|i| {
                LogEntry::from_raw(logai_core::RawLogEntry {
                    message: format!("m{i}"),
                    timestamp: None,
                    service: Some("svc".into()),
                    level: None,
                    trace_id: None,
                    fields: Default::default(),
                })
            })
            .collect();
        sink.send(entries.clone()).await.unwrap();
        for expected in &entries {
            let msg = tokio::time::timeout(Duration::from_secs(5), sub.next())
                .await
                .unwrap()
                .unwrap();
            let got: LogEntry = serde_json::from_slice(&msg.payload).unwrap();
            assert_eq!(got.id, expected.id);
        }

        // Larger than the server's max payload: rejected before publishing.
        let huge = LogEntry::from_raw(logai_core::RawLogEntry {
            message: "x".repeat(client.server_info().max_payload + 1),
            timestamp: None,
            service: None,
            level: None,
            trace_id: None,
            fields: Default::default(),
        });
        assert!(matches!(
            sink.send(vec![huge]).await,
            Err(SinkError::Rejected(_))
        ));
    }
}
