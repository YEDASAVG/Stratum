//! P2 acceptance tests beyond the conformance suites (lite.md 11, P2):
//! crash safety, reads during sustained writes, maintenance, migrations,
//! close, and the embedding dedup flow of section 4.7.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use logai_store::{
    BucketQuery, EMBEDDING_DIM, LogEntry, LogLevel, LogQuery, LogStore, Metric, StoreError,
    VectorFilter, VectorPayload, VectorPoint, VectorStore, VectorTouch,
};
use logai_store_lite::{MaintenancePolicy, SCHEMA_VERSION, SqliteConfig, SqliteStore};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A new directory under cargo's per-target temp dir (`target/tmp`).
fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("temp dir")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime")
}

async fn open(path: &Path) -> Arc<SqliteStore> {
    SqliteStore::open(SqliteConfig::new(path))
        .await
        .expect("open SqliteStore")
}

fn entry(ts: DateTime<Utc>, level: LogLevel, service: &str, message: &str) -> LogEntry {
    LogEntry {
        id: Uuid::new_v4(),
        timestamp: ts,
        level,
        service: service.to_string(),
        message: message.to_string(),
        raw: format!("raw: {message}"),
        trace_id: None,
        span_id: None,
        error_category: None,
        fields: Default::default(),
        ingested_at: ts,
    }
}

/// Batch `n` of a crash test: `size` rows that all carry the word
/// `batch<n>z` (the `z` keeps `batch1` from prefix-matching `batch10`).
fn crash_batch(n: u64, size: usize) -> Vec<LogEntry> {
    let now = Utc::now();
    (0..size)
        .map(|i| {
            entry(
                now,
                LogLevel::Info,
                "crash",
                &format!("batch{n}z row {i} some payload text for the index"),
            )
        })
        .collect()
}

/// A unit vector that depends only on `seed` (splitmix64).
fn seeded_vector(seed: u64) -> Vec<f32> {
    let mut state = seed;
    let mut v: Vec<f32> = (0..EMBEDDING_DIM)
        .map(|_| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            (z >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
        })
        .collect();
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

fn vpoint(id: u64, ts: DateTime<Utc>, message: &str) -> VectorPoint {
    VectorPoint {
        id,
        vector: seeded_vector(id),
        payload: VectorPayload {
            log_id: Uuid::new_v4(),
            service: "api".into(),
            level: LogLevel::Error,
            message: message.to_string(),
            timestamp: ts,
            occurrences: 1,
        },
    }
}

/// A plain connection to check the file from outside the store.
fn raw_conn(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).expect("open raw connection")
}

fn integrity_ok(path: &Path) {
    let conn = raw_conn(path);
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("integrity_check");
    assert_eq!(result, "ok", "PRAGMA integrity_check");
    conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES ('integrity-check', 0)",
        [],
    )
    .expect("FTS5 integrity-check");
}

/// Rows per `batch<n>z` word, counted from the logs table (not FTS).
fn rows_per_batch(path: &Path) -> HashMap<u64, u64> {
    let conn = raw_conn(path);
    let mut stmt = conn
        .prepare("SELECT message FROM logs l JOIN services s ON s.id = l.service_id WHERE s.name = 'crash'")
        .unwrap();
    let mut counts = HashMap::new();
    for msg in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
        let msg = msg.unwrap();
        let n: u64 = msg
            .split_whitespace()
            .next()
            .and_then(|w| w.strip_prefix("batch"))
            .and_then(|w| w.strip_suffix('z'))
            .and_then(|n| n.parse().ok())
            .expect("batch word");
        *counts.entry(n).or_insert(0) += 1;
    }
    counts
}

/// Every batch is fully present or absent, in the table and in FTS.
async fn assert_batches_whole(
    store: &Arc<SqliteStore>,
    path: &Path,
    size: u64,
) -> HashMap<u64, u64> {
    let counts = rows_per_batch(path);
    for (n, count) in &counts {
        assert_eq!(
            *count, size,
            "batch {n} is partial ({count} of {size} rows)"
        );
    }
    // FTS agrees with the table for a sample of batches.
    for n in counts.keys().take(20) {
        let rows = store
            .query(&LogQuery {
                text: Some(format!("batch{n}z")),
                limit: 1000,
                ..Default::default()
            })
            .await
            .expect("text query");
        assert_eq!(rows.len() as u64, size, "FTS rows for batch {n}");
    }
    counts
}

