//! Stratum Lite storage: logs and vectors in one SQLite file (lite.md 4).
//!
//! `SqliteStore` implements both `LogStore` (rows, FTS5 keyword search,
//! stats) and `VectorStore` (sqlite-vec `vec0`, 384 floats, cosine). One
//! writer thread owns the only read-write connection; reads use a small pool
//! of read-only connections. The file is in WAL mode, so reads never wait
//! for writes.
//!
//! Durability: the file runs with `synchronous = NORMAL` in WAL mode. A
//! process crash (panic, `kill -9`, OOM kill) loses nothing that was
//! acknowledged. A power loss or kernel crash can lose the last few
//! acknowledged batches (those not yet synced by a checkpoint), but never
//! corrupts the file or leaves a batch half stored. This trade is what makes
//! about 200k rows/s on one writer possible.
//!
//! Files: `stratum.db` is created with mode 0600 and SQLite gives its `-wal`
//! and `-shm` files the same mode. A file the process cannot write is refused
//! at `open` (`Unavailable`) rather than opened read-only.
//!
//! ```no_run
//! # async fn demo() -> logai_store::StoreResult<()> {
//! use std::sync::Arc;
//! use logai_store::{LogStore, VectorStore};
//! use logai_store_lite::{SqliteConfig, SqliteStore};
//!
//! let store = SqliteStore::open(SqliteConfig::new("/data/stratum.db")).await?;
//! let logs: Arc<dyn LogStore> = store.clone();
//! let vectors: Arc<dyn VectorStore> = store.clone();
//! # let _ = (logs, vectors);
//! store.close().await?;
//! # Ok(()) }
//! ```

use std::collections::HashSet;
use std::collections::hash_map::{Entry, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use logai_store::{
    BucketQuery, BucketStats, EMBEDDING_DIM, LogEntry, LogLevel, LogQuery, LogRow, LogStats,
    LogStore, Metric, StoreError, StoreResult, VectorFilter, VectorHit, VectorPoint, VectorStore,
    VectorTouch, level_str,
};
use tokio::sync::{mpsc, oneshot};

mod error;
mod read;
mod schema;
mod text;
mod writer;

use error::backend;
use read::ReaderPool;
use writer::{Command, MergedTouch, NewLog, NewPoint, VacuumStep, Writer};

pub use schema::SCHEMA_VERSION;

/// Rows per delete transaction for `LogStore::delete_older_than`
/// (lite.md 4.5: about 200 ms per chunk).
pub const DEFAULT_DELETE_CHUNK: usize = 10_000;

/// Most vectors per delete transaction. A vec0 delete rewrites parts of its
/// chunk's blobs, and deletes scattered over many chunks cost about 50 us
/// each, so vector chunks are kept smaller than log chunks to keep every
/// transaction (and the ingest pause it causes) near 100 ms.
const VECTOR_DELETE_CHUNK: usize = 2_000;

/// Free pages released per `PRAGMA incremental_vacuum` step (16 MiB with
/// 4 KiB pages), so a big vacuum never blocks ingest for long.
const VACUUM_STEP_PAGES: u32 = 4096;

/// How to open the database file.
#[derive(Debug, Clone)]
pub struct SqliteConfig {
    /// `<data_dir>/stratum.db`. The directory must exist.
    pub path: PathBuf,
    /// Read-only connections in the pool. Default 4.
    pub read_connections: usize,
    /// Keep `LogEntry::raw` (`STRATUM_STORE_RAW`). Default false.
    pub store_raw: bool,
    /// Writer page cache in MB. Default 32.
    pub cache_mb: u32,
}

impl SqliteConfig {
    /// Defaults for everything but the path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            read_connections: 4,
            store_raw: false,
            cache_mb: 32,
        }
    }
}

