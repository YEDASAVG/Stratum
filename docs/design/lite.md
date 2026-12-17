# Stratum Lite: design

Status: proposed, for implementation by parallel work packages.
Base: `main` at v0.2.0 (commit b2ddf58).
Milestone issues: #21 (storage interfaces), #22 (embedded backend), #23 (single binary), #24 (dashboard), #25 (docs), #6 (Docker collector), #7 (notifiers).

Every claim about today's code cites `file:line` on b2ddf58. Every claim about a library was checked with a spike on 2026-12-16; commands and output are in [Appendix A](#appendix-a-spikes).

---

## 0. Decisions at a glance

| Topic | Decision |
|---|---|
| Storage traits | New crate `crates/logai-store` with `LogStore` and `VectorStore`, `#[async_trait]`, used as `Arc<dyn ...>`. |
| Full backends | New crate `crates/logai-store-full`: `ClickHouseLogStore`, `QdrantVectorStore`. Table DDL and Qdrant payload stay compatible with v0.2.0 data. |
| Lite backend | New crate `crates/logai-store-lite`: one `SqliteStore` implementing both traits. `rusqlite 0.44` (bundled SQLite 3.55) + `sqlite-vec =0.1.9` (`vec0`, 384 floats, cosine). FTS5 for keywords. WAL. One writer thread. |
| Vector growth in Lite | Embeddings are deduplicated by a hash of service, level and normalized message, and capped (default 200,000 vectors). |
| Embedding | New crate `crates/logai-embed`: one shared fastembed `AllMiniLML6V2` (384 dims) instance, loads in the background, runs on blocking threads. |
| Ingest | New crate `crates/logai-pipeline`: `IngestWorker` (batching, storage, dedup, embedding) shared by the full worker and Lite. In-process queue is a bounded `tokio::mpsc` of `LogEntry` (default 10,000). |
| Single binary | New crate `crates/stratum`, binary `stratum`: `serve` (Lite all-in-one), `collect` (collector only, posts to any API), `healthcheck`, `version`. `stratum serve` is Lite only. Full keeps its three binaries, now thin wrappers over the shared libraries. |
| Mode switch | No `STRATUM_MODE` variable. The binary decides the mode: `stratum serve` is Lite, `logai-api` + `logai-worker` + `anomaly-runner` is Full. |
| Dashboard | Same Next.js app, two builds: default `standalone` (Full, keeps the proxy) and `STRATUM_DASHBOARD_TARGET=static` (Lite, `output: "export"`). Proven by spike. |
| Lite auth | Same-origin, no CORS. If `LOGAI_API_KEY` is set: `X-API-Key` header or HTTP Basic auth (any user name, password = key). No sessions, no login page. Host allowlist against DNS rebinding. |
| Collector | New crate `crates/logai-collector` on `bollard 0.22` (proven on this machine against the real daemon and a fake unix-socket API). GET requests only. |
| Notifiers | `Notifier` trait in `logai-anomaly`; ntfy, Discord, Gotify, generic webhook, Slack on the same trait. Per-notifier retry. |
| Packaging | New image `ghcr.io/yedasavg/stratum-lite` from `Dockerfile.lite` (dashboard static files + `stratum`). New `docker-compose.lite.yml`. `setup.sh` offers Lite first for new installs. Target under 160 MB uncompressed. |

---

## 1. Today's architecture (verified)

```
clients/CLI --HTTP--> logai-api :3000 --NATS "logs.ingest"--> logai-worker --> ClickHouse logai.logs
                         |                                         \-> fastembed -> Qdrant "log_embeddings"
                         |-- search/ask/chat: fastembed + Qdrant search (+scroll) --> RAG (logai-rag) --> Ollama/Groq
                         \-- stats/recent/services/alerts/anomalies: ClickHouse SQL
anomaly-runner --> ClickHouse SQL on rules --> Slack webhook
dashboard (Next.js standalone :3001) --/api proxy allowlist--> logai-api
```

Facts the design depends on:

- The API publishes each log to NATS one at a time: `crates/logai-api/src/handlers/ingest.rs:19-20`, and once per parsed line for raw ingest at `:54-55`.
- The worker inserts one row per message into ClickHouse and embeds one message at a time: `crates/logai-worker/src/main.rs:66-89`, `:118-163`, `:193-214`. Table DDL: `:165-191`.
- Embedding model: `EmbeddingModel::AllMiniLML6V2`, 384 dims, cosine distance: `crates/logai-worker/src/main.rs:13`, `:55-57`, `:107`; API loads a second copy at `crates/logai-api/src/main.rs:79`. Text embedded is `"service:{} level:{:?} {}"` (`crates/logai-worker/src/main.rs:124-127`).
- Qdrant payload: `log_id`, `service`, `level` (Debug form, for example `"Error"`), `message`, `timestamp` (RFC 3339), `timestamp_unix`; point id is the log UUID: `crates/logai-worker/src/main.rs:143-154`.
- Levels are stored as `format!("{:?}", level)`, so `"Error"`, `"Warn"` (`crates/logai-worker/src/main.rs:200`). SQL filters compare to `'Error'` (`crates/logai-api/src/handlers/stats.rs:33`, `crates/logai-anomaly/src/detection.rs:235`).
- `logai-rag` has no storage code. Retrieval lives in the API handlers (`crates/logai-api/src/handlers/search.rs`, `chat.rs`). `RagEngine::query` takes `Vec<String>` of log JSON (`crates/logai-rag/src/engine.rs:220`).
- The anomaly detector only needs: distinct services, a metric over the last N minutes, and avg plus population stddev over 5-minute buckets (`crates/logai-anomaly/src/detection.rs:121-138`, `:224-262`, `:264-319`).
- `/api/anomalies` computes its own heuristic with different SQL (baseline averages only over buckets that have errors) (`crates/logai-api/src/handlers/alerts.rs:82-227`).
- Chat's causal path scrolls Qdrant for "all logs in a 5-minute window", limit 200 (`crates/logai-api/src/handlers/chat.rs:286-305`). Qdrant scroll returns points in id order, so today this is an arbitrary 200, not the newest 200.
- API auth is a plain string compare of `X-API-Key` (`crates/logai-api/src/middleware.rs:8-32`, compare at `:28`); CORS allows any origin (`crates/logai-api/src/main.rs:141-144`).
- Editions: api, worker, anomaly are 2024; core, rag, cli are 2021. No `rust-version` anywhere. CI uses stable (`.github/workflows/ci.yml:27`); the Docker build pins Rust 1.100.1 (`Dockerfile:13`). `async-trait 0.1` is already a dependency (`crates/logai-rag/Cargo.toml:16`).
- `next.config.mjs` uses `output: "standalone"`; the proxy is `dashboard/src/app/api/[...path]/route.ts` with `dynamic = "force-dynamic"`; the 404 page is a catch-all route `src/app/[...not-found]/page.tsx`; `not-found-404.tsx` uses `next/image`. All dashboard pages are client components.
- Root `.dockerignore` excludes `dashboard/` (line 32), so a root-context image cannot see the dashboard without its own ignore file.
- fastembed pulls `hf-hub` with `native-tls`, so the runtime image needs `libssl3t64` (verified with `cargo tree -i openssl-sys`).

---

## 2. Target architecture

### 2.1 Crates

```
logai-core          LogEntry, parsers, + sink.rs (LogSink trait)            [P0]
logai-store         traits, types, errors, conformance suite                 [P0]
logai-embed         shared fastembed wrapper, dedup id, normalization        [P0]
logai-store-full    ClickHouseLogStore, QdrantVectorStore                    [P1]
logai-store-lite    SqliteStore (LogStore + VectorStore), maintenance        [P2]
logai-collector     Docker collector, HttpSink                               [P3]
logai-anomaly       + notify/ (Notifier and 5 implementations)              [P4], detection.rs [P1]
logai-pipeline      ChannelSink, IngestWorker, retention loop                [P6]
logai-api           becomes lib + bin: router, state, handlers (on traits)   [P1]
logai-worker        bin only: NATS -> IngestWorker                           [P6]
stratum             bin: serve | collect | healthcheck | version             [P6]
logai-cli, logai-rag  unchanged except CLI status in Lite                    [P6]
```

Dependency direction (no cycles):

```
logai-core <- logai-store <- logai-store-full, logai-store-lite
logai-core <- logai-embed
logai-core, logai-store, logai-embed <- logai-pipeline
logai-core <- logai-collector
logai-core, logai-store <- logai-anomaly
logai-core, logai-store, logai-embed, logai-rag, logai-store-full <- logai-api
everything <- stratum
```

New crates use `edition = "2024"`. `logai-store-lite` and `stratum` declare `rust-version = "1.89"` because `rusqlite 0.44` requires it (Appendix A.6). The Dockerfile comment at `Dockerfile:10-12` is updated from 1.85 to 1.89 by P6.

### 2.2 Lite runtime (one process)

```
                 +-------------------- stratum serve --------------------+
Docker socket -->| collector --ChannelSink(wait forever)--+               |
HTTP /api/logs*->| API router --ChannelSink(wait 2 s)-----+--> mpsc(10k) --> IngestWorker --> SqliteStore (writer thread)
browser -------->| static dashboard (/), API (/api)       |        |                 \--> embed queue --> Embedder --> vec0
                 | anomaly runner --LogStore--> notifiers (ntfy, Discord, Gotify, webhook, Slack)        |
                 | maintenance (hourly retention, vector cap, vacuum)                                    |
                 +---------------------------------------------------------------------------------------+
data dir: /data/stratum.db, /data/collector-state.json, /data/models/
```

### 2.3 Full runtime (unchanged topology)

`logai-api` (lib router + `NatsSink` + `ClickHouseLogStore` + `QdrantVectorStore`), `logai-worker` (NATS subscription feeding `IngestWorker` with the same full stores), `anomaly-runner` (runner + `ClickHouseLogStore`), dashboard standalone with proxy. Optional new `collector` Compose service runs `stratum collect` and posts to `POST /api/logs/batch`.

---

## 3. Storage interfaces (#21)

### 3.1 Where and how

- Crate: `crates/logai-store`. Not in `logai-core`, so core stays free of async and storage types.
- Async style: `#[async_trait]`. Reason: handlers and the runner need runtime choice of backend behind `Arc<dyn LogStore>`; native `async fn` in traits is not dyn-compatible without hand boxing, and `async-trait` is already in the tree. The trait methods take `&self`; implementations are `Send + Sync + 'static`.
- Time windows are computed in Rust and passed as absolute timestamps. Today ClickHouse uses its own `now()`; moving the clock to the app makes the conformance suite deterministic.
- Timestamps are stored with millisecond precision in every backend (ClickHouse `DateTime64(3)` today).
- Levels: the stored string for a level is exactly `format!("{:?}", level)`, provided by `level_str`.

### 3.2 Exact code of `crates/logai-store/src/lib.rs` (P0 lands this verbatim)

`Cargo.toml` dependencies: `logai-core`, `async-trait = "0.1"`, `chrono = { version = "0.4", features = ["serde"] }`, `serde = { version = "1", features = ["derive"] }`, `thiserror = "2"`, `uuid = { version = "1", features = ["v4", "serde"] }`, and for the `conformance` feature: `tokio = { version = "1", features = ["full"] }`. A second feature, `test-util`, adds `logai_store::memory::MemoryStore`: one in-memory object implementing both traits (like `SqliteStore`) that passes both conformance suites. Use it as the fake store in API, pipeline and runner tests. The crate dev-depends on itself with both features, so its own `cargo test` runs the suites against `MemoryStore`.

The landed file also has a short doc comment on every public item; the code below shows the signatures and is otherwise exact.

```rust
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

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type StoreResult<T> = Result<T, StoreError>;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    NewestFirst,
    OldestFirst,
}

/// Filters for `LogStore::query`. All filters are ANDed.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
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
    pub order: Order,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogRow {
    pub id: Uuid,
    /// Millisecond precision.
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub service: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogStats {
    pub total_logs: u64,
    /// Rows with timestamp > now - 24 h (strict).
    pub logs_24h: u64,
    /// Rows with level == Error (Fatal is not counted, as today).
    pub error_count: u64,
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

#[derive(Debug, Clone)]
pub struct BucketQuery {
    pub service: String,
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

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BucketStats {
    /// Mean of the bucket values; 0.0 when there are no buckets.
    pub avg: f64,
    /// Population standard deviation of the bucket values; 0.0 when none.
    pub stddev_pop: f64,
    pub buckets: u64,
}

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

    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats>;

    /// Metric over rows of `service` with timestamp > since (strict).
    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64>;

    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats>;

    /// Delete rows with timestamp < cutoff. Returns the number deleted.
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64>;
}

/// Data stored next to each vector.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorPayload {
    /// The most recent log this vector stands for.
    pub log_id: Uuid,
    pub service: String,
    pub level: LogLevel,
    /// The message of the first log that created this vector.
    pub message: String,
    /// Last time a matching log was seen (millisecond precision).
    pub timestamp: DateTime<Utc>,
    /// How many logs this vector stands for. Always >= 1.
    pub occurrences: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorPoint {
    pub id: u64,
    /// Exactly EMBEDDING_DIM values.
    pub vector: Vec<f32>,
    pub payload: VectorPayload,
}

/// "Seen again" update for an existing vector. Ignored if `id` is unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorTouch {
    pub id: u64,
    pub log_id: Uuid,
    /// Applied only if newer than the stored timestamp (then log_id too).
    pub timestamp: DateTime<Utc>,
    /// Added to occurrences.
    pub add_occurrences: u64,
}

/// Filters on the payload, applied before the top-k cut.
#[derive(Debug, Clone, Default)]
pub struct VectorFilter {
    pub service: Option<String>,
    pub level: Option<LogLevel>,
    /// Inclusive bounds on payload.timestamp.
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorHit {
    /// Point id. A v0.2.0 Qdrant point, whose id is the log UUID, reports
    /// `logai_embed::point_id_for_log(uuid)`.
    pub id: u64,
    /// Cosine similarity in [-1, 1]; higher is closer.
    pub score: f32,
    pub payload: VectorPayload,
}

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

    /// Several touches of one id in one call all count (occurrences add up,
    /// newest time wins).
    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()>;

    /// Up to `limit` hits (clamped to MAX_SEARCH_LIMIT), best first.
    /// `limit` 0 returns an empty list.
    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>>;

    async fn count(&self) -> StoreResult<u64>;

    /// Delete points whose payload.timestamp < cutoff. Returns the number
    /// deleted (Qdrant: counted just before deleting, so approximate).
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64>;
}
```

Notes for implementers:

- ClickHouse and Qdrant errors must not carry URLs (they can hold credentials). Wrap with the URL stripped, the same way `crates/logai-anomaly/src/slack.rs:87` uses `without_url()`.
- `insert_batch` with an empty slice is a no-op returning `Ok(())`.
- Error mapping follows the `StoreError` docs: overload and resource limits are `Unavailable`, never `Backend`, so the pipeline's "three `Backend` errors, then row by row" rule (section 5.3) never drops logs because the backend is busy.
- Read your writes, at-least-once delivery and millisecond truncation of every time argument are part of the contract (module docs above).
- A row exactly at `since` is included by `query` and excluded by `metric_value` and `bucket_stats`. This matches today's SQL (`gte` in Qdrant filters, `timestamp > now() - ...` in ClickHouse).

### 3.3 Sink trait in `logai-core` (P0)

Added as `crates/logai-core/src/sink.rs`, re-exported from `lib.rs`. New core dependencies: `async-trait`, `thiserror`.

```rust
use async_trait::async_trait;
use crate::LogEntry;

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
    /// Queue or deliver every entry, all or nothing. The batch is consumed
    /// even on error: a caller that retries must keep its own copy (clone first).
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError>;
}
```

### 3.4 Conformance suite (P0 writes, P1 and P2 must pass)

`logai-store` feature `conformance` provides `pub mod conformance` with one `pub async fn` per case (`l01_empty_store(store: Arc<dyn LogStore>)` to `v10_ensure_ready_twice(store: Arc<dyn VectorStore>)`) and two macros that expand into one plain `#[test]` per case. Each test runs its case on a fresh 4-worker multi-thread tokio runtime (`conformance::run_case`), so the backend crate needs no tokio test macros:

```rust
// in a backend crate's tests/conformance.rs
logai_store::log_store_conformance!(|| async { make_fresh_store().await as Arc<dyn LogStore> });
logai_store::vector_store_conformance!(|| async { make_fresh_store().await as Arc<dyn VectorStore> });

// Full backends: the closure may return Option<Arc<dyn ...>>; None prints "skipped" and passes.
logai_store::log_store_conformance!(|| async {
    let url = std::env::var("STRATUM_TEST_CLICKHOUSE_URL").ok()?;
    let db = format!("logai_test_{}", uuid::Uuid::new_v4().simple());
    Some(Arc::new(ClickHouseLogStore::new(&url, &db)) as Arc<dyn LogStore>)
});
```

Each case gets a brand-new empty store from the closure (SQLite: a temp directory; ClickHouse: database `logai_test_<uuid>`; Qdrant: collection `test_<uuid>`). Every case calls `ensure_ready` itself first, so the closure does not have to. Full-backend tests read `STRATUM_TEST_CLICKHOUSE_URL` and `STRATUM_TEST_QDRANT_URL`; when unset the closure returns `None`, the case prints "skipped" and passes, so `cargo test --workspace` stays green without services. They are not `#[ignore]`d. Both macros may be used in one file (case names do not clash).

Contract details the suite pins down:

- `text` that is only whitespace means no text filter. A word with no letters or digits matches nothing (L05 checks `"`, `*`, `-`, `%`, `_`, `' OR 1=1 --` and others return no rows). Other matching may be wider than "start of a word" (ClickHouse substring search passes); the suite checks whole words, prefixes, AND, and that other hostile input (`NEAR`, `NOT`, `OR`, `connection*`) neither errors nor matches every row.
- `search` with `limit` 0 returns an empty list (V02); `bucket_secs` 0 is `InvalidInput` (L09).
- Two touches of one id in one `touch` call both count (V06).
- `LogStats::storage_bytes` is not checked.
- Point ids above `i64::MAX` round trip (`u64::MAX - 6` and `1 << 63` are in the fixtures), which matters for SQLite's signed ids.
- `VectorPayload::timestamp` is cut to milliseconds on `upsert` and `touch`, like log timestamps.
- An `upsert` batch with one wrong-length vector fails with `InvalidInput` and stores nothing.
- `upsert(vec![])`, `touch(vec![])`, `existing_ids(&[])` and `insert_batch(&[])` succeed.

