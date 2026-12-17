//! Full ingest worker: NATS `logs.ingest` -> `IngestWorker` -> ClickHouse
//! (logs) and Qdrant (vectors), through the `logai-store-full` backends.
//!
//! Same subject, payload, table and collection as v0.2.0, so it runs
//! against existing data. Startup waits for ClickHouse and Qdrant to come
//! up; SIGTERM or Ctrl+C stops the subscription and stores what is queued.

mod config;
mod feeder;

use std::error::Error;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::Event;
use logai_core::{WORKER_HEARTBEAT_EVERY, WORKER_HEARTBEAT_SUBJECT};
use logai_embed::Embedder;
use logai_pipeline::{
    CancellationToken, IngestConfig, IngestWorker, LogThrottle, cancel_on_shutdown_signal,
    ingest_channel, retention_loop,
};
use logai_store::{LogStore, StoreError, StoreResult, VectorStore};
use logai_store_full::{
    ClickHouseLogStore, DEFAULT_COLLECTION, DEFAULT_DATABASE, QdrantVectorStore, redact_urls,
};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::feeder::{FeedEnd, Feeder};

/// NATS subject the API publishes to.
const INGEST_SUBJECT: &str = "logs.ingest";
/// How often old rows are deleted when `STRATUM_RETENTION_DAYS` is set.
const RETENTION_EVERY: Duration = Duration::from_secs(3600);
const STARTUP_RETRY_MAX: Duration = Duration::from_secs(30);
/// The slow-consumer warning is logged at most this often.
const SLOW_CONSUMER_LOG_EVERY: Duration = Duration::from_secs(10);

type BoxError = Box<dyn Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    tracing_subscriber::fmt::init();

    let config = Config::from_env().map_err(|e| {
        error!("{e}");
        e
    })?;
    let shutdown = cancel_on_shutdown_signal();

    let logs: Arc<dyn LogStore> = Arc::new(ClickHouseLogStore::new(
        &config.clickhouse_url,
        DEFAULT_DATABASE,
    ));
    let vectors: Arc<dyn VectorStore> = Arc::new(
        QdrantVectorStore::new(&config.qdrant_url, DEFAULT_COLLECTION).map_err(|e| {
            error!(error = %e, "Invalid Qdrant settings");
            e
        })?,
    );

    // Database, table and collection (same DDL as v0.2.0). Waits while
    // ClickHouse and Qdrant are still starting.
    info!(url = %redact_urls(&config.clickhouse_url), database = DEFAULT_DATABASE, "Preparing ClickHouse");
    if !wait_until_ready("ClickHouse", &shutdown, || logs.ensure_ready()).await? {
        return Ok(());
    }
    info!("ClickHouse ready");
    info!(url = %redact_urls(&config.qdrant_url), collection = DEFAULT_COLLECTION, "Preparing Qdrant");
    if !wait_until_ready("Qdrant", &shutdown, || vectors.ensure_ready()).await? {
        return Ok(());
    }
    info!("Qdrant ready");

    // The model loads in the background, so logs are stored from the first
    // message. Only the logs that fit in the embed queue (about 4,000) wait
    // for the model; the rest of what arrives before it is ready is stored
    // without a vector (`embed_dropped`, reported as a rate-limited warning).
    let embedder = Embedder::spawn_load(None);

    let slow_consumer = SlowConsumerLog::new();
    let Some(nats) = connect_nats(&config.nats_url, &shutdown, slow_consumer.clone()).await else {
        return Ok(());
    };
    let subscriber = nats.subscribe(INGEST_SUBJECT).await?;
    // Make sure the server has the subscription before the first heartbeat
    // tells the API that logs can flow.
    nats.flush().await?;
    info!(subject = INGEST_SUBJECT, "Subscribed");
    // While subscribed, tell the API we are here: it answers ingest with 503
    // when it has not heard this for 10 s.
    let heartbeat_stop = shutdown.child_token();
    let heartbeat = tokio::spawn(heartbeat_loop(
        nats.clone(),
        WORKER_HEARTBEAT_EVERY,
        heartbeat_stop.clone(),
    ));

    let ingest = IngestConfig {
        dedup: config.dedup,
        ..IngestConfig::full()
    };
    info!(
        dedup = config.dedup,
        queue_capacity = config.queue_capacity,
        retention_days = ?config.retention_days,
        "Worker ready, waiting for logs"
    );
    let (tx, rx) = ingest_channel(config.queue_capacity);
    let worker = IngestWorker::new(logs.clone(), vectors.clone(), embedder, ingest);
    // The worker gets its own token: it starts draining only after the
    // subscription is drained into its queue.
    let worker_stop = CancellationToken::new();
    let worker_task = tokio::spawn(worker.run(rx, worker_stop.clone()));

    if let Some(days) = config.retention_days {
        tokio::spawn(retention_loop(
            logs.clone(),
            vectors.clone(),
            chrono::Duration::days(i64::from(days)),
            RETENTION_EVERY,
            shutdown.clone(),
        ));
    }

    let end = Feeder::new(tx, shutdown.clone()).run(subscriber).await;
    heartbeat_stop.cancel();
    let _ = heartbeat.await;
    worker_stop.cancel();
    let result = worker_task.await;
    // Flush anything the client still buffers (nothing is published here,
    // but the drain also closes the connection cleanly).
    let _ = nats.drain().await;
    slow_consumer.report_rest();

    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            error!(error = %e, "Ingest worker stopped with lost logs");
            return Err(e.into());
        }
        Err(e) => {
            error!(error = %e, "Ingest worker task failed");
            return Err(e.into());
        }
    }
    match end {
        FeedEnd::Shutdown => {
            info!("Worker shut down cleanly");
            Ok(())
        }
        FeedEnd::SubscriptionEnded => Err("the NATS subscription ended unexpectedly".into()),
        FeedEnd::QueueClosed => Err("the ingest queue closed unexpectedly".into()),
    }
}

