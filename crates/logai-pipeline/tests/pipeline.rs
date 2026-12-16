//! IngestWorker and ChannelSink behaviour (lite.md sections 5.2, 5.3 and the
//! P6 acceptance list), on `MemoryStore` and `Embedder::fake()`.

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::*;
use logai_core::{LogLevel, LogSink, SinkError};
use logai_embed::{EmbedState, Embedder};
use logai_pipeline::{
    ChannelSink, IngestConfig, IngestWorker, PipelineError, ingest_channel, retention_loop,
};
use logai_store::memory::MemoryStore;
use logai_store::{LogStore, VectorStore};
use tokio_util::sync::CancellationToken;

type RunHandle = tokio::task::JoinHandle<Result<(), PipelineError>>;

fn start(
    logs: Arc<dyn LogStore>,
    vectors: Arc<dyn VectorStore>,
    embedder: Arc<Embedder>,
    cfg: IngestConfig,
    capacity: usize,
) -> (
    tokio::sync::mpsc::Sender<logai_core::LogEntry>,
    Arc<logai_pipeline::IngestMetrics>,
    CancellationToken,
    RunHandle,
) {
    let (tx, rx) = ingest_channel(capacity);
    let worker = IngestWorker::new(logs, vectors, embedder, cfg);
    let metrics = worker.metrics();
    let token = CancellationToken::new();
    let handle = tokio::spawn(worker.run(rx, token.clone()));
    (tx, metrics, token, handle)
}

#[tokio::test]
async fn stores_every_entry_and_makes_one_vector_per_log_in_full_mode() {
    let logs = FaultyLogStore::new();
    let vectors = CountingVectorStore::new();
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        vectors.clone(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    let sent = entries(1200, "full");
    for chunk in sent.chunks(300) {
        sink.send(chunk.to_vec()).await.unwrap();
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() == 1200
        })
        .await,
        "every log gets its own vector"
    );
    token.cancel();
    handle.await.unwrap().unwrap();

    assert_eq!(logs.count().await, 1200);
    assert!(logs.calls().iter().all(|&n| n <= 512), "batch_max honoured");
    let m = metrics.snapshot();
    assert_eq!(m.received, 1200);
    assert_eq!(m.stored, 1200);
    assert_eq!(m.embedded, 1200);
    assert_eq!(m.store_dropped, 0);
    assert_eq!(m.embed_dropped, 0);
    // Full mode never needs existence checks or touches.
    assert_eq!(vectors.existing_calls.load(Ordering::SeqCst), 0);
    assert_eq!(vectors.touch_calls.load(Ordering::SeqCst), 0);
    let hit = vectors.all_points().await;
    let point = hit.iter().find(|h| h.payload.log_id == sent[0].id).unwrap();
    assert_eq!(point.id, logai_embed::point_id_for_log(sent[0].id));
    assert_eq!(point.payload.occurrences, 1);
    assert_eq!(point.payload.message, sent[0].message);
}

#[tokio::test]
async fn store_stage_retries_unavailable_without_losing_or_duplicating_entries() {
    let logs = FaultyLogStore::new();
    logs.unavailable_next.store(4, Ordering::SeqCst);
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    let sent = entries(300, "retry");
    ChannelSink::new(tx, None).send(sent.clone()).await.unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 300
        })
        .await,
        "all entries stored after the store comes back"
    );
    token.cancel();
    handle.await.unwrap().unwrap();

    let m = metrics.snapshot();
    assert_eq!(m.store_errors, 4);
    assert_eq!(m.stored, 300);
    assert_eq!(m.store_dropped, 0);
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert_eq!(ids.len(), 300);
    assert_eq!(logs.stored_ids().len(), 300, "no row stored twice");
    assert!(sent.iter().all(|e| ids.contains(&e.id)));
    // Unavailable never triggers row-by-row inserts.
    assert!(logs.calls().iter().all(|&n| n > 1));
}