LogStore cases:

| Id | Proves |
|---|---|
| L01 | Empty store: `query` is empty, `stats` is all zero, `services` empty, `metric_value` 0.0, `bucket_stats` default. |
| L02 | Round trip after `insert_batch`: id, timestamp (truncated to ms), level, service, message are equal. Newest first; `limit` honoured; `limit: 0` gives empty. |
| L03 | `Order::OldestFirst`. Fixture timestamps are unique (no tie order is guaranteed). |
| L04 | Filters service, level, `since` and `until` inclusive at the exact millisecond, and all combined. |
| L05 | `text`: case-insensitive whole word, word prefix (`connect` matches `connection`), several words ANDed, no match gives empty, and hostile input (`"`, `*`, `-`, `:`, `NEAR`, `' OR 1=1 --`, backslashes) neither errors nor matches everything. |
| L06 | `services` is distinct and sorted; a service whose rows were all deleted disappears. |
| L07 | `stats`: total, 24 h strict boundary, Error only (a Fatal row is not counted), services count. |
| L08 | `metric_value` for the three metrics; strict `since`; ErrorRate is 0.0 with no rows; other services do not leak in. |
| L09 | `bucket_stats` against a hand-computed fixture: three 5-minute buckets with error counts 2, 0, 4 give avg 2.0 and stddev 1.632993; with `skip_zero_buckets` avg 3.0 and stddev 1.0; a bucket with no rows does not exist; buckets align to the epoch (rows at `:04:59.999` and `:05:00.000` fall in different buckets). |
| L10 | `delete_older_than` returns the count and removes rows from `query`, `stats`, `services` and text search. |
| L11 | 5,000 rows in one `insert_batch`; `limit` above 1000 is clamped to 1000. |
| L12 | A 16 KiB message and non-ASCII service names round trip. |
| L13 | Four concurrent writers and readers for 2 seconds produce no errors and the final count is exact. |
| L14 | `ensure_ready` twice is fine. |
| L15 | Bounds with a sub-millisecond part are truncated: `since = t + 500 ns` includes the row at `t`; `delete_older_than(t + 500 ns)` keeps it. |

VectorStore cases:

| Id | Proves |
|---|---|
| V01 | Empty: `search` empty, `count` 0. |
| V02 | Upsert then search: the identical vector comes first with score >= 0.999; hits sorted by score; `limit` honoured; payload round trip. |
| V03 | Filters service, level, inclusive `since`/`until` are applied before top-k: with 50 near points of service A and 10 far points of service B, `service = B, limit 5` returns 5 B points. |
| V04 | Upsert with an existing id replaces vector and payload; `count` unchanged. |
| V05 | `existing_ids` returns exactly the stored subset. |
| V06 | `touch`: newer timestamp moves timestamp and log_id; older timestamp leaves them; occurrences always add; unknown id ignored. |
| V07 | `delete_older_than` by payload timestamp, with count. |
| V08 | Wrong dimension in `upsert` or `search` is `InvalidInput`. |
| V09 | Score is cosine similarity: orthogonal unit vectors about 0, opposite about -1. |
| V10 | `ensure_ready` twice is fine. |
| V11 | Payload time bounds work to the millisecond: a point at `base + 1500 ms` is excluded by `until = base + 1 s`, included by `since = base + 1200 ms` and by `since = base + 1500 ms + 300 ns`, and kept by `delete_older_than(base + 1200 ms)`. Whole-second filters fail this case. |

### 3.5 Call sites to move (complete inventory)

Found with `grep -rn` for `clickhouse`, `qdrant`, `async_nats`, `fastembed`, `TextEmbedding`, `.query(`, `search_points`, `scroll(`, `collection_info`, `upsert_points` over `crates/` (Appendix A.7). Nothing in `logai-rag` or `logai-core` touches storage (the only hit is a comment at `crates/logai-core/src/lib.rs:68`).

**logai-api (owner P1)**

| Location | Today | After |
|---|---|---|
| `src/main.rs:10,11,16` | imports ClickHouse, fastembed, Qdrant | imports `logai_store_full`, `logai_embed`, `logai_api::*` |
| `src/main.rs:53-75` | reads `NATS_URL`, `QDRANT_URL`, `CLICKHOUSE_URL`, connects | same env vars; builds `NatsSink`, `QdrantVectorStore::new(url, "log_embeddings")`, `ClickHouseLogStore::new(url, "logai")` |
| `src/main.rs:77-80` | loads `TextEmbedding` (blocks startup) | `Embedder::load(None).await?` (still blocks in Full, as today) |
| `src/main.rs:82-150` | parsers, RAG, state, routes | moves to `src/lib.rs` (`default_parser_registry()`, `protected_routes()`, `full_router(state)`) |
| `src/state.rs:1,2,5,12` | ClickHouse/fastembed/Qdrant imports, `COLLECTION_NAME` | removed (`COLLECTION_NAME` becomes `logai_store_full::DEFAULT_COLLECTION`) |
| `src/state.rs:29-32` | `nats`, `qdrant`, `clickhouse`, `model: Mutex<TextEmbedding>` | `sink: Arc<dyn LogSink>`, `vectors: Arc<dyn VectorStore>`, `logs: Arc<dyn LogStore>`, `embedder: Arc<Embedder>`, plus `mode: DeploymentMode` |
| `src/state.rs:64-67` | `SELECT DISTINCT service FROM logs` | `self.logs.services()` (same 5-minute cache, empty on error) |
| `src/handlers/mod.rs:15-20` | `get_string` for Qdrant payloads | deleted; payload is typed |
| `src/handlers/ingest.rs:19-20` | NATS publish of one entry | `state.sink.send(vec![entry])` |
| `src/handlers/ingest.rs:45-65` | NATS publish per parsed line | collect parsed entries, `sink.send` in chunks of 1000 |
| new in `src/handlers/ingest.rs` | | `POST /api/logs/batch` (section 6.6) |
| `src/handlers/search.rs:30-40`, `:118-127` | `model.lock().embed(...)` inside async code | `state.embedder.embed_query(&q).await` (runs on a blocking thread) |
| `src/handlers/search.rs:42-83` | Qdrant `Condition`/`Filter`/`SearchPointsBuilder`, limit clamp 500 | `VectorFilter { since: from, until: to, service, level }` and `state.vectors.search(&v, &filter, limit)`. `level` is new: the dashboard already sends it (`dashboard/src/lib/api.ts:132`) and today it is ignored |
| `src/handlers/search.rs:85-99`, `:160-173` | payload to `SearchResult` / log JSON | from `hit.payload`; `timestamp` keeps `to_rfc3339()` format, level keeps `level_str` |
| `src/handlers/search.rs:129-157` | ask: time filter, top 30 | `VectorFilter { since: analyzed.from, .. }`, limit 30 |
| `src/handlers/stats.rs:17-45` | four ClickHouse counts + Qdrant `collection_info` | `logs.stats(Utc::now())` and `vectors.count()`, each `unwrap_or_default()` (today every count falls back to 0) |
| `src/handlers/stats.rs:53` | `storage_mb = total * 0.5 / 1024` | `storage_bytes` when `Some`, else the same formula |
| `src/handlers/stats.rs:74-79` | `SELECT DISTINCT service ... ORDER BY service` | `logs.services()` |
| `src/handlers/stats.rs:91-99`, `:113-145` | `build_recent_logs_query` | `logs.query(&LogQuery { service, level, limit, .. })`. New optional `q` param maps to `text`. Level is parsed with `LogLevel::from_str`; an unknown level returns `[]` (today: no rows match) |
| `src/handlers/stats.rs:147-221` | SQL-injection tests of the builder | move to `logai-store-full` next to the SQL |
| `src/handlers/alerts.rs:21-45` | error rows in last 1 h (20) or 24 h (50) | `logs.query(&LogQuery { level: Some(Error), since: Some(now - 1h or 24h), limit: 20 or 50, .. })`; `fired_at` from `row.timestamp` |
| `src/handlers/alerts.rs:91-150` | per-service current and baseline counts | `services()` truncated to 20; `metric_value(ErrorCount, now-5m)`; `bucket_stats(ErrorCount, since now-1h, 300, skip_zero_buckets: true).avg`; same for `LogVolume`. `skip_zero_buckets: true` reproduces today's `WHERE level = 'Error' GROUP BY bucket` exactly |
| `src/handlers/alerts.rs:161-332` | query builders and their tests | move to `logai-store-full` |
| `src/handlers/chat.rs:7,18` | Qdrant imports, `COLLECTION_NAME` | removed |
| `src/handlers/chat.rs:192-201` | embed under a std `Mutex` | `embedder.embed_query` |
| `src/handlers/chat.rs:203-258` | time filter, top 100, payload to JSON | `vectors.search(&v, &VectorFilter { since: from, until: to, .. }, 100)` |
| `src/handlers/chat.rs:286-320` | Qdrant scroll of a 5-minute window, 200 points | `logs.query(&LogQuery { since: Some(start), until: Some(end), limit: 200, order: NewestFirst, .. })`. Required for Lite (deduplicated vectors are not "every log") and an improvement in Full (newest 200 instead of arbitrary 200) |
| `src/models/response.rs:145` | `#[derive(clickhouse::Row)]` on `RecentLogRow` | derive removed; `timestamp` formatted `%Y-%m-%d %H:%M:%S%.3f` in UTC, the same text ClickHouse `toString(DateTime64(3))` produced |
| `src/models/response.rs` `StatsResponse` | | add `mode`, `log_backend`, `vector_backend` (strings). Existing fields unchanged |
| `src/middleware.rs:28` | `key == expected` | constant-time compare (`subtle` or `constant_time_eq`) |
| `Cargo.toml` | `clickhouse`, `qdrant-client`, `fastembed` | replaced by `logai-store`, `logai-store-full`, `logai-embed`; `async-nats` stays for `NatsSink` |

**logai-anomaly (detection: P1; runner, config, notifiers: P4)**

| Location | Today | After |
|---|---|---|
| `src/detection.rs:5,53-60` | holds `clickhouse::Client` | holds `Arc<dyn LogStore>`; `AnomalyDetector::new(store: Arc<dyn LogStore>)` |
| `src/detection.rs:121-138` | wildcard: `SELECT DISTINCT service FROM logs` | `store.services()` |
| `src/detection.rs:224-262` | metric SQL, `RowNotFound` handling | `store.metric_value(service, metric.into(), now - minutes)`; non-finite values become 0.0 as today |
| `src/detection.rs:264-319` | baseline SQL in 5-minute buckets | `store.bucket_stats(&BucketQuery { bucket_secs: 300, skip_zero_buckets: false, .. })` giving `(avg, stddev_pop)` |
| `src/detection.rs:460-473` | test that SQL uses 5-minute buckets | moves to `logai-store-full` |
| `src/detection.rs` (new) | | `impl From<config::Metric> for logai_store::Metric` (P1 does not edit `config.rs`) |
| `src/runner.rs:5,33-66` | `new(path, clickhouse_url)`, `from_config(config, clickhouse_url)` | `from_config(config, store: Arc<dyn LogStore>)`; `new(path, store)` (section 9.5) |
| `src/bin/anomaly-runner.rs:44,69-76` | reads `CLICKHOUSE_URL`, passes the URL | builds `ClickHouseLogStore::new(&url, "logai")` and passes it |
| `tests/detection_test.rs:2,13-18` | live ClickHouse test (`#[ignore]`) | builds `ClickHouseLogStore`; stays `#[ignore]` |

**logai-worker (owner P6; rewritten on `logai-pipeline`)**

| Location | Today | After |
|---|---|---|
| `src/main.rs:1-13` | imports, `COLLECTION_NAME`, `VECTOR_SIZE` | gone |
| `src/main.rs:26-29`, `:60-89` | NATS subscribe, per-message loop | NATS subscription task decodes `LogEntry` and pushes into an mpsc consumed by `IngestWorker` |
| `src/main.rs:31-45`, `:165-191` | create database + table | `ClickHouseLogStore::ensure_ready()` (DDL text unchanged) |
| `src/main.rs:47-51`, `:93-115` | Qdrant collection setup | `QdrantVectorStore::ensure_ready()` (384, cosine, unchanged) |
| `src/main.rs:53-58` | load model | `Embedder::spawn_load` (as built in P6a, see section 11 P6; the doc first said `Embedder::load`) |
| `src/main.rs:117-163` | embed one log, upsert one point | `IngestWorker` (batches; dedup off by default in Full) |
| `src/main.rs:193-214` | single-row INSERT | `ClickHouseLogStore::insert_batch` (RowBinary insert) |

**logai-cli (owner P6)**: `src/main.rs:355-393` checks Qdrant, ClickHouse and NATS on localhost; `:656-728` falls back to ClickHouse and Qdrant HTTP. Both run only when `/api/stats` says `mode: "full"` or the API is unreachable.

**Non-Rust references** (Full keeps them; Lite adds its own): `docker-compose.yml`, `docker-compose.build.yml`, `Dockerfile:92-94`, `.env.example` (infrastructure section), `setup.sh`, `start.sh:168-190` (local Full dev only), `README.md`, `docs/unraid.md`, `docs/docker-logs.md`, `benches/README.md:198-200`, `dashboard/src/app/(dashboard-layout)/page.tsx:150-157` (hard-coded "ClickHouse" and "Vector DB" labels).

### 3.6 Full backend details (P1)

```rust
// crates/logai-store-full/src/lib.rs
pub const DEFAULT_DATABASE: &str = "logai";
pub const DEFAULT_COLLECTION: &str = "log_embeddings";
pub struct ClickHouseLogStore { /* clickhouse::Client */ }
impl ClickHouseLogStore { pub fn new(url: &str, database: &str) -> Self; }
pub struct QdrantVectorStore { /* qdrant_client::Qdrant, collection */ }
impl QdrantVectorStore { pub fn new(url: &str, collection: &str) -> StoreResult<Self>; }
```

- `ensure_ready` runs `CREATE DATABASE IF NOT EXISTS` with an unscoped client, then the exact DDL of `crates/logai-worker/src/main.rs:169-184`. Only the worker calls it in Full (the API never did); Lite calls it at startup.
- `insert_batch` uses `client.insert("logs")` with a `#[derive(clickhouse::Row)]` struct (`timestamp`/`ingested_at` as `i64` milliseconds for `DateTime64(3)`), one insert per batch.
- `text` search: one `positionCaseInsensitiveUTF8(message, ?) > 0` per word, bound parameters only.
- `bucket_stats`: the SQL of `crates/logai-anomaly/src/detection.rs:291-319` with `toStartOfInterval(timestamp, INTERVAL ? SECOND)` and `HAVING val > 0` when `skip_zero_buckets`.
- `delete_older_than`: `DELETE FROM logs WHERE timestamp < ?` (lightweight delete, ClickHouse 23.3+; Compose pins 24.1). Full runs it only if `STRATUM_RETENTION_DAYS` is set (default unset: no change from today).
- Qdrant point ids become `u64` (`logai_embed::point_id_for_log(uuid)` without dedup). Existing UUID points stay readable; ids are never read back by callers. A UUID point found by `search` reports `point_id_for_log(uuid)` as its `VectorHit::id`. Payload keeps the v0.2.0 keys and adds `occurrences`; reading an old point defaults `occurrences` to 1.
- `timestamp_unix` is now written as float seconds with milliseconds (`timestamp_millis() as f64 / 1000.0`), and every filter and delete bound is computed the same way, so bounds work to the millisecond (V11). v0.2.0 wrote integer seconds; those old points still compare correctly against float bounds (at whole-second precision).
- `touch` is read-modify-write via `get_points` plus `set_payload`; touches of the same id inside one call are merged first (occurrences summed, newest timestamp and its log_id kept).
- All writes use `wait = true` and counts use `exact = true` (read your writes). ClickHouse inserts are awaited to completion; no async inserts without wait.

As built (P1), details the list above left open:

- `logai_store_full::legacy_point_id(uuid)` is the id a v0.2.0 point reports. It is the same hash as `logai_embed::point_id_for_log` (a test checks they agree), repeated in `logai-store-full` so the ClickHouse-only `anomaly-runner` does not link fastembed and onnxruntime through `logai-embed`.
- `QdrantVectorStore::ensure_ready` also creates payload indexes: `service` and `level` (keyword) and `timestamp_unix` (float). The float index accepts the integer `timestamp_unix` of v0.2.0 points; `tests/legacy_data.rs` checks such a point is found with service, level and time filters.
- Payload read rules: `timestamp` (RFC 3339) wins over `timestamp_unix` because it has full precision on v0.2.0 points; the result is cut to milliseconds. A missing `log_id` falls back to the UUID point id; an unknown level string reads as `Info`.
- `QdrantVectorStore::new` skips qdrant-client's version check (it makes a blocking request inside `build()`); per-request timeout 30 s. Upserts go in chunks of 256 points.
- Every ClickHouse call has a 60 s limit (inserts: 30 s per chunk sent, 120 s for the end), and a timeout is `Unavailable`. `LogStats::storage_bytes` is `None` (the API keeps the v0.2.0 estimate).
- Time bounds are bound as `fromUnixTimestamp64Milli(toInt64(?), 'UTC')`, so they compare at the millisecond.
- `delete_older_than` counts first and skips the `DELETE` when nothing matches (no empty mutations).
- Error classification (`src/error.rs`): ClickHouse codes 159, 202, 241, 252 plus 160, 203, 209, 210, 236, 242, 319, 394, 425, 439, 999, the setup problems 243 (disk full), 516, 192, 194, 497 (auth), 81 (no database), 60 (no table), 164 (read-only user), 201 (quota exceeded; added in P6a), the client's `SchemaMismatch`, network errors, timeouts and HTTP statuses without a code (except 400) are `Unavailable`; other codes are `Backend`. Qdrant gRPC `UNAVAILABLE`, `RESOURCE_EXHAUSTED`, `DEADLINE_EXCEEDED`, `ABORTED`, `CANCELLED`, `UNKNOWN`, `INTERNAL` (qdrant-client reports a refused connection as `INTERNAL` "Failed to connect"), I/O errors and HTTP 429/502/503/504 are `Unavailable`. Messages are flattened into a string error with `user:password@` removed from every URL.
- L13 (four writers for 2 s) passed in repeated local runs against ClickHouse 24.1 at about 3,000 inserts of 20 rows into one partition; no too-many-parts error, so inserts stay plain synchronous inserts.
- `logai-api` and `logai-anomaly` have a default feature `full` that enables `logai-store-full` (and `async-nats`, `NatsSink` in the API) and is required by their binaries. `stratum` (P6) depends on both with `default-features = false`, so the Lite binary does not link the ClickHouse, Qdrant and NATS clients. In the dependency list of section 2.1, `logai-store-full <- logai-api` is therefore optional.

