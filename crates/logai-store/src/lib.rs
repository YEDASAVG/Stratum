//! Storage interfaces shared by Full (ClickHouse + Qdrant) and Lite (SQLite).
//!
//! Rules every backend follows:
//!
//! - Read your writes: a write is visible to every later call once it has
//!   returned `Ok` (Qdrant writes use `wait = true`, counts are exact,
//!   ClickHouse inserts are never fire-and-forget async inserts).
//! - Delivery is at least once: callers retry failed calls, so a retried
//!   `insert_batch` may store some rows twice. Nothing deduplicates logs.
//! - Every time given to a store (bounds, cutoffs, `now`) is truncated to
//!   whole milliseconds before it is compared, the same as stored times.

use std::collections::HashSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use logai_core::{LogEntry, LogLevel};

#[cfg(feature = "conformance")]
pub mod conformance;

#[cfg(feature = "test-util")]
pub mod memory;

/// Dimension of every stored vector (fastembed AllMiniLML6V2).
pub const EMBEDDING_DIM: usize = 384;
/// Largest `LogQuery::limit` a store returns. Larger values are clamped.
pub const MAX_QUERY_LIMIT: u32 = 1000;
/// Largest `limit` for `VectorStore::search`. Larger values are clamped.
pub const MAX_SEARCH_LIMIT: usize = 500;

/// Any error a backend library returns, boxed.
pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;
/// Result type of every store method.
pub type StoreResult<T> = Result<T, StoreError>;

/// What went wrong in a store call.
///
/// The split between `Unavailable` and `Backend` decides whether the ingest
/// pipeline waits and retries (`Unavailable`) or starts isolating bad rows
/// (`Backend`), so overload must never be reported as `Backend`.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The backend cannot serve the call right now; the same call should
    /// work later. Network errors, timeouts, overload and resource limits:
    /// ClickHouse error codes 159 (timeout), 202 (too many simultaneous
    /// queries), 241 (memory limit), 252 (too many parts); Qdrant
    /// `UNAVAILABLE`, `RESOURCE_EXHAUSTED`, `DEADLINE_EXCEEDED` (and HTTP
    /// 429/502/503/504); SQLite `BUSY`, `LOCKED`, `FULL`, `IOERR`.
    #[error("storage unavailable: {0}")]
    Unavailable(#[source] BoxError),
    /// The caller passed something the store cannot accept. Do not retry.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The backend rejected the request itself (bad data, schema mismatch,
    /// constraint failure). The same call will likely fail again. Anything
    /// not clearly caused by the request is `Unavailable` instead.
    #[error("storage error: {0}")]
    Backend(#[source] BoxError),
    /// The store was shut down.
    #[error("storage is closed")]
    Closed,
}

impl StoreError {
    /// True only for `Unavailable`: the same call may work later.
    pub fn is_retryable(&self) -> bool {
        matches!(self, StoreError::Unavailable(_))
    }
}

/// The string a level is stored as: identical to `format!("{:?}", level)`.
pub fn level_str(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "Trace",
        LogLevel::Debug => "Debug",
        LogLevel::Info => "Info",
        LogLevel::Warn => "Warn",
        LogLevel::Error => "Error",
        LogLevel::Fatal => "Fatal",
    }
}

/// Inverse of `level_str` (exact match). User input goes through
/// `LogLevel::from_str`, which is case-insensitive.
pub fn level_from_stored(s: &str) -> Option<LogLevel> {
    match s {
        "Trace" => Some(LogLevel::Trace),
        "Debug" => Some(LogLevel::Debug),
        "Info" => Some(LogLevel::Info),
        "Warn" => Some(LogLevel::Warn),
        "Error" => Some(LogLevel::Error),
        "Fatal" => Some(LogLevel::Fatal),
        _ => None,
    }
}

/// Sort order of `LogStore::query` results, by timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    /// Latest timestamp first (the default).
    #[default]
    NewestFirst,
    /// Earliest timestamp first.
    OldestFirst,
}

/// Filters for `LogStore::query`. All filters are ANDed.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    /// Exact service name.
    pub service: Option<String>,
    /// Exact level match (not "at least").
    pub level: Option<LogLevel>,
    /// Inclusive lower bound on the log timestamp.
    pub since: Option<DateTime<Utc>>,
    /// Inclusive upper bound on the log timestamp.
    pub until: Option<DateTime<Utc>>,
    /// Keyword search on the message. Split on whitespace; every word must
    /// appear, case-insensitive, as a whole word or as the start of a word.
    /// Characters with meaning in a query language are taken literally.
    /// A word with no letters or digits matches nothing. Only whitespace
    /// means no text filter. Full (substring match) may return more rows
    /// than Lite (FTS5 word match) for the same words.
    pub text: Option<String>,
    /// 0 returns an empty list. Values above MAX_QUERY_LIMIT are clamped.
    pub limit: u32,
    /// Sort order by timestamp.
    pub order: Order,
}