#[tokio::test]
async fn long_outage_backs_up_to_the_sources_and_loses_nothing() {
    let logs = FaultyLogStore::new();
    logs.down.store(true, Ordering::SeqCst);
    let mut cfg = fast(IngestConfig::full());
    cfg.batch_max = 10;
    let (tx, metrics, token, handle) =
        start(logs.clone(), MemoryStore::new(), Embedder::fake(), cfg, 20);
    let sink = ChannelSink::new(tx, Some(Duration::from_millis(200)));

    // The worker holds one batch of 10, the queue holds 20 more.
    let mut accepted = Vec::new();
    let mut refused = 0;
    for i in 0..10 {
        let batch = entries(5, &format!("outage{i}"));
        match sink.send(batch.clone()).await {
            Ok(()) => accepted.extend(batch),
            Err(SinkError::Full) => refused += 1,
            Err(e) => panic!("unexpected {e}"),
        }
    }
    assert!(refused > 0, "a full queue answers Full");
    // The worker holds one batch (5 or 10, depending on what arrived while
    // it lingered) and the queue holds 20 more.
    assert!(
        (25..=30).contains(&accepted.len()),
        "accepted {}",
        accepted.len()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(logs.count().await, 0);

    logs.down.store(false, Ordering::SeqCst);
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == accepted.len()
        })
        .await,
        "everything accepted during the outage is stored afterwards"
    );
    sink.send(entries(5, "after")).await.unwrap();
    let total = accepted.len() + 5;
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == total
        })
        .await
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(accepted.iter().all(|e| ids.contains(&e.id)));
    assert_eq!(metrics.snapshot().store_dropped, 0);
}

#[tokio::test]
async fn poison_row_is_isolated_and_only_it_is_dropped() {
    let logs = FaultyLogStore::new();
    *logs.poison.lock().unwrap() = Some("POISON".into());
    let vectors = CountingVectorStore::new();
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        vectors.clone(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    let mut batch = entries(10, "good");
    let poison = entry("api", LogLevel::Error, "this row is POISON");
    batch.insert(4, poison.clone());
    ChannelSink::new(tx, None)
        .send(batch.clone())
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 10
        })
        .await
    );
    token.cancel();
    handle.await.unwrap().unwrap();

    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(!ids.contains(&poison.id));
    assert!(
        batch
            .iter()
            .filter(|e| e.id != poison.id)
            .all(|e| ids.contains(&e.id))
    );
    // Three whole-batch attempts, then one call per row.
    let calls = logs.calls();
    assert_eq!(&calls[..3], &[11, 11, 11]);
    assert_eq!(calls[3..].len(), 11);
    assert!(calls[3..].iter().all(|&n| n == 1));
    let m = metrics.snapshot();
    assert_eq!(m.stored, 10);
    assert_eq!(m.store_dropped, 1);
    assert_eq!(m.store_errors, 4);
    // The dropped row gets no vector; the stored ones do.
    assert!(
        eventually(Duration::from_secs(2), || async {
            vectors.inner.count().await.unwrap() == 10
        })
        .await
    );
}

#[tokio::test]
async fn store_refusing_every_write_holds_the_logs_instead_of_dropping_them() {
    // A quota or read-only user: every insert is `Backend`, whatever the
    // rows. That is not a bad row, so nothing may be dropped.
    let logs = FaultyLogStore::new();
    logs.backend_next.store(u32::MAX, Ordering::SeqCst);
    let mut cfg = fast(IngestConfig::full());
    cfg.batch_max = 16;
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let sent = entries(2000, "refused");
    ChannelSink::new(tx, None).send(sent.clone()).await.unwrap();
    // Rows are tried alone until twice `batch_max` distinct rows were all
    // rejected: most likely the store refuses writes. The logs are held
    // (visible in `store_held`) and the queue pushes back on senders.
    assert!(
        eventually(Duration::from_secs(5), || async {
            metrics.snapshot().store_held >= 32
        })
        .await,
        "{:?}",
        metrics.snapshot()
    );
    let single_rows = || logs.calls().iter().filter(|&&n| n == 1).count();
    let before = single_rows();
    let held_before = metrics.snapshot().store_held;
    assert!(
        before <= 3 + 32 + 20,
        "about 32 distinct rows tried alone, not the whole queue: {before}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let m = metrics.snapshot();
    assert_eq!(m.stored, 0, "{m:?}");
    assert_eq!(m.store_dropped, 0, "held, not dropped: {m:?}");
    let more = single_rows() - before;
    assert!(
        more <= 15,
        "past the cap, one row per retry (20 ms here) checks for recovery: {more}"
    );
    // Each of those is a fresh queue row (the queue is not empty), so the
    // held rows grow by one per round, not by the whole queue.
    assert!(
        m.store_held >= held_before && m.store_held - held_before <= 15,
        "held rows grow by at most one per round: {held_before} -> {m:?}"
    );
    // Every row taken is held (one may be in flight while the snapshot is
    // read).
    assert!(
        m.received >= m.store_held && m.received - m.store_held <= 1,
        "every row taken is held: {m:?}"
    );

    // The store accepts writes again: everything is stored, once.
    logs.backend_next.store(0, Ordering::SeqCst);
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 2000
        })
        .await,
        "{:?}",
        metrics.snapshot()
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert_eq!(ids.len(), 2000);
    assert_eq!(logs.stored_ids().len(), 2000, "no row stored twice");
    assert!(sent.iter().all(|e| ids.contains(&e.id)));
    let m = metrics.snapshot();
    assert_eq!(m.store_dropped, 0);
    assert_eq!(m.stored, 2000);
    assert_eq!(m.received, 2000);
    assert_eq!(m.store_held, 0);
}

