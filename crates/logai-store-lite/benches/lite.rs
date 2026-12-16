//! Size and speed numbers for lite.md 4.8 and the P2 acceptance list.
//! Not a test: run it by hand and record the output.
//!
//! ```text
//! cargo bench -p logai-store-lite --bench lite
//! STRATUM_BENCH_ROWS=200000 STRATUM_BENCH_VECTORS=50000 cargo bench -p logai-store-lite --bench lite
//! STRATUM_BENCH_DIR=/tmp cargo bench -p logai-store-lite --bench lite   # tmpfs, like the spike
//! ```
//!
//! Logs: the same rows as the lite.md Appendix A.3 spike (its six message
//! templates of about 85 characters, numbers below 100,000, 10 services,
//! times spread evenly over one day from the spike's fixed start), inserted
//! through `LogStore::insert_batch` in batches of 1,000 (one writer). The
//! last steps delete the older half, as the spike did, and vacuum.
//! `STRATUM_BENCH_SHUFFLE=1` gives every row a random time inside the day
//! instead (out-of-order ingest: every index insert lands on a random page).
//!
//! Vectors: random unit vectors, 10 services, 6 levels, timestamps over 24 h
//! in insert order (random with `STRATUM_BENCH_SHUFFLE=1`), upserted in
//! batches of 1,000, then capped to half.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use logai_store::{
    BucketQuery, EMBEDDING_DIM, LogEntry, LogLevel, LogQuery, LogStore, Metric, VectorFilter,
    VectorPayload, VectorPoint, VectorStore,
};
use logai_store_lite::{MaintenancePolicy, SqliteConfig, SqliteStore};
use uuid::Uuid;

const LEVELS: [LogLevel; 6] = [
    LogLevel::Trace,
    LogLevel::Debug,
    LogLevel::Info,
    LogLevel::Warn,
    LogLevel::Error,
    LogLevel::Fatal,
];

/// The spike's first timestamp (2025-12-15, Unix ms).
const SPIKE_START_MS: i64 = 1_765_800_000_000;

/// The spike's templates (lite.md Appendix A.3); `{}` is a number < 100,000.
const TEMPLATES: [(&str, LogLevel); 6] = [
    (
        "GET /api/v1/items/{} HTTP/1.1 200 {} bytes in {}ms user-agent=Mozilla/5.0 (X11; Linux x86_64)",
        LogLevel::Info,
    ),
    (
        "connection to database host 10.0.{}.{} refused after {} retries, will retry in 5s",
        LogLevel::Info,
    ),
    (
        "user {} logged in from 192.168.1.{} session={}",
        LogLevel::Info,
    ),
    (
        "[warn] slow query took {}ms: SELECT * FROM media WHERE id = {} LIMIT {}",
        LogLevel::Warn,
    ),
    (
        "ERROR failed to fetch metadata for item {}: upstream returned 503 after {}ms (attempt {})",
        LogLevel::Error,
    ),
    (
        "scheduled task library-scan finished, scanned {} files, {} new, {} updated",
        LogLevel::Info,
    ),
];

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn unit_vector(&mut self) -> Vec<f32> {
        let mut v: Vec<f32> = (0..EMBEDDING_DIM)
            .map(|_| (self.next() >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0)
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter_mut().for_each(|x| *x /= norm);
        v
    }
}