/// Calls `ensure_ready` until it succeeds. `Unavailable` (the service is
/// still starting, or unreachable) waits and retries, 1 s doubling to 30 s.
/// Other errors stop startup. `Ok(false)`: shutdown was requested.
async fn wait_until_ready<F, Fut>(
    what: &str,
    shutdown: &CancellationToken,
    mut ensure_ready: F,
) -> Result<bool, StoreError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = StoreResult<()>>,
{
    let mut wait = Duration::from_secs(1);
    loop {
        let result = tokio::select! {
            _ = shutdown.cancelled() => return Ok(false),
            r = ensure_ready() => r,
        };
        match result {
            Ok(()) => return Ok(true),
            Err(e) if e.is_retryable() => {
                warn!(error = %e, retry_in_secs = wait.as_secs(), "{what} is not reachable yet; retrying");
            }
            Err(e) => {
                error!(error = %e, "{what} setup failed");
                return Err(e);
            }
        }
        tokio::select! {
            _ = shutdown.cancelled() => return Ok(false),
            _ = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(STARTUP_RETRY_MAX);
    }
}

/// async-nats reports every message it drops (its subscription buffer is
/// full) as its own `SlowConsumer` event. One warning per event would be a
/// per-entry log flood (section 5.3), so the events are counted and logged
/// at most once per [`SLOW_CONSUMER_LOG_EVERY`].
#[derive(Clone)]
struct SlowConsumerLog(Arc<Mutex<LogThrottle>>);

impl SlowConsumerLog {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(LogThrottle::new(
            SLOW_CONSUMER_LOG_EVERY,
        ))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LogThrottle> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One dropped message. Returns the count to log now, if one is due.
    fn record(&self, now: Instant) -> Option<u64> {
        self.lock().add(1, now)
    }

    fn on_event(&self, subscription: u64) {
        if let Some(dropped) = self.record(Instant::now()) {
            warn!(
                subscription,
                dropped, "NATS dropped messages: the worker fell behind (slow consumer)"
            );
        }
    }

    /// At shutdown: logs the drops not reported yet.
    fn report_rest(&self) {
        let dropped = self.lock().take();
        if dropped > 0 {
            warn!(
                dropped,
                "NATS dropped messages: the worker fell behind (slow consumer)"
            );
        }
    }
}

/// Publishes a small heartbeat on [`WORKER_HEARTBEAT_SUBJECT`] every
/// `every` until `stop` is cancelled. Failures are only logged: the client
/// buffers while NATS is away and reconnects (resubscribing first).
async fn heartbeat_loop(nats: async_nats::Client, every: Duration, stop: CancellationToken) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        if let Err(e) = nats.publish(WORKER_HEARTBEAT_SUBJECT, "alive".into()).await {
            warn!(error = %e, "Could not publish the worker heartbeat");
        }
    }
}

