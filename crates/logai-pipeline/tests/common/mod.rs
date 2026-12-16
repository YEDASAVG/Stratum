//! Fakes shared by the pipeline tests: a log store whose failures the test
//! controls, and a vector store that counts calls. Both wrap `MemoryStore`.

#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use logai_core::{LogEntry, LogLevel, RawLogEntry};
use logai_pipeline::IngestConfig;
use logai_store::memory::MemoryStore;
use logai_store::{
    BucketQuery, BucketStats, LogQuery, LogRow, LogStats, LogStore, Metric, StoreError,
    StoreResult, VectorFilter, VectorHit, VectorPoint, VectorStore, VectorTouch,
};
use tokio::sync::watch;

pub fn entry(service: &str, level: LogLevel, message: &str) -> LogEntry {
    LogEntry::from_raw(RawLogEntry {
        message: message.to_string(),
        timestamp: None,
        service: Some(service.to_string()),
        level: Some(level),
        trace_id: None,
        fields: Default::default(),
    })
}

pub fn entries(n: usize, prefix: &str) -> Vec<LogEntry> {
    (0..n)
        .map(|i| {
            entry(
                "api",
                LogLevel::Info,
                &format!("{prefix} unique message {i}"),
            )
        })
        .collect()
}

/// Fast retries and short waits so tests run in milliseconds.
pub fn fast(mut cfg: IngestConfig) -> IngestConfig {
    cfg.batch_linger = Duration::from_millis(5);
    cfg.retry_initial = Duration::from_millis(5);
    cfg.retry_max = Duration::from_millis(20);
    cfg.drain_timeout = Duration::from_secs(5);
    cfg.embed_drain_timeout = Duration::from_secs(5);
    cfg
}

fn unavailable() -> StoreError {
    StoreError::Unavailable("test: backend is down".into())
}

/// `LogStore` with failures the test switches on and off.
pub struct FaultyLogStore {
    pub inner: Arc<MemoryStore>,
    /// While true every insert is `Unavailable`.
    pub down: AtomicBool,
    /// Scripted outcomes, one per insert call: 'U' Unavailable, 'B' Backend.
    pub script: Mutex<std::collections::VecDeque<char>>,
    /// The next N inserts are `Unavailable`.
    pub unavailable_next: AtomicU32,
    /// The next N inserts are `Backend`.
    pub backend_next: AtomicU32,
    /// A batch with a row whose message contains this is `Backend`.
    pub poison: Mutex<Option<String>>,
    /// Inserts wait while this is true.
    pub blocked: watch::Sender<bool>,
    /// Size of every insert_batch call, in order.
    pub calls: Mutex<Vec<usize>>,
    /// Ids of every row stored, in order (a row stored twice shows twice).
    pub inserted_ids: Mutex<Vec<uuid::Uuid>>,
}

impl FaultyLogStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            down: AtomicBool::new(false),
            script: Mutex::new(Default::default()),
            unavailable_next: AtomicU32::new(0),
            backend_next: AtomicU32::new(0),
            poison: Mutex::new(None),
            blocked: watch::Sender::new(false),
            calls: Mutex::new(Vec::new()),
            inserted_ids: Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<usize> {
        self.calls.lock().unwrap().clone()
    }

    pub async fn count(&self) -> usize {
        self.inner.stats(Utc::now()).await.unwrap().total_logs as usize
    }

    pub fn stored_ids(&self) -> Vec<uuid::Uuid> {
        self.inserted_ids.lock().unwrap().clone()
    }
}

