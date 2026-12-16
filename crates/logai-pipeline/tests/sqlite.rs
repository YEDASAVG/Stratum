//! The Lite setup end to end: ChannelSink -> IngestWorker -> SqliteStore
//! (logs and deduplicated vectors in one file), then shutdown and reopen.

mod common;

use std::time::Duration;

use common::{entry, fast};
use logai_core::{LogLevel, LogSink};
use logai_embed::Embedder;
use logai_pipeline::{ChannelSink, IngestConfig, IngestWorker, ingest_channel};
use logai_store::{LogQuery, LogStore, Metric, VectorFilter, VectorStore};
use logai_store_lite::{SqliteConfig, SqliteStore};
use tokio_util::sync::CancellationToken;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lite_pipeline_on_sqlite_stores_everything_and_dedups_vectors() {
    let dir = tempfile::Builder::new()
        .prefix("pipeline-sqlite-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let path = dir.path().join("stratum.db");
    let store = SqliteStore::open(SqliteConfig::new(&path)).await.unwrap();
    LogStore::ensure_ready(store.as_ref()).await.unwrap();
    VectorStore::ensure_ready(store.as_ref()).await.unwrap();

    let (tx, rx) = ingest_channel(10_000);
    let mut cfg = fast(IngestConfig::lite());
    cfg.touch_interval = Duration::from_millis(100);
    let worker = IngestWorker::new(store.clone(), store.clone(), Embedder::fake(), cfg);
    let metrics = worker.metrics();
    let token = CancellationToken::new();
    let handle = tokio::spawn(worker.run(rx, token.clone()));

    // HTTP-style sink and collector-style sink on the same queue.
    let http = ChannelSink::new(tx.clone(), Some(Duration::from_secs(2)));
    let collector = ChannelSink::new(tx, None);
    let patterns = [
        ("db", LogLevel::Error, "connection to 10.1.2.3:5432 refused"),
        ("api", LogLevel::Warn, "request 42 took 1500 ms"),
        ("api", LogLevel::Info, "user 7 logged in"),
        ("worker", LogLevel::Error, "job 0xdeadbeef01 failed"),
    ];
    let mut sent = 0;
    for round in 0..50 {
        let batch: Vec<_> = (0..100)
            .map(|i| {
                let (svc, lvl, msg) = patterns[i % patterns.len()];
                // Same pattern, different numbers.
                let msg = msg.replace("42", &(round * 100 + i).to_string());
                entry(svc, lvl, &msg)
            })
            .collect();
        sent += batch.len();
        if round % 2 == 0 {
            http.send(batch).await.unwrap();
        } else {
            collector.send(batch).await.unwrap();
        }
    }
    // Shut down right away: the drain stores everything still queued.
    token.cancel();
    handle.await.unwrap().unwrap();
    let m = metrics.snapshot();
    assert_eq!(m.stored, sent as u64);
    assert_eq!(m.store_dropped, 0);
    store.close().await.unwrap();
    drop(store);

    // Everything is on disk after a reopen.
    let store = SqliteStore::open(SqliteConfig::new(&path)).await.unwrap();
    let stats = store.stats(chrono::Utc::now()).await.unwrap();
    assert_eq!(stats.total_logs, sent as u64);
    assert_eq!(
        store.services().await.unwrap(),
        vec!["api".to_string(), "db".to_string(), "worker".to_string()]
    );
    let rows = store
        .query(&LogQuery {
            text: Some("refused".into()),
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1000,
        "keyword search finds them (clamped to 1000)"
    );
    let db_rows = store
        .metric_value("db", Metric::LogVolume, chrono::DateTime::UNIX_EPOCH)
        .await
        .unwrap();
    assert_eq!(db_rows as usize, sent / 4);

    // One vector per pattern; together they stand for every embedded log.
    assert_eq!(VectorStore::count(store.as_ref()).await.unwrap(), 4);
    let probe = Embedder::fake()
        .embed_query("connection refused")
        .await
        .unwrap();
    let hits = store
        .search(&probe, &VectorFilter::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 4);
    let occurrences: u64 = hits.iter().map(|h| h.payload.occurrences).sum();
    assert_eq!(occurrences + m.embed_dropped, sent as u64, "{m:?}");
    assert_eq!(hits[0].payload.service, "db");
    store.close().await.unwrap();
}