#[tokio::test]
async fn lone_bad_row_is_held_until_good_rows_show_the_store_works() {
    let logs = FaultyLogStore::new();
    *logs.poison.lock().unwrap() = Some("POISON".into());
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    let poison = entry("api", LogLevel::Error, "lone POISON row");
    sink.send(vec![poison.clone()]).await.unwrap();
    // Alone, a rejected row cannot be told apart from a store that
    // refuses everything: it is held.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(metrics.snapshot().store_dropped, 0);
    assert_eq!(logs.count().await, 0);

    let good = entries(5, "after the bad row");
    sink.send(good.clone()).await.unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            metrics.snapshot().store_dropped == 1
        })
        .await,
        "{:?}",
        metrics.snapshot()
    );
    assert!(eventually(Duration::from_secs(5), || async { logs.count().await == 5 }).await);
    token.cancel();
    handle.await.unwrap().unwrap();
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(!ids.contains(&poison.id));
    assert!(good.iter().all(|e| ids.contains(&e.id)));
    let m = metrics.snapshot();
    assert_eq!(m.stored, 5);
    assert_eq!(m.received, 6);
}

#[tokio::test]
async fn full_batch_of_bad_rows_does_not_stall_ingest() {
    // Every row of a full batch is bad, the store works: the rows tried
    // alone are all rejected and none of the batch can be stored. Fresh
    // rows from the queue show that the store works, so the bad rows are
    // dropped and the good logs behind them flow.
    let logs = FaultyLogStore::new();
    *logs.poison.lock().unwrap() = Some("POISON".into());
    let mut cfg = fast(IngestConfig::full());
    cfg.batch_max = 8;
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let mut sent: Vec<_> = (0..8)
        .map(|i| entry("api", LogLevel::Error, &format!("bad POISON row {i}")))
        .collect();
    let good = entries(20, "behind the bad rows");
    sent.extend(good.iter().cloned());
    ChannelSink::new(tx, None).send(sent).await.unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 20
        })
        .await,
        "the good logs behind a full batch of bad rows are stored: {:?}",
        metrics.snapshot()
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(good.iter().all(|e| ids.contains(&e.id)));
    assert_eq!(logs.stored_ids().len(), 20, "no row stored twice");
    let m = metrics.snapshot();
    assert_eq!(m.store_dropped, 8, "only the bad rows are dropped: {m:?}");
    assert_eq!(m.stored, 20);
    assert_eq!(m.received, 28);
    assert_eq!(m.store_held, 0, "nothing is held any more");
}

#[tokio::test]
async fn burst_of_bad_rows_beyond_the_hold_cap_does_not_stall_ingest() {
    // More bad rows in a row than the hold cap (2 x batch_max = 8 here),
    // the store works. Once the cap is reached the worker still tries one
    // fresh queue row per round, so it reaches the good logs, sees the
    // store work, drops only the bad rows and flows again on its own.
    let logs = FaultyLogStore::new();
    *logs.poison.lock().unwrap() = Some("POISON".into());
    let mut cfg = fast(IngestConfig::full());
    cfg.batch_max = 4;
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let mut sent: Vec<_> = (0..14)
        .map(|i| entry("api", LogLevel::Error, &format!("bad POISON row {i}")))
        .collect();
    let good = entries(10, "behind a long run of bad rows");
    sent.extend(good.iter().cloned());
    ChannelSink::new(tx, None).send(sent).await.unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 10
        })
        .await,
        "the good logs behind more bad rows than the hold cap are stored: {:?}",
        metrics.snapshot()
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(good.iter().all(|e| ids.contains(&e.id)));
    assert_eq!(logs.stored_ids().len(), 10, "no row stored twice");
    let m = metrics.snapshot();
    assert_eq!(m.store_dropped, 14, "only the bad rows are dropped: {m:?}");
    assert_eq!(m.stored, 10);
    assert_eq!(m.received, 24);
    assert_eq!(m.store_held, 0, "nothing is held any more");
}