/// Connects to NATS, retrying while it is not reachable. Lost connections
/// later are re-established by the client. `None`: shutdown was requested.
async fn connect_nats(
    url: &str,
    shutdown: &CancellationToken,
    slow_consumer: SlowConsumerLog,
) -> Option<async_nats::Client> {
    info!(url = %redact_urls(url), "Connecting to NATS");
    let mut wait = Duration::from_secs(1);
    loop {
        let slow_consumer = slow_consumer.clone();
        let connect = async_nats::ConnectOptions::new()
            .event_callback(move |event| {
                let slow_consumer = slow_consumer.clone();
                async move {
                    match event {
                        Event::SlowConsumer(sid) => slow_consumer.on_event(sid),
                        Event::Disconnected => warn!("Disconnected from NATS; reconnecting"),
                        Event::Connected => info!("Connected to NATS"),
                        other => info!(event = %other, "NATS event"),
                    }
                }
            })
            .connect(url);
        let result = tokio::select! {
            _ = shutdown.cancelled() => return None,
            r = connect => r,
        };
        match result {
            Ok(client) => return Some(client),
            Err(e) => warn!(
                error = %redact_urls(&e.to_string()),
                retry_in_secs = wait.as_secs(),
                "NATS is not reachable yet; retrying"
            ),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            _ = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(STARTUP_RETRY_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test(start_paused = true)]
    async fn startup_waits_for_unavailable_backends() {
        let calls = AtomicU32::new(0);
        let token = CancellationToken::new();
        let ready = wait_until_ready("test", &token, || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 3 {
                    Err(StoreError::Unavailable("starting".into()))
                } else {
                    Ok(())
                }
            }
        })
        .await
        .unwrap();
        assert!(ready);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn startup_stops_on_a_real_setup_error() {
        let token = CancellationToken::new();
        let err = wait_until_ready("test", &token, || async {
            Err(StoreError::Backend("bad schema".into()))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, StoreError::Backend(_)));
    }

    #[test]
    fn slow_consumer_events_are_logged_as_a_rate_limited_count() {
        // async-nats sends one event per dropped message.
        let log = SlowConsumerLog::new();
        let start = Instant::now();
        assert_eq!(log.record(start), Some(1), "the first drop is reported");
        let mut reports = 0;
        for i in 0..2000u64 {
            if log.record(start + Duration::from_millis(i * 2)).is_some() {
                reports += 1;
            }
        }
        assert_eq!(reports, 0, "no warning per dropped message");
        assert_eq!(
            log.record(start + SLOW_CONSUMER_LOG_EVERY),
            Some(2001),
            "one warning with the count since the last one"
        );
        log.record(start + SLOW_CONSUMER_LOG_EVERY + Duration::from_secs(1));
        assert_eq!(log.lock().take(), 1);
    }

    #[tokio::test]
    async fn startup_wait_ends_on_shutdown() {
        let token = CancellationToken::new();
        token.cancel();
        let ready = wait_until_ready("test", &token, || async {
            Err(StoreError::Unavailable("down".into()))
        })
        .await
        .unwrap();
        assert!(!ready);
    }

    /// Live NATS only (`STRATUM_TEST_NATS_URL`); skipped when unset.
    #[tokio::test]
    async fn heartbeats_flow_until_stopped() {
        use futures::StreamExt;
        let Some(url) = std::env::var("STRATUM_TEST_NATS_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("skipped (STRATUM_TEST_NATS_URL not set)");
            return;
        };
        let watcher = async_nats::connect(&url).await.unwrap();
        let mut beats = watcher.subscribe(WORKER_HEARTBEAT_SUBJECT).await.unwrap();
        watcher.flush().await.unwrap();
        let worker = async_nats::connect(&url).await.unwrap();
        let stop = CancellationToken::new();
        let task = tokio::spawn(heartbeat_loop(
            worker,
            Duration::from_millis(50),
            stop.clone(),
        ));
        for _ in 0..3 {
            tokio::time::timeout(Duration::from_secs(5), beats.next())
                .await
                .expect("no heartbeat")
                .unwrap();
        }
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    /// Live NATS only (`STRATUM_TEST_NATS_URL`); skipped when unset. The
    /// whole Full path except ClickHouse and Qdrant: publish on
    /// `logs.ingest`, the feeder queues it, `IngestWorker` stores it, and
    /// shutdown drains the subscription.
    #[tokio::test]
    async fn nats_to_store_end_to_end() {
        let Some(url) = std::env::var("STRATUM_TEST_NATS_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("skipped (STRATUM_TEST_NATS_URL not set)");
            return;
        };
        let client = async_nats::connect(&url).await.unwrap();
        let subject = INGEST_SUBJECT;
        let sub = client.subscribe(subject).await.unwrap();
        client.flush().await.unwrap();

        let store = logai_store::memory::MemoryStore::new();
        let (tx, rx) = ingest_channel(100);
        let worker = IngestWorker::new(
            store.clone(),
            store.clone(),
            logai_embed::Embedder::fake(),
            IngestConfig::full(),
        );
        let worker_stop = CancellationToken::new();
        let worker_task = tokio::spawn(worker.run(rx, worker_stop.clone()));
        let shutdown = CancellationToken::new();
        let feeder = tokio::spawn(Feeder::new(tx, shutdown.clone()).run(sub));

        let publisher = async_nats::connect(&url).await.unwrap();
        for i in 0..500 {
            let entry = logai_core::LogEntry::from_raw(logai_core::RawLogEntry {
                message: format!("nats e2e {i}"),
                timestamp: None,
                service: Some("e2e".into()),
                level: None,
                trace_id: None,
                fields: Default::default(),
            });
            publisher
                .publish(subject, serde_json::to_vec(&entry).unwrap().into())
                .await
                .unwrap();
        }
        publisher.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        shutdown.cancel();
        assert_eq!(feeder.await.unwrap(), FeedEnd::Shutdown);
        worker_stop.cancel();
        worker_task.await.unwrap().unwrap();
        let stored = store
            .query(&logai_store::LogQuery {
                service: Some("e2e".into()),
                limit: 1000,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(stored.len(), 500);
    }
}