---

## 4. Embedded backend (#22)

### 4.1 Spike verdict

`rusqlite 0.44` with `bundled` plus `sqlite-vec =0.1.9` works on this machine (Appendix A.1, A.2):

- Extension registered with `sqlite3_auto_extension(sqlite3_vec_init)`; `vec_version()` = v0.1.9, `sqlite_version()` = 3.55.0; WAL and FTS5 available.
- `vec0` table with `float[384] distance_metric=cosine`, metadata columns (`service`, `level`, `ts`) and an auxiliary column (`+message`).
- KNN with metadata filters (`service = ? AND level = ? AND ts BETWEEN`) returns a full k of filtered rows (pre-filter). 20k vectors: 7 ms filtered, 10 ms unfiltered. 200k vectors: 72 ms filtered, 104 ms unfiltered (brute force, about 0.5 ms per 1,000 vectors).
- `UPDATE` of metadata columns, `DELETE ... WHERE ts < ?` and `IN (...)` filters work.
- `INSERT OR REPLACE` is not supported on `vec0` ("UNIQUE constraint failed"): upsert is `DELETE` then `INSERT` in one transaction.
- Size: 200k vectors with metadata = 326 MB, about 1.63 KB per vector.

Decision: use sqlite-vec. Alternatives considered: `usearch` (HNSW, fast, but a second file outside the SQLite transaction and its own persistence and delete story) and a hand-written brute force over a BLOB column (same speed class, more code). Neither is needed while vectors are capped. If caps must grow past about 1M, revisit HNSW.

### 4.2 Crate API (P2)

```rust
// crates/logai-store-lite/src/lib.rs
pub struct SqliteConfig {
    pub path: PathBuf,              // <data_dir>/stratum.db
    pub read_connections: usize,    // default 4
    pub store_raw: bool,            // default false (STRATUM_STORE_RAW)
    pub cache_mb: u32,              // writer page cache, default 32
}
pub struct MaintenancePolicy {
    pub retention: chrono::Duration, // default 7 days (STRATUM_RETENTION_DAYS)
    pub vector_cap: u64,             // default 200_000 (STRATUM_VECTOR_MAX)
    pub delete_chunk: usize,         // default 10_000
}
#[derive(Debug, Default)]
pub struct MaintenanceReport { pub logs_deleted: u64, pub vectors_deleted: u64, pub vectors_evicted: u64, pub vectors_moved: u64, pub pages_freed: u64 }

pub struct SqliteStore { /* writer handle, read pool */ }
impl SqliteStore {
    /// Opens or creates the file, runs migrations, starts the writer thread.
    pub async fn open(cfg: SqliteConfig) -> StoreResult<Arc<Self>>;
    pub async fn maintenance(&self, policy: &MaintenancePolicy) -> StoreResult<MaintenanceReport>;
    /// Finishes queued writes, wal_checkpoint(TRUNCATE), PRAGMA optimize. Later calls return Closed
    /// (a second close is a no-op).
    pub async fn close(&self) -> StoreResult<()>;
    pub fn db_bytes(&self) -> u64;
}
impl LogStore for SqliteStore { /* backend_name() = "sqlite" */ }
impl VectorStore for SqliteStore { /* backend_name() = "sqlite-vec" */ }
```

`Arc<SqliteStore>` coerces to both `Arc<dyn LogStore>` and `Arc<dyn VectorStore>`. `SqliteConfig::new(path)` fills in the defaults; `MaintenancePolicy` implements `Default`. `open` refuses a file whose `user_version` is newer than the build knows (`Backend`).

### 4.3 Schema (migration 1, `PRAGMA user_version = 1`)

```sql
-- Must run before any table exists, or it has no effect.
PRAGMA auto_vacuum = INCREMENTAL;
PRAGMA journal_mode = WAL;

CREATE TABLE services (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
);

CREATE TABLE logs (
  rowid          INTEGER PRIMARY KEY,   -- FTS5 rowid
  id             BLOB    NOT NULL,      -- 16-byte UUID
  ts             INTEGER NOT NULL,      -- Unix ms
  level          INTEGER NOT NULL,      -- 0 Trace .. 5 Fatal (LogLevel order)
  service_id     INTEGER NOT NULL REFERENCES services(id),
  message        TEXT    NOT NULL,
  raw            TEXT,                  -- NULL unless store_raw
  trace_id       TEXT,
  span_id        TEXT,
  error_category TEXT,
  fields         TEXT,                  -- JSON, NULL when empty
  ingested_at    INTEGER NOT NULL
);
CREATE INDEX logs_ts         ON logs(ts);
CREATE INDEX logs_service_ts ON logs(service_id, ts);
CREATE INDEX logs_level_ts   ON logs(level, ts);

-- Index only (no second copy of the text); rows are deleted by rowid.
CREATE VIRTUAL TABLE logs_fts USING fts5(
  message, content='', contentless_delete=1, tokenize='unicode61'
);

CREATE VIRTUAL TABLE vec_logs USING vec0(
  id          INTEGER PRIMARY KEY,      -- u64 point id stored as i64 (same bits)
  embedding   float[384] distance_metric=cosine,
  service     TEXT,
  level       TEXT,                     -- level_str
  ts          INTEGER,                  -- payload.timestamp, Unix ms
  +log_id     BLOB,
  +message    TEXT,
  +occurrences INTEGER
);
```

- `raw` is dropped by default because nothing reads it (no reader in the codebase) and it roughly doubles row size; `STRATUM_STORE_RAW=true` keeps it.
- Service names go through the `services` table (cached in the writer), so indexes hold integers.
- `services()` is `SELECT name FROM services s WHERE EXISTS (SELECT 1 FROM logs WHERE service_id = s.id) ORDER BY name`.
- Keyword search: each whitespace word is split into its runs of letters and digits (as the `unicode61` tokenizer splits messages, and as `MemoryStore` matches); every run becomes a quoted FTS5 prefix term (`"run"*`), all joined with `AND`, and the rows are selected with `rowid IN (SELECT rowid FROM logs_fts WHERE logs_fts MATCH ?)` plus the other filters. A word with no letters or digits returns no rows without running SQL. User text is never spliced in unquoted. (Quoting a whole word such as `"foo-bar"*` would make it a phrase, which is narrower than the contract.)
- Bundled SQLite has no `sqrt` (Appendix A.3). `bucket_stats` selects `count(*)` and the error count per bucket (`GROUP BY` floor of `ts / (bucket_secs*1000)`, also correct before 1970) and computes the metric, mean and population stddev in Rust in two passes. The one-pass `avg(val*val) - avg(val)^2` was dropped: with nearly equal buckets its rounding error, after `sqrt`, is close to the 1e-6 the conformance suite allows.
- Score: `vec0` returns cosine distance; the store returns `1.0 - distance` as `score`.
- Future migrations: numbered functions run inside a transaction, keyed on `user_version`. Each runs under `BEGIN IMMEDIATE` and re-reads `user_version` after taking the write lock, so two processes opening a new file at once cannot both migrate. Changing the `sqlite-vec` version requires a migration test that opens a database written by the old version.

### 4.4 Pragmas and connections

- Writer connection: `synchronous = NORMAL`, `temp_store = MEMORY`, `cache_size = -32000`, `busy_timeout = 5000`, `foreign_keys = OFF` (integrity is kept by the writer), `journal_size_limit = 64 MB` (the WAL shrinks back after a burst).
- Durability: with `synchronous = NORMAL` in WAL mode an application crash (panic, `kill -9`, OOM kill) loses nothing acknowledged; a power loss or kernel crash can lose the last few acknowledged batches, never corrupting the file or leaving a batch half stored.
- Files: `stratum.db` is created with mode 0600 before SQLite opens it; SQLite gives `-wal` and `-shm` the same mode. A file the process cannot write (mode 0444, another owner after an image update) is refused at `open` with `Unavailable`, because SQLite would otherwise open it read-only and every write would fail. `SQLITE_READONLY`, `SQLITE_CANTOPEN`, `SQLITE_NOTADB` and `SQLITE_CORRUPT` (all extended codes) map to `Unavailable` too, so the pipeline never drops rows because of the file.
- Readers: `read_connections` connections opened with `SQLITE_OPEN_READ_ONLY`, `busy_timeout = 5000`, held in a small hand-written pool (`Mutex<Vec<Connection>>` plus a `tokio::sync::Semaphore`). No `r2d2_sqlite`, so the rusqlite version is not tied to another crate.
- All SQLite calls run in `spawn_blocking` (readers) or on the writer thread, never on async worker threads.

### 4.5 Concurrency model: one writer

- One OS thread owns the writer connection. Async callers send commands over a `tokio::mpsc` channel (capacity 64) and wait on a `oneshot` reply: `InsertLogs`, `UpsertVectors`, `TouchVectors`, `DeleteLogs` (one chunk), `DeleteVectors` (one chunk), `EnforceVectorCap` (one chunk), `CompactVectors`, `IncrementalVacuum` (one step), `Checkpoint`, `Close`. A panic inside a command becomes a `Backend` error for that caller; the thread keeps running.
- Each command is one transaction. Large deletes are split into chunks of `delete_chunk` rows, each its own transaction, so ingest is never blocked for long (measured: 10k-row chunks take about 200 ms). Vector chunks are capped at 2,000 rows: a vec0 delete rewrites parts of its chunk's blobs and costs about 50 to 125 us when deletes are spread over many chunks.
- WAL lets readers run while the writer writes.

### 4.6 Retention and maintenance

`SqliteStore::maintenance` (called by `stratum serve` at startup and every hour):

1. Delete logs older than `retention` in chunks: select rowids, delete from `logs` and `logs_fts` by rowid.
2. Delete vectors with `ts < cutoff`.
3. If vectors exceed `vector_cap`, delete the oldest (`ORDER BY ts, id LIMIT n`).
4. Compact vectors: sqlite-vec 0.1.9 appends new vectors to the newest 1,024-slot chunk (1.5 MB of floats) and frees a chunk only when it is completely empty. A vector that keeps being touched outlives its neighbours and would pin a mostly empty chunk. Vectors in chunks that are under a quarter full (not the newest) are re-inserted, so those chunks empty out and are freed. This and `count` read the `vec_logs_rowids` / `vec_logs_chunks` shadow tables of the pinned version (a test checks the assumptions); `count` is a b-tree count of `vec_logs_rowids` (1 ms instead of a 70 ms `vec0` scan at 200k).
5. `PRAGMA incremental_vacuum(4096)` steps, each stepped until it returns no rows, until the free list is empty. The pragma frees pages one step at a time; running it through `execute_batch` frees one page only (Appendix A.3: 37,500 free pages stayed until the statement was stepped to the end, then the file went from 283 MB to 129 MB).
6. `PRAGMA wal_checkpoint(PASSIVE)`: never waits for readers, so the single writer is not held up (TRUNCATE waited up to the 5 s busy timeout while readers were active, measured about 1.1 s per run). `close` still uses TRUNCATE.

### 4.7 Embedding dedup

- Dedup id: `logai_embed::dedup_id(service, level, message)` = `xxh3_64` (seed 0) of `service + "\x1f" + level_str + "\x1f" + normalize_message(message)`. The id is persistent, so the hash function and normalization are part of the storage format (changing them only creates new points; old ones age out). Golden values in `logai-embed`'s tests were cross-checked with the reference C tool (`printf 'api\x1fError\x1fconnection refused' | xxhsum -H3` gives `96fa639a3d5127cf`).
- `normalize_message`, in this order: UUIDs become `<uuid>`; ISO-8601 dates and timestamps (`2026-12-16`, optional `T` or space time, fraction, `Z` or offset) become `<ts>`; IPv4 addresses (optional port) `<ip>`; hex runs of 8+ characters `<hex>`, but only with a `0x` prefix or a mix of digits and letters, so words like `feedface` and plain numbers are not hex; remaining ASCII digit runs (with decimals) `<n>`. Then whitespace is collapsed to single spaces and trimmed, and the result is cut at 512 bytes on a char boundary (trailing space removed). Normalizing twice changes nothing. Unit-tested with fixed examples.
- The vector embeds the first message seen; repeats update `timestamp`, `log_id`, `occurrences` through `touch` (throttled, section 5.3).
- Lite: dedup on (`STRATUM_EMBED_DEDUP=true` default). Full: off by default (one point per log, as today); same variable turns it on.

### 4.8 Expected sizes

Measured (Appendix A.3, messages of about 85 characters): 1M rows in 5.0 s on one writer (200k rows/s with FTS5), 260 bytes per row including all indexes and FTS. Queries at 1M rows: newest 100 = 0.3 ms, filtered newest = 0.4 ms, `count(*)` = 4 ms, 24 h count = 8 ms, 5-minute metric = 0.2 ms, 60-minute bucket baseline = 2.2 ms, FTS on a common word = 55 to 90 ms, 5-minute window = 0.3 ms.

| Load | Logs (7-day retention) | Vectors | Total |
|---|---|---|---|
| 100k logs/day, 150-char messages | about 0.23 GB | dedup: typically under 20k vectors, about 33 MB | about 0.3 GB |
| 1M logs/day, 150-char messages (about 330 B/row) | about 2.3 GB | capped at 200k, at most 330 MB | about 2.6 GB |
| 1M logs/day, no dedup possible (unique text everywhere) | about 2.3 GB | 200k cap reached in hours; oldest evicted | about 2.6 GB |

The spike ran in `/tmp`, which is tmpfs on the measuring machine. P2 measured `SqliteStore` through `insert_batch` (batches of 1,000) with the same rows as the spike, back to back with the spike binary (`cargo bench -p logai-store-lite --bench lite`, `STRATUM_BENCH_DIR` picks the file system):

| Measurement | tmpfs | btrfs (zstd) home disk |
|---|---|---|
| 1M rows insert | 5.4 s (spike binary the same hour: 5.6 to 5.9 s) | 8.8 s (spike binary: 9.9 s) |
| File size after checkpoint | 258 MB (258 B/row) | 258 MB |
| Delete older half (500k rows, 10k chunks) / vacuum | 11.6 s / 0.27 s, 131.7 MB left | 12.0 s / 1.05 s |
| Queries at 1M | newest 100: 0.08 ms; service + level: 0.14 ms; stats: 15 ms; 5-min metric: 0.05 ms; 60-min buckets: 2.0 ms; 24 h buckets: 58 ms; FTS common words: 129 ms; FTS prefix + service: 16 ms; 5-min window: 0.09 ms | |
| 200k vectors upsert (1,000 per call) | 4.8 s, 351 MB | 11.1 s |
| KNN at 200k (k = 10, unfiltered / service + level + 12 h) | 115 ms / 75 ms | 106 ms / 69 ms |
| Vector cap 200k to 100k (2,000 per transaction) | 12.5 s | 15.0 s |

RAM target for `stratum serve`: under 512 MB RSS at 1M logs/day (model about 90 MB on disk, page cache 32 MB, queue at most 10,000 entries). P6 measures and records it.

---

## 5. Embedding and ingest pipeline

### 5.1 `crates/logai-embed` (P0)

```rust
pub const DIM: usize = 384; // asserted equal to logai_store::EMBEDDING_DIM in a test

#[derive(Debug, Clone, thiserror::Error)]
pub enum EmbedError {
    #[error("embedding model is still loading")]
    NotReady,
    #[error("embedding model is not available: {0}")]
    LoadFailed(String),
    #[error("embedding failed: {0}")]
    Failed(String),
}

pub const MAX_TEXTS_PER_LOCK: usize = 64;
pub const LOAD_RETRY_INTERVAL: Duration = Duration::from_secs(300);
pub const MAX_NORMALIZED_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedState {
    Loading,
    Ready,
    /// Last load attempt failed. spawn_load keeps this state while it waits to retry.
    Failed(String),
}
impl EmbedState {
    pub fn as_str(&self) -> &'static str; // "loading" | "ready" | "failed", for /api/status
    pub fn error(&self) -> Option<&str>;  // the Failed message
}

pub struct Embedder { /* OnceLock<Arc<Mutex<TextEmbedding>>>, watch::Sender<EmbedState> */ }
impl Embedder {
    /// Starts loading on its own OS thread and returns at once (Lite).
    /// A failed load is retried every 5 minutes. Needs no tokio runtime and
    /// never delays runtime shutdown; the thread stops once the Embedder is dropped.
    pub fn spawn_load(cache_dir: Option<PathBuf>) -> Arc<Self>;
    /// Loads and waits (Full binaries, same startup behaviour as today).
    pub async fn load(cache_dir: Option<PathBuf>) -> Result<Arc<Self>, EmbedError>;
    pub fn state(&self) -> EmbedState;
    /// NotReady while loading, LoadFailed after a failed load. Runs on spawn_blocking.
    pub async fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbedError>;
    /// Waits until ready, also while a failed load waits to retry (drop the
    /// future to give up). Runs on spawn_blocking, at most 64 texts per lock.
    pub async fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, EmbedError>;
    /// Deterministic hash-based vectors, no model download. Feature "test-util".
    /// Unit length; texts that share words get similar vectors. Starts Ready.
    #[cfg(feature = "test-util")]
    pub fn fake() -> Arc<Self>;
    /// Drives a fake's state to test NotReady/LoadFailed paths. No-op on a real one.
    #[cfg(feature = "test-util")]
    pub fn fake_set_state(&self, state: EmbedState);
}
pub fn embedding_text(service: &str, level: LogLevel, message: &str) -> String; // "service:{} level:{:?} {}"
pub fn normalize_message(message: &str) -> String;
pub fn dedup_id(service: &str, level: LogLevel, message: &str) -> u64;
pub fn point_id_for_log(id: Uuid) -> u64; // xxh3_64 (seed 0) of the 16 UUID bytes; golden-tested
```

`cache_dir: None` means fastembed's default, which honours `FASTEMBED_CACHE_DIR` (the existing Dockerfile sets it). The API maps `NotReady` and `LoadFailed` to HTTP 503 with the message.

