//! Collector tests C1 to C10 (design doc section 11, P3) against a fake
//! Docker API served by axum on a unix socket. No real Docker daemon.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use common::*;
use logai_collector::{
    CollectMode, Collector, CollectorConfig, CollectorError, CollectorState, LogLevel,
    StatusHandle, read_checkpoints,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(10);

struct Running {
    shutdown: CancellationToken,
    status: StatusHandle,
    task: JoinHandle<Result<(), CollectorError>>,
}

impl Running {
    async fn stop(self) -> Result<(), CollectorError> {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(20), self.task)
            .await
            .expect("collector stops in time")
            .expect("collector task did not panic")
    }
}

fn spawn(cfg: CollectorConfig, sink: Arc<RecordingSink>) -> Running {
    let collector = Collector::new(cfg, sink);
    let status = collector.status();
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(collector.run(shutdown.clone()));
    Running {
        shutdown,
        status,
        task,
    }
}

fn ns(t: DateTime<Utc>) -> i64 {
    t.timestamp_nanos_opt().unwrap()
}

fn at(base: DateTime<Utc>, nanos: i64) -> DateTime<Utc> {
    base + chrono::Duration::nanoseconds(nanos)
}

async fn wait_running(status: &StatusHandle) {
    wait_until(WAIT, || status.state() == CollectorState::Running)
        .await
        .expect("collector reaches Running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c01_discovery_service_naming_stream_field_and_docker_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let web_ts = at(t, 123_456_789);
    let db_ts = at(t, 1_000_000_001);
    let plain_ts = at(t, 2_999_999_999);
    fake.add(
        FakeContainer::new(&cid(1), "proj-web-1")
            .label("stratum.service", "custom")
            .label("com.docker.compose.service", "web")
            .line(1, web_ts, "hello from web"),
    );
    fake.add(
        FakeContainer::new(&cid(2), "proj-db-1")
            .label("com.docker.compose.service", "db")
            .line(2, db_ts, "db complains on stderr"),
    );
    fake.add(FakeContainer::new(&cid(3), "plain-name").line(1, plain_ts, "plain says hi"));
    // Not running: not followed.
    let mut stopped = FakeContainer::new(&cid(4), "stopped").line(1, t, "old");
    stopped.running = false;
    fake.add(stopped);

    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    let entries = sink.wait_for(3, WAIT).await;
    assert_eq!(entries.len(), 3, "{:?}", sink.messages());
    wait_running(&run.status).await;
    assert_eq!(run.status.snapshot().containers, 3);

    let by_msg = |m: &str| entries.iter().find(|e| e.message == m).unwrap().clone();
    let web = by_msg("hello from web");
    assert_eq!(web.service, "custom");
    assert_eq!(field(&web, "container"), Some("proj-web-1"));
    assert_eq!(field(&web, "stream"), Some("stdout"));
    assert_eq!(web.timestamp, web_ts);
    assert_eq!(ns(web.timestamp) % 1_000_000_000, 123_456_789);
    assert_eq!(web.level, LogLevel::Info);

    let db = by_msg("db complains on stderr");
    assert_eq!(db.service, "db");
    assert_eq!(field(&db, "stream"), Some("stderr"));
    assert_eq!(db.timestamp, db_ts);

    let plain = by_msg("plain says hi");
    assert_eq!(plain.service, "plain-name");
    assert_eq!(field(&plain, "container"), Some("plain-name"));
    assert_eq!(plain.timestamp, plain_ts);

    // Follow request shape; a first-seen container starts at StartedAt.
    let req = &fake.log_requests(&cid(1))[0];
    assert_eq!(req.param("follow").as_deref(), Some("true"));
    assert_eq!(req.param("timestamps").as_deref(), Some("true"));
    assert_eq!(req.param("stdout").as_deref(), Some("true"));
    assert_eq!(req.param("stderr").as_deref(), Some("true"));
    let started = (t - chrono::Duration::seconds(60)).timestamp().to_string();
    assert_eq!(req.param("since"), Some(started));
    assert!(fake.log_requests(&cid(4)).is_empty());

    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c02_multiplexed_frames_split_and_reassembled() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let ts = |n: i64| docker_ts(at(t, n));
    fake.add(
        FakeContainer::new(&cid(1), "app")
            // Several lines in one frame.
            .frame(1, &format!("{} out one\n{} out two\n", ts(1), ts(2)))
            // A stdout line split across two frames, with a stderr frame between.
            .frame(1, &format!("{} split ", ts(3)))
            .frame(2, &format!("{} [ERROR] err line\n", ts(4)))
            .frame(1, "line\n")
            // A partial line at the end of the stream.
            .frame(1, &format!("{} partial tail", ts(5)))
            .closed_stream(),
    );

    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    let entries = sink.wait_for(5, WAIT).await;
    // The stream ended while the container still runs, so the follower is
    // restarted after 1 s; nothing may be read twice.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert!(
        fake.log_requests(&cid(1)).len() >= 2,
        "follower was restarted"
    );
    assert_eq!(sink.entries().len(), 5, "{:?}", sink.messages());

    let got: Vec<(String, String)> = entries
        .iter()
        .map(|e| (field(e, "stream").unwrap().to_string(), e.message.clone()))
        .collect();
    let want = [
        ("stdout", "out one"),
        ("stdout", "out two"),
        ("stderr", "[ERROR] err line"),
        ("stdout", "split line"),
        ("stdout", "partial tail"),
    ];
    for (stream, msg) in want {
        assert!(
            got.contains(&(stream.to_string(), msg.to_string())),
            "missing {stream} {msg:?} in {got:?}"
        );
    }
    let err = entries
        .iter()
        .find(|e| e.message.ends_with("err line"))
        .unwrap();
    assert_eq!(err.level, LogLevel::Error);
    let split = entries.iter().find(|e| e.message == "split line").unwrap();
    assert_eq!(split.timestamp, at(t, 3));

    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c03_tty_container_raw_stream() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let ts = |n: i64| docker_ts(at(t, n));
    fake.add(
        FakeContainer::new(&cid(1), "shell")
            .tty()
            .raw(&format!("{} tty one\r\n{} tty t", ts(1), ts(2)))
            .raw("wo\r\n")
            .raw(&format!("{} [warn] tty three\r\n", ts(3))),
    );

    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    let entries = sink.wait_for(3, WAIT).await;
    let msgs: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(msgs, vec!["tty one", "tty two", "[warn] tty three"]);
    assert!(entries.iter().all(|e| field(e, "stream") == Some("tty")));
    assert_eq!(entries[1].timestamp, at(t, 2));
    assert_eq!(entries[2].level, LogLevel::Warn);

    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c04_ignore_label_and_labeled_mode() {
    let t = base_time();

    // Mode all: everything except stratum.ignore=true.
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    fake.add(FakeContainer::new(&cid(1), "normal").line(1, t, "from normal"));
    fake.add(
        FakeContainer::new(&cid(2), "noisy")
            .label("stratum.ignore", "true")
            .line(1, t, "from noisy"),
    );
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    sink.wait_for(1, WAIT).await;
    wait_running(&run.status).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sink.messages(), vec!["from normal"]);
    assert!(fake.log_requests(&cid(2)).is_empty());
    run.stop().await.unwrap();
    fake.assert_only_gets();

    // Mode labeled: only stratum.collect=true, and ignore still wins.
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    fake.add(FakeContainer::new(&cid(1), "unlabeled").line(1, t, "from unlabeled"));
    fake.add(
        FakeContainer::new(&cid(2), "opted-in")
            .label("stratum.collect", "true")
            .line(1, t, "from opted-in"),
    );
    fake.add(
        FakeContainer::new(&cid(3), "both")
            .label("stratum.collect", "true")
            .label("stratum.ignore", "true")
            .line(1, t, "from both"),
    );
    let mut cfg = config(&fake.host(), dir.path().join("state.json"));
    cfg.mode = CollectMode::Labeled;
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(cfg, sink.clone());
    sink.wait_for(1, WAIT).await;
    wait_running(&run.status).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sink.messages(), vec!["from opted-in"]);
    assert!(fake.log_requests(&cid(1)).is_empty());
    assert!(fake.log_requests(&cid(3)).is_empty());
    assert_eq!(run.status.snapshot().containers, 1);
    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c05_self_exclusion_by_configured_id() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    fake.add(FakeContainer::new(&cid(1), "stratum").line(1, t, "own output"));
    fake.add(FakeContainer::new(&cid(2), "other").line(1, t, "other output"));
    let mut cfg = config(&fake.host(), dir.path().join("state.json"));
    // A short id (prefix), as HOSTNAME or `docker ps` would show it.
    cfg.self_container_id = Some(cid(1)[..12].to_string());
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(cfg, sink.clone());
    sink.wait_for(1, WAIT).await;
    wait_running(&run.status).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sink.messages(), vec!["other output"]);
    assert!(fake.log_requests(&cid(1)).is_empty());
    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c06_start_die_destroy_events() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(config(&fake.host(), state_file.clone()), sink.clone());
    wait_running(&run.status).await;
    fake.wait_events_subscribed(WAIT).await;
    assert_eq!(run.status.snapshot().containers, 0);

    // `start` starts a follower.
    let id = cid(7);
    let mut c = FakeContainer::new(&id, "late");
    c.running = false;
    fake.add(c);
    fake.start_container(&id);
    fake.wait_for_request(&format!("/containers/{id}/logs"), WAIT)
        .await;
    let t = base_time();
    fake.push_line(&id, 1, at(t, 1_000), "first live line");
    fake.push_line(&id, 1, at(t, 2_000), "second live line");
    let entries = sink.wait_for(2, WAIT).await;
    assert_eq!(
        entries
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>(),
        vec!["first live line", "second live line"]
    );
    assert_eq!(run.status.snapshot().containers, 1);

    // `die` stops it and saves the checkpoint.
    fake.die(&id);
    wait_until(WAIT, || {
        read_checkpoints(&state_file).unwrap().get(&id) == Some(&ns(at(t, 2_000)))
    })
    .await
    .expect("checkpoint saved after die");
    wait_until(WAIT, || run.status.snapshot().containers == 0)
        .await
        .expect("follower stopped");

    // `destroy` removes it from the state file.
    fake.destroy(&id);
    wait_until(WAIT, || {
        !read_checkpoints(&state_file).unwrap().contains_key(&id)
    })
    .await
    .expect("checkpoint removed after destroy");

    run.stop().await.unwrap();
    assert!(read_checkpoints(&state_file).unwrap().is_empty());
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c07_restart_resumes_from_checkpoint_without_duplicates_or_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let id = cid(1);
    // Several lines inside the same second, and one in the second before.
    fake.add(
        FakeContainer::new(&id, "app")
            .line(1, at(t, -1), "line 0 (previous second)")
            .line(1, at(t, 1), "line 1")
            .line(2, at(t, 2), "line 2")
            .line(1, at(t, 500_000_000), "line 3"),
    );

    // First run reads lines 0 to 3, then shuts down cleanly.
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(config(&fake.host(), state_file.clone()), sink.clone());
    sink.wait_for(4, WAIT).await;
    run.stop().await.unwrap();
    assert_eq!(sink.entries().len(), 4);
    let saved = read_checkpoints(&state_file).unwrap();
    assert_eq!(saved.get(&id), Some(&ns(at(t, 500_000_000))));

    // More lines arrive while the collector is down, two in the same second
    // as the checkpoint.
    fake.push_line(&id, 1, at(t, 500_000_001), "line 4");
    fake.push_line(&id, 2, at(t, 900_000_000), "line 5");
    fake.push_line(&id, 1, at(t, 1_200_000_000), "line 6");

    let sink2 = Arc::new(RecordingSink::default());
    let run2 = spawn(config(&fake.host(), state_file.clone()), sink2.clone());
    sink2.wait_for(3, WAIT).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // `since` is the floor of the checkpoint in seconds: the fake sends lines
    // 1 to 6, the collector drops 1 to 3 by their nanosecond timestamps.
    let reqs = fake.log_requests(&id);
    let last = reqs.last().unwrap();
    assert_eq!(last.param("since"), Some(t.timestamp().to_string()));
    assert_eq!(sink2.messages(), vec!["line 4", "line 5", "line 6"]);
    run2.stop().await.unwrap();
    assert_eq!(
        read_checkpoints(&state_file).unwrap().get(&id),
        Some(&ns(at(t, 1_200_000_000)))
    );
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c08_rate_limit_caps_a_burst_and_reports_drops_once() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let mut c = FakeContainer::new(&cid(1), "noisy").closed_stream();
    // 10,000 lines, 100 per frame.
    for f in 0..100i64 {
        let mut payload = String::new();
        for l in 0..100i64 {
            let n = f * 100 + l;
            payload.push_str(&format!("{} line {n}\n", docker_ts(at(t, n * 1_000))));
        }
        c = c.frame(1, &payload);
    }
    fake.add(c);

    let (rate, burst) = (50u32, 100u32);
    let mut cfg = config(&fake.host(), dir.path().join("state.json"));
    cfg.rate_per_sec = rate;
    cfg.burst = burst;
    let sink = Arc::new(RecordingSink::default());
    let started = Instant::now();
    let run = spawn(cfg, sink.clone());
    let is_report = |e: &logai_collector::LogEntry| e.message.starts_with("stratum: dropped");
    wait_until(WAIT, || sink.entries().iter().any(is_report))
        .await
        .expect("a dropped-lines entry");
    let elapsed = started.elapsed().as_secs_f64();
    // Let a follower restart happen too: it must not report again.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let entries = sink.entries();
    let reports: Vec<_> = entries.iter().filter(|e| is_report(e)).collect();
    let kept = entries.len() - reports.len();
    assert_eq!(reports.len(), 1, "exactly one dropped-lines entry");
    let max_kept = f64::from(burst) + f64::from(rate) * elapsed;
    assert!(
        (kept as f64) <= max_kept + 1.0,
        "kept {kept} lines, limit {max_kept:.1} after {elapsed:.2}s"
    );
    assert!(kept >= burst as usize);
    let report = reports[0];
    let dropped = 10_000 - kept as u64;
    assert_eq!(
        report.message,
        format!("stratum: dropped {dropped} lines from noisy (rate limit)")
    );
    assert_eq!(report.level, LogLevel::Warn);
    assert_eq!(
        report.fields.get("dropped_lines").and_then(|v| v.as_u64()),
        Some(dropped)
    );
    let status = run.status.snapshot();
    assert_eq!(status.lines_dropped_rate_limit, dropped);
    assert_eq!(status.lines_sent, entries.len() as u64);

    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c09_fake_server_fails_on_any_non_get_request() {
    // The guard itself works: a POST is recorded as a violation.
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let docker = bollard::Docker::connect_with_host(&fake.host()).unwrap();
    let _ = docker
        .stop_container(
            "abc",
            None::<bollard::query_parameters::StopContainerOptions>,
        )
        .await;
    let v = fake.violations();
    assert_eq!(v.len(), 1, "{v:?}");
    assert!(v[0].starts_with("POST /containers/abc/stop"), "{v:?}");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fake.assert_only_gets())).is_err()
    );

    // A full collector session (discovery, logs, events, die, destroy,
    // shutdown) sends GET requests only.
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    fake.add(FakeContainer::new(&cid(1), "a").line(1, t, "a1"));
    fake.add(
        FakeContainer::new(&cid(2), "b")
            .tty()
            .raw(&format!("{} b1\r\n", docker_ts(t))),
    );
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    sink.wait_for(2, WAIT).await;
    fake.wait_events_subscribed(WAIT).await;
    let mut late = FakeContainer::new(&cid(3), "c");
    late.running = false;
    fake.add(late);
    fake.start_container(&cid(3));
    fake.wait_for_request(&format!("/containers/{}/logs", cid(3)), WAIT)
        .await;
    fake.push_line(&cid(3), 1, at(t, 5), "c1");
    sink.wait_for(3, WAIT).await;
    fake.die(&cid(1));
    fake.destroy(&cid(1));
    tokio::time::sleep(Duration::from_millis(200)).await;
    run.stop().await.unwrap();

    let reqs = fake.requests();
    let paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    for expected in ["/version", "/containers/json", "/events"] {
        assert!(paths.contains(&expected), "{paths:?}");
    }
    assert!(paths.iter().any(|p| p.ends_with("/logs")));
    assert!(paths.iter().any(|p| p.starts_with("/containers/")
        && p.ends_with("/json")
        && *p != "/containers/json"));
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c10_socket_missing_unavailable_then_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("docker.sock");
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(
        config(
            &format!("unix://{}", sock.display()),
            dir.path().join("state.json"),
        ),
        sink.clone(),
    );
    wait_until(WAIT, || run.status.state() == CollectorState::Unavailable)
        .await
        .expect("Unavailable while the socket is missing");
    let status = run.status.snapshot();
    assert!(status.last_error.is_some(), "{status:?}");
    // Still retrying, still unavailable a moment later.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(run.status.state(), CollectorState::Unavailable);

    // The socket appears: the collector recovers on its own.
    let fake = FakeDocker::start(&sock).await;
    fake.add(FakeContainer::new(&cid(1), "web").line(1, base_time(), "back online"));
    let entries = sink.wait_for(1, Duration::from_secs(15)).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].message, "back online");
    wait_running(&run.status).await;
    let status = run.status.snapshot();
    assert_eq!(status.last_error, None);
    assert_eq!(status.containers, 1);

    let status = run.status.clone();
    run.stop().await.unwrap();
    assert_eq!(status.state(), CollectorState::Stopped);
    fake.assert_only_gets();
}