/// What `SqliteStore::maintenance` enforces.
#[derive(Debug, Clone)]
pub struct MaintenancePolicy {
    /// Logs and vectors older than this are deleted (`STRATUM_RETENTION_DAYS`).
    /// Default 7 days.
    pub retention: chrono::Duration,
    /// Most vectors kept; the oldest above the cap are evicted
    /// (`STRATUM_VECTOR_MAX`). Default 200,000.
    pub vector_cap: u64,
    /// Rows per delete transaction. Default 10,000.
    pub delete_chunk: usize,
}

impl Default for MaintenancePolicy {
    fn default() -> Self {
        Self {
            retention: chrono::Duration::days(7),
            vector_cap: 200_000,
            delete_chunk: DEFAULT_DELETE_CHUNK,
        }
    }
}

/// What one `maintenance` run did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MaintenanceReport {
    /// Logs older than the retention.
    pub logs_deleted: u64,
    /// Vectors whose payload timestamp is older than the retention.
    pub vectors_deleted: u64,
    /// Oldest vectors removed to get back under the cap.
    pub vectors_evicted: u64,
    /// Vectors re-inserted so that sparse sqlite-vec chunks could be freed.
    pub vectors_moved: u64,
    /// Database pages returned to the file system by the vacuum.
    pub pages_freed: u64,
}