Dependencies: `logai-core`, `fastembed = "5"`, `regex`, `thiserror`, `tokio` (`rt`, `sync`), `tracing`, `uuid`, `xxhash-rust = { version = "0.8", features = ["xxh3"] }`. Dev: itself with `test-util`, and `logai-store` for the `DIM` test (no normal dependency on `logai-store`, as in section 2.1).

A panic inside the model loader is caught: `spawn_load` turns it into `Failed("model loader panicked: ...")` and retries like any other failure (`load` returns it as `LoadFailed`). `point_id_for_log` hashes all 16 bytes so v7 UUIDs (timestamp first) still spread out; it is stored data, so it is fixed by golden tests.

Measured: model files 87 MB, 256 texts embedded in 180 ms on this machine, vectors are unit length (Appendix A.4).

### 5.2 Queue and backpressure (`crates/logai-pipeline`, P6)

```rust
pub fn ingest_channel(capacity: usize) -> (mpsc::Sender<LogEntry>, mpsc::Receiver<LogEntry>);

pub struct ChannelSink { /* tx, wait */ }
impl ChannelSink {
    /// wait = None: wait for room as long as needed (collector).
    /// wait = Some(d): give up after d with SinkError::Full (HTTP ingest).
    pub fn new(tx: mpsc::Sender<LogEntry>, wait: Option<Duration>) -> Self;
}
impl LogSink for ChannelSink { /* reserve_many(n) then send; all or nothing */ }
```

- Queue unit is one `LogEntry`; capacity `STRATUM_QUEUE_CAPACITY` (default 10,000). A batch reserves its slots with `Sender::reserve_many(n)` (tokio 1.49 has it, Appendix A.7), so a batch is either fully queued or not at all. `n > capacity` gives `SinkError::TooLarge`.
- HTTP ingest uses `wait = 2 s`: when the queue stays full the API answers 503 with `Retry-After: 5` and `{"error":"ingest queue is full, retry later"}`.
- The collector uses `wait = None`: it stops reading the Docker stream, Docker keeps the lines in its log files, and the collector resumes. Nothing is lost unless Docker rotates the files away first.
- On shutdown the worker calls `Receiver::close()`: further sends fail with `Closed` (API answers 503), buffered entries are drained.

### 5.3 `IngestWorker` (P6)

```rust
pub struct IngestConfig {
    pub batch_max: usize,          // 512
    pub batch_linger: Duration,    // 200 ms
    pub dedup: bool,               // Lite true, Full false
    pub embed_queue: usize,        // 4096 entries
    pub embed_batch: usize,        // 64
    pub seen_cache: usize,         // 100_000 ids (LRU)
    pub touch_interval: Duration,  // 60 s
    pub drain_timeout: Duration,   // 10 s
}
pub struct IngestWorker { /* logs, vectors, embedder, cfg, metrics */ }
impl IngestWorker {
    pub fn new(logs: Arc<dyn LogStore>, vectors: Arc<dyn VectorStore>, embedder: Arc<Embedder>, cfg: IngestConfig) -> Self;
    pub fn metrics(&self) -> Arc<IngestMetrics>; // atomics: received, stored, store_errors, embedded, embed_skipped_duplicate, embed_dropped
    pub async fn run(self, rx: mpsc::Receiver<LogEntry>, shutdown: CancellationToken) -> Result<(), PipelineError>;
}
pub async fn retention_loop(logs: Arc<dyn LogStore>, vectors: Arc<dyn VectorStore>, retention: chrono::Duration, every: Duration, shutdown: CancellationToken);
```

Two stages so slow embedding never delays storage:

1. **Store stage.** `rx.recv_many(&mut buf, batch_max)` with `batch_linger`, then `logs.insert_batch`. `Unavailable`: retry with backoff (1 s doubling to 30 s) holding the batch; the queue fills and backpressure reaches the sources. `Backend` three times in a row: insert rows one by one and drop only the failing rows, logged at `error` with the log id. `Backend` means the request itself was rejected; overload and resource limits are `Unavailable` (see `StoreError`), so a busy backend only slows ingest and never drops rows. A retry after a timeout may store a batch twice (at-least-once, section 3.2). Then `try_send` the batch's (id, service, level, message, timestamp) to the embed stage; if its queue is full, count `embed_dropped` and move on.
2. **Embed stage.** For each batch of up to `embed_batch`: compute ids (dedup id or `point_id_for_log`). Ids in the LRU: add to the pending occurrence count; send a `touch` at most once per `touch_interval` per id. Other ids: `existing_ids`; existing ones are touched and cached; new ones are embedded with `embedding_text` and `upsert`ed with `occurrences` = repeats inside the batch.

Per-entry logging is `debug`, never `info` (today the API and worker log every entry at info: `crates/logai-api/src/handlers/ingest.rs:24-29`, `crates/logai-worker/src/main.rs:69-74`). With a collector that could see Stratum's own output, info per entry would be a feedback loop.

As built (P6a), details the sections above left open:

- Library surface: `ingest_channel`, `ChannelSink` (plus `queued()` and `capacity()` for `/api/status`), `DEFAULT_QUEUE_CAPACITY` (10,000), `HTTP_SINK_WAIT` (2 s), `IngestConfig`, `IngestWorker`, `IngestMetrics` (with `snapshot()` into a plain `MetricsSnapshot`), `PipelineError`, `retention_loop`, `retention_once`, `shutdown_signal`, `cancel_on_shutdown_signal` and a re-export of `CancellationToken`.
- `IngestConfig` has three more fields so tests run in milliseconds and shutdown is bounded: `embed_drain_timeout` (5 s, the "give the embed stage 5 s" of section 6.5), `retry_initial` (1 s) and `retry_max` (30 s). `IngestConfig::full()` (also `Default`) has `dedup: false`; `IngestConfig::lite()` is the same with `dedup: true`.
- Metrics add `store_dropped` (rows rejected on their own, plus entries left when the shutdown drain runs out of time), `store_held` (gauge: rows held while the store rejects every row tried alone), `touches` and `stale_vectors` (dedup: cached patterns whose point was gone). `embedded` counts vectors created; `embed_skipped_duplicate` counts entries whose pattern already had a vector.
- `run` returns `PipelineError::DrainTimedOut(n)` when the shutdown drain gives up with `n` entries not stored, and `PipelineError::StoreClosed(n)` if the store answers `Closed`. A clean drain returns `Ok`.
- Store stage: an `Unavailable` between two `Backend` errors resets the count, so only three `Backend` errors in a row split the batch. `InvalidInput` from `insert_batch` counts as `Backend`. In row-by-row mode each row gets one attempt for `Backend` (the batch already failed three times) and unlimited retries for `Unavailable`. A rejected row is dropped only when the store stores other rows of the same batch, or right after it stored a row while the batch was held (below). If the first three rows tried alone are all rejected and none is stored (or every row of a smaller batch is rejected), the rows may be bad or the store may refuse every write (for example a quota or a read-only user reporting `Backend`), so nothing is dropped and the batch is held. While held, each round waits with backoff as for `Unavailable` (1 s doubling to 30 s), then tries rows alone that were not tried alone yet: the rest of the batch first, then entries taken off the queue, 3 rows in the first round, doubling each round up to `batch_max`. As soon as one row is stored the store is known to work: the held rows are tried again as a batch at once, and if that fails, row by row, dropping the rows it still rejects. So a batch made only of bad rows no longer blocks the good logs behind it. If `2 x batch_max` held rows (1,024 by default) were each rejected alone with none stored, the store most likely refuses writes, so each round now tries only one row alone: the next entry off the queue if there is one (if rejected it joins the held rows, so they grow by at most one row per round, about 2,900 a day at the 30 s backoff), else the oldest held row. Nothing is dropped, the queue fills and pushes back on the senders (HTTP 503, collector waits), and Stratum logs an `error` at most every 30 s. While the queue is empty, the oldest held row is tried again each round. Because a fresh row keeps being tried, a run of more than 1,024 bad rows in a row on a working store does not stall ingest for good: the first good row behind them is stored, which ends the hold and drops only the bad rows. Recovery from such a run is slow (one row per round past the cap, so a run of 2,000 bad rows takes about 8 hours at the 30 s backoff), but it needs no operator and loses no good log. The metric `store_held` (a gauge for `/api/status`) is the number of rows held; 0 means ingest flows, a growing value means the store refuses writes or a long run of bad rows is being worked through. Rejected rows are logged one by one up to 10 per batch, then as a count. Once shutdown starts, a store call still in flight is cut off at the drain deadline. "Embed queue full" drops are logged at `debug` per batch and as a `warn` with a count at most every 30 s. If the embed stage itself has stopped (its queue is closed), that is logged once at `error` ("Embed stage stopped: logs are still stored, but new logs get no vector"), not as a full queue; later drops of that kind are `debug` and still counted in `embed_dropped`.
- Embed stage with `dedup: false` (Full default) skips the seen cache and `existing_ids` and upserts one point per log with id `point_id_for_log` and `occurrences: 1`, as v0.2.0 did. A redelivered log replaces its own point with the same data, so at-least-once delivery does not inflate counts.
- Embed stage with dedup: a new point's payload has the first message of its group and the newest `log_id` and timestamp. The seen cache is a small hand-written LRU (no new dependency); an id pushed out of it sends its pending repeats as a touch first. Pending repeats are also sent by a timer every `touch_interval` and all at once when the stage ends. Before a cached id is touched (on a repeat or by the timer) the stage checks `existing_ids`, because retention or the Lite vector cap may have deleted the point since it was cached: a repeat whose point is gone is embedded again (with the pending repeats as `occurrences`), and the timer flush forgets such ids so their next repeat is embedded. The check costs one `existing_ids` call per touch round, which is at most once per `touch_interval` per id. Vector store `Unavailable` is retried with backoff until the stage is stopped; other vector errors drop that round (counted in `embed_dropped`).
- Not moved: `anomaly-runner` keeps its own copy of `shutdown_signal`. Depending on `logai-pipeline` would link fastembed and onnxruntime into the ClickHouse-only runner (section 3.6 avoids that for the same reason).

---

## 6. Single binary (#23)

### 6.1 Commands

Crate `crates/stratum`, binary `stratum`, `clap 4` (already used by the CLI).

| Command | Does |
|---|---|
| `stratum serve` | Lite all-in-one: API, static dashboard, ingest worker, anomaly runner, Docker collector, maintenance. |
| `stratum collect` | Collector only; sends to `--api-url` (env `STRATUM_API_URL`) via `POST /api/logs/batch` with `LOGAI_API_KEY`. For Full, or a Lite instance on another host. |
| `stratum healthcheck` | GET `http://127.0.0.1:$PORT/health`, exit 0 on 200, else 1. Used by the image HEALTHCHECK (no curl in the Lite image). |
| `stratum version` | Version and git revision. |

### 6.2 Configuration (environment)

| Variable | Default | Meaning |
|---|---|---|
| `PORT` | `3000` | One port for dashboard and API. |
| `STRATUM_DATA_DIR` | `/data` in the image, `./stratum-data` otherwise | Everything Stratum writes. |
| `STRATUM_WEB_DIR` | `/app/web` | Static dashboard files. Missing: `/` shows a short "dashboard files not found, API is running" page. |
| `STRATUM_RETENTION_DAYS` | `7` | Lite log and vector retention. In Full (worker): unset means no deletes (unchanged). |
| `STRATUM_VECTOR_MAX` | `200000` | Lite vector cap. |
| `STRATUM_STORE_RAW` | `false` | Keep the `raw` column in Lite. |
| `STRATUM_EMBED_DEDUP` | `true` Lite, `false` Full | Section 4.7. |
| `STRATUM_QUEUE_CAPACITY` | `10000` | In-process queue size. |
| `STRATUM_COLLECT` | `auto` | `auto` (on if the Docker endpoint answers), `on` (warn and keep retrying if not), `off`. |
| `STRATUM_COLLECT_MODE` | `all` | `all` (opt out with label) or `labeled` (opt in with label). |
| `STRATUM_COLLECT_BACKFILL` | `1h` | How far back to read a container seen for the first time. |
| `STRATUM_COLLECT_RATE` / `STRATUM_COLLECT_BURST` | `200` / `2000` | Lines per second per container, and burst. |
| `DOCKER_HOST` | `unix:///var/run/docker.sock` | Docker endpoint (also `tcp://` for a socket proxy). Not passed by `docker-compose.lite.yml`: set by the socket-proxy override, or when running the binary yourself. |
| `STRATUM_SELF_CONTAINER` | auto-detected | Container id to never collect. |
| `LOGAI_API_KEY` | empty | Enables auth (section 6.7). |
| `STRATUM_ALLOWED_HOSTS` | empty (falls back to `DASHBOARD_ALLOWED_HOSTS`) | Host header allowlist, same syntax as the dashboard proxy; `localhost` and IP addresses always pass. Empty: only local names pass (section 6.7). |
| `ANOMALY_CONFIG` | `$STRATUM_DATA_DIR/anomaly-rules.toml` if it exists, else `config/anomaly-rules.toml` | Rules and notifiers. |
| `FASTEMBED_CACHE_DIR` | `$STRATUM_DATA_DIR/models` | Model cache, so it survives image updates. |
| LLM and notifier variables | as today, plus section 9 | `LLM_PROVIDER`, `OLLAMA_*`, `GROQ_*`, `TYPESAFE_API_KEY`, `LOGAI_MAX_CONTEXT_LOGS`, `SLACK_WEBHOOK_URL`, `STRATUM_NTFY_*`, ... |

Unknown `STRATUM_*` values that fail to parse stop startup with a clear message (no silent defaults).

### 6.3 Data directory

```
$STRATUM_DATA_DIR/
  stratum.db, stratum.db-wal, stratum.db-shm   SQLite (logs, FTS, vectors)
  collector-state.json                         per-container checkpoints
  models/                                      fastembed cache (about 90 MB)
  anomaly-rules.toml                           optional user override
```

Backup: stop the container and copy the directory, or run `sqlite3 stratum.db ".backup x.db"` while running (documented by P7).

### 6.4 Startup order (`serve`)

1. Parse config; create the data dir; open `SqliteStore` (migrations); `ensure_ready` on both traits.
2. `Embedder::spawn_load` (background).
3. `ingest_channel(capacity)`; start `IngestWorker`.
4. Build `AppState { mode: Lite, logs, vectors, sink: ChannelSink(wait 2 s), embedder, ... }`; start the Ollama check exactly as `crates/logai-api/src/main.rs:48-51`.
5. Start the anomaly runner with the same store.
6. Start the collector (if enabled) with `ChannelSink(wait None)`.
7. Run `maintenance` once, then hourly.
8. Bind the HTTP server last. `/health` is "ok" from that moment; logs are accepted before the model is ready. Only the logs that fit in the embed queue (`embed_queue` 4096 plus one `embed_batch`, about 4,100) wait for the model and are embedded when it is ready; later ones are stored without a vector (`embed_dropped`, warned about at most every 30 s with a count).

### 6.5 Graceful shutdown

One `tokio_util::sync::CancellationToken`, triggered by SIGTERM or Ctrl+C (reuse `shutdown_signal` from `crates/logai-anomaly/src/bin/anomaly-runner.rs:83-115`, moved to a shared helper in `logai-pipeline`). Order, within 25 seconds total (Compose sets `stop_grace_period: 30s`):

1. HTTP: `axum::serve(...).with_graceful_shutdown(token)`; in-flight requests get up to 15 s (slow chats are cut).
2. Collector: stop followers, hand remaining complete lines to the sink, save checkpoints.
3. Ingest worker: `rx.close()`, drain the store stage (up to `drain_timeout`), give the embed stage 5 s, then drop the rest (vectors are best effort).
4. Anomaly runner: its `run_until` already stops on a future (`crates/logai-anomaly/src/runner.rs:181-221`).
5. `SqliteStore::close()`.

As built: steps 1, 2, 4 and 5 share a 25 s budget from the signal; the worker (step 3) has its own deadline, 17 s after it is told to stop, never later than 28 s after the signal (Compose kills at 30 s). If the worker is cut off, `serve` exits non-zero only when some received log is not stored (`stored + store_dropped < received`, or the queue still holds logs); a cut-off that only lost vectors is a warning.

### 6.6 HTTP surface