#[tokio::test]
async fn fewer_than_three_backend_errors_keep_the_batch_whole() {
    let logs = FaultyLogStore::new();
    logs.backend_next.store(2, Ordering::SeqCst);
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    ChannelSink::new(tx, None)
        .send(entries(20, "transient"))
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 20
        })
        .await
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    assert_eq!(logs.calls(), vec![20, 20, 20]);
    assert_eq!(metrics.snapshot().store_dropped, 0);
}

#[tokio::test]
async fn unavailable_between_backend_errors_never_drops_rows() {
    // Backend, Unavailable, Backend, Backend: the run of Backend errors is
    // broken by the outage, so the batch is not split.
    let logs = FaultyLogStore::new();
    logs.script.lock().unwrap().extend("BUBB".chars());
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    ChannelSink::new(tx, None)
        .send(entries(5, "mixed"))
        .await
        .unwrap();
    assert!(eventually(Duration::from_secs(5), || async { logs.count().await == 5 }).await);
    token.cancel();
    handle.await.unwrap().unwrap();
    assert_eq!(logs.calls(), vec![5, 5, 5, 5, 5], "never split");
    assert_eq!(metrics.snapshot().store_dropped, 0);
    assert_eq!(metrics.snapshot().store_errors, 4);
}

#[tokio::test]
async fn embed_queue_full_never_blocks_storage() {
    // A model that never finishes loading: embed_batch waits forever.
    let embedder = Embedder::fake();
    embedder.fake_set_state(EmbedState::Loading);
    let logs = FaultyLogStore::new();
    let vectors = CountingVectorStore::new();
    let mut cfg = fast(IngestConfig::full());
    cfg.embed_queue = 8;
    cfg.embed_batch = 4;
    cfg.embed_drain_timeout = Duration::from_millis(200);
    let (tx, metrics, token, handle) =
        start(logs.clone(), vectors.clone(), embedder.clone(), cfg, 10_000);
    let sink = ChannelSink::new(tx, Some(Duration::from_secs(2)));
    let started = Instant::now();
    for i in 0..20 {
        sink.send(entries(100, &format!("noembed{i}")))
            .await
            .unwrap();
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 2000
        })
        .await,
        "storage keeps going while embedding is stuck"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    let m = metrics.snapshot();
    assert_eq!(m.stored, 2000);
    assert!(m.embed_dropped >= 2000 - 8 - 4, "{m:?}");
    assert_eq!(vectors.upsert_calls.load(Ordering::SeqCst), 0);

    // When the model becomes ready the queued entries are embedded.
    embedder.fake_set_state(EmbedState::Ready);
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() > 0
        })
        .await
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let m = metrics.snapshot();
    assert_eq!(m.embedded + m.embed_dropped, 2000, "{m:?}");
}

#[tokio::test]
async fn blocked_vector_store_never_blocks_storage_and_shutdown_is_bounded() {
    let logs = FaultyLogStore::new();
    let vectors = CountingVectorStore::new();
    vectors.blocked.send_replace(true);
    let mut cfg = fast(IngestConfig::lite());
    cfg.embed_queue = 16;
    cfg.embed_drain_timeout = Duration::from_millis(300);
    let (tx, metrics, token, handle) =
        start(logs.clone(), vectors.clone(), Embedder::fake(), cfg, 10_000);
    let sink = ChannelSink::new(tx, Some(Duration::from_secs(2)));
    for i in 0..10 {
        sink.send(entries(100, &format!("vecblock{i}")))
            .await
            .unwrap();
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            logs.count().await == 1000
        })
        .await
    );
    let started = Instant::now();
    token.cancel();
    handle.await.unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "a stuck embed stage is cut off after embed_drain_timeout"
    );
    assert!(metrics.snapshot().embed_dropped > 0);
}