/// One spike template with its numbers filled in, and its level.
fn message(rng: &mut Rng) -> (String, LogLevel) {
    let (template, level) = TEMPLATES[rng.below(6) as usize];
    let mut parts = template.split("{}");
    let mut m = String::with_capacity(160);
    m.push_str(parts.next().unwrap_or_default());
    for part in parts {
        m.push_str(&rng.below(100_000).to_string());
        m.push_str(part);
    }
    (m, level)
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

/// Median time of `runs` calls.
async fn time<F, Fut, T>(name: &str, runs: usize, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = T>,
    T: std::fmt::Debug,
{
    let mut times = Vec::with_capacity(runs);
    let mut last = None;
    for _ in 0..runs {
        let start = Instant::now();
        last = Some(f().await);
        times.push(start.elapsed());
    }
    times.sort();
    let median = times[times.len() / 2];
    let summary = format!("{:?}", last.unwrap());
    let summary: String = summary.chars().take(60).collect();
    println!("  {name:<44} median {:>9.3} ms   ({summary})", ms(median));
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

async fn bench_logs(dir: &Path, rows: usize, shuffle: bool) {
    println!(
        "== logs: {rows} rows, {} ==",
        if shuffle {
            "random time order"
        } else {
            "time order"
        }
    );
    let mut cfg = SqliteConfig::new(dir.join("logs.db"));
    cfg.cache_mb = env_usize("STRATUM_BENCH_CACHE_MB", 32) as u32;
    cfg.read_connections = env_usize("STRATUM_BENCH_READERS", 4);
    let store = SqliteStore::open(cfg).await.unwrap();
    let mut rng = Rng(42);
    // The spike's clock: rows spread evenly over one day from a fixed start.
    let day = 86_400_000i64;
    let start = DateTime::from_timestamp_millis(SPIKE_START_MS).unwrap();
    let now = start + chrono::Duration::milliseconds(day);
    let mut gen_time = Duration::ZERO;
    let mut insert_time = Duration::ZERO;
    let batch_size = 1000;
    for b in 0..rows.div_ceil(batch_size) {
        let g = Instant::now();
        let n = batch_size.min(rows - b * batch_size);
        let batch: Vec<LogEntry> = (0..n)
            .map(|i| {
                let i = (b * batch_size + i) as i64;
                let offset = if shuffle {
                    rng.below(day as u64) as i64
                } else {
                    i * day / rows as i64
                };
                let ts = start + chrono::Duration::milliseconds(offset);
                let (message, level) = message(&mut rng);
                LogEntry {
                    id: Uuid::new_v4(),
                    timestamp: ts,
                    level,
                    service: format!("service-{}", rng.below(10)),
                    message,
                    raw: String::new(),
                    trace_id: None,
                    span_id: None,
                    error_category: None,
                    fields: Default::default(),
                    ingested_at: ts,
                }
            })
            .collect();
        gen_time += g.elapsed();
        let t = Instant::now();
        store.insert_batch(&batch).await.unwrap();
        insert_time += t.elapsed();
    }
    let keep_all = MaintenancePolicy {
        retention: chrono::Duration::days(3650),
        ..Default::default()
    };
    store.maintenance(&keep_all).await.unwrap();
    let bytes = store.db_bytes();
    println!(
        "  insert: {:.2} s ({:.0} rows/s), data generation {:.2} s not included",
        insert_time.as_secs_f64(),
        rows as f64 / insert_time.as_secs_f64(),
        gen_time.as_secs_f64()
    );
    println!(
        "  size after checkpoint: {:.1} MB ({:.0} bytes/row)",
        mb(bytes),
        bytes as f64 / rows as f64
    );

    let runs = 20;
    let since_5m = now - chrono::Duration::minutes(5);
    let queries: Vec<(&str, LogQuery)> = vec![
        (
            "newest 100",
            LogQuery {
                limit: 100,
                ..Default::default()
            },
        ),
        (
            "newest 100, service + level",
            LogQuery {
                service: Some("service-3".into()),
                level: Some(LogLevel::Error),
                limit: 100,
                ..Default::default()
            },
        ),
        (
            "text 'refused retries' newest 50",
            LogQuery {
                text: Some("refused retries".into()),
                limit: 50,
                ..Default::default()
            },
        ),
        (
            "text prefix 'metadat' + service, 50",
            LogQuery {
                text: Some("metadat".into()),
                service: Some("service-1".into()),
                limit: 50,
                ..Default::default()
            },
        ),
        (
            "text rare 'session=12345' newest 50",
            LogQuery {
                text: Some("session=12345".into()),
                limit: 50,
                ..Default::default()
            },
        ),
        (
            "5-minute window, 200 rows (chat causal)",
            LogQuery {
                since: Some(now - chrono::Duration::minutes(30)),
                until: Some(now - chrono::Duration::minutes(25)),
                limit: 200,
                ..Default::default()
            },
        ),
    ];
    for (name, query) in &queries {
        time(name, runs, || async {
            store.query(query).await.map(|r| r.len())
        })
        .await;
    }
    time("stats (4 counts)", runs, || store.stats(now)).await;
    time("services", runs, || store.services()).await;
    time("metric error_count 5 min", runs, || {
        store.metric_value("service-3", Metric::ErrorCount, since_5m)
    })
    .await;
    time("metric error_rate 5 min", runs, || {
        store.metric_value("service-3", Metric::ErrorRate, since_5m)
    })
    .await;
    let buckets_1h = BucketQuery {
        service: "service-3".into(),
        metric: Metric::ErrorCount,
        since: now - chrono::Duration::minutes(60),
        bucket_secs: 300,
        skip_zero_buckets: false,
    };
    time("bucket_stats 60 min, 5-min buckets", runs, || {
        store.bucket_stats(&buckets_1h)
    })
    .await;
    let buckets_24h = BucketQuery {
        service: "service-3".into(),
        metric: Metric::ErrorRate,
        since: now - chrono::Duration::hours(24),
        bucket_secs: 300,
        skip_zero_buckets: false,
    };
    time("bucket_stats 24 h, 5-min buckets", runs, || {
        store.bucket_stats(&buckets_24h)
    })
    .await;

    // Retention as in the spike: delete the older half, then vacuum.
    let t = Instant::now();
    let deleted =
        LogStore::delete_older_than(&*store, start + chrono::Duration::milliseconds(day / 2))
            .await
            .unwrap();
    println!(
        "  retention delete: {deleted} rows in {:.2} s (10k-row transactions)",
        t.elapsed().as_secs_f64()
    );
    let t = Instant::now();
    let report = store.maintenance(&keep_all).await.unwrap();
    println!(
        "  vacuum + checkpoint: {:.2} s, {report:?}",
        t.elapsed().as_secs_f64()
    );
    println!(
        "  size after retention + vacuum: {:.1} MB",
        mb(store.db_bytes())
    );
    store.close().await.unwrap();
}

async fn bench_vectors(dir: &Path, count: usize, shuffle: bool) {
    println!(
        "== vectors: {count}, {} ==",
        if shuffle {
            "random time order"
        } else {
            "time order"
        }
    );
    let store: Arc<SqliteStore> = SqliteStore::open(SqliteConfig::new(dir.join("vectors.db")))
        .await
        .unwrap();
    let mut rng = Rng(7);
    let now = Utc::now();
    let mut insert_time = Duration::ZERO;
    let batch_size = 1000;
    for b in 0..count.div_ceil(batch_size) {
        let n = batch_size.min(count - b * batch_size);
        let points: Vec<VectorPoint> = (0..n)
            .map(|i| {
                let i = (b * batch_size + i) as i64;
                // New patterns arrive in time order over 24 h, or at random
                // times with STRATUM_BENCH_SHUFFLE=1 (worst case for deletes).
                let age_ms = if shuffle {
                    rng.below(86_400_000) as i64
                } else {
                    86_400_000 - i * 86_400_000 / count as i64
                };
                VectorPoint {
                    id: rng.next(),
                    vector: rng.unit_vector(),
                    payload: VectorPayload {
                        log_id: Uuid::new_v4(),
                        service: format!("service-{}", rng.below(10)),
                        level: LEVELS[rng.below(6) as usize],
                        message: message(&mut rng).0,
                        timestamp: now - chrono::Duration::milliseconds(age_ms),
                        occurrences: 1,
                    },
                }
            })
            .collect();
        let t = Instant::now();
        store.upsert(points).await.unwrap();
        insert_time += t.elapsed();
    }
    let keep_all = MaintenancePolicy {
        retention: chrono::Duration::days(3650),
        vector_cap: u64::MAX,
        ..Default::default()
    };
    store.maintenance(&keep_all).await.unwrap();
    let bytes = store.db_bytes();
    println!(
        "  upsert: {:.2} s ({:.0} vectors/s)",
        insert_time.as_secs_f64(),
        count as f64 / insert_time.as_secs_f64()
    );
    println!(
        "  size after checkpoint: {:.1} MB ({:.0} bytes/vector)",
        mb(bytes),
        bytes as f64 / count as f64
    );
    let queries: Vec<Vec<f32>> = (0..20).map(|_| rng.unit_vector()).collect();
    let no_filter = VectorFilter::default();
    let mut q = queries.iter().cycle();
    time("KNN k=10, no filter", 20, || {
        store.search(q.next().unwrap(), &no_filter, 10)
    })
    .await;
    let mut q = queries.iter().cycle();
    time("KNN k=100, no filter", 20, || {
        store.search(q.next().unwrap(), &no_filter, 100)
    })
    .await;
    let mut q = queries.iter().cycle();
    let filter = VectorFilter {
        service: Some("service-3".into()),
        level: Some(LogLevel::Error),
        since: Some(now - chrono::Duration::hours(12)),
        until: Some(now),
    };
    time("KNN k=10, service + level + 12 h", 20, || {
        store.search(q.next().unwrap(), &filter, 10)
    })
    .await;
    let mut q = queries.iter().cycle();
    let filter = VectorFilter {
        since: Some(now - chrono::Duration::hours(1)),
        ..Default::default()
    };
    time("KNN k=30, last hour (ask)", 20, || {
        store.search(q.next().unwrap(), &filter, 30)
    })
    .await;
    time("count", 20, || VectorStore::count(&*store)).await;
    let ids: Vec<u64> = (0..64).map(|_| rng.next()).collect();
    time("existing_ids, 64 ids", 20, || store.existing_ids(&ids)).await;

    let t = Instant::now();
    let report = store
        .maintenance(&MaintenancePolicy {
            vector_cap: count as u64 / 2,
            ..keep_all.clone()
        })
        .await
        .unwrap();
    println!(
        "  cap to half: {:.2} s, {report:?}, size {:.1} MB",
        t.elapsed().as_secs_f64(),
        mb(store.db_bytes())
    );
    store.close().await.unwrap();
}

fn main() {
    // `cargo test --benches` passes `--bench`-less args; only run for real
    // under `cargo bench` (which passes `--bench`).
    if !std::env::args().any(|a| a == "--bench") {
        println!("lite bench: skipped (run with cargo bench)");
        return;
    }
    let rows = env_usize("STRATUM_BENCH_ROWS", 1_000_000);
    let vectors = env_usize("STRATUM_BENCH_VECTORS", 200_000);
    let shuffle = std::env::var("STRATUM_BENCH_SHUFFLE").is_ok_and(|v| v == "1");
    // STRATUM_BENCH_DIR picks the file system (the spike ran on tmpfs).
    let parent = std::env::var("STRATUM_BENCH_DIR")
        .unwrap_or_else(|_| env!("CARGO_TARGET_TMPDIR").to_string());
    let dir = tempfile::Builder::new()
        .prefix("lite-bench-")
        .tempdir_in(&parent)
        .unwrap();
    println!("bench directory: {}", dir.path().display());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        if rows > 0 {
            bench_logs(dir.path(), rows, shuffle).await;
        }
        if vectors > 0 {
            bench_vectors(dir.path(), vectors, shuffle).await;
        }
    });
}