- Everything the full API has, from `logai_api::protected_routes()`: the same paths, methods and JSON.
- New in `logai-api` (P1), used by both modes: `POST /api/logs/batch`, body a JSON array of `RawLogEntry` (1 to 1000 items, axum's default 2 MB body limit), answers `200 {"accepted": n}`. 400 for an empty array, 413 for more than 1000 items, 503 for a full queue. Error bodies are the API's usual `{"error": "...", "code": N}` (for a full queue `"error": "ingest queue is full, retry later"`). Sink errors map the same way on all three ingest routes: `Full`, `Closed`, `Unavailable` give 503 with `Retry-After: 5`, `TooLarge` 413, `Rejected` 400. In Full, `NatsSink` answers `Full` when the NATS client's send buffer stays full for 2 s (NATS down); it checks every entry against the server's max payload before publishing, so an oversized entry rejects the whole batch with nothing sent. With NATS down, the client buffer (about 2,048 messages, the async-nats default) still accepts roughly two full 1,000-entry batches before the 503s start; those are delivered on reconnect or lost if the API stops first, the same as v0.2.0.
- New in `stratum` (P6), Lite only: `GET /api/status` (auth like the rest):

```json
{"mode":"lite","version":"0.3.0","uptime_secs":120,
 "embedding":{"state":"ready","error":null},
 "queue":{"capacity":10000,"depth":3},
 "ingest":{"received":1200,"stored":1200,"store_errors":0,"embedded":140,"embed_skipped_duplicate":1060,"embed_dropped":0},
 "collector":{"state":"running","containers":7,"lines_sent":1180,"lines_dropped_rate_limit":0,"last_error":null},
 "storage":{"db_bytes":104857600,"retention_days":7,"vectors":140,"vector_cap":200000}}
```

- `/health`: plain `ok`, no auth, no host check (Docker probes use 127.0.0.1). As built, `serve` watches the ingest worker: if it ends while running (error or panic), `serve` stops and exits non-zero so Docker restarts the container, so `/health` never says `ok` for a process that cannot store logs. An anomaly runner or collector task that ends early (error or panic) keeps the process up and shows in `/api/status`: `anomaly.state = "stopped"` with `anomaly.error`, or `collector.state = "stopped"` with the reason in `collector.last_error`.
- Full only (as built): the API answers the three ingest routes with 503 and `Retry-After: 5` while no ingest worker is subscribed. The worker publishes a heartbeat on `stratum.worker.heartbeat` every 3 s while it is subscribed to `logs.ingest`; the API subscribes to it and refuses ingest when none arrived in the last 10 s (also right after the API starts, until the first heartbeat). NATS drops messages nobody subscribes to, and after a host reboot Docker starts every container at once and ignores `depends_on`, so before this a client (or the collector) could get 200 for logs that were never stored. This narrows that v0.2.0 gap to at most 10 s: after a worker crash, or a NATS restart where the API reconnects before the worker, the API keeps answering 200 until the last heartbeat is 10 s old, and logs sent in that window can still be dropped. Clients and the collector retry 503 without moving their position (`HttpSink` retries 5xx with backoff, then reports `Unavailable`; the collector keeps the batch and its checkpoints until the sink accepts it).
- Unknown `/api/...`: JSON 404 `{"error":"Not found"}`. Everything else goes to the static dashboard (section 7.4).

### 6.7 Auth in Lite

Decision: same-origin dashboard, no CORS layer, and, when `LOGAI_API_KEY` is set, accept either the `X-API-Key` header (CLI, collectors, scripts) or HTTP Basic auth with any user name and the key as password (browsers). Unauthenticated requests get `401` with `WWW-Authenticate: Basic realm="Stratum", charset="UTF-8"`, so the browser shows its own login prompt once and then sends the credentials on every same-origin request, including the dashboard's `fetch` calls.

Why this and not a session cookie: a static page has no server of its own to hide a key, so the browser must hold some credential. Basic auth needs no login page, no session store, no signing secret and no CSRF token, and works unchanged with the static export. A cookie session would add all of those for a nicer logout. Trade-offs, documented by P7: no logout button (close the browser), and the password travels with every request, so remote access must go through HTTPS (reverse proxy), the same as `X-API-Key` today.

Middleware order in `stratum` (P6, `crates/stratum/src/auth.rs`):

1. `/health` bypasses everything below.
2. Host allowlist (`STRATUM_ALLOWED_HOSTS`) against DNS rebinding, 403 JSON. Same parsing rules as `dashboard/src/app/api/[...path]/route.ts:101-137`. As built: host names a rebinding site cannot use always pass, with or without a list: IP literals (IPv4, bracketed IPv6), `localhost` (and `*.localhost`), single-label names (`tower`, `unraid`, `my_box`) and names ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal` or `.localdomain`. The list adds other names. A request carrying the right key skips the host check (a rebinding page cannot know the key), so remote collectors and scripts can use Tailscale or reverse proxy names. Other names get 403 with a short message saying to add the name to `STRATUM_ALLOWED_HOSTS` (JSON for `/api`, an HTML page otherwise); each refused name is logged once (at most 64 names).
3. Cross-site guard: a request with `Sec-Fetch-Site` other than `same-origin` or `none` and without `X-API-Key` gets 403.
4. Auth check (only if a key is set), constant-time compare. After 10 failures from one IP in a minute, answer 429 for a minute (in-memory map, at most 10,000 IPs). As built: credentials are checked first and the right key always passes; only wrong credentials are counted, and only wrong credentials get the 429. IPv6 clients are counted by their /64.
5. Static files are protected too, so the prompt appears when the page opens.

Without a key, Lite relies on network trust, like Full today; the startup log says so (a warning), as `crates/logai-api/src/main.rs:153-161` does. A key shorter than 16 characters also gets a startup warning: since the right key always passes, the 429 does not stop guessing, so the key itself must be long.

---

## 7. Dashboard (#24)

### 7.1 Build switch (proven, Appendix A.5)

`dashboard/next.config.mjs`:

```js
// STRATUM_DASHBOARD_TARGET picks the build:
//   standalone (default) - Node server with the /api proxy route (Full)
//   static               - plain files served by the stratum binary (Lite)
const isStatic = process.env.STRATUM_DASHBOARD_TARGET === "static"

/** @type {import('next').NextConfig} */
const nextConfig = {
  transpilePackages: ["lucide-react"],
  ...(isStatic
    ? {
        output: "export",
        trailingSlash: true,
        images: { unoptimized: true },
        // Only .tsx/.jsx files are routes here, so the proxy at
        // app/api/[...path]/route.ts is left out of the static build.
        // A one-item array breaks Next 15.2.8 ("pageExtensions.map is not a function").
        pageExtensions: ["tsx", "jsx"],
      }
    : { output: "standalone" }),
}

export default nextConfig
```

Other changes:

- Replace `src/app/[...not-found]/page.tsx` with `src/app/not-found.tsx` (same component). Static export rejects the catch-all: `Page "/[...not-found]" is missing "generateStaticParams()"` (verified). The standalone build was verified with `not-found.tsx` too: no new warnings, proxy still works.
- `package.json`: add `"build:static": "STRATUM_DASHBOARD_TARGET=static next build"`. `pnpm build` stays the Full build.
- Rule: no page, layout or special file may use `.ts` or `.js`, or the static build would drop it. A CI step checks that `src/app` contains no `.ts`/`.js` file except `api/[...path]/route.ts`.
- `src/lib/api.ts` needs no change: it already defaults to same-origin `/api` (`dashboard/src/lib/api.ts:10`). Add optional `mode`, `log_backend`, `vector_backend` to `Stats`.
- `src/app/(dashboard-layout)/page.tsx:150-157`: show `stats.log_backend` and `stats.vector_backend` with "ClickHouse"/"Qdrant" as fallback for older APIs.
- Rejected alternative: renaming the proxy to `route.proxy.ts` and adding `"proxy.ts"` to `pageExtensions` in the Full build. It works but the standalone build prints "Failed to copy traced files ... route_client-reference-manifest.js" (verified), so it is not used.

### 7.2 Output

`out/` with `index.html`, `logs/index.html`, `chat/index.html`, `anomalies/index.html`, `404.html`, `_next/static/...`, `images/`, `favicon.ico`; 3.0 MB; no `api` directory.

### 7.3 Where it goes

`Dockerfile.lite` builds it in a `node:22-alpine` stage and copies `out/` to `/app/web`.

### 7.4 Serving (P6, `crates/stratum/src/web.rs`, proven in Appendix A.5)

- `tower-http 0.6` `ServeDir::new(web_dir).append_index_html_on_directories(true).not_found_service(ServeFile::new(web_dir/404.html))` as the router fallback; `/api` routes are matched first and have their own JSON 404.
- `/logs` redirects (307) to `/logs/`; unknown paths get `404.html` with status 404. No SPA fallback to `index.html` is needed: every route is a real file.
- Cache headers: `/_next/static/*` gets `public, max-age=31536000, immutable`; everything else `no-cache`.
- tower-http features to add: `fs`, `set-header`.
- As built, two guards in front of `ServeDir`: a path starting with more than one `/` (or with `\`) is collapsed to a single `/`, so `GET //logs` redirects to `/logs/` and never to `//logs/` (an open redirect to the host `logs`); and a path that resolves through symlinks outside the canonical dashboard folder (also a folder whose `index.html` does) gets the 404 page.

---

## 8. Docker log collector (#6)

### 8.1 Crate and API (P3)

`crates/logai-collector`, on `bollard = "0.22"` (compiles with the workspace toolchain; proven against Docker 29.10.1, API 1.57, and against a fake API over a unix socket, Appendix A.6). Raw hyper was not chosen: bollard already handles the multiplexed stream framing, events, TCP and unix endpoints.

```rust
pub enum CollectMode { All, Labeled }
pub struct CollectorConfig {
    pub docker_host: Option<String>,     // None: DOCKER_HOST or unix:///var/run/docker.sock
    pub mode: CollectMode,
    pub state_file: PathBuf,             // <data_dir>/collector-state.json
    pub self_container_id: Option<String>,
    pub backfill: Duration,              // 1 h
    pub rate_per_sec: u32,               // 200
    pub burst: u32,                      // 2000
    pub max_line_bytes: usize,           // 16_384
    pub batch_max: usize,                // 500
    pub batch_linger: Duration,          // 250 ms
}
pub struct Collector { /* ... */ }
impl Collector {
    pub fn new(cfg: CollectorConfig, sink: Arc<dyn LogSink>) -> Self;
    pub fn status(&self) -> StatusHandle; // StatusHandle::snapshot() -> CollectorStatus
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), CollectorError>;
}
pub enum CollectorState { Starting, Running, Unavailable, Stopped }
pub struct CollectorStatus { pub state: CollectorState, pub containers: usize, pub lines_sent: u64, pub lines_dropped_rate_limit: u64, pub last_error: Option<String> }

/// POSTs batches to {api_url}/api/logs/batch with X-API-Key. Retries 5xx, 408, 429
/// and network errors with backoff, honouring Retry-After up to the maximum backoff
/// (blocking the caller: backpressure); after the last attempt (default 6, 500 ms
/// doubling to 10 s) it returns Unavailable and the collector retries the same batch
/// later. Only 400 and 422 (bad data) give Rejected. 401, 403, 404, 413, redirects
/// and other answers give Unavailable at once with a hint (key, URL, size), so a
/// rotated key never drops logs. Redirects are not followed (the key stays with
/// api_url). Batches over 1000 entries or 1 MiB go out as several requests.
pub struct HttpSink { /* reqwest client */ }
impl HttpSink {
    pub fn new(api_url: &str, api_key: Option<String>) -> Self;
    pub fn with_retry(self, max_attempts: u32, initial: Duration, max: Duration) -> Self;
}
impl LogSink for HttpSink {}

pub fn detect_level(line: &str) -> Option<LogLevel>;
```

### 8.2 Behaviour

- **Read-only use.** The collector only calls GET endpoints: `/version`, `/containers/json`, `/containers/{id}/json`, `/containers/{id}/logs`, `/events`. A test fails if any other method is sent. Note: mounting the socket with `:ro` does not make the API read-only; real enforcement needs a socket proxy (section 10.3).
- **Discovery.** Subscribe to `/events` (filters `type=container`, `event=start|die|destroy`) first, then list running containers, so no container starting in between is missed. bollard sends a stream request only when it is first polled, so the subscription also passes `since = now - 1 s`, which makes Docker replay anything that happened while the list was read; a container seen both ways is started once. One follower task per container id. After `die`, the follower gets up to 2 s to read the last lines (Docker ends the stream itself) before it is stopped.
- **Following.** `logs(id, follow=true, stdout=true, stderr=true, timestamps=true, since=S)`. bollard yields `StdOut`/`StdErr` frames for normal containers and `Console` for TTY containers (`Config.Tty`, from inspect). Frames are not lines: a line can span frames and a frame can hold many lines (verified with a split line in the fake API). The follower buffers per stream until `\n`, cuts lines at `max_line_bytes` (flagging `truncated` in fields), and flushes a partial line when the stream ends.
- **Timestamps.** Each line starts with Docker's RFC 3339 nanosecond timestamp (verified on the real daemon); it becomes `LogEntry.timestamp` and is stripped from the message.
- **Checkpoints.** `since` is whole seconds (`bollard` `LogsOptions.since: i32`, Appendix A.6). State per container: `last_ts_ns` of the last line handed to the sink. On resume: `since = floor(last_ts_ns / 1e9)`, and lines with `ts_ns <= last_ts_ns` are dropped until the first line after the checkpoint arrives, so there are no duplicates and no gaps. Known edge: two lines with the very same nanosecond timestamp, split by a stop, lose the second. Clock jumps: `since` is never later than now; a checkpoint ahead of the clock resumes from now without skipping (a few duplicates instead of losing lines); lines older than the checkpoint that come after a newer line are kept. A container without a checkpoint starts at `max(StartedAt, now - backfill)`. State is written atomically (temp file, fsync, rename, fsync of the folder) every 5 s when changed, whenever a follower stops, and on shutdown; entries for containers that no longer exist are removed at startup (list with `all=true`) and on `destroy` (recently destroyed ids are remembered, at most 1,024, to ignore late acks).
  File format: `{"version":1,"containers":{"<id>":{"last_ts_ns":1765879200123456789}}}`.
- **Loss window.** In Lite the checkpoint means "queued", not "stored": a crash loses at most the queue content (10,000 lines). A clean shutdown loses nothing.
- **Service name.** Label `stratum.service`, else `com.docker.compose.service`, else the container name without the leading `/`.
- **Opt out / opt in.** `stratum.ignore=true` skips a container. In `labeled` mode only `stratum.collect=true` containers are read.
- **Self-exclusion.** Own container id from `/proc/self/mountinfo`: the `containers/<64 hex>/` component of the mount whose mount point is `/etc/hostname`, `/etc/hosts` or `/etc/resolv.conf` (works on cgroup v1 and v2, with a moved Docker data-root, and for Podman's `overlay-containers/<id>/`). Only those three mount points count: a process on the host also sees `.../containers/<id>/mounts/shm` of other containers. Else `HOSTNAME` as an id prefix when it is 12 or more hex characters. `STRATUM_SELF_CONTAINER` (`CollectorConfig::self_container_id`) is excluded in addition to the detected id, not instead of it. The Compose files also put `stratum.ignore=true` on Stratum's own services.
- **Level.** `detect_level` in order: a JSON object with a `level`, `severity`, `lvl` or `log.level` string (also nested `{"log":{"level":..}}`, and pino/bunyan numbers 10 to 60); logfmt `level=...`; a level word (the same words `LogLevel::from_str` accepts, `crates/logai-core/src/lib.rs:27-37`) as the first token, optionally in `[...]`; else `None`, stored as Info. stderr alone does not mean error.
- **Message and fields.** The message is the full line (JSON lines are kept whole so error details stay searchable). Fields: `container` (name) and `stream` (`stdout`/`stderr`/`tty`). Blank lines are skipped.
- **Rate limit.** Token bucket per container (`rate_per_sec`, `burst`; `rate_per_sec = 0` turns it off). Dropped lines are counted, and at most once a minute per container one Warn entry is emitted: `stratum: dropped N lines from <service> (rate limit)` (fields `stream = "stratum"`, `dropped_lines = N`); pending drops are also reported when the stream ends or the collector stops.
- **Batching.** Up to `batch_max` entries or `batch_linger`, then `sink.send`.
- **Errors.** Docker unreachable: state `Unavailable`, one warning, retry with backoff up to 60 s, recover when it comes back. The backoff resets only after a session stayed up for 30 s, so a proxy that answers `/version` but blocks `/events` does not cause a reconnect every second. A follower error restarts that follower from its checkpoint (backoff 1 s doubling to 30 s). A container whose logging driver cannot be read through the API is skipped until it starts again. Sink `Full`/`Unavailable`: the same batch is retried (500 ms doubling to 30 s), the error shows in `last_error` until the sink works again, and checkpoints move only after the sink accepts it; during shutdown, once one batch is given up no later batch is sent, so no checkpoint passes undelivered lines; `Rejected` drops the batch with an error log; `Closed` stops the collector with `CollectorError::SinkClosed`.

### 8.3 Feeding Lite and Full

- Lite: `Collector::new(cfg, Arc::new(ChannelSink::new(tx, None)))` inside `stratum serve`.
- Full: Compose service `collector` (profile `collector`) running `stratum collect` from the Lite image with `STRATUM_API_URL=http://api:3000`, using `HttpSink`. NATS is not used by the collector, so it works against Lite and Full the same way. While no worker heartbeat reaches the Full API, ingest answers 503 (section 6.6) and the collector holds its batch and position until the API accepts it.

---

## 9. Notifiers (#7)

### 9.1 Trait (P4, `crates/logai-anomaly/src/notify/mod.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertEvent { Firing, Resolved }