#[tokio::test]
async fn dedup_creates_one_vector_per_pattern_and_throttles_touches() {
    let vectors = CountingVectorStore::new();
    let mut cfg = fast(IngestConfig::lite());
    cfg.touch_interval = Duration::from_secs(3600);
    let (tx, metrics, token, handle) = start(
        MemoryStore::new(),
        vectors.clone(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    // 30 rounds of the same two patterns (numbers differ, so the messages
    // differ but normalize to the same text).
    let mut last_conn = None;
    for round in 0..30 {
        let a = entry(
            "db",
            LogLevel::Error,
            &format!("connection to 10.0.0.{round}:5432 refused after {round} ms"),
        );
        let b = entry("api", LogLevel::Warn, &format!("slow request id {round}"));
        last_conn = Some(a.clone());
        sink.send(vec![a.clone(), a, b]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            metrics.snapshot().embedded + metrics.snapshot().embed_skipped_duplicate == 90
        })
        .await
    );
    // Inside the interval nothing is touched; repeats wait in the cache.
    assert_eq!(vectors.touch_calls.load(Ordering::SeqCst), 0);
    assert_eq!(vectors.upserted_points.load(Ordering::SeqCst), 2);
    assert_eq!(vectors.inner.count().await.unwrap(), 2);

    token.cancel();
    handle.await.unwrap().unwrap();
    // Shutdown flushes the pending repeats in one call.
    assert_eq!(vectors.touch_calls.load(Ordering::SeqCst), 1);
    let points = vectors.all_points().await;
    let total: u64 = points.iter().map(|p| p.payload.occurrences).sum();
    assert_eq!(total, 90);
    let conn = points.iter().find(|p| p.payload.service == "db").unwrap();
    assert_eq!(conn.payload.occurrences, 60);
    assert_eq!(
        conn.payload.message,
        "connection to 10.0.0.0:5432 refused after 0 ms"
    );
    let last = last_conn.unwrap();
    assert_eq!(conn.payload.log_id, last.id, "newest log wins");
    assert_eq!(
        conn.id,
        logai_embed::dedup_id("db", LogLevel::Error, &last.message)
    );
    let m = metrics.snapshot();
    assert_eq!(m.embedded, 2);
    assert_eq!(m.embed_skipped_duplicate, 88);
}

#[tokio::test]
async fn dedup_touches_are_sent_at_most_once_per_interval() {
    let vectors = CountingVectorStore::new();
    let mut cfg = fast(IngestConfig::lite());
    cfg.touch_interval = Duration::from_millis(200);
    cfg.embed_batch = 1;
    let (tx, metrics, token, handle) = start(
        MemoryStore::new(),
        vectors.clone(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    let started = Instant::now();
    let mut sent = 0u64;
    while started.elapsed() < Duration::from_millis(1000) {
        sink.send(vec![entry(
            "web",
            LogLevel::Info,
            &format!("GET /health {sent}"),
        )])
        .await
        .unwrap();
        sent += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            let m = metrics.snapshot();
            m.embedded + m.embed_skipped_duplicate == sent
        })
        .await
    );
    let during = vectors.touch_calls.load(Ordering::SeqCst);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    assert!(sent > 50, "sent {sent}");
    assert!(
        during >= 2,
        "touches do happen while repeats arrive: {during}"
    );
    assert!(
        during <= elapsed_ms / 200 + 2,
        "at most one touch per 200 ms: {during} touches in {elapsed_ms} ms"
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let points = vectors.all_points().await;
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].payload.occurrences, sent, "no repeat is lost");
}

#[tokio::test]
async fn dedup_touches_existing_vectors_instead_of_embedding_again() {
    let vectors = CountingVectorStore::new();
    // A vector from an earlier run of the process.
    let old = entry("db", LogLevel::Error, "disk 1 is full");
    let id = logai_embed::dedup_id(&old.service, old.level, &old.message);
    let vector = Embedder::fake().embed_query("x").await.unwrap();
    vectors
        .inner
        .upsert(vec![logai_store::VectorPoint {
            id,
            vector,
            payload: logai_store::VectorPayload {
                log_id: old.id,
                service: old.service.clone(),
                level: old.level,
                message: old.message.clone(),
                timestamp: old.timestamp,
                occurrences: 7,
            },
        }])
        .await
        .unwrap();

    let (tx, metrics, token, handle) = start(
        MemoryStore::new(),
        vectors.clone(),
        Embedder::fake(),
        fast(IngestConfig::lite()),
        10_000,
    );
    let new = entry("db", LogLevel::Error, "disk 2 is full");
    ChannelSink::new(tx, None)
        .send(vec![
            new.clone(),
            entry("db", LogLevel::Error, "disk 3 is full"),
        ])
        .await
        .unwrap();
    token.cancel();
    handle.await.unwrap().unwrap();
    assert_eq!(vectors.upsert_calls.load(Ordering::SeqCst), 0);
    let points = vectors.all_points().await;
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].payload.occurrences, 9);
    assert_eq!(points[0].payload.message, "disk 1 is full");
    assert_eq!(metrics.snapshot().embed_skipped_duplicate, 2);
}