/// One stored log, as `LogStore::query` returns it.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRow {
    /// `LogEntry::id`.
    pub id: Uuid,
    /// Millisecond precision.
    pub timestamp: DateTime<Utc>,
    /// Log level.
    pub level: LogLevel,
    /// Service name.
    pub service: String,
    /// Log message.
    pub message: String,
}

/// Totals shown by `/api/stats`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogStats {
    /// All stored rows.
    pub total_logs: u64,
    /// Rows with timestamp > now - 24 h (strict).
    pub logs_24h: u64,
    /// Rows with level == Error (Fatal is not counted, as today).
    pub error_count: u64,
    /// Distinct services with at least one row.
    pub services_count: u64,
    /// Real on-disk size when the backend knows it (SQLite), else None.
    pub storage_bytes: Option<u64>,
}

/// Metrics the anomaly detector and /api/anomalies use. Serde names match
/// `metric = "error_count"` in config/anomaly-rules.toml.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Rows with level == Error.
    ErrorCount,
    /// Error rows * 100 / all rows; 0.0 when there are no rows.
    ErrorRate,
    /// All rows.
    LogVolume,
}

/// Input of `LogStore::bucket_stats`.
#[derive(Debug, Clone)]
pub struct BucketQuery {
    /// Exact service name.
    pub service: String,
    /// Value computed per bucket.
    pub metric: Metric,
    /// Only rows with timestamp > since (strict). No upper bound.
    pub since: DateTime<Utc>,
    /// Bucket width in seconds, aligned to the Unix epoch.
    /// 300 reproduces ClickHouse toStartOfFiveMinutes. 0 is InvalidInput.
    pub bucket_secs: u32,
    /// Leave out buckets whose metric value is 0. Buckets without any rows
    /// never exist, with or without this flag.
    pub skip_zero_buckets: bool,
}

/// Output of `LogStore::bucket_stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BucketStats {
    /// Mean of the bucket values; 0.0 when there are no buckets.
    pub avg: f64,
    /// Population standard deviation of the bucket values; 0.0 when none.
    pub stddev_pop: f64,
    /// Number of buckets the mean was taken over.
    pub buckets: u64,
}

/// Where logs are stored and read back. ClickHouse in Full, SQLite in Lite.
#[async_trait]
pub trait LogStore: Send + Sync + 'static {
    /// "clickhouse" or "sqlite". Shown by /api/stats and the dashboard.
    fn backend_name(&self) -> &'static str;

    /// Create database, tables and indexes if missing. Idempotent.
    async fn ensure_ready(&self) -> StoreResult<()>;

    /// Store all entries or none. Order inside the batch does not matter.
    async fn insert_batch(&self, entries: &[LogEntry]) -> StoreResult<()>;

    /// Recent logs, time-window reads and keyword search.
    async fn query(&self, query: &LogQuery) -> StoreResult<Vec<LogRow>>;

    /// Distinct services that have at least one stored row, sorted.
    async fn services(&self) -> StoreResult<Vec<String>>;

    /// Totals for /api/stats. `now` sets the 24 h window.
    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats>;

    /// Metric over rows of `service` with timestamp > since (strict).
    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64>;

    /// Mean and population standard deviation of a metric over time buckets.
    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats>;

    /// Delete rows with timestamp < cutoff. Returns the number deleted.
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64>;
}

/// Data stored next to each vector.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorPayload {
    /// The most recent log this vector stands for.
    pub log_id: Uuid,
    /// Service of the log(s).
    pub service: String,
    /// Level of the log(s).
    pub level: LogLevel,
    /// The message of the first log that created this vector.
    pub message: String,
    /// Last time a matching log was seen (millisecond precision).
    pub timestamp: DateTime<Utc>,
    /// How many logs this vector stands for. Always >= 1.
    pub occurrences: u64,
}

/// A vector with its id and payload, as given to `VectorStore::upsert`.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorPoint {
    /// Point id (`logai_embed::dedup_id` or `point_id_for_log`).
    pub id: u64,
    /// Exactly EMBEDDING_DIM values.
    pub vector: Vec<f32>,
    /// Data stored next to the vector.
    pub payload: VectorPayload,
}