#[derive(Debug, Clone)]
pub struct AlertMessage {
    pub alert_id: Uuid,
    pub event: AlertEvent,
    pub rule: String,
    pub service: String,
    pub severity: Severity,
    pub message: String,
    pub current_value: Option<f64>,
    pub expected_value: Option<f64>,
    pub fired_at: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    /// Network error, already stripped of the URL.
    #[error("request failed: {0}")]
    Transport(String),
    /// Non-2xx answer; body cut to 200 characters.
    #[error("{kind} answered HTTP {status}: {body}")]
    Status { kind: &'static str, status: u16, body: String },
    /// The channel cannot send at all (legacy `[slack]` enabled with an empty URL).
    #[error("{kind} is not configured: {reason}")]
    NotConfigured { kind: &'static str, reason: &'static str },
}

#[async_trait]
pub trait Notifier: Send + Sync {
    fn kind(&self) -> &'static str;          // "ntfy", "discord", "gotify", "webhook", "slack"
    fn name(&self) -> &str;                  // from config, never contains secrets
    fn min_severity(&self) -> Severity;      // default Info
    fn notify_resolved(&self) -> bool;       // default false
    async fn send(&self, alert: &AlertMessage) -> Result<(), NotifyError>;
}

pub fn build_notifiers(config: &AnomalyConfig) -> Vec<Arc<dyn Notifier>>;   // skips invalid entries (logged)
pub fn try_build_notifiers(config: &AnomalyConfig) -> Result<Vec<Arc<dyn Notifier>>, ConfigError>; // startup check
```

`Severity` gains `PartialOrd, Ord` with `Info < Warning < Critical` (`crates/logai-anomaly/src/config.rs:165-171`). `ActiveAlert` gains `current_value` and `expected_value` so the webhook can send them.

### 9.2 Implementations

One shared `reqwest::Client`: 10 s total, 5 s connect (today's Slack values, `crates/logai-anomaly/src/slack.rs:9-10`), redirects not followed (a 3xx answer is an error, so `X-Gotify-Key` and custom headers never reach another host). Every error goes through `without_url()`; at most 4 KB of an error body is read. Sends for all alerts of one rule tick run concurrently, at most 8 at a time.

| Kind | Request |
|---|---|
| ntfy | `POST {url}` JSON `{"topic","title","message","priority","tags"}` (JSON publishing avoids non-ASCII header problems). Priority: Critical 5, Warning 4, Info 3. `Authorization: Bearer {token}` if set. Title: `[Stratum] {severity}: {rule} on {service}`. A `url` with a path is read as a topic URL (`https://ntfy.sh/my-topic`): its last segment is the topic when `topic` is empty or equal; anything else (including ntfy under a sub-path) is a config error. |
| Discord | `POST {webhook_url}` JSON `{"username":"Stratum","embeds":[{"title","description","color","fields":[service,severity],"timestamp","footer":{"text":"Stratum Anomaly Detection"}}]}`; title cut to 256, description to 4096 characters. `"allowed_mentions":{"parse":[]}`, and every `@` in text gets a zero-width space after it so log content cannot ping anyone. |
| Gotify | `POST {url}/message` with header `X-Gotify-Key: {token}` (not `?token=`, so it never appears in a URL), JSON `{"title","message","priority"}`; Critical 8, Warning 5, Info 2. |
| Webhook | `POST {url}` with optional extra headers (a configured `Content-Type` replaces the JSON one; the same header twice is a config error), JSON below. |
| Slack | Today's message format (`crates/logai-anomaly/src/slack.rs:100-132`) behind the trait. |

Webhook body, version 1:

```json
{"version":1,"source":"stratum","event":"alert.firing","alert_id":"8c6e...","rule":"Error Spike",
 "service":"api","severity":"warning","message":"Error count spike detected: ...",
 "current_value":30.0,"expected_value":5.0,"fired_at":"2026-12-16T10:00:00Z"}
```

`event` is `alert.firing` or `alert.resolved`.

### 9.3 Configuration

`config/anomaly-rules.toml` keeps working unchanged. New optional `[[notifiers]]` entries; `[slack]` becomes optional (`#[serde(default)]`, disabled):

```toml
[[notifiers]]
type = "ntfy"
name = "phone"
url = "https://ntfy.sh"          # default
topic = "my-stratum-alerts"
# token = "tk_..."
# min_severity = "warning"
# notify_resolved = true

[[notifiers]]
type = "discord"
webhook_url = "https://discord.com/api/webhooks/..."

[[notifiers]]
type = "gotify"
url = "https://gotify.example.com"
token = "A1b2..."

[[notifiers]]
type = "webhook"
url = "https://example.com/hooks/stratum"
headers = { Authorization = "Bearer ..." }

[[notifiers]]
type = "slack"
webhook_url = "https://hooks.slack.com/services/..."
```

Environment overrides, for setups that do not edit files. A non-empty variable replaces all `[[notifiers]]` of that type with one built from the environment:

| Variable | Builds |
|---|---|
| `SLACK_WEBHOOK_URL` | Unchanged meaning: enables legacy `[slack]` with this URL (`crates/logai-anomaly/src/config.rs:51-66`). |
| `STRATUM_NTFY_URL` (+ `STRATUM_NTFY_TOKEN`) | ntfy; full topic URL such as `https://ntfy.sh/my-topic`, split at the last `/`. |
| `STRATUM_DISCORD_WEBHOOK_URL` | Discord. |
| `STRATUM_GOTIFY_URL` + `STRATUM_GOTIFY_TOKEN` | Gotify (both required; one alone is a startup error). |
| `STRATUM_WEBHOOK_URL` (+ `STRATUM_WEBHOOK_AUTH_HEADER`) | Webhook; the second sets the `Authorization` header value. |

`AnomalyConfig::apply_env_overrides()` returns `Result<EnvOverrides, ConfigError>` (it returned `bool` in v0.2.0); the binary then calls `try_build_notifiers` so a bad entry stops startup. `SLACK_WEBHOOK_URL` also removes `[[notifiers]]` entries of type `slack`, so exactly one Slack channel remains. Legacy `[slack]` enabled with an empty URL stays a startup warning, as in v0.2.0. Notifier entries reject unknown fields; unnamed entries are named after their type (`ntfy`, `ntfy-2`, ...).

### 9.4 Secret redaction

- Custom `Debug` on every config struct, as `SlackConfig` does today (`crates/logai-anomaly/src/config.rs:33-45`): URLs show scheme and host only; tokens, ntfy topics (a topic is a read secret on public ntfy) and header values show `<redacted>`.
- Logs name a notifier by `kind` and `name` only.
- `NotifyError` never contains the request URL or request headers.

### 9.5 Runner changes

- Final signatures: `AnomalyRunner::with_parts(config: AnomalyConfig, detector: AnomalyDetector, notifiers: Vec<Arc<dyn Notifier>>) -> Self` (P4) and `AnomalyRunner::from_config(config: AnomalyConfig, store: Arc<dyn LogStore>) -> Self`, which calls `with_parts(config, AnomalyDetector::new(store), build_notifiers(&config))` (P1 changes only this function's first lines and the test constructor calls).
- Delivery: an alert that passes dedup and cooldown is sent to every notifier whose `min_severity` it meets. If all fail: not marked notified, everything retried next tick (today's behaviour, `crates/logai-anomaly/src/runner.rs:139-171`). If some succeed: marked notified (cooldown starts) and only the failed notifiers are retried each tick until they succeed or the alert resolves.
- Resolved alerts go to notifiers with `notify_resolved = true` that received the firing message (`current_value` and `expected_value` are null). Resolved sends are not retried.
- Missed channels are also retried on ticks where the rule check fails, since they do not depend on the store.
- No notifiers configured, or the alert is below every notifier's `min_severity`: log-only path unchanged (`crates/logai-anomaly/src/runner.rs:159-170`).
- P4 edits the body of `from_config` once (it now calls `with_parts`), so P1 only swaps the client lines for the store. Adding fields to `ActiveAlert` needs two lines in the struct literal at `crates/logai-anomaly/tests/detection_test.rs:105-115` (P1's file, far from P1's edit spots); P4 adds them.

---

## 10. Packaging

### 10.1 `Dockerfile.lite` (P6)

```dockerfile
ARG RUST_VERSION=1.100.1
ARG CARGO_CHEF_VERSION=0.1.78

FROM node:22-alpine AS web
WORKDIR /web
RUN corepack enable && corepack prepare pnpm@10.8.1 --activate
COPY dashboard/package.json dashboard/pnpm-lock.yaml dashboard/pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile
COPY dashboard/ ./
ENV NEXT_TELEMETRY_DISABLED=1
RUN pnpm build:static

FROM lukemathwalker/cargo-chef:${CARGO_CHEF_VERSION}-rust-${RUST_VERSION}-trixie AS chef
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev cmake clang \
    && rm -rf /var/lib/apt/lists/*

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked -p stratum --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p stratum

FROM debian:trixie-slim
LABEL org.opencontainers.image.source="https://github.com/YEDASAVG/Stratum" \
      org.opencontainers.image.description="Stratum Lite: one container for home labs" \
      org.opencontainers.image.licenses="Apache-2.0"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3t64 \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --gid 10001 stratum \
    && useradd --uid 10001 --gid stratum --home-dir /app --no-create-home --shell /usr/sbin/nologin stratum \
    && mkdir -p /data && chown stratum:stratum /data
WORKDIR /app
COPY --from=builder /app/target/release/stratum /app/stratum
COPY --from=web /web/out /app/web
COPY config/ /app/config/
COPY docker/lite-entrypoint.sh /app/lite-entrypoint.sh
ENV STRATUM_DATA_DIR=/data STRATUM_WEB_DIR=/app/web FASTEMBED_CACHE_DIR=/data/models PORT=3000 RUST_LOG=info
VOLUME /data
EXPOSE 3000
HEALTHCHECK --interval=15s --timeout=5s --start-period=30s CMD ["/app/stratum", "healthcheck"]
ENTRYPOINT ["/app/lite-entrypoint.sh"]
CMD ["serve"]
```

- `Dockerfile.lite.dockerignore` (BuildKit reads `<Dockerfile>.dockerignore` next to the Dockerfile): like `.dockerignore` but keeps `dashboard/` and excludes `dashboard/node_modules`, `dashboard/.next`, `dashboard/out`. The Rust stages copy only `Cargo.toml`, `Cargo.lock`, `crates/`, so dashboard edits do not rebuild Rust.
- `docker/lite-entrypoint.sh`: when started as root, makes `/data` owned by 10001 if needed, adds the Docker socket's group id (from `stat -c %g`) as a supplementary group, and drops to 10001 with `setpriv --reuid=10001 --regid=10001 --groups=<gid>,10001` (`setpriv` is in util-linux, part of Debian slim). When started as non-root (`user:` set), it just `exec`s. This avoids asking users for their docker group id (it differs on Unraid, Synology and plain Debian).
- The model is downloaded on first start into `/data/models` (87 MB), as Full does today. Not baked in.
- Size target: under 160 MB uncompressed, under 65 MB compressed (amd64): base about 75 MB, `stratum` about 35 to 45 MB stripped (fastembed alone is a 27 MB stripped binary, Appendix A.4), web 3 MB. CI fails above 200 MB.

### 10.2 `docker-compose.lite.yml` (P6)

```yaml
# Stratum Lite: one container. Run: docker compose -f docker-compose.lite.yml up -d
# (setup.sh writes COMPOSE_FILE=docker-compose.lite.yml to .env, so plain
#  `docker compose up -d` works too.)
services:
  stratum:
    image: ghcr.io/yedasavg/stratum-lite:${STRATUM_VERSION:-latest}
    ports:
      - "3000:3000"
    volumes:
      - stratum_data:/data
      # Gives Stratum full Docker API access (":ro" does not limit the API).
      # See docs for the socket-proxy option.
      - /var/run/docker.sock:/var/run/docker.sock:ro
    extra_hosts:
      - "host.docker.internal:host-gateway"
    environment:
      - LLM_PROVIDER=${LLM_PROVIDER:-}
      - OLLAMA_URL=${OLLAMA_URL:-http://host.docker.internal:11434}
      - OLLAMA_MODEL=${OLLAMA_MODEL:-llama3.2:3b}
      - OLLAMA_NUM_CTX=${OLLAMA_NUM_CTX:-8192}
      - OLLAMA_TIMEOUT_SECS=${OLLAMA_TIMEOUT_SECS:-240}
      - OLLAMA_KEEP_ALIVE=${OLLAMA_KEEP_ALIVE:-30m}
      - GROQ_API_KEY=${GROQ_API_KEY:-}
      - GROQ_MODEL=${GROQ_MODEL:-openai/gpt-oss-20b}
      - LOGAI_MAX_CONTEXT_LOGS=${LOGAI_MAX_CONTEXT_LOGS:-25}
      - LOGAI_API_KEY=${LOGAI_API_KEY:-}
      - STRATUM_ALLOWED_HOSTS=${STRATUM_ALLOWED_HOSTS:-}
      - STRATUM_RETENTION_DAYS=${STRATUM_RETENTION_DAYS:-7}
      - SLACK_WEBHOOK_URL=${SLACK_WEBHOOK_URL:-}
      - STRATUM_NTFY_URL=${STRATUM_NTFY_URL:-}
      - STRATUM_NTFY_TOKEN=${STRATUM_NTFY_TOKEN:-}
      - STRATUM_DISCORD_WEBHOOK_URL=${STRATUM_DISCORD_WEBHOOK_URL:-}
      - STRATUM_GOTIFY_URL=${STRATUM_GOTIFY_URL:-}
      - STRATUM_GOTIFY_TOKEN=${STRATUM_GOTIFY_TOKEN:-}
      - STRATUM_WEBHOOK_URL=${STRATUM_WEBHOOK_URL:-}
      - TYPESAFE_API_KEY=${TYPESAFE_API_KEY:-}
    labels:
      - "stratum.ignore=true"
    stop_grace_period: 30s
    restart: unless-stopped

  ollama:   # identical to docker-compose.yml, profile "ollama"
    ...

volumes:
  stratum_data:
  ollama_data:
```

### 10.3 Optional socket proxy

`docker-compose.lite-proxy.yml` (override): adds a socket-proxy service (for example `lscr.io/linuxserver/socket-proxy` with `CONTAINERS=1`, `EVENTS=1`, `INFO=1`, `POST=0`), removes the socket mount from `stratum`, sets `DOCKER_HOST=tcp://socket-proxy:2375`. P6 picks and pins the proxy image after checking its current env names.

### 10.4 Full Compose additions

`docker-compose.yml`: optional `collector` service, profile `collector`, image `stratum-lite`, `command: ["collect"]`, `STRATUM_API_URL=http://api:3000`, `LOGAI_API_KEY`, socket mount, label `stratum.ignore=true`, volume for `collector-state.json`. Labels `stratum.ignore=true` on `api`, `worker`, `anomaly`, `dashboard`, and also on `nats`, `clickhouse`, `qdrant` and `ollama` (in `docker-compose.yml`, `docker-compose.lite.yml` and `docker-compose.dev.yml`), so the collector never reads Stratum's own services: ClickHouse logs every insert, which would loop. `docker-compose.build.yml`: `collector` builds from `Dockerfile.lite`.

### 10.5 setup.sh

- New first question: `1) Lite: one container, recommended for home labs` (default) / `2) Full: ClickHouse, Qdrant, NATS, for larger setups`. Non-interactive: `STRATUM_SETUP=lite|full`. As built, without a terminal and without `STRATUM_SETUP`, setup does not stop at this question: it keeps an existing install's mode, otherwise picks Lite and prints what it chose.
- If the folder already runs Full (existing `.env` without `COMPOSE_FILE`, or `docker compose ps` lists `clickhouse`), the default is Full, so an upgrade never switches mode silently.
- Lite writes `COMPOSE_FILE=docker-compose.lite.yml` into `.env`; the LLM questions are unchanged; the final message prints `http://<host>:3000` (Full keeps `:3001`).
- `start.sh` and `stop.sh` stay Full-only dev helpers.

### 10.6 Release and CI workflows

- `release.yml`: add `stratum-lite` to the `build` matrix (`context: .`, `file: ./Dockerfile.lite`, `cache_mode: max`, description "Stratum Lite: one container for home labs") and to the `merge` matrix. Add `file:` to all three matrix entries and pass it to `docker/build-push-action`. The digest pattern `digests-stratum-linux-*` does not match `digests-stratum-lite-linux-*`, so the existing separation keeps working.
- `docker.yml`: same matrix entry; validate `docker-compose.lite.yml`; smoke test on amd64: run the image without a socket, wait for `/health` = ok within 60 s, `POST /api/logs/batch` one entry, read it back from `/api/logs/recent`, check image size under 200 MB.
- `ci.yml`: dashboard job runs both `pnpm build` and `pnpm build:static` and the `.ts`-route check (P5); new job `store-conformance` with GitHub service containers `clickhouse/clickhouse-server:24.1` and `qdrant/qdrant:v1.15.0`, running the full-backend conformance tests with `STRATUM_TEST_*` set (P1).

---

## 11. Work packages

Rules for everyone: do not edit files outside your list. If you need a change in someone else's file, ask that package's owner. Shared root files (`Cargo.toml` members list, `Cargo.lock`) are edited by everyone; conflicts there are resolved by re-running `cargo build` after rebase.

### P0. Contracts (first PR of the P1 engineer, target 2 days, merges first)

Creates:
- `crates/logai-store/**` (section 3.2 verbatim, `conformance` module and the two macros, section 3.4)
- `crates/logai-embed/**` (section 5.1, with `normalize_message` and `dedup_id` unit tests, and `test-util` feature)
- `crates/logai-core/src/sink.rs`

Edits: `crates/logai-core/src/lib.rs` (`pub mod sink; pub use sink::*;`), `crates/logai-core/Cargo.toml`, root `Cargo.toml` (members).

Acceptance: `cargo test --workspace` green; the conformance module compiles and both suites pass against `logai_store::memory::MemoryStore` (feature `test-util`), which P1 and P6 reuse as their fake store; `dedup_id` is stable across runs (golden values in a test).

Until P0 merges, P2, P3 and P6 code against the signatures in this document.

### P1. Full backends and call-site migration (#21)

Creates: `crates/logai-store-full/**` (including moved SQL builders and their tests), `crates/logai-api/src/lib.rs`, `crates/logai-api/src/nats_sink.rs`, `crates/logai-store-full/tests/conformance.rs`, `crates/logai-store-full/tests/legacy_data.rs` (v0.2.0 rows and points written the old way, then read through the stores), `crates/logai-api/tests/api.rs` (endpoint tests).

Edits:
- `crates/logai-api/**` (all files: `main.rs`, `state.rs`, `middleware.rs`, `handlers/*.rs`, `models/*.rs`, `Cargo.toml`)
- `crates/logai-anomaly/src/detection.rs`, `crates/logai-anomaly/tests/detection_test.rs`, `crates/logai-anomaly/Cargo.toml` (store dependencies only)
- `crates/logai-anomaly/src/runner.rs`: only `from_config`/`new` and the constructor calls in its tests (section 9.5)
- `crates/logai-anomaly/src/bin/anomaly-runner.rs`: only the store construction (`:44`, `:69-76`)
- `.github/workflows/ci.yml`: append the `store-conformance` job only
- root `Cargo.toml` members

Does not touch `crates/logai-worker` (P6 rewrites it). The worker keeps its direct ClickHouse and Qdrant code until P6 lands, and it keeps working because the table and payload formats do not change.

Library surface for P6 (as built): `AppState::new(mode, logs, vectors, sink, embedder, rag_engine, jev)` fills in the default parsers, a reranker and empty session and service caches. `protected_routes()` returns the `/api` routes without any auth layer (Lite adds its own); `full_router(state)` adds `/health`, `require_api_key` and the open CORS layer exactly as v0.2.0. `GET /api/search` answers 400 when `from` or `to` is outside the representable time range (v0.2.0 passed any number to Qdrant). The `store-conformance` CI job fails if any case prints "skipped", so a misconfigured job cannot pass silently, and the `rust` job builds `logai-api` and `logai-anomaly` with `--no-default-features` so the Lite build cannot break unnoticed.

Acceptance:
- Conformance suites pass against ClickHouse 24.1 and Qdrant 1.15 in the `store-conformance` CI job.
- Moved SQL-injection tests pass in their new crate.
- No `clickhouse::` or `qdrant_client` outside `logai-store-full` and `logai-worker` (`grep -rn` check in the PR description).
- API JSON compatibility: a test per endpoint asserting the v0.2.0 field names are all present (`/api/logs/recent`, `/api/search`, `/api/ask`, `/api/chat`, `/api/stats`, `/api/alerts`, `/api/anomalies`, `/api/services`, `/api/session`), using a fake `LogStore`/`VectorStore` and `Embedder::fake()`.
- `POST /api/logs/batch` tests: 1, 1000, 0 (400), 1001 (413), full queue (503 with `Retry-After`).
- Manual Full smoke on a Compose stack built from the branch: ingest, recent, search, chat, anomalies, stats work; existing v0.2.0 data (UUID point ids) is still found by search.

### P2. Lite storage backend (#22)

Creates: `crates/logai-store-lite/**` (including `tests/conformance.rs` and `benches/`). Edits: root `Cargo.toml` members.

Dependencies: `rusqlite = { version = "0.44", default-features = false, features = ["bundled", "cache"] }` (the default features only add a wasm build, `sqlite-wasm-rs`, and would bump `thiserror` workspace-wide in `Cargo.lock`), `sqlite-vec = "=0.1.9"`, `zerocopy`, `serde_json`, `tracing`, `tempfile` (dev), `logai-embed` (dev, for the dedup flow test).

Acceptance:
- Both conformance suites pass in plain `cargo test` (temp directories, no services).
- Vectors that are NaN, infinite or of zero length (in f32, as sqlite-vec computes) are `InvalidInput`: they have no cosine distance and would break every later search reaching them.
- Crash safety: drop the store without `close()` in the middle of a stream of batches, reopen, `PRAGMA integrity_check` = ok, every batch fully present or absent. This covers application crashes; on power loss `synchronous = NORMAL` may lose the last few acknowledged batches (section 4.4).
- Concurrency: reads during sustained writes never return `SQLITE_BUSY`.
- Maintenance: after deleting half of 200k rows, the file shrinks (vacuum stepped to the end); vector cap evicts the oldest.
- Migration: opening an existing v1 file is a no-op; `user_version` checked.
- Bench (not a test, numbers recorded in the PR): 1M rows insert time and file size within 25% of section 4.8; KNN at 200k vectors.

### P3. Docker collector (#6)

Creates: `crates/logai-collector/**`. Edits: root `Cargo.toml` members.

Acceptance (fake Docker API: axum on a `UnixListener` in a temp dir, pattern proven in Appendix A.6):
- C1 discovery and service naming (label order), `stream` field, Docker timestamp used.
- C2 multiplexed frames: stdout and stderr split; a line across two frames reassembled; several lines in one frame split; partial line flushed at stream end.
- C3 TTY container (`Config.Tty = true`) parsed from the raw stream.
- C4 `stratum.ignore=true` skipped; `labeled` mode only reads `stratum.collect=true`.
- C5 self-exclusion by configured id; mountinfo parser unit test with real cgroup v1 and v2 samples.
- C6 `start` event starts a follower; `die` stops it and saves the checkpoint; `destroy` removes it from state.
- C7 restart from saved state: `since` is the floor of the checkpoint seconds, lines at or before the checkpoint nanosecond are dropped, nothing missing (fixture with several lines inside the same second).
- C8 rate limit: a 10,000-line burst emits at most burst + rate x elapsed lines plus one "dropped" entry.
- C9 the fake server fails the test on any non-GET request.
- C10 socket missing: state `Unavailable`, retries, recovers when the socket appears.
- C11 `HttpSink`: batch POST shape, `X-API-Key`, retry on 503, `Rejected` on 400.
- C12 `detect_level` table tests (JSON, logfmt, bracketed and bare tokens, default `None`).

### P4. Notifiers (#7)

Creates: `crates/logai-anomaly/src/notify/{mod,ntfy,discord,gotify,webhook,slack}.rs`.

Edits: `crates/logai-anomaly/src/runner.rs` (everything except `from_config`/`new`), `src/config.rs`, `src/alerting.rs`, `src/slack.rs`, `src/lib.rs`, `src/bin/anomaly-runner.rs` (notifier startup logs only, `:52-67`), `crates/logai-anomaly/Cargo.toml` (`async-trait`, `thiserror`), `config/anomaly-rules.toml` (commented examples).

Acceptance:
- Per notifier, against a local TCP fake (as in `crates/logai-anomaly/src/runner.rs:290-362`): method, path, headers (Bearer, `X-Gotify-Key`) and JSON body.
- Timeout: a server that never answers fails within 11 s.
- Redaction: `format!("{:?}", config)` and every `NotifyError` string contain no token, topic or webhook path (assert with a secret marker string, like `crates/logai-anomaly/src/slack.rs:182-190`).
- Partial failure: ntfy 200 and Discord 503, then next tick only Discord is called; on resolve the retry set is cleared.
- `min_severity` and `notify_resolved` filters.
- Env overrides replace TOML entries of the same type; Gotify with only one of its two variables is an error.
- Existing Slack and runner tests still pass; v0.2.0 `anomaly-rules.toml` parses unchanged.

### P5. Dashboard static build (#24)

Edits: `dashboard/next.config.mjs`, `dashboard/package.json` (script only), `dashboard/src/lib/api.ts` (`Stats` fields), `dashboard/src/app/(dashboard-layout)/page.tsx` (backend labels), `.github/workflows/ci.yml` (dashboard job steps only). Creates `dashboard/src/app/not-found.tsx`. Deletes `dashboard/src/app/[...not-found]/page.tsx`.

Acceptance:
- `pnpm build`: output lists `ƒ /api/[...path]`, no new warnings, standalone server still proxies (probe `/api/stats` returns the proxy's 502 JSON when no API runs).
- `pnpm build:static`: `out/` has `index.html`, `logs/index.html`, `chat/index.html`, `anomalies/index.html`, `404.html`, and no `api/`.
- `pnpm lint` passes; CI runs both builds and the `.ts` route check.

### P6. Pipeline, single binary, packaging (#23)

Creates: `crates/logai-pipeline/**`, `crates/stratum/**` (`main.rs`, `config.rs`, `serve.rs`, `web.rs`, `auth.rs`, `status.rs`, `collect.rs`, `health.rs`, `tests/`), `Dockerfile.lite`, `Dockerfile.lite.dockerignore`, `docker/lite-entrypoint.sh`, `docker-compose.lite.yml`, `docker-compose.lite-proxy.yml`.

Edits: `crates/logai-worker/**` (rewrite on `IngestWorker`), `crates/logai-cli/src/main.rs` (Lite-aware status and stats), `Dockerfile` (comment at `:10-12` only), `docker-compose.yml`, `docker-compose.build.yml`, `setup.sh`, `.github/workflows/release.yml`, `.github/workflows/docker.yml`, root `Cargo.toml` members.

Order inside P6: `logai-pipeline` right after P0 (tests with a fake store or `SqliteStore` from P2's branch and `Embedder::fake()`); worker rewrite after P1; `stratum` after P1, P2, P3, P4 are merged; packaging last.

P6 is split in two PRs: P6a (`crates/logai-pipeline`, the `logai-worker` rewrite, root `Cargo.toml` and `Cargo.lock`) and P6b (`crates/stratum`, CLI, Dockerfiles, Compose, `setup.sh`, workflows). As built in P6a, the rewritten worker:

- Reads `NATS_URL`, `CLICKHOUSE_URL`, `QDRANT_URL` (defaults as v0.2.0), `STRATUM_EMBED_DEDUP` (default false), `STRATUM_QUEUE_CAPACITY` (default 10,000) and `STRATUM_RETENTION_DAYS` (unset: no deletes; set: `retention_loop` every hour). Empty values count as unset; a value that does not parse stops startup naming the variable.
- Calls `ensure_ready` on ClickHouse, then Qdrant, retrying `Unavailable` (1 s doubling to 30 s) while they start; any other error stops startup. NATS connect is retried the same way (v0.2.0 exited instead). async-nats reports every message it drops as its own slow-consumer event, so they are counted and logged as one warning at most every 10 s (and once more at shutdown).
- Loads the model with `Embedder::spawn_load` instead of `Embedder::load`, and subscribes right away: logs are stored from the first message. Only the logs that fit in the embed queue (about 4,100) wait for the model and are embedded once it is ready; the rest of what arrives during the first-start download (or while the model keeps failing to load) is stored without a vector, counted in `embed_dropped` and warned about at most every 30 s. v0.2.0 subscribed only after the model loaded, so logs published during the download were not stored at all.
- Shutdown (SIGTERM or Ctrl+C): the subscription is drained into the queue (up to 2 s), then the worker's own token starts the `IngestWorker` drain (up to 10 s) and the embed stage gets 5 s. Messages still buffered in the subscription when the 2 s run out are counted in the feeder's lost count, not discarded silently. Normal shutdown takes well under a second, but the worst case is about 18 s, over Docker's default 10 s stop timeout, so P6a already sets `stop_grace_period: 30s` on the Compose `worker` service. P6b should pass `STRATUM_RETENTION_DAYS` and `STRATUM_EMBED_DEDUP` through to it.
- CI: the `store-conformance` job also starts NATS and sets `STRATUM_TEST_NATS_URL`, so the worker's NATS end-to-end test runs there (a skipped case fails the job).
- Per-entry logging is `debug`. Payload, subject, table DDL and the Qdrant collection are unchanged; `grep -rn "clickhouse::\|qdrant_client" crates --include=*.rs` matches only `crates/logai-store-full`.

As built in P6b (`crates/stratum`, CLI, packaging), details the sections above left open or changed:

- Crate layout: `main.rs` (clap), `lib.rs`, `config.rs`, `serve.rs`, `web.rs`, `auth.rs`, `status.rs`, `collect.rs`, `health.rs`, `tests/serve.rs`. `stratum::serve(cfg, overrides, token)` is a library function; `Overrides` lets the tests swap the embedder (`Embedder::fake()`), the stores (a blocked fake for backpressure), the LLM config, the listener and the notifier variables. `cargo tree -p stratum -e normal` has no `clickhouse`, `qdrant-client`, `async-nats` or `logai-store-full`.
- Configuration is read through one lookup function; empty values count as unset and a value that does not parse stops startup naming the variable. New optional variable `STRATUM_BIND` (default `0.0.0.0`, also when empty): the listen address, for example `127.0.0.1` for the binary run outside Docker or with host networking. `stratum collect` also takes `--api-url`.
- Full API worker gate (6.6): `logai-worker` publishes a heartbeat on `stratum.worker.heartbeat` every 3 s while subscribed (after a flush, so the subscription is registered first); `NatsSink::watch_worker_heartbeat` in `logai-api` listens and `send` answers `SinkError::Unavailable` (503, `Retry-After: 5`) when no heartbeat came in the last 10 s. The worker's NATS `/connz` health check stays. The subject and both times are constants in `logai-core`.
- `STRATUM_COLLECT=auto` probes the endpoint once at startup: a unix socket or `tcp://` address that accepts a connection within 2 s turns the collector on; endpoints it cannot probe (TLS) count as reachable. With the collector off, `/api/status` reports `collector.state = "off"`.
- Anomaly rules: `ANOMALY_CONFIG` must exist when set. Otherwise `<data_dir>/anomaly-rules.toml`, then `config/anomaly-rules.toml` (in the image: `/app/config`), then built-in rules equal to the bundled default, so a binary started outside the image still runs. Notifier variables are applied and every notifier is checked at startup (a bad one stops startup).
- `logai-anomaly` change: the detector and `AnomalyRunner::run`/`run_until` now return `Box<dyn Error + Send + Sync>` (was `Box<dyn Error>`), so the runner can run as a tokio task inside `stratum serve`. `anomaly-runner` converts the error back; behaviour is unchanged.
- Startup order is as in 6.4, except that maintenance runs in a background task (first run at once, then hourly), so a large first cleanup never delays the HTTP server.
- Shutdown: HTTP (up to 15 s for in-flight requests) and the collector stop together; then the worker drains; then the runner and maintenance; then `SqliteStore::close()`. HTTP, the collector, the runner and maintenance share a 25 s budget; the worker has its own deadline (17 s after it is told to stop, never past 28 s after the signal). A worker cut off by it is aborted; `serve` returns an error (exit code 1) only when some received log is not stored (`stored + store_dropped < received`, or logs left in the queue), and only warns when just embeddings were pending. A normal stop takes well under a second (156 ms measured in the container).
- Supervision: the main loop also watches the ingest worker task. If it ends while running (error or panic), `serve` shuts down and returns an error, so the process exits non-zero and Docker restarts it. The anomaly runner and the collector run under a small watcher: if one ends early (error, panic or an early return), `/api/status` shows `anomaly.state = "stopped"` with `anomaly.error`, or `collector.state = "stopped"` with the reason in `collector.last_error`; the process keeps running. `/health` stays a plain liveness check.
- `/api/status` is as in 6.6, plus `ingest.store_dropped`, `ingest.store_held` and `anomaly` (`{"state": "running" | "stopped", "error": null | "..."}`).
- Auth details (6.7): credentials are checked first, and the right key always passes, even from a blocked address. Failures are counted only for wrong credentials (a request without any gets 401 but is not counted, so the browser's first request does not count). While an address is blocked, wrong credentials from it get 429 with `Retry-After`; no credentials still get the 401 prompt. The client address is the TCP peer (`X-Forwarded-For` is not trusted), so behind a reverse proxy all clients share one counter, and past 10,000 tracked addresses new ones share one overflow counter; neither can lock out a client with the right key. IPv6 addresses are counted by their /64 (IPv4-mapped IPv6 as IPv4). Trade-off: since a right key passes during a block, the block does not slow down guessing; the key must be long and random, and a key shorter than 16 characters gets a startup warning. An `Authorization` header with a scheme other than Basic counts as no credentials. 401 and 403 bodies use the API's `{"error", "code"}` shape.
- Host check (6.7): local names always pass, and `STRATUM_ALLOWED_HOSTS` (or `DASHBOARD_ALLOWED_HOSTS`) adds more; a request with the right key skips the check. Local names are IP addresses, `localhost`, single-label names and names ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal`, `.localdomain` (or `.localhost`), so the default install is not open to DNS rebinding (before this, `Host: evil.example` with `Sec-Fetch-Site: same-origin` could read `/api/stats`). A refused name gets 403 with a short plain message that says to add it to `STRATUM_ALLOWED_HOSTS` (JSON for `/api`, HTML otherwise) and is logged once (at most 64 names). A missing `Host` (not a browser) passes only without a list. Startup logs a warning when no key is set and says which host rule is active.
- Cross-site guard: a top-level page load (GET or HEAD with `Sec-Fetch-Mode: navigate` and `Sec-Fetch-Dest: document`) outside `/api` is allowed from another site, so a link on a home lab start page still opens the dashboard. Frames, `fetch`/form posts and any cross-site `/api` call still get 403. Without a key, cross-site `/api` calls are blocked too.
- Static serving (7.4): only tower-http `fs` was needed (`set-status` comes with it; the cache header is set by a small middleware). Hashed files under `/_next/static/` get the year-long header only on success; a missing one gets the HTML 404 with `no-cache`. `/api` itself also gets the JSON 404. Leading `//` (or `\`) is collapsed to `/` before the file server, so there is no open redirect (`//logs` gives `Location: /logs/`), and a path that resolves through a symlink outside the canonical dashboard folder gets the 404 page.
- Memory: Lite embeds 16 texts per call (`IngestConfig::embed_batch`; Full keeps 64) and the image sets `MALLOC_ARENA_MAX=2`. On a first start with a large collector backfill (about 2,700 lines kept, 35,000 dropped by the rate limit, 890 vectors) the RSS peak went from 498 MB (64 texts, default glibc arenas) to 269 MB. The ONNX runtime keeps the working memory of its largest batch, which is what the smaller batch limits. Measured RSS of `stratum serve` in the container: about 270 MB at 1.18M logs/day (6 `logai-simulate --burst` processes, 3 minutes) after that start; 173 MB at 1.07M logs/day after a restart (old image settings); 289 MB during a 60 s burst of 200 logs/s with 12,900 distinct vectors. All under the 512 MB target.
- `stratum healthcheck` speaks plain HTTP/1.0 over a `TcpStream` (no HTTP client). Logs have no colour codes unless stdout is a terminal.
- Packaging: `Dockerfile.lite` as in 10.1 plus `ENV CARGO_PROFILE_RELEASE_STRIP=symbols` (the binary is 43 MB stripped), an optional `CARGO_BUILD_JOBS` build argument (also added to `Dockerfile`), the `STRATUM_GIT_REV` build argument (the release passes the commit) and `MALLOC_ARENA_MAX=2`. `util-linux` (`setpriv`) is already in `debian:trixie-slim`, so only `ca-certificates` and `libssl3t64` are installed. Image size on amd64: 146 MB unpacked by layers (131 MB by `du` inside the container), 52.8 MB compressed; the CI smoke test measures with `du` inside the container, which reads the same on every Docker storage driver (`docker image inspect` reports 199 MB with the containerd store because it adds the compressed blobs).
- `docker/lite-entrypoint.sh`: `chown -R` of the data directory only when something in it is not owned by 10001 (`find "$DATA_DIR" ! -uid 10001 -print -quit`); if `chown` fails it says what to do (fix the host folder's owner, or run with `user:`) and exits non-zero. The socket group comes from `DOCKER_HOST` when it is a unix socket; when the socket is mounted but uid 10001 still cannot read and write it with that group, the entrypoint prints a warning. With `STRATUM_COLLECT=auto`, the "collector off" log line gives the probe's reason (for example permission denied) and names missing permissions as a possible cause. `setpriv` also clears inheritable capabilities and sets no-new-privs.
- Compose: `docker-compose.lite.yml` passes every Lite and notifier variable (empty means the default) and `DASHBOARD_ALLOWED_HOSTS` for the fallback. New `docker-compose.lite.build.yml` builds the Lite image from source (`setup.sh` falls back to it). `docker-compose.lite.yml` also passes `STRATUM_SELF_CONTAINER` and `STRATUM_BIND` (empty means the default) but not `DOCKER_HOST`. `docker-compose.lite-proxy.yml` pins `lscr.io/linuxserver/socket-proxy:3.4.9-r0-ls109` with `CONTAINERS=1`, `ALLOW_LOGS=1` (this image denies `/containers/{id}/logs` without it), `EVENTS=1`, `VERSION=1`, `PING=1`, `POST=0`, read-only root and a tmpfs `/run`; it removes the socket mount with `!override`, which needs Docker Compose 2.24 or newer. It sets `STRATUM_COLLECT=on`: with `auto` the one startup probe gives up if the proxy is not ready within 2 s (after a reboot both start together), while `on` starts the collector anyway and it retries Docker with backoff up to 60 s. In `docker-compose.yml` the `collector` service disables the image health check (it probes the Lite web server, which `collect` does not run) and waits for a healthy `worker`. The `worker` got a health check (`curl` of NATS's `/connz?subs=1` until a connection subscribes to `logs.ingest`): in the integration run the collector's first backfill reached the API about 1 s before the worker had subscribed, the API answered 200 and NATS dropped the messages because nobody subscribed yet. With the check, a fresh start stores the whole backfill. The health check only orders a normal start: after a host reboot Docker ignores `depends_on`, and a worker restart alone does not stop the API either. That gap (also in v0.2.0, for any client) is closed by the worker heartbeat: the API answers ingest with 503 until it hears the worker (section 6.6). The `worker` also gets `STRATUM_RETENTION_DAYS`, `STRATUM_EMBED_DEDUP` and `STRATUM_QUEUE_CAPACITY`, the `anomaly` service gets all notifier variables, and `api`, `worker`, `anomaly`, `dashboard`, `nats`, `clickhouse`, `qdrant` and `ollama` carry `stratum.ignore=true` (also `ollama` in the Lite file and the infrastructure in `docker-compose.dev.yml`).
- `setup.sh`: the first question is Lite (default) or Full; `STRATUM_SETUP=lite|full` answers it non-interactively. An existing `.env` decides the mode (a colon-separated `COMPOSE_FILE` entry whose base name is `docker-compose.lite.yml`, also as `./docker-compose.lite.yml` or an absolute path, is Lite; anything else Full) and a `STRATUM_SETUP` that disagrees stops with an explanation instead of switching. Without `.env`, an existing ClickHouse container of this folder's Full stack makes Full the default. Without a terminal (and without `STRATUM_SETUP`) setup does not stop at the question: it keeps that existing Full stack, otherwise picks Lite, and prints the choice. In Full mode setup stops with a clear error when `docker compose config --services` has no `api` service (a `COMPOSE_FILE` that does not name the Full file), instead of pulling the wrong services or building from source. Lite pulls only the `stratum` service and opens port 3000. `STRATUM_SETUP` is documented in `.env.example`, `RELEASING.md` and the README's non-interactive setup list.
- CI: `docker.yml` builds `stratum-lite` like the other images (every matrix entry now names its `file`), validates the Lite Compose files and overrides, and on amd64 loads the image and runs the smoke test of 10.6 (size under 200 MB, `/health` within 60 s, the image health status `healthy` within 45 s, the main process running as uid 10001, one log through `/api/logs/batch` read back from `/api/logs/recent`, dashboard at `/`). It can also be started by hand. `release.yml` publishes `ghcr.io/yedasavg/stratum-lite` for amd64 and arm64 with the same check, build-by-digest and merge pattern; its check job waits for a green `ci.yml` push run and a green `docker.yml` run (push or started by hand) on `main` for the tagged commit, with the same polling pattern.
- CLI (security): the HTTP client follows no redirects, so `X-API-Key` is only sent to `--api-url`.
- CLI: `logai status` checks `/health` and reads `mode` from `/api/stats`; for Lite it prints `/api/status` (model state, queue, ingest counters, collector, anomaly runner, storage) and skips the Qdrant, ClickHouse and NATS probes. When `/health` answers but `/api/stats` gives 401 or 403, it prints "wrong or missing API key" and stops instead of probing ClickHouse, Qdrant and NATS. `logai stats` prints the mode and backends; the direct ClickHouse fallback runs only when the API cannot be reached, not when it answers with an error.

Acceptance:
- `IngestWorker`: store stage retries on `Unavailable` without losing entries; poison row isolated; embed queue full never blocks storage; dedup touches throttled; drain on shutdown stores every queued entry.
- `crates/stratum/tests` (in-process, temp data dir, collector off, `Embedder::fake()`):
  - 1,000 entries via `/api/logs/batch` are readable from `/api/logs/recent` within 5 s; `/api/stats` counts them.
  - Shutdown via the token after accepting 5,000 entries: all 5,000 are in the database after restart on the same directory.
  - Backpressure: queue capacity 10 with a blocked fake store gives 503 with `Retry-After` after about 2 s.
  - Auth: no key means open; with a key, no credentials gives 401 and `WWW-Authenticate: Basic`, Basic and `X-API-Key` both work, wrong key 401, 11th failure in a minute 429, `/health` always open; cross-site `Sec-Fetch-Site` gives 403; host allowlist 403.
  - Static: cache headers as in section 7.4, `/logs` gives 307 to `/logs/`, unknown page 404 HTML, unknown `/api/x` 404 JSON.
- `docker.yml` smoke test passes on amd64; image under the size limit; arm64 builds in the release dry run.
- Full mode: the existing Compose stack built from the branch passes the same manual smoke as P1, now through the rewritten worker.
- RSS of `stratum serve` measured under a 1M-logs/day simulation (`logai-simulate`) and recorded in the PR.

### P7. Docs (#25, last)

Edits: `README.md` (Lite quick start first, Full second; ports; hardware), `docs/docker-logs.md` (rewritten around the collector; the `jq` recipe kept for Full without collector), new `docs/lite.md` (user guide: install, data dir, backup, retention, auth, socket risk and proxy), new `docs/notifications.md`, `docs/unraid.md`, `docs/proxmox.md`, `.env.example` (Lite and notifier variables from sections 6.2 and 9.3), `SECURITY.md` (socket access, Basic auth over HTTPS), `CHANGELOG.md` (including: Qdrant point ids are now numbers; chat's causal window now reads the newest 200 logs; `level` filter on `/api/search` now applied).

Acceptance: every environment variable read by the code appears in `.env.example` or the docs (a grep of `env::var("` names compared with the docs, done in the PR); a fresh Lite install following only the README works on a clean machine.

### 11.1 Dependencies and timeline

```
day 0-2   P0 ----+
day 0+    P2, P3, P4, P5 (start now, against this document)
day 2+    P1 (after P0)        P6a logai-pipeline (after P0)
          P4 merges before P1 when possible (smaller runner.rs diff for P1)
after P1  P6b worker rewrite
after P1+P2+P3+P4   P6c stratum binary, then P6d packaging
last      P7 docs
```

Merge order: P0, then P2 / P3 / P4 / P5 in any order, then P1, then P6, then P7.

### 11.2 Integration step (owned by P6)

1. Rebase on main with P0 to P5 merged; `cargo build --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, both dashboard builds.
2. Wire `stratum serve` (section 6.4) and run `crates/stratum/tests`.
3. Build `Dockerfile.lite`; run it on a host with Docker: containers appear as services within a minute; an error spike created with `logai-simulate` triggers an ntfy notification to a test topic; chat answers with a reachable Ollama.
4. Build and run the Full stack from the branch; P1 smoke again; run the `collector` profile against it.
5. Hand the final variable list to P7.

---

## 12. Risks and open questions

| # | Risk or question | Recommendation |
|---|---|---|
| 1 | sqlite-vec is pre-1.0 (0.1.9 stable, later releases are alphas); on-disk format could change. | Pin `=0.1.9`. Bump only with a migration test that opens an old file. Fallback if it breaks: brute force over a BLOB column in Rust (same speed class while capped). |
| 2 | `rusqlite 0.44` needs Rust 1.89; the repo claims nothing but the Dockerfile comment says 1.85. | Accept 1.89 (Docker uses 1.100.1, CI uses stable). Set `rust-version = "1.89"` on the new crates. If a lower MSRV is ever needed, `rusqlite 0.40` has no declared minimum. |
| 3 | The Docker socket is root-equivalent; `:ro` does not change that. | GET-only collector with a test; Compose comment; optional socket-proxy override; SECURITY.md section. |
| 4 | Lite vectors stand for message patterns, not single logs; search shows the newest example and a count. | Acceptable for chat and search; time-window context comes from the log store. Full keeps one point per log by default. |
| 5 | Full: Qdrant point ids change from UUID to u64. | Harmless: ids are never read back; mixed ids coexist; noted in CHANGELOG. |
| 6 | Basic auth over plain HTTP exposes the key on the network. | Same exposure as `X-API-Key` today. Recommend a TLS reverse proxy for remote access; LAN use is the target. Revisit cookie sessions if users ask for logout. |
| 7 | The first start needs internet for the 87 MB model. | Logs are still collected and stored offline; search and chat answer 503 until the model is there; load retried every 5 minutes. Open question: publish a `-with-model` image tag. Recommendation: not in v1; document pre-filling `/data/models`. |
| 8 | Collector loss: crash loses at most the queue content; Docker may rotate logs away while Stratum is down for long. | Documented. A clean shutdown loses nothing. |
| 9 | Service name collisions across Compose projects (two `db` services). | Default: plain service name (what home-lab users expect). `stratum.service` label to rename. Revisit a `project-service` option if collisions are reported. |
| 10 | `/api/anomalies` (dashboard heuristic) and the anomaly runner can disagree. | Kept as is to avoid changing Full behaviour. Follow-up issue: store runner alerts so the dashboard shows the same alerts. |
| 11 | `ErrorCount` ignores Fatal rows (today's SQL). | Keep for compatibility; follow-up issue to count Error and Fatal. |
| 12 | Lite has a time limit but no disk-size limit. | `/api/status` reports size. Add `STRATUM_MAX_DB_GB` later if users need it. |
| 13 | No data migration from Full to Lite or back. | Out of scope for v1; say so in docs. |
| 14 | Next 15.2.8 quirk: one-item `pageExtensions` fails. | Use `["tsx", "jsx"]` (verified); CI check that routes are `.tsx`. |
| 15 | ClickHouse lightweight delete needs 23.3+. | Compose pins 24.1; Full retention is opt-in. |
| 16 | arm64: sqlite-vec and SQLite compile from C. | Same toolchain as today's arm64 builds (ort already works there); the release dry run on `ubuntu-24.04-arm` covers it. |
| 17 | Single SQLite writer could become the bottleneck. | Measured 200k rows/s on one writer with FTS5; home labs need tens per second. |
| 18 | Alert notifications do not include an AI explanation yet ("explains what broke" happens in chat). | Follow-up: add sample error lines from `LogStore::query` to `AlertMessage`, then an optional short LLM summary. Fields can be added without breaking the trait. |
| 19 | Lite memory with a large model is dominated by Ollama, which runs elsewhere. | Lite target is under 512 MB RSS for Stratum itself; Ollama sizing stays in the README hardware table. |

---

## Appendix A: spikes

All spikes live in the session scratchpad `lite-spike/` (not in the repo). Build environment: `OPENSSL_INCLUDE_DIR=/usr/include/openssl-3 OPENSSL_LIB_DIR=/usr/lib/openssl-3 LD_LIBRARY_PATH=/usr/lib/openssl-3`, rustc 1.98.1.

### A.1 rusqlite + sqlite-vec, 384-dim KNN with filters

`Cargo.toml`: `rusqlite = { version = "0.44", features = ["bundled"] }`, `sqlite-vec = "=0.1.9"`, `zerocopy = { version = "0.8", features = ["derive"] }`. Extension loaded with `sqlite3_auto_extension(Some(transmute(sqlite3_vec_init as *const ())))`. Table:

```sql
CREATE VIRTUAL TABLE vec_logs USING vec0(
  msg_hash INTEGER PRIMARY KEY, embedding float[384] distance_metric=cosine,
  service TEXT, level TEXT, ts INTEGER, +message TEXT);
-- query
SELECT msg_hash, distance, service, level, ts, message FROM vec_logs
WHERE embedding MATCH ?1 AND k = 10 AND service = ?2 AND level = ?3 AND ts >= ?4 AND ts <= ?5
ORDER BY distance;
```

Output (20k, then 200k vectors, file-backed, WAL):

```
journal_mode=wal sqlite_version=3.55.0 vec_version=v0.1.9
fts5 ok
inserted 20000 vectors in 208.372973ms
filtered knn: 10 rows in 7.907368ms; first=Some((10502, 0.8049988150596619, "api", "Error", 1700010502, "message 10502"))
unfiltered knn: 10 rows in 9.887217ms
deleted 10000 rows by ts in 100.777141ms
duplicate pk insert -> Err("UNIQUE constraint failed on vec_logs primary key")
insert or replace -> Err("UNIQUE constraint failed on vec_logs primary key")
db file size 33 MB

inserted 200000 vectors in 2.222067094s
filtered knn: 10 rows in 72.215917ms
unfiltered knn: 10 rows in 104.417851ms
deleted 100000 rows by ts in 1.088102292s
db file size 326 MB
```

### A.2 vec0 metadata update, direct delete, IN filter

```
update metadata -> Ok(1)
ts after update = 100
direct delete by metadata -> Ok(4)
count after = 6
knn with IN on metadata -> Ok([3, 5, 6, 7, 8])
```

### A.3 1M-row log schema (section 4.3 schema, FTS5 contentless_delete, 1000-row transactions)

```
inserted 1000000 rows in 4.97279312s (201094 rows/s)
db size after checkpoint: 259.7 MB (260 bytes/row)
recent limit 100: 100 rows in 266.411µs
recent service+level: 100 rows in 395.444µs
stats total: 1 rows in 3.957147ms
stats 24h: 1 rows in 8.371333ms
stats errors: 1 rows in 3.098861ms
services distinct: 10 rows in 48.181µs
metric error_count 5m: 1 rows in 184.326µs
metric error_rate 5m: 1 rows in 68.96µs
baseline error_count 60m (avg, avg of squares, buckets): 1 rows in 2.199709ms first=Some("Real(56.0),Real(3244.5),Integer(12)")
fts 'refused retries': 50 rows in 88.266994ms
fts prefix 'metadat*' + service: 50 rows in 55.585954ms
window 5 min (causal): 200 rows in 337.886µs
retention: deleted 500000 rows in 10.387386796s
```

First attempt failed with `no such function: sqrt` (bundled SQLite has no math functions), hence stddev in Rust. Vacuum:

```
auto_vacuum=2 page_size=4096 page_count=69041 freelist=36714
(execute_batch("PRAGMA incremental_vacuum")) -> page_count=69040 freelist=37500 size=282.8 MB
(stepping every row of "PRAGMA incremental_vacuum") vacuum stepped in 303.982424ms
after vacuum page_count=31494 freelist=0 size=129.0 MB
```

### A.4 fastembed

`fastembed = "=5.9.0"` (the version in `Cargo.lock`), `AllMiniLML6V2`, release build with `strip = true`:

```
-rwxr-xr-x 26942672 target/release/emb-spike
model load 10.048090311s        (includes first download)
embedded 256 docs, dim=384 in 179.913109ms
l2 norm of first vector = 1.0000
87M  emb-cache
```

### A.5 Dashboard builds and static serving

Copy of `dashboard/` with deps from `pnpm install --frozen-lockfile` (pnpm 10.8.1):

- `STRATUM_DASHBOARD_TARGET=static pnpm build` with section 7.1 config and `not-found.tsx`: exit 0, routes `/`, `/_not-found`, `/anomalies`, `/chat`, `/logs` all `○ (Static)`; `out/` 3.0 MB, no `api/`.
- Same with `pageExtensions: ["tsx"]`: `Failed to compile ... pageExtensions.map is not a function`.
- Same with the original `[...not-found]` route: `Error: Page "/[...not-found]" is missing "generateStaticParams()" so it cannot be used with "output: export" config.`
- Default `pnpm build` (original config, `not-found.tsx`): exit 0, 0 occurrences of "Failed to copy traced"; `ƒ /api/[...path]` present.
- Rejected variant (`route.proxy.ts` + `pageExtensions` incl. `proxy.ts`): builds, proxy works, but warns `Failed to copy traced files for .../api/[...path]/route.js [Error: ENOENT ... route_client-reference-manifest.js]`.
- Standalone server from the rejected variant, no API running: `GET /api/stats -> 502 {"error":"The Stratum API is unreachable"}`, `POST /api/logs -> 404`, `GET /logs -> 200`, `GET /nope -> 404`.

Axum + `tower-http 0.6` (`fs`, `set-header`) serving `out/`:

```
200 cc=[no-cache]  ct=[text/html]  /
307 cc=[no-cache] loc=[/logs/]     /logs
200 cc=[no-cache]  ct=[text/html]  /logs/
200 cc=[no-cache]  ct=[text/html]  /chat/
200 ct=[text/plain]                /api/stats      (test route)
404 cc=[no-cache]  ct=[text/html]  /api/nope       (fixed in the design: /api gets a JSON 404)
404 cc=[no-cache]  ct=[text/html]  /nope
200 cc=[public, max-age=31536000, immutable] ct=[text/javascript] /_next/static/chunks/webpack-...js
```

### A.6 bollard against a fake API and the real daemon

`bollard = "0.22"` (resolved `bollard-stubs 1.57.0-rc.29.10.0`), fake Docker API = axum on `tokio::net::UnixListener` serving `/{v}/containers/json`, `/{v}/containers/{id}/logs` (hand-built 8-byte multiplexed frames) and `/{v}/events`; real daemon calls are read-only (`version`, `list_containers`, `inspect_container`, `logs` with `tail=3`, only timestamps printed):

```
fake list: id=Some("abc123") names=Some(["/web-1"]) labels=Some({"com.docker.compose.service": "web"})
fake list: id=Some("def456") names=Some(["/noisy"]) labels=Some({"stratum.ignore": "true"})
fake stdout frame: "2026-12-16T10:00:00.000000001Z hello from stdout\n"
fake stderr frame: "2026-12-16T10:00:01.000000002Z boom on stderr\n"
fake stdout frame: "2026-12-16T10:00:02.000000003Z partial "
fake stdout frame: "line\n"
fake event: action=Some("start") id=Some("abc123")
real docker: version=Some("29.10.1") api=Some("1.57")
real docker: 2 running containers
real docker: first container tty=Some(false) has_labels=3
real docker: frame 138 bytes, timestamp prefix=2026-12-16T10:50:52.141075439Z
real docker: 3 frames from tail=3
```

`LogsOptions` in bollard-stubs: `pub since: i32`, `pub until: i32`, `pub tail: String` (whole seconds, hence nanosecond dedup on resume). `rusqlite` versions 0.41 to 0.44 declare `rust-version = "1.89.0"`; 0.40 and older declare none (crates.io API). `sqlite-vec` releases: 0.1.9 is the newest non-alpha.

### A.7 Inventory and toolchain checks

```
grep -rn --include=*.rs -E "clickhouse|qdrant|\.query\(|search_points|scroll\(|collection_info|upsert_points|async_nats|nats\.|fastembed|TextEmbedding" crates
cargo tree -i openssl-sys -e normal --workspace   # native-tls via hf-hub (fastembed) and reqwest 0.12 (qdrant-client)
grep -n "pub async fn reserve_many\|pub async fn recv_many" tokio-1.49.0/src/sync/mpsc/bounded.rs
  319: pub async fn recv_many(&mut self, buffer: &mut Vec<T>, limit: usize) -> usize
  1177: pub async fn reserve_many(&self, n: usize) -> Result<PermitIterator<'_, T>, SendError<()>>
```