#[tokio::test]
async fn dedup_embeds_a_pattern_again_after_its_vector_was_deleted() {
    // Retention (or the Lite vector cap) deletes a vector the seen cache
    // still remembers. The next repeat must create it again, not touch
    // a point that is gone.
    let vectors = CountingVectorStore::new();
    let mut cfg = fast(IngestConfig::lite());
    cfg.touch_interval = Duration::from_millis(50);
    let (tx, metrics, token, handle) = start(
        MemoryStore::new(),
        vectors.clone(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    let message = "disk full on node 7";
    sink.send(vec![entry("db", LogLevel::Error, message)])
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() == 1
        })
        .await
    );
    let cutoff = chrono::Utc::now() + chrono::Duration::minutes(1);
    VectorStore::delete_older_than(vectors.inner.as_ref(), cutoff)
        .await
        .unwrap();
    assert_eq!(vectors.inner.count().await.unwrap(), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;

    for _ in 0..5 {
        sink.send(vec![entry("db", LogLevel::Error, message)])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() == 1
        })
        .await,
        "the pattern has a vector again: {:?}",
        metrics.snapshot()
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    let points = vectors.all_points().await;
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].payload.message, message);
    assert_eq!(
        points[0].payload.occurrences, 5,
        "the repeats since the delete"
    );
    let m = metrics.snapshot();
    assert_eq!(m.embedded, 2, "{m:?}");
    assert_eq!(m.stale_vectors, 1, "{m:?}");
    assert_eq!(m.embed_dropped, 0, "{m:?}");
}

#[tokio::test]
async fn dedup_timer_flush_forgets_patterns_whose_vector_is_gone() {
    // The repeat arrives inside the touch interval, so it waits in the
    // cache; the timer flush finds the point gone and forgets the pattern,
    // so the next repeat is embedded again.
    let vectors = CountingVectorStore::new();
    let mut cfg = fast(IngestConfig::lite());
    cfg.touch_interval = Duration::from_millis(300);
    let (tx, metrics, token, handle) = start(
        MemoryStore::new(),
        vectors.clone(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    let sink = ChannelSink::new(tx, None);
    let message = "cache miss for key 1";
    sink.send(vec![entry("web", LogLevel::Warn, message)])
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() == 1
        })
        .await
    );
    let cutoff = chrono::Utc::now() + chrono::Duration::minutes(1);
    VectorStore::delete_older_than(vectors.inner.as_ref(), cutoff)
        .await
        .unwrap();
    sink.send(vec![entry("web", LogLevel::Warn, message)])
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            metrics.snapshot().stale_vectors == 1
        })
        .await,
        "{:?}",
        metrics.snapshot()
    );
    sink.send(vec![entry("web", LogLevel::Warn, message)])
        .await
        .unwrap();
    assert!(
        eventually(Duration::from_secs(5), || async {
            vectors.inner.count().await.unwrap() == 1
        })
        .await,
        "{:?}",
        metrics.snapshot()
    );
    token.cancel();
    handle.await.unwrap().unwrap();
    assert_eq!(metrics.snapshot().embedded, 2);
}

