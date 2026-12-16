//! Backend-independent tests every `LogStore` and `VectorStore` must pass
//! (feature `conformance`).
//!
//! A backend crate runs them with one line per trait in `tests/conformance.rs`:
//!
//! ```ignore
//! logai_store::log_store_conformance!(|| async { make_fresh_store().await as Arc<dyn LogStore> });
//! logai_store::vector_store_conformance!(|| async { make_fresh_store().await as Arc<dyn VectorStore> });
//! ```
//!
//! Each macro expands into one `#[test]` per case. Every case calls the
//! closure once and must get a brand-new, empty store. The closure may also
//! return `Option<Arc<dyn ...>>`: `None` prints "skipped" and the test passes
//! (used by the Full backends when `STRATUM_TEST_*_URL` is unset).
//!
//! Each case is also a plain `pub async fn` taking the store, so a backend
//! can call a single case from its own test if it needs to.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use uuid::Uuid;

use crate::{
    BucketQuery, BucketStats, EMBEDDING_DIM, LogEntry, LogLevel, LogQuery, LogRow, LogStats,
    LogStore, MAX_QUERY_LIMIT, Metric, Order, StoreError, VectorFilter, VectorPayload, VectorPoint,
    VectorStore, VectorTouch,
};

// ---------------------------------------------------------------------------
// Runner used by the macros
// ---------------------------------------------------------------------------

/// What a conformance factory closure may return: a store, or `None` to skip.
pub trait TestStore<S: ?Sized> {
    /// The store to test, or `None` to skip the case.
    fn into_test_store(self) -> Option<Arc<S>>;
}

impl<S: ?Sized> TestStore<S> for Arc<S> {
    fn into_test_store(self) -> Option<Arc<S>> {
        Some(self)
    }
}

impl<S: ?Sized> TestStore<S> for Option<Arc<S>> {
    fn into_test_store(self) -> Option<Arc<S>> {
        self
    }
}

/// Runs one case on a fresh multi-thread tokio runtime. Used by the macros;
/// the backend crate does not need tokio's test macros.
pub fn run_case<S, F, Fut, T, C, CFut>(name: &str, factory: F, case: C)
where
    S: ?Sized,
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
    T: TestStore<S>,
    C: FnOnce(Arc<S>) -> CFut,
    CFut: Future<Output = ()>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    runtime.block_on(async {
        match factory().await.into_test_store() {
            Some(store) => case(store).await,
            None => eprintln!("{name}: skipped (no test backend configured)"),
        }
    });
}

/// Expands into one `#[test]` per `LogStore` case (L01 to L15).
///
/// The argument is a closure returning a future of `Arc<dyn LogStore>` or
/// `Option<Arc<dyn LogStore>>` (None skips). It is called once per case.
#[macro_export]
macro_rules! log_store_conformance {
    ($factory:expr $(,)?) => {
        $crate::__conformance_cases! {
            $factory;
            l01_empty_store,
            l02_round_trip_newest_first_and_limit,
            l03_oldest_first,
            l04_filters,
            l05_text_search,
            l06_services,
            l07_stats,
            l08_metric_value,
            l09_bucket_stats,
            l10_delete_older_than,
            l11_large_batch_and_limit_clamp,
            l12_large_message_and_unicode,
            l13_concurrent_writers_and_readers,
            l14_ensure_ready_twice,
            l15_nanosecond_bounds,
        }
    };
}