/// "Seen again" update for an existing vector. Ignored if `id` is unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorTouch {
    /// Point to update.
    pub id: u64,
    /// The newest log seen for this point.
    pub log_id: Uuid,
    /// Applied only if newer than the stored timestamp (then log_id too).
    pub timestamp: DateTime<Utc>,
    /// Added to occurrences.
    pub add_occurrences: u64,
}

/// Filters on the payload, applied before the top-k cut.
#[derive(Debug, Clone, Default)]
pub struct VectorFilter {
    /// Exact service name.
    pub service: Option<String>,
    /// Exact level.
    pub level: Option<LogLevel>,
    /// Inclusive bounds on payload.timestamp.
    pub since: Option<DateTime<Utc>>,
    /// Inclusive upper bound on payload.timestamp.
    pub until: Option<DateTime<Utc>>,
}

/// One result of `VectorStore::search`.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorHit {
    /// Point id. A v0.2.0 Qdrant point, whose id is the log UUID, reports
    /// `logai_embed::point_id_for_log(uuid)`.
    pub id: u64,
    /// Cosine similarity in [-1, 1]; higher is closer.
    pub score: f32,
    /// Stored payload.
    pub payload: VectorPayload,
}

/// Where embeddings are stored and searched. Qdrant in Full, sqlite-vec in Lite.
#[async_trait]
pub trait VectorStore: Send + Sync + 'static {
    /// "qdrant" or "sqlite-vec".
    fn backend_name(&self) -> &'static str;

    /// Create the collection or table if missing. Idempotent.
    async fn ensure_ready(&self) -> StoreResult<()>;

    /// Insert or fully replace points by id. Wrong dimension: InvalidInput.
    async fn upsert(&self, points: Vec<VectorPoint>) -> StoreResult<()>;

    /// Which of `ids` exist.
    async fn existing_ids(&self, ids: &[u64]) -> StoreResult<HashSet<u64>>;

    /// Apply "seen again" updates. Unknown ids are skipped. Several touches
    /// of one id in one call all count (occurrences add up, newest time wins).
    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()>;

    /// Up to `limit` hits (clamped to MAX_SEARCH_LIMIT), best first.
    /// `limit` 0 returns an empty list.
    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>>;

    /// Number of stored points.
    async fn count(&self) -> StoreResult<u64>;

    /// Delete points whose payload.timestamp < cutoff. Returns the number
    /// deleted (Qdrant: counted just before deleting, so approximate).
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_LEVELS: [LogLevel; 6] = [
        LogLevel::Trace,
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warn,
        LogLevel::Error,
        LogLevel::Fatal,
    ];

    #[test]
    fn level_str_matches_debug_format_and_round_trips() {
        for level in ALL_LEVELS {
            assert_eq!(level_str(level), format!("{level:?}"));
            assert_eq!(level_from_stored(level_str(level)), Some(level));
        }
        assert_eq!(level_from_stored("error"), None);
        assert_eq!(level_from_stored(""), None);
    }

    #[test]
    fn only_unavailable_is_retryable() {
        let io = || -> BoxError { Box::new(std::io::Error::other("down")) };
        assert!(StoreError::Unavailable(io()).is_retryable());
        assert!(!StoreError::Backend(io()).is_retryable());
        assert!(!StoreError::InvalidInput("x".into()).is_retryable());
        assert!(!StoreError::Closed.is_retryable());
    }

    #[test]
    fn store_error_keeps_its_source() {
        use std::error::Error as _;
        let err = StoreError::Unavailable(Box::new(std::io::Error::other("timed out")));
        assert_eq!(err.to_string(), "storage unavailable: timed out");
        assert_eq!(err.source().unwrap().to_string(), "timed out");
    }

    #[test]
    fn metric_serde_names_match_rule_files() {
        assert_eq!(
            serde_json::to_string(&Metric::ErrorCount).unwrap(),
            "\"error_count\""
        );
        assert_eq!(
            serde_json::from_str::<Metric>("\"error_rate\"").unwrap(),
            Metric::ErrorRate
        );
        assert_eq!(
            serde_json::from_str::<Metric>("\"log_volume\"").unwrap(),
            Metric::LogVolume
        );
    }

    #[test]
    fn traits_are_dyn_compatible() {
        fn takes(
            _: Option<std::sync::Arc<dyn LogStore>>,
            _: Option<std::sync::Arc<dyn VectorStore>>,
        ) {
        }
        takes(None, None);
    }

    #[test]
    fn query_defaults() {
        let q = LogQuery::default();
        assert_eq!(q.limit, 0);
        assert_eq!(q.order, Order::NewestFirst);
    }
}