#[tokio::test]
async fn drain_on_shutdown_stores_every_queued_entry() {
    let logs = FaultyLogStore::new();
    let (tx, rx) = ingest_channel(10_000);
    let sink = ChannelSink::new(tx, Some(Duration::from_secs(2)));
    let sent = entries(5000, "drain");
    for chunk in sent.chunks(1000) {
        sink.send(chunk.to_vec()).await.unwrap();
    }
    // Shutdown is requested before the worker has taken anything.
    let token = CancellationToken::new();
    token.cancel();
    let worker = IngestWorker::new(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
    );
    let metrics = worker.metrics();
    worker.run(rx, token).await.unwrap();

    assert_eq!(logs.count().await, 5000);
    let ids: HashSet<_> = logs.stored_ids().into_iter().collect();
    assert!(sent.iter().all(|e| ids.contains(&e.id)));
    assert_eq!(metrics.snapshot().stored, 5000);
    // The queue is closed now.
    assert!(matches!(
        sink.send(entries(1, "late")).await,
        Err(SinkError::Closed)
    ));
}

#[tokio::test]
async fn drain_waits_out_a_short_outage_during_shutdown() {
    let logs = FaultyLogStore::new();
    logs.down.store(true, Ordering::SeqCst);
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        10_000,
    );
    ChannelSink::new(tx, None)
        .send(entries(700, "shortoutage"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    token.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    logs.down.store(false, Ordering::SeqCst);
    handle.await.unwrap().unwrap();
    assert_eq!(logs.count().await, 700);
    assert_eq!(metrics.snapshot().store_dropped, 0);
}

#[tokio::test]
async fn drain_gives_up_after_drain_timeout_and_reports_the_loss() {
    let logs = FaultyLogStore::new();
    logs.down.store(true, Ordering::SeqCst);
    let mut cfg = fast(IngestConfig::full());
    cfg.drain_timeout = Duration::from_millis(300);
    cfg.batch_max = 100;
    let (tx, metrics, token, handle) = start(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        cfg,
        10_000,
    );
    ChannelSink::new(tx, None)
        .send(entries(250, "lost"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    token.cancel();
    let result = handle.await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    match result {
        Err(PipelineError::DrainTimedOut(n)) => assert_eq!(n, 250),
        other => panic!("expected DrainTimedOut, got {other:?}"),
    }
    assert_eq!(metrics.snapshot().store_dropped, 250);
}

#[tokio::test]
async fn closed_store_stops_the_worker_with_an_error() {
    struct ClosedStore;
    #[async_trait::async_trait]
    impl LogStore for ClosedStore {
        fn backend_name(&self) -> &'static str {
            "closed"
        }
        async fn ensure_ready(&self) -> logai_store::StoreResult<()> {
            Ok(())
        }
        async fn insert_batch(&self, _: &[logai_core::LogEntry]) -> logai_store::StoreResult<()> {
            Err(logai_store::StoreError::Closed)
        }
        async fn query(
            &self,
            _: &logai_store::LogQuery,
        ) -> logai_store::StoreResult<Vec<logai_store::LogRow>> {
            Ok(vec![])
        }
        async fn services(&self) -> logai_store::StoreResult<Vec<String>> {
            Ok(vec![])
        }
        async fn stats(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> logai_store::StoreResult<logai_store::LogStats> {
            Ok(Default::default())
        }
        async fn metric_value(
            &self,
            _: &str,
            _: logai_store::Metric,
            _: chrono::DateTime<chrono::Utc>,
        ) -> logai_store::StoreResult<f64> {
            Ok(0.0)
        }
        async fn bucket_stats(
            &self,
            _: &logai_store::BucketQuery,
        ) -> logai_store::StoreResult<logai_store::BucketStats> {
            Ok(Default::default())
        }
        async fn delete_older_than(
            &self,
            _: chrono::DateTime<chrono::Utc>,
        ) -> logai_store::StoreResult<u64> {
            Ok(0)
        }
    }
    let (tx, _metrics, _token, handle) = start(
        Arc::new(ClosedStore),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
        100,
    );
    ChannelSink::new(tx, None)
        .send(entries(3, "closed"))
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(PipelineError::StoreClosed(3))));
}

// ---- ChannelSink -------------------------------------------------------

#[tokio::test]
async fn sink_answers_full_after_its_wait_when_the_queue_stays_full() {
    let (tx, mut rx) = ingest_channel(10);
    let sink = ChannelSink::new(tx, Some(Duration::from_secs(2)));
    sink.send(entries(6, "a")).await.unwrap();
    assert_eq!(sink.queued(), 6);

    let started = Instant::now();
    let result = sink.send(entries(5, "b")).await;
    let waited = started.elapsed();
    assert!(matches!(result, Err(SinkError::Full)), "{result:?}");
    assert!(
        waited >= Duration::from_millis(1950) && waited < Duration::from_secs(3),
        "waited {waited:?}"
    );
    // All or nothing: the refused batch left no entries behind.
    assert_eq!(sink.queued(), 6);
    assert_eq!(rx.len(), 6);

    // Room appears while a send waits: it goes through.
    let waiter = {
        let sink = sink.clone();
        tokio::spawn(async move { sink.send(entries(5, "c")).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut got = Vec::new();
    rx.recv_many(&mut got, 3).await;
    waiter.await.unwrap().unwrap();
    assert_eq!(rx.len(), 8);
}

#[tokio::test]
async fn sink_without_wait_waits_as_long_as_needed() {
    let (tx, mut rx) = ingest_channel(4);
    let sink = ChannelSink::new(tx, None);
    sink.send(entries(4, "fill")).await.unwrap();
    let waiter = {
        let sink = sink.clone();
        tokio::spawn(async move { sink.send(entries(2, "later")).await })
    };
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!waiter.is_finished(), "still waiting after more than 2 s");
    let mut got = Vec::new();
    rx.recv_many(&mut got, 2).await;
    waiter.await.unwrap().unwrap();
    assert_eq!(rx.len(), 4);
}

#[tokio::test]
async fn sink_rejects_batches_larger_than_the_queue_and_accepts_empty_ones() {
    let (tx, rx) = ingest_channel(10);
    let sink = ChannelSink::new(tx, Some(Duration::from_secs(2)));
    assert!(matches!(
        sink.send(entries(11, "big")).await,
        Err(SinkError::TooLarge(11))
    ));
    sink.send(Vec::new()).await.unwrap();
    assert_eq!(rx.len(), 0);
    assert_eq!(sink.capacity(), 10);
}

#[tokio::test]
async fn sink_answers_closed_after_shutdown_even_for_waiting_senders() {
    let (tx, rx) = ingest_channel(2);
    // A second sender, as the API and the collector each hold their own.
    let tx2 = tx.clone();
    let sink = ChannelSink::new(tx, None);
    sink.send(entries(2, "fill")).await.unwrap();
    let waiter = {
        let sink = sink.clone();
        tokio::spawn(async move { sink.send(entries(1, "w")).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The worker closes the queue on shutdown and drains it.
    let token = CancellationToken::new();
    token.cancel();
    let logs = FaultyLogStore::new();
    let worker = IngestWorker::new(
        logs.clone(),
        MemoryStore::new(),
        Embedder::fake(),
        fast(IngestConfig::full()),
    );
    worker.run(rx, token).await.unwrap();
    assert_eq!(logs.count().await, 2);
    assert!(matches!(waiter.await.unwrap(), Err(SinkError::Closed)));
    assert!(matches!(
        sink.send(entries(1, "x")).await,
        Err(SinkError::Closed)
    ));
    let timed = ChannelSink::new(tx2, Some(Duration::from_secs(2)));
    assert!(matches!(
        timed.send(entries(1, "y")).await,
        Err(SinkError::Closed)
    ));
}

// ---- retention ---------------------------------------------------------

#[tokio::test]
async fn retention_loop_deletes_old_logs_and_vectors_until_shutdown() {
    let store = MemoryStore::new();
    let mut old = entry("api", LogLevel::Info, "old");
    old.timestamp = chrono::Utc::now() - chrono::Duration::days(10);
    let fresh = entry("api", LogLevel::Info, "fresh");
    store.insert_batch(&[old.clone(), fresh]).await.unwrap();
    let vector = Embedder::fake().embed_query("old").await.unwrap();
    store
        .upsert(vec![logai_store::VectorPoint {
            id: 1,
            vector,
            payload: logai_store::VectorPayload {
                log_id: old.id,
                service: "api".into(),
                level: LogLevel::Info,
                message: "old".into(),
                timestamp: old.timestamp,
                occurrences: 1,
            },
        }])
        .await
        .unwrap();
    let token = CancellationToken::new();
    let task = tokio::spawn(retention_loop(
        store.clone(),
        store.clone(),
        chrono::Duration::days(7),
        Duration::from_secs(3600),
        token.clone(),
    ));
    assert!(
        eventually(Duration::from_secs(2), || async {
            store.stats(chrono::Utc::now()).await.unwrap().total_logs == 1
        })
        .await
    );
    assert_eq!(VectorStore::count(store.as_ref()).await.unwrap(), 0);
    token.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}