/// Logs (`LogStore`) and vectors (`VectorStore`) in one SQLite file.
///
/// `Arc<SqliteStore>` coerces to both `Arc<dyn LogStore>` and
/// `Arc<dyn VectorStore>`. Dropping the last `Arc` without `close` is safe:
/// every acknowledged write is already committed.
pub struct SqliteStore {
    tx: mpsc::Sender<Command>,
    readers: Arc<ReaderPool>,
    closed: AtomicBool,
    path: PathBuf,
    store_raw: bool,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("path", &self.path)
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Opens or creates the file, runs migrations, starts the writer thread
    /// and opens the read pool. A file with a newer schema than this build
    /// knows (`SCHEMA_VERSION`) is refused with `Backend`.
    pub async fn open(cfg: SqliteConfig) -> StoreResult<Arc<Self>> {
        let (tx, rx) = mpsc::channel(writer::CHANNEL_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel::<StoreResult<usize>>();
        let writer_path = cfg.path.clone();
        let cache_mb = cfg.cache_mb;
        let handle = std::thread::Builder::new()
            .name("stratum-sqlite-writer".into())
            .spawn(move || {
                let opened = schema::open_writer(&writer_path, cache_mb).and_then(|mut conn| {
                    let applied = schema::migrate(&mut conn)?;
                    Ok((conn, applied))
                });
                match opened {
                    Ok((conn, applied)) => {
                        let _ = ready_tx.send(Ok(applied));
                        Writer::new(conn).run(rx);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| StoreError::Unavailable(Box::new(e)))?;
        let applied = ready_rx
            .await
            .map_err(|_| backend("the SQLite writer thread stopped while opening"))??;
        if applied > 0 {
            tracing::info!(
                path = %cfg.path.display(),
                applied,
                version = SCHEMA_VERSION,
                "SQLite schema migrated"
            );
        }

        let reader_path = cfg.path.clone();
        let size = cfg.read_connections;
        let readers = tokio::task::spawn_blocking(move || ReaderPool::open(reader_path, size))
            .await
            .map_err(|e| backend(format!("opening SQLite readers failed: {e}")))??;

        Ok(Arc::new(Self {
            tx,
            readers: Arc::new(readers),
            closed: AtomicBool::new(false),
            path: cfg.path,
            store_raw: cfg.store_raw,
            writer: Mutex::new(Some(handle)),
        }))
    }

    /// Path of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Retention, vector cap, vacuum and checkpoint (lite.md 4.6). Every step
    /// is cut into short transactions so ingest keeps flowing meanwhile.
    pub async fn maintenance(&self, policy: &MaintenancePolicy) -> StoreResult<MaintenanceReport> {
        let chunk = policy.delete_chunk.max(1);
        let vector_chunk = chunk.min(VECTOR_DELETE_CHUNK);
        let cutoff = ms(Utc::now() - policy.retention);
        let mut report = MaintenanceReport {
            logs_deleted: self.delete_logs_before(cutoff, chunk).await?,
            vectors_deleted: self.delete_vectors_before(cutoff, vector_chunk).await?,
            ..Default::default()
        };
        loop {
            let n = self
                .call(|reply| Command::EnforceVectorCap {
                    cap: policy.vector_cap,
                    limit: vector_chunk,
                    reply,
                })
                .await?;
            report.vectors_evicted += n;
            if n == 0 {
                break;
            }
        }
        loop {
            let n = self
                .call(|reply| Command::CompactVectors {
                    limit: vector_chunk,
                    reply,
                })
                .await?;
            report.vectors_moved += n;
            if n == 0 {
                break;
            }
        }
        loop {
            let step: VacuumStep = self
                .call(|reply| Command::IncrementalVacuum {
                    pages: VACUUM_STEP_PAGES,
                    reply,
                })
                .await?;
            report.pages_freed += step.freed;
            if step.remaining == 0 || step.freed == 0 {
                break;
            }
        }
        // PASSIVE: never waits for readers, so ingest is not held up; with
        // journal_size_limit the WAL shrinks once a checkpoint resets it.
        self.call(Command::Checkpoint).await?;
        Ok(report)
    }

    /// Finishes queued writes, runs `wal_checkpoint(TRUNCATE)` and
    /// `PRAGMA optimize`, and stops the writer thread. Every later call
    /// returns `Closed`; calling `close` again is a no-op.
    pub async fn close(&self) -> StoreResult<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        let result = match self.tx.send(Command::Close(reply)).await {
            Ok(()) => rx.await.unwrap_or(Ok(())),
            // The writer is already gone; nothing is left to flush.
            Err(_) => Ok(()),
        };
        self.readers.close();
        let handle = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        result
    }

    /// Bytes on disk: the database file plus its WAL.
    pub fn db_bytes(&self) -> u64 {
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let mut wal = self.path.clone().into_os_string();
        wal.push("-wal");
        size(&self.path) + size(Path::new(&wal))
    }

    async fn call<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<StoreResult<T>>) -> Command,
    ) -> StoreResult<T> {
        if self.closed.load(Ordering::Acquire) {
            return Err(StoreError::Closed);
        }
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(make(reply))
            .await
            .map_err(|_| StoreError::Closed)?;
        rx.await.map_err(|_| StoreError::Closed)?
    }

    async fn read<T, F>(&self, f: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Connection) -> StoreResult<T> + Send + 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(StoreError::Closed);
        }
        self.readers.run(f).await
    }

    async fn delete_logs_before(&self, cutoff: i64, chunk: usize) -> StoreResult<u64> {
        let mut total = 0;
        loop {
            let n = self
                .call(|reply| Command::DeleteLogs {
                    cutoff,
                    limit: chunk,
                    reply,
                })
                .await?;
            total += n;
            if (n as usize) < chunk {
                return Ok(total);
            }
        }
    }

    async fn delete_vectors_before(&self, cutoff: i64, chunk: usize) -> StoreResult<u64> {
        let mut total = 0;
        loop {
            let n = self
                .call(|reply| Command::DeleteVectors {
                    cutoff,
                    limit: chunk,
                    reply,
                })
                .await?;
            total += n;
            if (n as usize) < chunk {
                return Ok(total);
            }
        }
    }

    /// Test and bench hook: live vectors per vec0 chunk id (empty chunks
    /// included with 0).
    #[doc(hidden)]
    pub async fn vector_chunks(&self) -> StoreResult<HashMap<i64, i64>> {
        self.read(read::vector_chunks).await
    }
}

// ---------------------------------------------------------------------------
// Conversions shared by the reader and writer code
// ---------------------------------------------------------------------------

/// Unix milliseconds; every bound and stored time goes through this, which
/// is the contract's millisecond truncation (floor, also before 1970).
pub(crate) fn ms(ts: DateTime<Utc>) -> i64 {
    ts.timestamp_millis()
}