// ---------------------------------------------------------------------------
// Crash safety
// ---------------------------------------------------------------------------

/// Drop the store without `close()` while four writers are in the middle of
/// a stream of batches, reopen, and check the file and every batch.
#[test]
fn crash_drop_without_close_mid_stream() {
    const SIZE: usize = 250;
    let dir = temp_dir("crash-drop-");
    let path = dir.path().join("stratum.db");
    let acked = Arc::new(AtomicU64::new(0));

    let rt = runtime();
    rt.block_on(async {
        let store = open(&path).await;
        let next = Arc::new(AtomicU64::new(0));
        for _ in 0..4 {
            let store = store.clone();
            let next = next.clone();
            let acked = acked.clone();
            tokio::spawn(async move {
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    store.insert_batch(&crash_batch(n, SIZE)).await.unwrap();
                    acked.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
        while acked.load(Ordering::SeqCst) < 40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    // Drops every task mid-await (and with them every Arc of the store),
    // while batches are queued for or being written by the writer thread.
    rt.shutdown_background();
    let acked = acked.load(Ordering::SeqCst);

    let rt = runtime();
    rt.block_on(async {
        // The old writer thread may still be finishing its last command; the
        // new writer waits for its lock (busy_timeout).
        let store = open(&path).await;
        integrity_ok(&path);
        let counts = assert_batches_whole(&store, &path, SIZE as u64).await;
        assert!(
            counts.len() as u64 >= acked,
            "{} batches stored, {acked} were acknowledged",
            counts.len()
        );
        // The store keeps working after the crash.
        store
            .insert_batch(&crash_batch(1_000_000, SIZE))
            .await
            .unwrap();
        store.close().await.unwrap();
    });
    integrity_ok(&path);
}

/// Child half of `crash_kill_9_mid_stream`: writes batches forever and
/// prints `ACK n` after each acknowledged batch. Does nothing in a normal run.
#[test]
fn crash_child_writer() {
    let Ok(db) = std::env::var("STRATUM_LITE_CRASH_CHILD_DB") else {
        return;
    };
    runtime().block_on(async {
        let store = open(Path::new(&db)).await;
        let mut out = std::io::stdout().lock();
        // Runs until the parent kills this process.
        let mut n = 0u64;
        loop {
            store.insert_batch(&crash_batch(n, 500)).await.unwrap();
            writeln!(out, "ACK {n}").unwrap();
            out.flush().unwrap();
            n += 1;
        }
    });
}

/// A real crash: SIGKILL a child process in the middle of a stream of
/// batches. Every acknowledged batch must survive (WAL + synchronous=NORMAL
/// loses nothing on a process crash), no batch may be partial, and the file
/// must pass `integrity_check`.
#[test]
fn crash_kill_9_mid_stream() {
    if std::env::var("STRATUM_LITE_CRASH_CHILD_DB").is_ok() {
        return;
    }
    let dir = temp_dir("crash-kill-");
    let path = dir.path().join("stratum.db");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash_child_writer",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("STRATUM_LITE_CRASH_CHILD_DB", &path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");
    let stdout = child.stdout.take().unwrap();
    let mut last_ack: Option<u64> = None;
    for line in BufReader::new(stdout).lines() {
        let line = line.unwrap();
        if let Some(n) = line.strip_prefix("ACK ") {
            let n: u64 = n.trim().parse().unwrap();
            last_ack = Some(n);
            if n >= 60 {
                break;
            }
        }
    }
    child.kill().expect("SIGKILL child");
    child.wait().unwrap();
    let last_ack = last_ack.expect("child acknowledged batches");

    runtime().block_on(async {
        let store = open(&path).await;
        integrity_ok(&path);
        let counts = assert_batches_whole(&store, &path, 500).await;
        for n in 0..=last_ack {
            assert!(counts.contains_key(&n), "acknowledged batch {n} was lost");
        }
        store.close().await.unwrap();
    });
}

// ---------------------------------------------------------------------------
// Concurrency
// ---------------------------------------------------------------------------

/// Readers of every kind during 3 seconds of sustained log and vector writes,
/// deletes, vacuum and checkpoints never get an error (in particular never
/// `SQLITE_BUSY`).
#[test]
fn reads_during_sustained_writes_never_busy() {
    let dir = temp_dir("busy-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        // Every loop runs for 3 s and at least a fixed number of rounds, so
        // the counts asserted below never depend on how busy the machine is.
        let stop_at = Instant::now() + Duration::from_secs(3);
        let maintenance_runs = Arc::new(AtomicU64::new(0));
        let reads = Arc::new(AtomicU64::new(0));
        let writes = Arc::new(AtomicU64::new(0));
        let mut tasks = Vec::new();

        for w in 0..2u64 {
            let store = store.clone();
            let writes = writes.clone();
            tasks.push(tokio::spawn(async move {
                let mut n = 0u64;
                while n < 10 || Instant::now() < stop_at {
                    let now = Utc::now();
                    let batch: Vec<LogEntry> = (0..500)
                        .map(|i| {
                            entry(
                                now,
                                if i % 7 == 0 {
                                    LogLevel::Error
                                } else {
                                    LogLevel::Info
                                },
                                &format!("svc-{}", i % 5),
                                &format!("writer {w} batch {n} row {i} connection status ok"),
                            )
                        })
                        .collect();
                    store.insert_batch(&batch).await.expect("insert_batch");
                    writes.fetch_add(1, Ordering::Relaxed);
                    n += 1;
                }
            }));
        }
        {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                let mut id = 1u64;
                let mut rounds = 0u32;
                while rounds < 10 || Instant::now() < stop_at {
                    rounds += 1;
                    let points: Vec<VectorPoint> = (0..50)
                        .map(|_| {
                            id += 1;
                            vpoint(id, Utc::now(), "vector")
                        })
                        .collect();
                    store.upsert(points).await.expect("upsert");
                    store
                        .touch(vec![VectorTouch {
                            id: 2,
                            log_id: Uuid::new_v4(),
                            timestamp: Utc::now(),
                            add_occurrences: 1,
                        }])
                        .await
                        .expect("touch");
                }
            }));
        }
        {
            // Deletes, vacuum steps and checkpoints while the readers run:
            // the moments most likely to make a reader busy.
            let store = store.clone();
            let maintenance_runs = maintenance_runs.clone();
            tasks.push(tokio::spawn(async move {
                let mut runs = 0u64;
                while runs < 3 || Instant::now() < stop_at {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    LogStore::delete_older_than(
                        &*store,
                        Utc::now() - chrono::Duration::milliseconds(300),
                    )
                    .await
                    .expect("delete_older_than");
                    store
                        .maintenance(&MaintenancePolicy {
                            vector_cap: 500,
                            ..Default::default()
                        })
                        .await
                        .expect("maintenance");
                    runs += 1;
                }
                maintenance_runs.store(runs, Ordering::Relaxed);
            }));
        }
        for r in 0..8u64 {
            let store = store.clone();
            let reads = reads.clone();
            tasks.push(tokio::spawn(async move {
                let mut rounds = 0u32;
                while rounds < 30 || Instant::now() < stop_at {
                    rounds += 1;
                    let result: Result<(), StoreError> = async {
                        match r % 4 {
                            0 => {
                                store
                                    .query(&LogQuery {
                                        limit: 100,
                                        ..Default::default()
                                    })
                                    .await?;
                                store.stats(Utc::now()).await?;
                            }
                            1 => {
                                store
                                    .query(&LogQuery {
                                        text: Some("connection status".into()),
                                        service: Some("svc-1".into()),
                                        limit: 50,
                                        ..Default::default()
                                    })
                                    .await?;
                                store.services().await?;
                            }
                            2 => {
                                let since = Utc::now() - chrono::Duration::minutes(5);
                                store
                                    .metric_value("svc-0", Metric::ErrorRate, since)
                                    .await?;
                                store
                                    .bucket_stats(&BucketQuery {
                                        service: "svc-0".into(),
                                        metric: Metric::ErrorCount,
                                        since: Utc::now() - chrono::Duration::hours(1),
                                        bucket_secs: 300,
                                        skip_zero_buckets: false,
                                    })
                                    .await?;
                            }
                            _ => {
                                store
                                    .search(&seeded_vector(r), &VectorFilter::default(), 10)
                                    .await?;
                                VectorStore::count(&*store).await?;
                                store.existing_ids(&[1, 2, 3]).await?;
                            }
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(e) = result {
                        panic!("reader {r} failed during writes: {e} ({e:?})");
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for t in tasks {
            t.await.expect("task panicked");
        }
        let (reads, writes) = (
            reads.load(Ordering::Relaxed),
            writes.load(Ordering::Relaxed),
        );
        let runs = maintenance_runs.load(Ordering::Relaxed);
        eprintln!(
            "concurrency: {reads} read rounds during {writes} write batches \
             and {runs} maintenance runs"
        );
        // Guaranteed by the loop minimums; the real check is that no call
        // above returned an error.
        assert!(reads >= 8 * 30, "reads {reads}");
        assert!(writes >= 2 * 10, "writes {writes}");
        assert!(runs >= 3, "maintenance runs {runs}");
        store.close().await.unwrap();
    });
}

// ---------------------------------------------------------------------------
// Maintenance
// ---------------------------------------------------------------------------

/// Delete half of 200k rows by retention: the file shrinks once the vacuum
/// has been stepped to the end and the WAL truncated.
#[test]
fn maintenance_retention_shrinks_file() {
    let dir = temp_dir("retention-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let now = Utc::now();
        let old = now - chrono::Duration::days(10);
        for b in 0..40 {
            let ts = if b % 2 == 0 {
                old
            } else {
                now - chrono::Duration::hours(1)
            };
            let batch: Vec<LogEntry> = (0..5000)
                .map(|i| {
                    entry(
                        ts + chrono::Duration::milliseconds(i),
                        LogLevel::Info,
                        &format!("svc-{}", i % 10),
                        &format!(
                            "request {b}-{i} handled by worker {} in {} ms with status 200 ok",
                            i % 16,
                            i % 900
                        ),
                    )
                })
                .collect();
            store.insert_batch(&batch).await.unwrap();
        }
        // Baseline: nothing to delete, only checkpoint.
        let keep_all = MaintenancePolicy {
            retention: chrono::Duration::days(365),
            ..Default::default()
        };
        let report = store.maintenance(&keep_all).await.unwrap();
        assert_eq!(report.logs_deleted, 0);
        // The main file: the hourly checkpoint is PASSIVE, so the WAL file
        // keeps its size until SQLite reuses it (capped by journal_size_limit).
        let main_file = |p: &Path| std::fs::metadata(p).unwrap().len();
        let before = main_file(&path);

        let report = store
            .maintenance(&MaintenancePolicy::default())
            .await
            .unwrap();
        let after = main_file(&path);
        eprintln!("retention: {report:?}, {before} -> {after} bytes");
        assert_eq!(report.logs_deleted, 100_000, "half of 200k rows");
        assert!(report.pages_freed > 0, "vacuum freed pages");
        assert!(
            (after as f64) < before as f64 * 0.65,
            "file must shrink: {before} -> {after} bytes"
        );
        let free: i64 = raw_conn(&path)
            .pragma_query_value(None, "freelist_count", |r| r.get(0))
            .unwrap();
        assert_eq!(free, 0, "vacuum stepped to the end");

        let stats = store.stats(now).await.unwrap();
        assert_eq!(stats.total_logs, 100_000);
        assert_eq!(stats.storage_bytes, Some(store.db_bytes()));
        let rows = store
            .query(&LogQuery {
                text: Some("request".into()),
                until: Some(now - chrono::Duration::days(7)),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(rows.is_empty(), "old rows gone from FTS too");
        store.close().await.unwrap();
    });
    integrity_ok(&path);
}

/// The vector cap evicts the oldest vectors; a touched vector counts as new.
#[test]
fn maintenance_vector_cap_evicts_oldest() {
    let dir = temp_dir("cap-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let start = Utc::now() - chrono::Duration::hours(2);
        let points: Vec<VectorPoint> = (0..3000u64)
            .map(|i| vpoint(i + 1, start + chrono::Duration::seconds(i as i64), "m"))
            .collect();
        store.upsert(points).await.unwrap();
        // Point 1 is the oldest, but is seen again now.
        store
            .touch(vec![VectorTouch {
                id: 1,
                log_id: Uuid::new_v4(),
                timestamp: Utc::now(),
                add_occurrences: 1,
            }])
            .await
            .unwrap();

        let policy = MaintenancePolicy {
            vector_cap: 1000,
            delete_chunk: 700,
            ..Default::default()
        };
        let report = store.maintenance(&policy).await.unwrap();
        assert_eq!(report.vectors_evicted, 2000);
        assert_eq!(report.vectors_deleted, 0);
        assert_eq!(VectorStore::count(&*store).await.unwrap(), 1000);

        let found = store.existing_ids(&[1, 2, 2001, 2002, 3000]).await.unwrap();
        assert!(found.contains(&1), "touched point survives");
        assert!(!found.contains(&2), "oldest evicted");
        assert!(!found.contains(&2001), "the cut is at the cap");
        assert!(
            found.contains(&2002) && found.contains(&3000),
            "newest kept"
        );

        // Under the cap: nothing more to do.
        let report = store.maintenance(&policy).await.unwrap();
        assert_eq!(report.vectors_evicted, 0);
        store.close().await.unwrap();
    });
    integrity_ok(&path);
}

/// Retention deletes old vectors; sparse sqlite-vec chunks left behind are
/// compacted so they can be freed, and moved vectors keep vector and payload.
#[test]
fn maintenance_vector_retention_and_compaction() {
    let dir = temp_dir("compact-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let now = Utc::now();
        // 4096 vectors = 4 full chunks. Every 10th is recent, the rest old.
        let points: Vec<VectorPoint> = (0..4096u64)
            .map(|i| {
                let ts = if i % 10 == 0 {
                    now - chrono::Duration::minutes(1)
                } else {
                    now - chrono::Duration::days(30)
                };
                vpoint(u64::MAX - i, ts, &format!("message {i}"))
            })
            .collect();
        let keeper = points[10].clone();
        store.upsert(points).await.unwrap();
        assert_eq!(store.vector_chunks().await.unwrap().len(), 4);

        let report = store
            .maintenance(&MaintenancePolicy::default())
            .await
            .unwrap();
        eprintln!("compaction: {report:?}");
        let live = 4096u64.div_ceil(10);
        assert_eq!(report.vectors_deleted, 4096 - live);
        assert!(report.vectors_moved > 0, "sparse chunks compacted");
        assert_eq!(VectorStore::count(&*store).await.unwrap(), live);
        let chunks = store.vector_chunks().await.unwrap();
        assert!(chunks.len() <= 2, "chunks after compaction: {chunks:?}");

        let hits = store
            .search(&keeper.vector, &VectorFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(hits[0].id, keeper.id);
        assert!(hits[0].score >= 0.999);
        let mut expected = keeper.payload.clone();
        expected.timestamp =
            DateTime::from_timestamp_millis(expected.timestamp.timestamp_millis()).unwrap();
        assert_eq!(hits[0].payload, expected, "payload survives the move");
        store.close().await.unwrap();
    });
    integrity_ok(&path);
}

// ---------------------------------------------------------------------------
// Migrations, close, raw column
// ---------------------------------------------------------------------------

fn schema_sql(path: &Path) -> Vec<String> {
    let conn = raw_conn(path);
    let mut stmt = conn
        .prepare("SELECT coalesce(sql, name) FROM sqlite_schema ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn user_version(path: &Path) -> i64 {
    raw_conn(path)
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

#[test]
fn migration_is_a_no_op_on_reopen_and_checks_user_version() {
    let dir = temp_dir("migrate-");
    let path = dir.path().join("stratum.db");
    let rt = runtime();
    let e = entry(Utc::now(), LogLevel::Warn, "api", "kept across reopen");
    rt.block_on(async {
        let store = open(&path).await;
        store.insert_batch(std::slice::from_ref(&e)).await.unwrap();
        store
            .upsert(vec![vpoint(u64::MAX, Utc::now(), "kept")])
            .await
            .unwrap();
        store.close().await.unwrap();
    });
    assert_eq!(user_version(&path), SCHEMA_VERSION);
    let schema = schema_sql(&path);
    let auto_vacuum: i64 = raw_conn(&path)
        .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
        .unwrap();
    assert_eq!(auto_vacuum, 2, "incremental auto_vacuum");

    rt.block_on(async {
        let store = open(&path).await;
        let rows = store
            .query(&LogQuery {
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, e.id);
        assert_eq!(VectorStore::count(&*store).await.unwrap(), 1);
        store.close().await.unwrap();
    });
    assert_eq!(
        user_version(&path),
        SCHEMA_VERSION,
        "reopen keeps the version"
    );
    assert_eq!(schema_sql(&path), schema, "reopen changes no schema");

    // A file from a newer Stratum is refused, not guessed at.
    raw_conn(&path)
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    let err = rt
        .block_on(SqliteStore::open(SqliteConfig::new(&path)))
        .expect_err("newer schema must be refused");
    assert!(matches!(err, StoreError::Backend(_)), "{err:?}");
    assert!(err.to_string().contains("newer"), "{err}");
}

#[test]
fn close_finishes_writes_truncates_wal_then_refuses_calls() {
    let dir = temp_dir("close-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        // Queue many writes, then close while they are in flight.
        let mut writes = Vec::new();
        for n in 0..20 {
            let store = store.clone();
            writes.push(tokio::spawn(async move {
                store.insert_batch(&crash_batch(n, 100)).await
            }));
        }
        tokio::task::yield_now().await;
        store.close().await.unwrap();
        let mut ok = 0;
        for w in writes {
            match w.await.unwrap() {
                Ok(()) => ok += 1,
                Err(StoreError::Closed) => {}
                Err(e) => panic!("unexpected error {e:?}"),
            }
        }
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "close truncates the WAL");

        assert!(matches!(
            store.insert_batch(&crash_batch(99, 1)).await,
            Err(StoreError::Closed)
        ));
        assert!(matches!(
            store
                .query(&LogQuery {
                    limit: 1,
                    ..Default::default()
                })
                .await,
            Err(StoreError::Closed)
        ));
        assert!(matches!(
            VectorStore::count(&*store).await,
            Err(StoreError::Closed)
        ));
        assert!(matches!(
            LogStore::ensure_ready(&*store).await,
            Err(StoreError::Closed)
        ));
        store.close().await.expect("second close is a no-op");

        let reopened = open(&path).await;
        let counts = assert_batches_whole(&reopened, &path, 100).await;
        assert_eq!(counts.len(), ok, "every acknowledged batch is stored");
        reopened.close().await.unwrap();
    });
}

#[test]
fn raw_column_only_with_store_raw() {
    for store_raw in [false, true] {
        let dir = temp_dir("raw-");
        let path = dir.path().join("stratum.db");
        runtime().block_on(async {
            let store = SqliteStore::open(SqliteConfig {
                store_raw,
                ..SqliteConfig::new(&path)
            })
            .await
            .unwrap();
            let mut e = entry(Utc::now(), LogLevel::Error, "api", "boom");
            e.fields.insert("k".into(), serde_json_value("v"));
            e.error_category = Some(logai_core::ErrorCategory::ConnectionError);
            store.insert_batch(&[e]).await.unwrap();
            store.close().await.unwrap();
        });
        let (raw, fields, category): (Option<String>, Option<String>, Option<String>) =
            raw_conn(&path)
                .query_row("SELECT raw, fields, error_category FROM logs", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
        assert_eq!(raw.is_some(), store_raw, "raw kept only with store_raw");
        assert_eq!(fields.as_deref(), Some(r#"{"k":"v"}"#));
        assert_eq!(category.as_deref(), Some("connection_error"));
    }
}

fn serde_json_value(s: &str) -> serde_json::Value {
    serde_json::Value::String(s.to_string())
}

/// `count`, the vector cap and compaction read sqlite-vec's shadow tables.
/// This pins down what they rely on in the pinned sqlite-vec version: one
/// `vec_logs_rowids` row per live vector, keyed by the point id's bits.
#[test]
fn sqlite_vec_shadow_tables_match_assumptions() {
    let dir = temp_dir("shadow-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let now = Utc::now();
        let ids = [1u64, 2, 1 << 63, u64::MAX, u64::MAX - 6];
        store
            .upsert(ids.iter().map(|id| vpoint(*id, now, "m")).collect())
            .await
            .unwrap();
        store
            .upsert(vec![vpoint(2, now, "replaced")])
            .await
            .unwrap();
        store
            .upsert(vec![vpoint(9, now - chrono::Duration::days(1), "old")])
            .await
            .unwrap();
        VectorStore::delete_older_than(&*store, now - chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(VectorStore::count(&*store).await.unwrap(), 5);

        let conn = raw_conn(&path);
        let scan: i64 = conn
            .query_row("SELECT count(*) FROM vec_logs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(scan, 5, "vec0 scan agrees with the shadow count");
        let mut stmt = conn
            .prepare("SELECT rowid FROM vec_logs_rowids ORDER BY rowid")
            .unwrap();
        let mut rowids: Vec<u64> = stmt
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap() as u64)
            .collect();
        rowids.sort();
        let mut expected = ids.to_vec();
        expected.sort();
        assert_eq!(rowids, expected, "shadow rowid is the point id");
        store.close().await.unwrap();
    });
}

/// Words that Rust counts as letters but SQLite's tokenizer drops or splits
/// (combining marks, Indic vowel signs) must not make FTS5 fail.
#[test]
fn text_search_unicode_edge_cases_never_error() {
    let dir = temp_dir("unicode-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        store
            .insert_batch(&[
                entry(Utc::now(), LogLevel::Info, "api", "क्या हाल है café naïve"),
                entry(Utc::now(), LogLevel::Info, "api", "plain ascii row"),
            ])
            .await
            .unwrap();
        for text in [
            "\u{093e}",
            "\u{0345}",
            "a\u{0301}",
            "क्या",
            "हाल",
            "cafe",
            "café",
            "nai\u{0308}ve",
            "ǅ",
            "\u{1f680}",
            "\u{200b}",
            "Ⅻ",
            "²",
        ] {
            let rows = store
                .query(&LogQuery {
                    text: Some(text.to_string()),
                    limit: 10,
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| panic!("text {text:?} must not error: {e}"));
            assert!(rows.len() < 2, "text {text:?} matched every row");
        }
        let rows = store
            .query(&LogQuery {
                text: Some("cafe NAIVE".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "diacritics are folded like the tokenizer does"
        );
        store.close().await.unwrap();
    });
}

/// A database file this process cannot write is refused at open with
/// `Unavailable` (SQLite would otherwise open it read-only and fail every
/// write as `Backend`, which the pipeline turns into dropped rows).
#[cfg(unix)]
#[test]
fn read_only_file_is_refused_as_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("readonly-");
    let path = dir.path().join("stratum.db");
    let rt = runtime();
    rt.block_on(async { open(&path).await.close().await.unwrap() });
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    // Root ignores file modes; the check below needs a normal user.
    if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
        eprintln!("skipped: running as a user that can write a 0444 file");
        return;
    }
    let err = rt
        .block_on(SqliteStore::open(SqliteConfig::new(&path)))
        .expect_err("a read-only file must be refused");
    assert!(matches!(err, StoreError::Unavailable(_)), "{err:?}");
    assert!(err.is_retryable());
    assert!(err.to_string().contains("not writable"), "{err}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A missing directory is the environment's fault: `Unavailable`.
#[test]
fn missing_directory_is_unavailable() {
    let dir = temp_dir("nodir-");
    let path = dir.path().join("no").join("such").join("stratum.db");
    let err = runtime()
        .block_on(SqliteStore::open(SqliteConfig::new(&path)))
        .expect_err("missing directory");
    assert!(matches!(err, StoreError::Unavailable(_)), "{err:?}");
}

/// `stratum.db`, `-wal` and `-shm` are private to the owner (0600).
#[cfg(unix)]
#[test]
fn database_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("modes-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        store.insert_batch(&crash_batch(0, 10)).await.unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let file = PathBuf::from(format!("{}{suffix}", path.display()));
            let mode = std::fs::metadata(&file)
                .unwrap_or_else(|e| panic!("{}: {e}", file.display()))
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "mode of {}", file.display());
        }
        store.close().await.unwrap();
    });
}

/// NaN, infinite and all-zero vectors have no cosine distance; they are
/// refused before they can break later searches.
#[test]
fn degenerate_vectors_are_invalid_input() {
    let dir = temp_dir("degenerate-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let now = Utc::now();
        let mut bad = Vec::new();
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut p = vpoint(1, now, "bad");
            p.vector[7] = value;
            bad.push(p);
        }
        let mut zero = vpoint(1, now, "zero");
        zero.vector = vec![0.0; EMBEDDING_DIM];
        bad.push(zero);
        let mut huge = vpoint(1, now, "overflowing norm");
        huge.vector = vec![f32::MAX; EMBEDDING_DIM];
        bad.push(huge);
        for p in bad {
            let what = p.payload.message.clone();
            let err = store
                .upsert(vec![vpoint(2, now, "good"), p.clone()])
                .await
                .expect_err("degenerate vector must be refused");
            assert!(
                matches!(err, StoreError::InvalidInput(_)),
                "{what}: {err:?}"
            );
            let err = store
                .search(&p.vector, &VectorFilter::default(), 5)
                .await
                .expect_err("degenerate query vector must be refused");
            assert!(
                matches!(err, StoreError::InvalidInput(_)),
                "{what}: {err:?}"
            );
        }
        assert_eq!(
            VectorStore::count(&*store).await.unwrap(),
            0,
            "nothing stored"
        );
        // A tiny but non-zero vector is fine.
        let mut tiny = vpoint(3, now, "tiny");
        tiny.vector = vec![1e-20; EMBEDDING_DIM];
        store.upsert(vec![tiny.clone()]).await.unwrap();
        let hits = store
            .search(&tiny.vector, &VectorFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(hits[0].id, 3);
        store.close().await.unwrap();
    });
}

/// The hourly checkpoint is PASSIVE: a reader holding an old snapshot does
/// not make maintenance (and with it the single writer) wait for the 5 s
/// busy timeout, as `wal_checkpoint(TRUNCATE)` would.
#[test]
fn maintenance_does_not_wait_for_readers() {
    let dir = temp_dir("passive-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        store.insert_batch(&crash_batch(0, 100)).await.unwrap();
        // A reader inside a read transaction, pinned to the current snapshot.
        let reader = raw_conn(&path);
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM logs", [], |r| r.get(0))
            .unwrap();
        store.insert_batch(&crash_batch(1, 100)).await.unwrap();

        let started = Instant::now();
        store
            .maintenance(&MaintenancePolicy::default())
            .await
            .unwrap();
        let took = started.elapsed();
        reader.execute_batch("COMMIT").unwrap();
        assert!(
            took < Duration::from_secs(3),
            "maintenance waited {took:?} for a reader"
        );
        store.close().await.unwrap();
    });
}

// ---------------------------------------------------------------------------
// Buckets before 1970, embedding dedup (lite.md 4.7)
// ---------------------------------------------------------------------------

#[test]
fn buckets_align_to_the_epoch_before_1970_too() {
    let dir = temp_dir("epoch-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let at = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap();
        store
            .insert_batch(&[
                // Bucket [-300 s, 0): two errors.
                entry(at(-300_000), LogLevel::Error, "api", "a"),
                entry(at(-1), LogLevel::Error, "api", "b"),
                // Bucket [0, 300 s): one error.
                entry(at(0), LogLevel::Error, "api", "c"),
                // Bucket [-600 s, -300 s): one error.
                entry(at(-300_001), LogLevel::Error, "api", "d"),
            ])
            .await
            .unwrap();
        let stats = store
            .bucket_stats(&BucketQuery {
                service: "api".into(),
                metric: Metric::ErrorCount,
                since: at(-1_000_000),
                bucket_secs: 300,
                skip_zero_buckets: false,
            })
            .await
            .unwrap();
        assert_eq!(stats.buckets, 3);
        assert!((stats.avg - 4.0 / 3.0).abs() < 1e-9, "{stats:?}");
        store.close().await.unwrap();
    });
}

/// The ingest flow of lite.md 4.7 against this store: repeats of a message
/// pattern map to one `dedup_id` point (often above i64::MAX), found by
/// `existing_ids` and counted up by `touch`.
#[test]
fn embedding_dedup_flow() {
    let dir = temp_dir("dedup-");
    let path = dir.path().join("stratum.db");
    runtime().block_on(async {
        let store = open(&path).await;
        let t0 = Utc::now();
        let first = "connection to 10.0.0.7:5432 refused after 3 retries";
        let again = "connection to 10.0.0.9:5432 refused after 5 retries";
        let id = logai_embed::dedup_id("api", LogLevel::Error, first);
        assert_eq!(id, logai_embed::dedup_id("api", LogLevel::Error, again));

        let mut p = vpoint(id, t0, first);
        p.payload.log_id = Uuid::new_v4();
        store.upsert(vec![p.clone()]).await.unwrap();

        // Second log of the same pattern: known id, so touch instead of embed.
        let later_log = Uuid::new_v4();
        let ids = store.existing_ids(&[id, id ^ 1]).await.unwrap();
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec![id]);
        store
            .touch(vec![VectorTouch {
                id,
                log_id: later_log,
                timestamp: t0 + chrono::Duration::seconds(5),
                add_occurrences: 1,
            }])
            .await
            .unwrap();
        let hits = store
            .search(&p.vector, &VectorFilter::default(), 1)
            .await
            .unwrap();
        assert_eq!(hits[0].id, id);
        assert_eq!(hits[0].payload.occurrences, 2);
        assert_eq!(hits[0].payload.log_id, later_log);
        assert_eq!(hits[0].payload.message, first, "first message is kept");

        // Dedup off: one point per log, id from the log UUID.
        let log = Uuid::new_v4();
        let pid = logai_embed::point_id_for_log(log);
        store.upsert(vec![vpoint(pid, t0, "single")]).await.unwrap();
        assert!(store.existing_ids(&[pid]).await.unwrap().contains(&pid));
        store.close().await.unwrap();
    });
}