/// Decrements `n` if it is above zero; true when it did. A plain
/// compare-exchange loop (works on every Rust version, unlike the renamed
/// `fetch_update`).
fn take_one(n: &std::sync::atomic::AtomicUsize) -> bool {
    use std::sync::atomic::Ordering;
    let mut current = n.load(Ordering::SeqCst);
    while current > 0 {
        match n.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
    false
}

/// Fails the first `fail` sends with the given error, then records.
struct FlakySink {
    fail: std::sync::atomic::AtomicUsize,
    closed: bool,
    inner: RecordingSink,
}

#[async_trait::async_trait]
impl logai_collector::LogSink for FlakySink {
    async fn send(
        &self,
        entries: Vec<logai_collector::LogEntry>,
    ) -> Result<(), logai_collector::SinkError> {
        if self.closed {
            return Err(logai_collector::SinkError::Closed);
        }
        if take_one(&self.fail) {
            return Err(logai_collector::SinkError::Unavailable("busy".into()));
        }
        self.inner.send(entries).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sink_unavailable_is_retried_without_loss_or_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let t = base_time();
    let mut c = FakeContainer::new(&cid(1), "app");
    for i in 0..50 {
        c = c.line(1, at(t, i), &format!("line {i}"));
    }
    fake.add(c);
    let sink = Arc::new(FlakySink {
        fail: std::sync::atomic::AtomicUsize::new(2),
        closed: false,
        inner: RecordingSink::default(),
    });
    let collector = Collector::new(
        config(&fake.host(), dir.path().join("state.json")),
        sink.clone(),
    );
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(collector.run(shutdown.clone()));
    let entries = sink.inner.wait_for(50, WAIT).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(entries.len(), 50);
    let want: Vec<String> = (0..50).map(|i| format!("line {i}")).collect();
    assert_eq!(sink.inner.messages(), want);
    shutdown.cancel();
    task.await.unwrap().unwrap();
    assert_eq!(
        read_checkpoints(&dir.path().join("state.json"))
            .unwrap()
            .get(&cid(1)),
        Some(&ns(at(t, 49)))
    );
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sink_closed_stops_the_collector_without_moving_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    fake.add(FakeContainer::new(&cid(1), "app").line(1, base_time(), "x"));
    let sink = Arc::new(FlakySink {
        fail: std::sync::atomic::AtomicUsize::new(0),
        closed: true,
        inner: RecordingSink::default(),
    });
    let collector = Collector::new(config(&fake.host(), dir.path().join("state.json")), sink);
    let status = collector.status();
    let result = tokio::time::timeout(WAIT, collector.run(CancellationToken::new()))
        .await
        .expect("collector stops on its own");
    assert!(
        matches!(result, Err(CollectorError::SinkClosed)),
        "{result:?}"
    );
    assert_eq!(status.state(), CollectorState::Stopped);
    assert!(
        read_checkpoints(&dir.path().join("state.json"))
            .unwrap()
            .is_empty()
    );
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_events_keep_backing_off_instead_of_reconnecting_every_second() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    fake.reject_events(true);
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(config(&fake.host(), dir.path().join("state.json")), sink);
    // Backoff 1 s, 2 s, 4 s: sessions start at about 0, 1, 3 and 7 s. Before
    // the fix every successful /version reset it, giving one cycle a second.
    tokio::time::sleep(Duration::from_millis(6000)).await;
    let versions = fake.count_requests("/version");
    assert!(
        (2..=4).contains(&versions),
        "{versions} /version calls in 6 s"
    );
    let status = run.status.snapshot();
    assert_eq!(status.state, CollectorState::Unavailable);
    let err = status.last_error.unwrap_or_default();
    assert!(err.contains("event stream"), "{err}");
    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clock_jump_checkpoint_ahead_of_now_resumes_from_now_without_skipping() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let id = cid(1);
    let now = Utc::now();
    // The checkpoint is a day ahead (the clock jumped back since it was saved).
    let ahead = ns(now + chrono::Duration::days(1));
    logai_collector::write_checkpoints(
        &state_file,
        &std::collections::BTreeMap::from([(id.clone(), ahead)]),
    )
    .unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    let mut c =
        FakeContainer::new(&id, "app").line(1, now + chrono::Duration::seconds(2), "fresh line");
    c.started_at = now - chrono::Duration::seconds(10);
    fake.add(c);
    let sink = Arc::new(RecordingSink::default());
    let started = Utc::now();
    let run = spawn(config(&fake.host(), state_file), sink.clone());
    sink.wait_for(1, WAIT).await;
    assert_eq!(sink.messages(), vec!["fresh line"]);
    let since: i64 = fake.log_requests(&id)[0]
        .param("since")
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        since <= Utc::now().timestamp(),
        "since {since} is in the future"
    );
    assert!(since >= started.timestamp() - 1);
    run.stop().await.unwrap();
    fake.assert_only_gets();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clock_jump_lines_older_than_checkpoint_after_a_newer_line_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("state.json");
    let id = cid(1);
    let t = base_time();
    logai_collector::write_checkpoints(
        &state_file,
        &std::collections::BTreeMap::from([(id.clone(), ns(at(t, 500)))]),
    )
    .unwrap();
    let fake = FakeDocker::start(&dir.path().join("docker.sock")).await;
    fake.add(
        FakeContainer::new(&id, "app")
            .line(1, at(t, 100), "already sent")
            .line(1, at(t, 500), "already sent too")
            .line(1, at(t, 900), "new line")
            // Docker's clock jumped back: older timestamp, but a new line.
            .line(1, at(t, 200), "after the jump"),
    );
    let sink = Arc::new(RecordingSink::default());
    let run = spawn(config(&fake.host(), state_file), sink.clone());
    sink.wait_for(2, WAIT).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(sink.messages(), vec!["new line", "after the jump"]);
    run.stop().await.unwrap();
    fake.assert_only_gets();
}