/// Expands into one `#[test]` per `VectorStore` case (V01 to V11).
///
/// The argument is a closure returning a future of `Arc<dyn VectorStore>` or
/// `Option<Arc<dyn VectorStore>>` (None skips). It is called once per case.
#[macro_export]
macro_rules! vector_store_conformance {
    ($factory:expr $(,)?) => {
        $crate::__conformance_cases! {
            $factory;
            v01_empty_store,
            v02_upsert_and_search,
            v03_filters_before_top_k,
            v04_upsert_replaces,
            v05_existing_ids,
            v06_touch,
            v07_delete_older_than,
            v08_wrong_dimension,
            v09_cosine_score,
            v10_ensure_ready_twice,
            v11_sub_second_bounds,
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __conformance_cases {
    ($factory:expr; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                $crate::conformance::run_case(
                    stringify!($case),
                    $factory,
                    $crate::conformance::$case,
                );
            }
        )*
    };
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Fixed start time, aligned to 5 and 10 minutes: 2026-06-01 12:00:00 UTC.
fn base() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
}

fn ms(n: i64) -> chrono::Duration {
    chrono::Duration::milliseconds(n)
}

fn secs(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

fn mins(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

fn trunc_ms(ts: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ts.timestamp_millis()).unwrap()
}

fn entry(ts: DateTime<Utc>, level: LogLevel, service: &str, message: &str) -> LogEntry {
    LogEntry {
        id: Uuid::new_v4(),
        timestamp: ts,
        level,
        service: service.to_string(),
        message: message.to_string(),
        raw: message.to_string(),
        trace_id: None,
        span_id: None,
        error_category: None,
        fields: Default::default(),
        ingested_at: ts,
    }
}

fn expected_row(e: &LogEntry) -> LogRow {
    LogRow {
        id: e.id,
        timestamp: trunc_ms(e.timestamp),
        level: e.level,
        service: e.service.clone(),
        message: e.message.clone(),
    }
}

fn q(limit: u32) -> LogQuery {
    LogQuery {
        limit,
        ..Default::default()
    }
}

fn approx(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{what}: expected {expected}, got {actual}"
    );
}

fn assert_bucket_stats(actual: BucketStats, avg: f64, stddev: f64, buckets: u64, what: &str) {
    approx(actual.avg, avg, &format!("{what} avg"));
    approx(actual.stddev_pop, stddev, &format!("{what} stddev_pop"));
    assert_eq!(actual.buckets, buckets, "{what} buckets");
}

async fn ready_logs(store: &Arc<dyn LogStore>) {
    store.ensure_ready().await.expect("ensure_ready");
}

async fn insert(store: &Arc<dyn LogStore>, entries: &[LogEntry]) {
    store.insert_batch(entries).await.expect("insert_batch");
}

async fn run(store: &Arc<dyn LogStore>, query: LogQuery) -> Vec<LogRow> {
    store.query(&query).await.expect("query")
}

fn counts(stats: &LogStats) -> (u64, u64, u64, u64) {
    (
        stats.total_logs,
        stats.logs_24h,
        stats.error_count,
        stats.services_count,
    )
}

/// Small deterministic generator (splitmix64), so tests need no rand crate.
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

/// A unit vector that depends only on `seed`.
fn seeded_vector(seed: u64) -> Vec<f32> {
    let mut state = seed;
    normalize(
        (0..EMBEDDING_DIM)
            .map(|_| (splitmix(&mut state) >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0)
            .collect(),
    )
}

/// `base` plus a little noise, normalized: cosine to `base` stays near 1.
fn near(base: &[f32], seed: u64) -> Vec<f32> {
    let noise = seeded_vector(seed);
    normalize(base.iter().zip(&noise).map(|(b, n)| b + 0.05 * n).collect())
}

fn negate(v: &[f32]) -> Vec<f32> {
    v.iter().map(|x| -x).collect()
}

fn basis(i: usize) -> Vec<f32> {
    let mut v = vec![0.0; EMBEDDING_DIM];
    v[i] = 1.0;
    v
}

fn payload(service: &str, level: LogLevel, ts: DateTime<Utc>, message: &str) -> VectorPayload {
    VectorPayload {
        log_id: Uuid::new_v4(),
        service: service.to_string(),
        level,
        message: message.to_string(),
        timestamp: ts,
        occurrences: 1,
    }
}

fn point(id: u64, vector: Vec<f32>, payload: VectorPayload) -> VectorPoint {
    VectorPoint {
        id,
        vector,
        payload,
    }
}

async fn ready_vectors(store: &Arc<dyn VectorStore>) {
    store.ensure_ready().await.expect("ensure_ready");
}

async fn upsert(store: &Arc<dyn VectorStore>, points: Vec<VectorPoint>) {
    store.upsert(points).await.expect("upsert");
}

/// Payload of point `id`, found by searching with its own vector.
async fn payload_of(store: &Arc<dyn VectorStore>, vector: &[f32], id: u64) -> VectorPayload {
    let hits = store
        .search(vector, &VectorFilter::default(), 10)
        .await
        .expect("search");
    hits.into_iter()
        .find(|h| h.id == id)
        .unwrap_or_else(|| panic!("point {id} not found"))
        .payload
}

/// An id above i64::MAX: backends that store ids as i64 must keep all 64 bits.
const HIGH_ID: u64 = u64::MAX - 6;

// ---------------------------------------------------------------------------
// LogStore cases
// ---------------------------------------------------------------------------

/// L01: an empty store returns nothing and zeros everywhere.
pub async fn l01_empty_store(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    assert!(run(&store, q(100)).await.is_empty(), "query on empty store");
    let stats = store.stats(base()).await.expect("stats");
    assert_eq!(counts(&stats), (0, 0, 0, 0), "stats on empty store");
    assert!(store.services().await.expect("services").is_empty());
    for metric in [Metric::ErrorCount, Metric::ErrorRate, Metric::LogVolume] {
        let v = store
            .metric_value("api", metric, base() - mins(60))
            .await
            .expect("metric_value");
        assert_eq!(v, 0.0, "{metric:?} on empty store");
        let b = store
            .bucket_stats(&BucketQuery {
                service: "api".into(),
                metric,
                since: base() - mins(60),
                bucket_secs: 300,
                skip_zero_buckets: false,
            })
            .await
            .expect("bucket_stats");
        assert_eq!(
            b,
            BucketStats::default(),
            "{metric:?} buckets on empty store"
        );
    }
}

/// L02: round trip of every field, newest first, `limit` honoured, 0 is empty.
pub async fn l02_round_trip_newest_first_and_limit(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    store.insert_batch(&[]).await.expect("empty insert_batch");

    let levels = [
        LogLevel::Trace,
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warn,
        LogLevel::Error,
        LogLevel::Fatal,
    ];
    let mut entries: Vec<LogEntry> = (0..10)
        .map(|i| {
            entry(
                base() + secs(i),
                levels[i as usize % levels.len()],
                if i % 2 == 0 { "api" } else { "db" },
                &format!("message number {i}"),
            )
        })
        .collect();
    // Sub-millisecond part must be cut, not rounded.
    entries[3].timestamp = base() + secs(3) + chrono::Duration::nanoseconds(123_987_654);
    // Insert in a mixed order: order inside a batch does not matter.
    let mut shuffled = entries.clone();
    shuffled.swap(0, 7);
    shuffled.swap(2, 9);
    insert(&store, &shuffled).await;

    let mut expected: Vec<LogRow> = entries.iter().map(expected_row).collect();
    expected.reverse();
    assert_eq!(expected[6].timestamp, base() + secs(3) + ms(123));

    let rows = run(&store, q(100)).await;
    assert_eq!(rows, expected, "all rows, newest first");

    let rows = run(&store, q(3)).await;
    assert_eq!(rows, expected[..3].to_vec(), "limit 3");

    assert!(run(&store, q(0)).await.is_empty(), "limit 0 gives empty");
}

/// L03: `Order::OldestFirst`.
pub async fn l03_oldest_first(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let entries: Vec<LogEntry> = (0..8)
        .rev()
        .map(|i| {
            entry(
                base() + ms(i * 250),
                LogLevel::Info,
                "api",
                &format!("m{i}"),
            )
        })
        .collect();
    insert(&store, &entries).await;

    let mut expected: Vec<LogRow> = entries.iter().map(expected_row).collect();
    expected.sort_by_key(|r| r.timestamp);

    let all = run(
        &store,
        LogQuery {
            limit: 100,
            order: Order::OldestFirst,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(all, expected, "oldest first");

    let first = run(
        &store,
        LogQuery {
            limit: 3,
            order: Order::OldestFirst,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(first, expected[..3].to_vec(), "oldest 3");
}

/// L04: service, level, inclusive `since` and `until`, and all combined.
pub async fn l04_filters(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    // 12 rows, one second apart, services api/db/web, levels Info/Error/Warn.
    let services = ["api", "db", "web"];
    let levels = [
        LogLevel::Info,
        LogLevel::Error,
        LogLevel::Warn,
        LogLevel::Error,
    ];
    let entries: Vec<LogEntry> = (0..12)
        .map(|i| {
            entry(
                base() + secs(i) + ms(7),
                levels[i as usize % 4],
                services[i as usize % 3],
                &format!("row {i}"),
            )
        })
        .collect();
    insert(&store, &entries).await;
    let ts = |i: usize| trunc_ms(entries[i].timestamp);

    let ids = |rows: Vec<LogRow>| -> Vec<Uuid> { rows.into_iter().map(|r| r.id).collect() };
    let expect = |pred: &dyn Fn(usize) -> bool| -> Vec<Uuid> {
        (0..12)
            .rev()
            .filter(|i| pred(*i))
            .map(|i| entries[i].id)
            .collect()
    };

    let rows = run(
        &store,
        LogQuery {
            service: Some("db".into()),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(ids(rows), expect(&|i| i % 3 == 1), "service filter");

    let rows = run(
        &store,
        LogQuery {
            level: Some(LogLevel::Error),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(ids(rows), expect(&|i| i % 2 == 1), "level filter is exact");

    let rows = run(
        &store,
        LogQuery {
            since: Some(ts(4)),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        ids(rows),
        expect(&|i| i >= 4),
        "since is inclusive to the ms"
    );

    let rows = run(
        &store,
        LogQuery {
            until: Some(ts(6)),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        ids(rows),
        expect(&|i| i <= 6),
        "until is inclusive to the ms"
    );

    let rows = run(
        &store,
        LogQuery {
            since: Some(ts(4) + ms(1)),
            until: Some(ts(6) - ms(1)),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(ids(rows), expect(&|i| i == 5), "1 ms inside both bounds");

    let rows = run(
        &store,
        LogQuery {
            service: Some("db".into()),
            level: Some(LogLevel::Error),
            since: Some(ts(1)),
            until: Some(ts(10)),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    // db rows: 1, 4, 7, 10; Error rows are odd: 1, 7.
    assert_eq!(
        ids(rows),
        expect(&|i| i == 1 || i == 7),
        "all filters combined"
    );

    let rows = run(
        &store,
        LogQuery {
            service: Some("nope".into()),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert!(rows.is_empty(), "unknown service");
}

/// L05: keyword search: case-insensitive whole word and prefix, ANDed words,
/// no match, and hostile input that must neither error nor match everything.
pub async fn l05_text_search(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let messages = [
        ("api", "Connection refused by upstream server"),
        ("db", "connection timeout after retry"),
        ("api", "User login succeeded"),
        ("web", "Disk usage high on volume data"),
        ("db", "Payment declined for order"),
    ];
    let entries: Vec<LogEntry> = messages
        .iter()
        .enumerate()
        .map(|(i, (svc, msg))| entry(base() + secs(i as i64), LogLevel::Info, svc, msg))
        .collect();
    insert(&store, &entries).await;
    let total = entries.len();

    let search = |text: &str, service: Option<&str>| LogQuery {
        text: Some(text.to_string()),
        service: service.map(str::to_string),
        limit: 100,
        ..Default::default()
    };
    let ids = |rows: Vec<LogRow>| -> HashSet<Uuid> { rows.into_iter().map(|r| r.id).collect() };
    let of = |idx: &[usize]| -> HashSet<Uuid> { idx.iter().map(|i| entries[*i].id).collect() };

    for (text, expected) in [
        ("connection", vec![0, 1]),
        ("CONNECTION", vec![0, 1]),
        ("connect", vec![0, 1]),
        ("Conn", vec![0, 1]),
        ("connection refused", vec![0]),
        ("refused connection", vec![0]),
        ("upstream", vec![0]),
        ("data", vec![3]),
        ("  timeout   retry  ", vec![1]),
        ("zebra", vec![]),
        ("connection zebra", vec![]),
    ] {
        let rows = run(&store, search(text, None)).await;
        assert_eq!(ids(rows), of(&expected), "text {text:?}");
    }

    let rows = run(&store, search("connection", Some("db"))).await;
    assert_eq!(ids(rows), of(&[1]), "text plus service filter");

    let rows = run(&store, search("   ", None)).await;
    assert_eq!(rows.len(), total, "whitespace only means no text filter");

    for hostile in [
        "\"",
        "*",
        "-",
        ":",
        "NEAR",
        "' OR 1=1 --",
        "\\",
        "\\\\",
        "a\"b",
        "\"connection",
        "connection*",
        "NOT",
        "AND",
        "OR",
        "(",
        ")",
        "^",
        "+",
        "{}",
        "%",
        "_",
        "connection \"",
        "NEAR(connection refused)",
        "message:connection",
    ] {
        let rows = store
            .query(&search(hostile, None))
            .await
            .unwrap_or_else(|e| panic!("text {hostile:?} must not error, got {e}"));
        assert!(
            rows.len() < total,
            "text {hostile:?} must not match everything ({} rows)",
            rows.len()
        );
        let has_empty_word = hostile
            .split_whitespace()
            .any(|w| !w.chars().any(char::is_alphanumeric));
        if has_empty_word {
            assert!(
                rows.is_empty(),
                "text {hostile:?} has a word without letters or digits, so it matches nothing"
            );
        }
    }
}

/// L06: services are distinct and sorted; fully deleted services disappear.
pub async fn l06_services(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    insert(
        &store,
        &[
            entry(base(), LogLevel::Info, "web", "old web row"),
            entry(base() + secs(1), LogLevel::Info, "api", "a"),
            entry(base() + mins(10), LogLevel::Info, "db", "b"),
            entry(base() + mins(11), LogLevel::Info, "api", "c"),
            entry(base() + mins(12), LogLevel::Info, "api", "d"),
        ],
    )
    .await;
    assert_eq!(
        store.services().await.expect("services"),
        vec!["api", "db", "web"]
    );

    let deleted = store
        .delete_older_than(base() + mins(5))
        .await
        .expect("delete_older_than");
    assert_eq!(deleted, 2);
    assert_eq!(store.services().await.expect("services"), vec!["api", "db"]);
}

/// L07: totals, strict 24 h boundary, Error only, services count.
pub async fn l07_stats(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let now = base() + chrono::Duration::hours(48);
    let day = chrono::Duration::hours(24);
    insert(
        &store,
        &[
            entry(now - day, LogLevel::Error, "api", "exactly 24 h ago"),
            entry(now - day + ms(1), LogLevel::Fatal, "api", "just inside"),
            entry(now - mins(60), LogLevel::Error, "db", "an hour ago"),
            entry(
                now - chrono::Duration::hours(30),
                LogLevel::Info,
                "web",
                "old",
            ),
            entry(now - secs(1), LogLevel::Warn, "db", "a second ago"),
        ],
    )
    .await;
    let stats = store.stats(now).await.expect("stats");
    assert_eq!(stats.total_logs, 5, "total_logs");
    assert_eq!(stats.logs_24h, 3, "logs_24h is strict: > now - 24 h");
    assert_eq!(
        stats.error_count, 2,
        "error_count counts Error only, not Fatal"
    );
    assert_eq!(stats.services_count, 3, "services_count");
}

/// L08: the three metrics, strict `since`, empty services, no leaking.
pub async fn l08_metric_value(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let since = base() - mins(5);
    insert(
        &store,
        &[
            entry(since, LogLevel::Error, "api", "exactly at since: excluded"),
            entry(since - secs(30), LogLevel::Error, "api", "before since"),
            entry(since + ms(1), LogLevel::Error, "api", "e1"),
            entry(since + secs(1), LogLevel::Info, "api", "i1"),
            entry(since + secs(2), LogLevel::Error, "api", "e2"),
            entry(since + secs(3), LogLevel::Warn, "api", "w1"),
            entry(since + secs(4), LogLevel::Fatal, "api", "f1"),
            entry(since + secs(5), LogLevel::Error, "db", "other service"),
            entry(since + secs(6), LogLevel::Error, "db", "other service"),
        ],
    )
    .await;
    let metric = |service: &'static str, metric: Metric| {
        let store = store.clone();
        async move {
            store
                .metric_value(service, metric, since)
                .await
                .expect("metric_value")
        }
    };
    approx(
        metric("api", Metric::ErrorCount).await,
        2.0,
        "api error_count",
    );
    approx(
        metric("api", Metric::LogVolume).await,
        5.0,
        "api log_volume",
    );
    approx(
        metric("api", Metric::ErrorRate).await,
        40.0,
        "api error_rate",
    );
    approx(
        metric("db", Metric::ErrorCount).await,
        2.0,
        "db error_count",
    );
    approx(
        metric("db", Metric::ErrorRate).await,
        100.0,
        "db error_rate",
    );
    approx(
        metric("ghost", Metric::ErrorRate).await,
        0.0,
        "error_rate without rows",
    );
    approx(
        metric("ghost", Metric::ErrorCount).await,
        0.0,
        "ghost error_count",
    );
    approx(
        metric("ghost", Metric::LogVolume).await,
        0.0,
        "ghost log_volume",
    );
}

/// L09: bucket mean and population stddev against hand-computed values.
pub async fn l09_bucket_stats(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let since = base() - ms(1);
    let e = |offset: chrono::Duration, level: LogLevel| entry(base() + offset, level, "api", "x");
    insert(
        &store,
        &[
            // Exactly at `since`: excluded. If it counted, it would add a
            // bucket [base - 5 min, base) with one error.
            entry(since, LogLevel::Error, "api", "at since"),
            // Bucket [base, base + 5 min): 2 errors, 3 rows. The last error is
            // at 04:59.999, the last millisecond of the bucket.
            e(secs(10), LogLevel::Error),
            e(secs(20), LogLevel::Info),
            e(mins(5) - ms(1), LogLevel::Error),
            // Bucket [base + 5 min, base + 10 min): 0 errors, 2 rows. The first
            // row is at 05:00.000, the first millisecond of the bucket.
            e(mins(5), LogLevel::Info),
            e(mins(7), LogLevel::Warn),
            // Bucket [base + 10 min, base + 15 min): no rows, so no bucket.
            // Bucket [base + 15 min, base + 20 min): 4 errors, 4 rows.
            e(mins(15), LogLevel::Error),
            e(mins(16), LogLevel::Error),
            e(mins(17), LogLevel::Error),
            e(mins(19) + secs(59), LogLevel::Error),
            // Another service in the same buckets must not leak in.
            entry(base() + mins(6), LogLevel::Error, "db", "x"),
            entry(base() + mins(11), LogLevel::Error, "db", "x"),
        ],
    )
    .await;
    let stats = |metric: Metric, bucket_secs: u32, skip_zero_buckets: bool| {
        let store = store.clone();
        async move {
            store
                .bucket_stats(&BucketQuery {
                    service: "api".into(),
                    metric,
                    since,
                    bucket_secs,
                    skip_zero_buckets,
                })
                .await
                .expect("bucket_stats")
        }
    };
    // Error counts 2, 0, 4.
    assert_bucket_stats(
        stats(Metric::ErrorCount, 300, false).await,
        2.0,
        (8.0f64 / 3.0).sqrt(),
        3,
        "error_count",
    );
    approx((8.0f64 / 3.0).sqrt(), 1.632993, "hand-computed stddev");
    // Without the zero bucket: 2, 4.
    assert_bucket_stats(
        stats(Metric::ErrorCount, 300, true).await,
        3.0,
        1.0,
        2,
        "error_count skip zero",
    );
    // Volumes 3, 2, 4.
    assert_bucket_stats(
        stats(Metric::LogVolume, 300, false).await,
        3.0,
        (2.0f64 / 3.0).sqrt(),
        3,
        "log_volume",
    );
    // Rates 66.67, 0, 100.
    let rates = [200.0 / 3.0, 0.0, 100.0];
    let avg = rates.iter().sum::<f64>() / 3.0;
    let var = rates.iter().map(|r| (r - avg) * (r - avg)).sum::<f64>() / 3.0;
    assert_bucket_stats(
        stats(Metric::ErrorRate, 300, false).await,
        avg,
        var.sqrt(),
        3,
        "error_rate",
    );
    // 10-minute buckets: [base, +10 min) has 2 errors, [+10, +20 min) has 4.
    assert_bucket_stats(
        stats(Metric::ErrorCount, 600, false).await,
        3.0,
        1.0,
        2,
        "error_count 10-minute buckets",
    );
    // Moving `since` past the first bucket leaves 0 and 4.
    let later = store
        .bucket_stats(&BucketQuery {
            service: "api".into(),
            metric: Metric::ErrorCount,
            since: base() + mins(5) - ms(1),
            bucket_secs: 300,
            skip_zero_buckets: false,
        })
        .await
        .expect("bucket_stats");
    assert_bucket_stats(later, 2.0, 2.0, 2, "error_count later since");

    let err = store
        .bucket_stats(&BucketQuery {
            service: "api".into(),
            metric: Metric::ErrorCount,
            since,
            bucket_secs: 0,
            skip_zero_buckets: false,
        })
        .await
        .expect_err("bucket_secs 0 must fail");
    assert!(
        matches!(err, StoreError::InvalidInput(_)),
        "bucket_secs 0: expected InvalidInput, got {err:?}"
    );
}

/// L10: deletes return the count and the rows vanish everywhere.
pub async fn l10_delete_older_than(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let entries: Vec<LogEntry> = (0..10)
        .map(|i| {
            let word = if i < 5 { "ancient" } else { "recent" };
            let svc = if i < 5 { "old-service" } else { "api" };
            entry(
                base() + mins(i),
                LogLevel::Error,
                svc,
                &format!("{word} entry {i}"),
            )
        })
        .collect();
    insert(&store, &entries).await;

    let deleted = store
        .delete_older_than(base() + mins(5))
        .await
        .expect("delete_older_than");
    assert_eq!(deleted, 5, "rows strictly older than the cutoff");

    let rows = run(&store, q(100)).await;
    let expected: Vec<Uuid> = entries[5..].iter().rev().map(|e| e.id).collect();
    assert_eq!(
        rows.into_iter().map(|r| r.id).collect::<Vec<_>>(),
        expected,
        "a row exactly at the cutoff stays"
    );
    let stats = store.stats(base() + mins(30)).await.expect("stats");
    assert_eq!(counts(&stats), (5, 5, 5, 1), "stats after delete");
    assert_eq!(store.services().await.expect("services"), vec!["api"]);
    let rows = run(
        &store,
        LogQuery {
            text: Some("ancient".into()),
            limit: 100,
            ..Default::default()
        },
    )
    .await;
    assert!(rows.is_empty(), "deleted rows leave text search");

    let again = store
        .delete_older_than(base() + mins(5))
        .await
        .expect("delete_older_than");
    assert_eq!(again, 0, "nothing left to delete");
}

/// L11: 5,000 rows in one batch; limits above 1000 are clamped.
pub async fn l11_large_batch_and_limit_clamp(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let entries: Vec<LogEntry> = (0..5000)
        .map(|i| {
            entry(
                base() + ms(i),
                LogLevel::Info,
                "bulk",
                &format!("bulk row {i}"),
            )
        })
        .collect();
    insert(&store, &entries).await;
    let stats = store.stats(base()).await.expect("stats");
    assert_eq!(stats.total_logs, 5000);
    let rows = run(&store, q(5000)).await;
    assert_eq!(
        rows.len(),
        MAX_QUERY_LIMIT as usize,
        "limit clamped to 1000"
    );
    assert_eq!(rows[0].id, entries[4999].id, "newest first");
    let rows = run(&store, q(u32::MAX)).await;
    assert_eq!(rows.len(), MAX_QUERY_LIMIT as usize, "u32::MAX clamped");
}

/// L12: a 16 KiB message and non-ASCII service names round trip.
pub async fn l12_large_message_and_unicode(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let mut big = String::new();
    while big.len() < 16 * 1024 {
        big.push_str("päyload ✓ 日本語 ");
    }
    let entries = vec![
        entry(base(), LogLevel::Error, "服务-α", &big),
        entry(base() + secs(1), LogLevel::Info, "сервис", "привет мир"),
        entry(base() + secs(2), LogLevel::Warn, "café ☕", "naïve façade"),
        entry(
            base() + secs(3),
            LogLevel::Info,
            "api",
            "emoji 🚀 and tab\tinside",
        ),
    ];
    insert(&store, &entries).await;

    let mut expected: Vec<LogRow> = entries.iter().map(expected_row).collect();
    expected.reverse();
    assert_eq!(run(&store, q(10)).await, expected, "round trip");

    let mut names: Vec<String> = entries.iter().map(|e| e.service.clone()).collect();
    names.sort();
    assert_eq!(store.services().await.expect("services"), names);

    let rows = run(
        &store,
        LogQuery {
            service: Some("сервис".into()),
            limit: 10,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(rows.len(), 1, "filter on a non-ASCII service");
}

/// L13: four writers and four readers for 2 seconds; no errors, exact count.
pub async fn l13_concurrent_writers_and_readers(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let stop_at = Instant::now() + Duration::from_secs(2);
    let written = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();

    for w in 0..4i64 {
        let store = store.clone();
        let written = written.clone();
        tasks.push(tokio::spawn(async move {
            let mut batch_no = 0i64;
            // The batch cap keeps very fast stores from filling memory.
            while Instant::now() < stop_at && batch_no < 1000 {
                let batch: Vec<LogEntry> = (0..20)
                    .map(|i| {
                        let n = batch_no * 20 + i;
                        entry(
                            base() + ms(w * 10_000_000 + n),
                            if n % 5 == 0 {
                                LogLevel::Error
                            } else {
                                LogLevel::Info
                            },
                            &format!("writer-{w}"),
                            &format!("writer {w} row {n}"),
                        )
                    })
                    .collect();
                store
                    .insert_batch(&batch)
                    .await
                    .unwrap_or_else(|e| panic!("writer {w}: insert_batch failed: {e}"));
                written.fetch_add(batch.len() as u64, Ordering::SeqCst);
                batch_no += 1;
                tokio::task::yield_now().await;
            }
        }));
    }
    for r in 0..4 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let mut n = 0u32;
            while Instant::now() < stop_at {
                let query = LogQuery {
                    service: (r % 2 == 0).then(|| format!("writer-{r}")),
                    text: (r == 3).then(|| "row".to_string()),
                    limit: 50,
                    ..Default::default()
                };
                store
                    .query(&query)
                    .await
                    .unwrap_or_else(|e| panic!("reader {r}: query failed: {e}"));
                store
                    .stats(base())
                    .await
                    .unwrap_or_else(|e| panic!("reader {r}: stats failed: {e}"));
                n += 1;
                if n.is_multiple_of(10) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else {
                    tokio::task::yield_now().await;
                }
            }
        }));
    }
    for t in tasks {
        t.await.expect("task panicked");
    }

    let expected = written.load(Ordering::SeqCst);
    assert!(expected > 0, "writers wrote nothing");
    let stats = store.stats(base()).await.expect("stats");
    assert_eq!(stats.total_logs, expected, "final count is exact");
    assert_eq!(stats.services_count, 4);
}

/// L14: `ensure_ready` twice is fine and the store still works.
pub async fn l14_ensure_ready_twice(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    ready_logs(&store).await;
    insert(
        &store,
        &[entry(base(), LogLevel::Info, "api", "after ready")],
    )
    .await;
    ready_logs(&store).await;
    assert_eq!(
        run(&store, q(10)).await.len(),
        1,
        "data survives ensure_ready"
    );
}

/// L15: bounds and cutoffs with a sub-millisecond part are truncated to
/// whole milliseconds before comparing.
pub async fn l15_nanosecond_bounds(store: Arc<dyn LogStore>) {
    ready_logs(&store).await;
    let t = base() + ms(1000);
    let ns = chrono::Duration::nanoseconds;
    let before = entry(t - ms(1), LogLevel::Info, "api", "before");
    let at = entry(t, LogLevel::Error, "api", "at");
    let after = entry(t + ms(1), LogLevel::Info, "api", "after");
    insert(&store, &[before.clone(), at.clone(), after.clone()]).await;
    let ids = |rows: Vec<LogRow>| -> Vec<Uuid> { rows.into_iter().map(|r| r.id).collect() };

    let rows = run(
        &store,
        LogQuery {
            since: Some(t + ns(500)),
            limit: 10,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        ids(rows),
        vec![after.id, at.id],
        "since t + 500 ns is truncated to t, so the row at t is included"
    );

    let rows = run(
        &store,
        LogQuery {
            until: Some(t + ns(999_999)),
            limit: 10,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(ids(rows), vec![at.id, before.id], "until t + 999999 ns");

    let deleted = store
        .delete_older_than(t + ns(500))
        .await
        .expect("delete_older_than");
    assert_eq!(
        deleted, 1,
        "cutoff t + 500 ns is truncated to t, so the row at t stays"
    );
    assert_eq!(store.stats(t).await.expect("stats").total_logs, 2);
}

// ---------------------------------------------------------------------------
// VectorStore cases
// ---------------------------------------------------------------------------

/// V01: an empty store finds nothing and counts 0.
pub async fn v01_empty_store(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let hits = store
        .search(&seeded_vector(1), &VectorFilter::default(), 10)
        .await
        .expect("search");
    assert!(hits.is_empty(), "search on empty store");
    assert_eq!(store.count().await.expect("count"), 0);
    assert!(
        store
            .existing_ids(&[1, 2, HIGH_ID])
            .await
            .expect("existing_ids")
            .is_empty()
    );
}

/// V02: the identical vector comes first, hits are sorted, payload round trips.
pub async fn v02_upsert_and_search(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    store.upsert(Vec::new()).await.expect("empty upsert");

    let ids: Vec<u64> = (1..20).chain([HIGH_ID]).collect();
    let mut points: Vec<VectorPoint> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mut p = payload(
                if i % 2 == 0 { "api" } else { "db" },
                if i % 3 == 0 {
                    LogLevel::Error
                } else {
                    LogLevel::Warn
                },
                base() + secs(i as i64),
                &format!("vector message {i} ✓"),
            );
            p.occurrences = 1 + i as u64;
            point(*id, seeded_vector(1000 + i as u64), p)
        })
        .collect();
    // Sub-millisecond part of the payload timestamp must be cut.
    points[4].payload.timestamp = base() + secs(4) + chrono::Duration::nanoseconds(5_999_999);
    upsert(&store, points.clone()).await;
    assert_eq!(store.count().await.expect("count"), points.len() as u64);

    for target in [&points[4], points.last().unwrap()] {
        let hits = store
            .search(&target.vector, &VectorFilter::default(), 10)
            .await
            .expect("search");
        assert_eq!(hits.len(), 10, "limit honoured");
        assert_eq!(hits[0].id, target.id, "identical vector first");
        assert!(hits[0].score >= 0.999, "score {}", hits[0].score);
        let mut expected = target.payload.clone();
        expected.timestamp = trunc_ms(expected.timestamp);
        assert_eq!(hits[0].payload, expected, "payload round trip");
        assert!(
            hits.windows(2).all(|w| w[0].score >= w[1].score),
            "hits sorted by score"
        );
    }

    let hits = store
        .search(&points[0].vector, &VectorFilter::default(), 3)
        .await
        .expect("search");
    assert_eq!(hits.len(), 3, "limit 3");

    let hits = store
        .search(&points[0].vector, &VectorFilter::default(), 0)
        .await
        .expect("search");
    assert!(hits.is_empty(), "limit 0 gives empty");
}

/// V03: payload filters apply before the top-k cut.
pub async fn v03_filters_before_top_k(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let query = seeded_vector(7);
    let far = negate(&query);
    let mut points = Vec::new();
    for i in 0..50u64 {
        points.push(point(
            i + 1,
            near(&query, 100 + i),
            payload("svc-a", LogLevel::Error, base() + secs(i as i64), "near a"),
        ));
    }
    for i in 0..10u64 {
        let level = if i % 2 == 0 {
            LogLevel::Error
        } else {
            LogLevel::Warn
        };
        points.push(point(
            1000 + i,
            near(&far, 200 + i),
            payload("svc-b", level, base() + mins(10) + secs(i as i64), "far b"),
        ));
    }
    upsert(&store, points).await;

    let search = |filter: VectorFilter, limit: usize| {
        let store = store.clone();
        let query = query.clone();
        async move { store.search(&query, &filter, limit).await.expect("search") }
    };
    let ids = |hits: &[crate::VectorHit]| -> HashSet<u64> { hits.iter().map(|h| h.id).collect() };

    let hits = search(
        VectorFilter {
            service: Some("svc-b".into()),
            ..Default::default()
        },
        5,
    )
    .await;
    assert_eq!(hits.len(), 5, "a full page of service B");
    assert!(hits.iter().all(|h| h.payload.service == "svc-b"));

    let hits = search(
        VectorFilter {
            service: Some("svc-b".into()),
            level: Some(LogLevel::Error),
            ..Default::default()
        },
        10,
    )
    .await;
    assert_eq!(ids(&hits), HashSet::from([1000, 1002, 1004, 1006, 1008]));

    let hits = search(
        VectorFilter {
            since: Some(base() + mins(10) + secs(2)),
            until: Some(base() + mins(10) + secs(6)),
            ..Default::default()
        },
        10,
    )
    .await;
    assert_eq!(
        ids(&hits),
        HashSet::from([1002, 1003, 1004, 1005, 1006]),
        "since and until are inclusive"
    );

    let hits = search(
        VectorFilter {
            service: Some("svc-a".into()),
            until: Some(base() + secs(9)),
            ..Default::default()
        },
        100,
    )
    .await;
    assert_eq!(ids(&hits), (1..=10).collect(), "service A until 9 s");

    let hits = search(
        VectorFilter {
            service: Some("none".into()),
            ..Default::default()
        },
        10,
    )
    .await;
    assert!(hits.is_empty(), "unknown service");
}

/// V04: upsert with an existing id replaces vector and payload.
pub async fn v04_upsert_replaces(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let v1 = seeded_vector(41);
    let v2 = seeded_vector(42);
    upsert(
        &store,
        vec![
            point(
                HIGH_ID,
                v1.clone(),
                payload("api", LogLevel::Info, base(), "first"),
            ),
            point(
                5,
                seeded_vector(43),
                payload("api", LogLevel::Info, base(), "other"),
            ),
        ],
    )
    .await;
    let mut p2 = payload("db", LogLevel::Error, base() + mins(1), "second");
    p2.occurrences = 9;
    upsert(&store, vec![point(HIGH_ID, v2.clone(), p2.clone())]).await;

    assert_eq!(store.count().await.expect("count"), 2, "count unchanged");
    let hits = store
        .search(&v2, &VectorFilter::default(), 1)
        .await
        .expect("search");
    assert_eq!(hits[0].id, HIGH_ID);
    assert!(hits[0].score >= 0.999, "new vector stored");
    assert_eq!(hits[0].payload, p2, "new payload stored");
    let hits = store
        .search(
            &v1,
            &VectorFilter {
                service: Some("db".into()),
                ..Default::default()
            },
            1,
        )
        .await
        .expect("search");
    assert!(
        hits[0].score < 0.5,
        "old vector is gone ({})",
        hits[0].score
    );
    let hits = store
        .search(
            &v1,
            &VectorFilter {
                service: Some("api".into()),
                level: Some(LogLevel::Info),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("search");
    assert_eq!(
        hits.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![5],
        "old payload is gone from filters"
    );
}

/// V05: `existing_ids` returns exactly the stored subset.
pub async fn v05_existing_ids(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let stored = [1u64, 2, 3, 1 << 63, HIGH_ID];
    upsert(
        &store,
        stored
            .iter()
            .map(|id| {
                point(
                    *id,
                    seeded_vector(*id),
                    payload("api", LogLevel::Info, base(), "m"),
                )
            })
            .collect(),
    )
    .await;
    let found = store
        .existing_ids(&[1, 3, 4, 1 << 63, HIGH_ID, HIGH_ID - 1, 0, 99])
        .await
        .expect("existing_ids");
    assert_eq!(found, HashSet::from([1, 3, 1 << 63, HIGH_ID]));
    assert!(
        store
            .existing_ids(&[])
            .await
            .expect("existing_ids")
            .is_empty()
    );
}

/// V06: `touch` moves timestamp and log_id only forward and always adds
/// occurrences; unknown ids are ignored.
pub async fn v06_touch(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let v = seeded_vector(61);
    let t0 = base();
    let original = payload("api", LogLevel::Error, t0, "first message");
    upsert(&store, vec![point(HIGH_ID, v.clone(), original.clone())]).await;

    let newer_id = Uuid::new_v4();
    store
        .touch(vec![VectorTouch {
            id: HIGH_ID,
            log_id: newer_id,
            timestamp: t0 + secs(30),
            add_occurrences: 2,
        }])
        .await
        .expect("touch newer");
    let p = payload_of(&store, &v, HIGH_ID).await;
    assert_eq!(p.timestamp, t0 + secs(30), "newer timestamp applied");
    assert_eq!(p.log_id, newer_id, "log_id follows the newer timestamp");
    assert_eq!(p.occurrences, 3);
    assert_eq!(p.message, original.message, "message is not changed");
    assert_eq!(p.service, original.service);
    assert_eq!(p.level, original.level);

    store
        .touch(vec![
            VectorTouch {
                id: HIGH_ID,
                log_id: Uuid::new_v4(),
                timestamp: t0 - secs(30),
                add_occurrences: 4,
            },
            VectorTouch {
                id: 999,
                log_id: Uuid::new_v4(),
                timestamp: t0 + mins(60),
                add_occurrences: 1,
            },
        ])
        .await
        .expect("touch older and unknown");
    let p = payload_of(&store, &v, HIGH_ID).await;
    assert_eq!(p.timestamp, t0 + secs(30), "older timestamp ignored");
    assert_eq!(p.log_id, newer_id, "log_id kept with the older timestamp");
    assert_eq!(p.occurrences, 7, "occurrences always add");
    assert_eq!(
        store.count().await.expect("count"),
        1,
        "unknown id not created"
    );

    // Filters see the moved timestamp.
    let hits = store
        .search(
            &v,
            &VectorFilter {
                since: Some(t0 + secs(30)),
                ..Default::default()
            },
            10,
        )
        .await
        .expect("search");
    assert_eq!(hits.len(), 1, "since filter uses the touched timestamp");

    // Two touches of the same id in one call: both counts add, newest time wins.
    let (id_a, id_b) = (Uuid::new_v4(), Uuid::new_v4());
    store
        .touch(vec![
            VectorTouch {
                id: HIGH_ID,
                log_id: id_a,
                timestamp: t0 + secs(50),
                add_occurrences: 1,
            },
            VectorTouch {
                id: HIGH_ID,
                log_id: id_b,
                timestamp: t0 + secs(40),
                add_occurrences: 2,
            },
        ])
        .await
        .expect("touch twice in one call");
    let p = payload_of(&store, &v, HIGH_ID).await;
    assert_eq!(p.occurrences, 10, "both touches in one call add up");
    assert_eq!(p.timestamp, t0 + secs(50), "the newest touch wins");
    assert_eq!(p.log_id, id_a, "log_id of the newest touch");

    store.touch(Vec::new()).await.expect("empty touch");
}

/// V07: delete by payload timestamp, with the number deleted.
pub async fn v07_delete_older_than(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    upsert(
        &store,
        (0..10u64)
            .map(|i| {
                point(
                    i + 1,
                    seeded_vector(700 + i),
                    payload("api", LogLevel::Info, base() + mins(i as i64), "m"),
                )
            })
            .collect(),
    )
    .await;
    let deleted = store
        .delete_older_than(base() + mins(5))
        .await
        .expect("delete_older_than");
    assert_eq!(deleted, 5);
    assert_eq!(store.count().await.expect("count"), 5);
    let hits = store
        .search(&seeded_vector(700), &VectorFilter::default(), 100)
        .await
        .expect("search");
    assert_eq!(hits.len(), 5);
    assert!(
        hits.iter().all(|h| h.payload.timestamp >= base() + mins(5)),
        "a point exactly at the cutoff stays"
    );
    let ids: HashSet<u64> = hits.iter().map(|h| h.id).collect();
    assert_eq!(ids, (6..=10).collect());
}

/// V08: wrong vector length is `InvalidInput` and stores nothing.
pub async fn v08_wrong_dimension(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    for len in [0, 1, EMBEDDING_DIM - 1, EMBEDDING_DIM + 1] {
        let err = store
            .upsert(vec![point(
                1,
                vec![0.5; len],
                payload("api", LogLevel::Info, base(), "m"),
            )])
            .await
            .expect_err("wrong dimension must fail");
        assert!(
            matches!(err, StoreError::InvalidInput(_)),
            "upsert len {len}: expected InvalidInput, got {err:?}"
        );
    }
    let err = store
        .upsert(vec![
            point(
                1,
                seeded_vector(1),
                payload("api", LogLevel::Info, base(), "ok"),
            ),
            point(
                2,
                vec![0.5; 10],
                payload("api", LogLevel::Info, base(), "bad"),
            ),
        ])
        .await
        .expect_err("a batch with one bad point must fail");
    assert!(matches!(err, StoreError::InvalidInput(_)), "got {err:?}");
    assert_eq!(
        store.count().await.expect("count"),
        0,
        "a rejected batch stores nothing"
    );

    for len in [0, 10, EMBEDDING_DIM + 1] {
        let err = store
            .search(&vec![0.5; len], &VectorFilter::default(), 5)
            .await
            .expect_err("wrong dimension must fail");
        assert!(
            matches!(err, StoreError::InvalidInput(_)),
            "search len {len}: expected InvalidInput, got {err:?}"
        );
    }
}

/// V09: score is cosine similarity: same 1, orthogonal 0, opposite -1.
pub async fn v09_cosine_score(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let e0 = basis(0);
    upsert(
        &store,
        vec![
            point(
                1,
                e0.clone(),
                payload("api", LogLevel::Info, base(), "same"),
            ),
            point(
                2,
                basis(1),
                payload("api", LogLevel::Info, base(), "orthogonal"),
            ),
            point(
                3,
                negate(&e0),
                payload("api", LogLevel::Info, base(), "opposite"),
            ),
        ],
    )
    .await;
    let hits = store
        .search(&e0, &VectorFilter::default(), 3)
        .await
        .expect("search");
    let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
    assert_eq!(ids, vec![1, 2, 3], "best first");
    assert!(
        (hits[0].score - 1.0).abs() < 0.01,
        "same: {}",
        hits[0].score
    );
    assert!(hits[1].score.abs() < 0.01, "orthogonal: {}", hits[1].score);
    assert!(
        (hits[2].score + 1.0).abs() < 0.01,
        "opposite: {}",
        hits[2].score
    );
}

/// V10: `ensure_ready` twice is fine and the store still works.
pub async fn v10_ensure_ready_twice(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    ready_vectors(&store).await;
    upsert(
        &store,
        vec![point(
            1,
            seeded_vector(1),
            payload("api", LogLevel::Info, base(), "m"),
        )],
    )
    .await;
    ready_vectors(&store).await;
    assert_eq!(
        store.count().await.expect("count"),
        1,
        "data survives ensure_ready"
    );
}

/// V11: payload time bounds work to the millisecond, not to the second
/// (Full must not filter on whole-second timestamps).
pub async fn v11_sub_second_bounds(store: Arc<dyn VectorStore>) {
    ready_vectors(&store).await;
    let ns = chrono::Duration::nanoseconds;
    upsert(
        &store,
        vec![
            point(
                1,
                seeded_vector(1100),
                payload("api", LogLevel::Info, base() + ms(1500), "at 1.5 s"),
            ),
            point(
                2,
                seeded_vector(1101),
                payload("api", LogLevel::Info, base() + ms(900), "at 0.9 s"),
            ),
        ],
    )
    .await;
    let ids = |since: Option<DateTime<Utc>>, until: Option<DateTime<Utc>>| {
        let store = store.clone();
        async move {
            let filter = VectorFilter {
                since,
                until,
                ..Default::default()
            };
            store
                .search(&seeded_vector(1100), &filter, 10)
                .await
                .expect("search")
                .into_iter()
                .map(|h| h.id)
                .collect::<HashSet<u64>>()
        }
    };

    assert_eq!(
        ids(None, Some(base() + secs(1))).await,
        HashSet::from([2]),
        "until 1 s excludes the point at 1.5 s"
    );
    assert_eq!(
        ids(Some(base() + ms(1200)), None).await,
        HashSet::from([1]),
        "since 1.2 s includes 1.5 s and excludes 0.9 s"
    );
    assert_eq!(
        ids(Some(base() + ms(1500) + ns(300)), None).await,
        HashSet::from([1]),
        "since 1.5 s + 300 ns is truncated to 1.5 s, so it is included"
    );
    assert_eq!(
        ids(Some(base() + ms(900)), Some(base() + ms(1500))).await,
        HashSet::from([1, 2]),
        "both bounds inclusive to the millisecond"
    );

    let deleted = store
        .delete_older_than(base() + ms(1200))
        .await
        .expect("delete_older_than");
    assert_eq!(deleted, 1, "only the point at 0.9 s is older than 1.2 s");
    let deleted = store
        .delete_older_than(base() + ms(1500) + ns(700))
        .await
        .expect("delete_older_than");
    assert_eq!(deleted, 0, "cutoff 1.5 s + 700 ns is truncated to 1.5 s");
    assert_eq!(
        store.count().await.expect("count"),
        1,
        "the 1.5 s point stays"
    );
}