/// `logs.level` code: the `LogLevel` order, 0 Trace to 5 Fatal.
pub(crate) fn level_code(level: LogLevel) -> i64 {
    match level {
        LogLevel::Trace => 0,
        LogLevel::Debug => 1,
        LogLevel::Info => 2,
        LogLevel::Warn => 3,
        LogLevel::Error => 4,
        LogLevel::Fatal => 5,
    }
}

pub(crate) fn level_from_code(code: i64) -> Option<LogLevel> {
    Some(match code {
        0 => LogLevel::Trace,
        1 => LogLevel::Debug,
        2 => LogLevel::Info,
        3 => LogLevel::Warn,
        4 => LogLevel::Error,
        5 => LogLevel::Fatal,
        _ => return None,
    })
}

/// u64 point ids are stored in SQLite's signed 64-bit key with the same bits,
/// so ids above `i64::MAX` become negative keys and come back unchanged.
pub(crate) fn point_id_to_sql(id: u64) -> i64 {
    id as i64
}

pub(crate) fn point_id_from_sql(id: i64) -> u64 {
    id as u64
}

/// Length, finiteness and a non-zero norm. A NaN, infinite or all-zero
/// vector has no cosine distance (vec0 returns NULL), so storing one would
/// break every later search that reaches it.
fn check_vector(vector: &[f32]) -> StoreResult<()> {
    if vector.len() != EMBEDDING_DIM {
        return Err(StoreError::InvalidInput(format!(
            "vector has {} values, expected {EMBEDDING_DIM}",
            vector.len()
        )));
    }
    if !vector.iter().all(|x| x.is_finite()) {
        return Err(StoreError::InvalidInput(
            "vector has a NaN or infinite value".into(),
        ));
    }
    // In f32, as sqlite-vec computes it: a squared length that overflows to
    // infinity or underflows to zero gives no distance either.
    let norm: f32 = vector.iter().map(|x| x * x).sum();
    if !norm.is_finite() || norm == 0.0 {
        return Err(StoreError::InvalidInput(
            "vector has zero (or overflowing) length".into(),
        ));
    }
    Ok(())
}

fn new_log(e: &LogEntry, store_raw: bool) -> NewLog {
    NewLog {
        id: e.id.into_bytes(),
        ts: ms(e.timestamp),
        level: level_code(e.level),
        service: e.service.clone(),
        message: e.message.clone(),
        raw: store_raw.then(|| e.raw.clone()),
        trace_id: e.trace_id.clone(),
        span_id: e.span_id.clone(),
        error_category: e.error_category.and_then(|c| {
            serde_json::to_value(c)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
        }),
        fields: if e.fields.is_empty() {
            None
        } else {
            serde_json::to_string(&e.fields).ok()
        },
        ingested_at: ms(e.ingested_at),
    }
}

// ---------------------------------------------------------------------------
// LogStore
// ---------------------------------------------------------------------------

#[async_trait]
impl LogStore for SqliteStore {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    /// The schema is created by `open`; this only checks the store is open.
    async fn ensure_ready(&self) -> StoreResult<()> {
        self.ensure_ready_inner()
    }

    async fn insert_batch(&self, entries: &[LogEntry]) -> StoreResult<()> {
        if entries.is_empty() {
            return self.ensure_ready_inner();
        }
        let rows: Vec<NewLog> = entries.iter().map(|e| new_log(e, self.store_raw)).collect();
        self.call(|reply| Command::InsertLogs(rows, reply)).await
    }

    async fn query(&self, query: &LogQuery) -> StoreResult<Vec<LogRow>> {
        let query = query.clone();
        self.read(move |conn| read::query_logs(conn, &query)).await
    }