fn take_one(counter: &AtomicU32) -> bool {
    let mut n = counter.load(Ordering::SeqCst);
    while n > 0 {
        match counter.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

#[async_trait]
impl LogStore for FaultyLogStore {
    fn backend_name(&self) -> &'static str {
        "faulty"
    }
    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }
    async fn insert_batch(&self, entries: &[LogEntry]) -> StoreResult<()> {
        self.calls.lock().unwrap().push(entries.len());
        let mut rx = self.blocked.subscribe();
        let _ = rx.wait_for(|b| !*b).await;
        let scripted = self.script.lock().unwrap().pop_front();
        match scripted {
            Some('U') => return Err(unavailable()),
            Some('B') => return Err(StoreError::Backend("test: scripted".into())),
            _ => {}
        }
        if self.down.load(Ordering::SeqCst) || take_one(&self.unavailable_next) {
            return Err(unavailable());
        }
        if take_one(&self.backend_next) {
            return Err(StoreError::Backend("test: rejected".into()));
        }
        if let Some(marker) = self.poison.lock().unwrap().as_deref()
            && entries.iter().any(|e| e.message.contains(marker))
        {
            return Err(StoreError::Backend("test: poison row".into()));
        }
        self.inner.insert_batch(entries).await?;
        self.inserted_ids
            .lock()
            .unwrap()
            .extend(entries.iter().map(|e| e.id));
        Ok(())
    }
    async fn query(&self, query: &LogQuery) -> StoreResult<Vec<LogRow>> {
        self.inner.query(query).await
    }
    async fn services(&self) -> StoreResult<Vec<String>> {
        self.inner.services().await
    }
    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        self.inner.stats(now).await
    }
    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64> {
        self.inner.metric_value(service, metric, since).await
    }
    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats> {
        self.inner.bucket_stats(query).await
    }
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        LogStore::delete_older_than(self.inner.as_ref(), cutoff).await
    }
}

/// `VectorStore` that counts calls and can block upserts.
pub struct CountingVectorStore {
    pub inner: Arc<MemoryStore>,
    pub upsert_calls: AtomicU64,
    pub upserted_points: AtomicU64,
    pub touch_calls: AtomicU64,
    pub touches: Mutex<Vec<VectorTouch>>,
    pub existing_calls: AtomicU64,
    /// Upserts wait while this is true.
    pub blocked: watch::Sender<bool>,
}

impl CountingVectorStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            upsert_calls: AtomicU64::new(0),
            upserted_points: AtomicU64::new(0),
            touch_calls: AtomicU64::new(0),
            touches: Mutex::new(Vec::new()),
            existing_calls: AtomicU64::new(0),
            blocked: watch::Sender::new(false),
        })
    }

    pub async fn all_points(&self) -> Vec<VectorHit> {
        let probe =
            vec![1.0f32 / (logai_store::EMBEDDING_DIM as f32).sqrt(); logai_store::EMBEDDING_DIM];
        self.inner
            .search(
                &probe,
                &VectorFilter::default(),
                logai_store::MAX_SEARCH_LIMIT,
            )
            .await
            .unwrap()
    }
}

#[async_trait]
impl VectorStore for CountingVectorStore {
    fn backend_name(&self) -> &'static str {
        "counting"
    }
    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }
    async fn upsert(&self, points: Vec<VectorPoint>) -> StoreResult<()> {
        let mut rx = self.blocked.subscribe();
        let _ = rx.wait_for(|b| !*b).await;
        self.upsert_calls.fetch_add(1, Ordering::SeqCst);
        self.upserted_points
            .fetch_add(points.len() as u64, Ordering::SeqCst);
        self.inner.upsert(points).await
    }
    async fn existing_ids(&self, ids: &[u64]) -> StoreResult<HashSet<u64>> {
        self.existing_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.existing_ids(ids).await
    }
    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()> {
        self.touch_calls.fetch_add(1, Ordering::SeqCst);
        self.touches.lock().unwrap().extend(touches.iter().cloned());
        self.inner.touch(touches).await
    }
    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>> {
        self.inner.search(vector, filter, limit).await
    }
    async fn count(&self) -> StoreResult<u64> {
        self.inner.count().await
    }
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        VectorStore::delete_older_than(self.inner.as_ref(), cutoff).await
    }
}

/// Polls `check` every 10 ms until it is true or `within` passes.
pub async fn eventually<F, Fut>(within: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let end = tokio::time::Instant::now() + within;
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