    async fn services(&self) -> StoreResult<Vec<String>> {
        self.read(read::services).await
    }

    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        let mut stats = self.read(move |conn| read::stats(conn, now)).await?;
        stats.storage_bytes = Some(self.db_bytes());
        Ok(stats)
    }

    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64> {
        let service = service.to_string();
        self.read(move |conn| read::metric_value(conn, &service, metric, since))
            .await
    }

    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats> {
        if query.bucket_secs == 0 {
            return Err(StoreError::InvalidInput("bucket_secs must be > 0".into()));
        }
        let query = query.clone();
        self.read(move |conn| read::bucket_stats(conn, &query))
            .await
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        self.delete_logs_before(ms(cutoff), DEFAULT_DELETE_CHUNK)
            .await
    }
}

impl SqliteStore {
    fn ensure_ready_inner(&self) -> StoreResult<()> {
        if self.closed.load(Ordering::Acquire) {
            Err(StoreError::Closed)
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// VectorStore
// ---------------------------------------------------------------------------

#[async_trait]
impl VectorStore for SqliteStore {
    fn backend_name(&self) -> &'static str {
        "sqlite-vec"
    }

    /// The `vec_logs` table is created by `open`; this only checks the store
    /// is open.
    async fn ensure_ready(&self) -> StoreResult<()> {
        self.ensure_ready_inner()
    }

    async fn upsert(&self, points: Vec<VectorPoint>) -> StoreResult<()> {
        // Check everything first so a bad point stores nothing.
        for p in &points {
            check_vector(&p.vector)?;
        }
        if points.is_empty() {
            return self.ensure_ready_inner();
        }
        let rows: Vec<NewPoint> = points
            .into_iter()
            .map(|p| NewPoint {
                id: point_id_to_sql(p.id),
                embedding: p.vector,
                service: p.payload.service,
                level: level_str(p.payload.level),
                ts: ms(p.payload.timestamp),
                log_id: p.payload.log_id.into_bytes(),
                message: p.payload.message,
                occurrences: i64::try_from(p.payload.occurrences).unwrap_or(i64::MAX),
            })
            .collect();
        self.call(|reply| Command::UpsertVectors(rows, reply)).await
    }

    async fn existing_ids(&self, ids: &[u64]) -> StoreResult<HashSet<u64>> {
        if ids.is_empty() {
            self.ensure_ready_inner()?;
            return Ok(HashSet::new());
        }
        let ids = ids.to_vec();
        self.read(move |conn| read::existing_ids(conn, &ids)).await
    }

    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()> {
        if touches.is_empty() {
            return self.ensure_ready_inner();
        }
        // Merge touches of the same id first: occurrences add up, the newest
        // time (and its log_id) wins.
        let mut order: Vec<u64> = Vec::new();
        let mut merged: HashMap<u64, MergedTouch> = HashMap::new();
        for t in touches {
            let ts = ms(t.timestamp);
            match merged.entry(t.id) {
                Entry::Occupied(mut o) => {
                    let m = o.get_mut();
                    m.add_occurrences = m.add_occurrences.saturating_add(t.add_occurrences);
                    if ts > m.ts {
                        m.ts = ts;
                        m.log_id = t.log_id.into_bytes();
                    }
                }
                Entry::Vacant(v) => {
                    order.push(t.id);
                    v.insert(MergedTouch {
                        id: point_id_to_sql(t.id),
                        log_id: t.log_id.into_bytes(),
                        ts,
                        add_occurrences: t.add_occurrences,
                    });
                }
            }
        }
        let rows: Vec<MergedTouch> = order
            .into_iter()
            .filter_map(|id| merged.remove(&id))
            .collect();
        self.call(|reply| Command::TouchVectors(rows, reply)).await
    }

    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>> {
        check_vector(vector)?;
        if limit == 0 {
            self.ensure_ready_inner()?;
            return Ok(Vec::new());
        }
        let vector = vector.to_vec();
        let filter = filter.clone();
        self.read(move |conn| read::search(conn, &vector, &filter, limit))
            .await
    }

    async fn count(&self) -> StoreResult<u64> {
        self.read(read::vector_count).await
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        self.delete_vectors_before(ms(cutoff), VECTOR_DELETE_CHUNK)
            .await
    }
}
