//! Acceptance tests for `stratum serve` (lite.md section 11, P6): the whole
//! Lite process in-process, with a temporary data directory, the collector
//! off, `Embedder::fake()` and no LLM calls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use logai_embed::Embedder;
use logai_pipeline::CancellationToken;
use logai_rag::RagConfig;
use logai_store::memory::MemoryStore;
use logai_store::{
    BucketQuery, BucketStats, LogEntry, LogQuery, LogRow, LogStats, LogStore, Metric, StoreResult,
    VectorStore,
};
use reqwest::StatusCode;
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE, HOST, LOCATION, RETRY_AFTER, WWW_AUTHENTICATE};
use serde_json::{Value, json};
use stratum::{BoxError, Overrides, ServeConfig};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Server {
    base: String,
    port: u16,
    token: CancellationToken,
    task: Option<JoinHandle<Result<(), BoxError>>>,
}

impl Server {
    /// Starts `stratum serve` with `vars` on top of the test defaults.
    async fn start(data_dir: &Path, vars: &[(&str, &str)], overrides: Overrides) -> Self {
        let mut map: HashMap<String, String> = HashMap::from([
            ("STRATUM_DATA_DIR".into(), data_dir.display().to_string()),
            ("STRATUM_COLLECT".into(), "off".into()),
            (
                "STRATUM_WEB_DIR".into(),
                data_dir.join("no-web").display().to_string(),
            ),
        ]);
        for (k, v) in vars {
            map.insert(k.to_string(), v.to_string());
        }
        let cfg = ServeConfig::from_lookup(&|name| map.get(name).cloned()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let overrides = Overrides {
            embedder: Some(overrides.embedder.unwrap_or_else(Embedder::fake)),
            // Nothing listens there; no test asks the LLM anything.
            rag: Some(RagConfig {
                ollama_url: "http://127.0.0.1:9".into(),
                ..RagConfig::default()
            }),
            listener: Some(listener),
            notifier_env: Some(Arc::new(|_: &str| None)),
            ..overrides
        };
        let token = CancellationToken::new();
        let task = tokio::spawn(stratum::serve(cfg, overrides, token.clone()));
        let server = Self {
            base: format!("http://127.0.0.1:{port}"),
            port,
            token,
            task: Some(task),
        };
        server.wait_healthy().await;
        server
    }

    async fn wait_healthy(&self) {
        let client = client();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(r) = client.get(self.url("/health")).send().await
                && r.status() == StatusCode::OK
            {
                return;
            }
            assert!(Instant::now() < deadline, "server did not become healthy");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Waits for `serve` to end on its own (no token), within `within`.
    async fn exited_by_itself(mut self, within: Duration) -> Result<(), BoxError> {
        let task = self.task.take().unwrap();
        tokio::time::timeout(within, task)
            .await
            .expect("serve did not stop by itself")
            .expect("serve task panicked")
    }

    /// Graceful shutdown through the token; returns what `serve` returned.
    async fn stop(mut self) -> Result<(), BoxError> {
        self.token.cancel();
        let task = self.task.take().unwrap();
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("serve did not stop within 30 s")
            .expect("serve task panicked")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.token.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

fn batch(service: &str, start: usize, n: usize) -> Value {
    Value::Array(
        (start..start + n)
            .map(|i| {
                json!({
                    "message": format!("request {i} handled by worker"),
                    "service": service,
                    "level": if i % 10 == 0 { "error" } else { "info" },
                })
            })
            .collect(),
    )
}

async fn post_batch(server: &Server, body: &Value) -> reqwest::Response {
    client()
        .post(server.url("/api/logs/batch"))
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn get_json(server: &Server, path: &str) -> Value {
    let r = client().get(server.url(path)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK, "{path}");
    r.json().await.unwrap()
}

async fn wait_for_total(server: &Server, want: u64, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        let stats = get_json(server, "/api/stats").await;
        if stats["total_logs"].as_u64() == Some(want) {
            return stats;
        }
        assert!(
            Instant::now() < deadline,
            "total_logs is {} after {within:?}, want {want}",
            stats["total_logs"]
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Ingest, read back, shutdown, restart
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thousand_entries_are_readable_within_five_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &[], Overrides::default()).await;

    let started = Instant::now();
    let r = post_batch(&server, &batch("checkout", 0, 1000)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"accepted": 1000}));

    // Readable from /api/logs/recent within 5 s (the route returns at most 500).
    let deadline = started + Duration::from_secs(5);
    loop {
        let recent = get_json(&server, "/api/logs/recent?limit=500&service=checkout").await;
        if recent.as_array().unwrap().len() == 500 {
            break;
        }
        assert!(Instant::now() < deadline, "logs not readable within 5 s");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stats = wait_for_total(
        &server,
        1000,
        deadline.saturating_duration_since(Instant::now()),
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(stats["error_count"], 100);
    assert_eq!(stats["services_count"], 1);
    assert_eq!(stats["mode"], "lite");
    assert_eq!(stats["log_backend"], "sqlite");
    assert_eq!(stats["vector_backend"], "sqlite-vec");

    // A keyword search through the store's FTS index.
    let hit = get_json(&server, "/api/logs/recent?q=request%20999").await;
    assert!(
        hit.as_array()
            .unwrap()
            .iter()
            .any(|r| r["message"] == "request 999 handled by worker")
    );

    let status = get_json(&server, "/api/status").await;
    assert_eq!(status["mode"], "lite");
    assert_eq!(status["embedding"]["state"], "ready");
    assert_eq!(status["queue"]["capacity"], 10_000);
    assert_eq!(status["ingest"]["received"], 1000);
    assert_eq!(status["ingest"]["stored"], 1000);
    assert_eq!(status["collector"]["state"], "off");
    assert_eq!(status["anomaly"]["state"], "running");
    assert_eq!(status["storage"]["retention_days"], 7);
    assert_eq!(status["storage"]["vector_cap"], 200_000);
    assert!(status["storage"]["db_bytes"].as_u64().unwrap() > 0);
    for key in ["uptime_secs", "version"] {
        assert!(status.get(key).is_some(), "{key} missing");
    }

    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_entries_survive_shutdown_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &[], Overrides::default()).await;
    for i in 0..5 {
        let r = post_batch(&server, &batch("billing", i * 1000, 1000)).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    // Shut down right away: whatever is still queued must be drained.
    server.stop().await.unwrap();
    assert!(dir.path().join("stratum.db").is_file());

    let server = Server::start(dir.path(), &[], Overrides::default()).await;
    let stats = get_json(&server, "/api/stats").await;
    assert_eq!(stats["total_logs"], 5000, "{stats}");
    server.stop().await.unwrap();
}

// ---------------------------------------------------------------------------
// Backpressure
// ---------------------------------------------------------------------------

/// A log store whose inserts never finish, like a disk that hangs.
struct BlockedStore(Arc<MemoryStore>);

#[async_trait]
impl LogStore for BlockedStore {
    fn backend_name(&self) -> &'static str {
        "blocked"
    }
    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }
    async fn insert_batch(&self, _entries: &[LogEntry]) -> StoreResult<()> {
        std::future::pending().await
    }
    async fn query(&self, q: &LogQuery) -> StoreResult<Vec<LogRow>> {
        LogStore::query(self.0.as_ref(), q).await
    }
    async fn services(&self) -> StoreResult<Vec<String>> {
        self.0.services().await
    }
    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        self.0.stats(now).await
    }
    async fn metric_value(&self, s: &str, m: Metric, since: DateTime<Utc>) -> StoreResult<f64> {
        self.0.metric_value(s, m, since).await
    }
    async fn bucket_stats(&self, q: &BucketQuery) -> StoreResult<BucketStats> {
        self.0.bucket_stats(q).await
    }
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        LogStore::delete_older_than(self.0.as_ref(), cutoff).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_queue_answers_503_with_retry_after_after_about_two_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let memory = MemoryStore::new();
    let logs: Arc<dyn LogStore> = Arc::new(BlockedStore(memory.clone()));
    let vectors: Arc<dyn VectorStore> = memory;
    let server = Server::start(
        dir.path(),
        &[("STRATUM_QUEUE_CAPACITY", "10")],
        Overrides {
            stores: Some((logs, vectors)),
            ..Overrides::default()
        },
    )
    .await;

    // The worker takes one batch off the queue (up to 512 entries, collected
    // for 200 ms) and hangs in the store; then the queue fills. Each request
    // carries 10 entries (the whole queue).
    let mut accepted = 0;
    let refused = loop {
        let t = Instant::now();
        let r = post_batch(&server, &batch("api", accepted * 10, 10)).await;
        if r.status() == StatusCode::OK {
            accepted += 1;
            assert!(accepted <= 60, "the queue never filled");
            continue;
        }
        break (r, t.elapsed());
    };
    let (r, waited) = refused;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()[RETRY_AFTER], "5");
    assert!(
        waited >= Duration::from_millis(1900) && waited < Duration::from_secs(4),
        "answered after {waited:?}, want about 2 s"
    );
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"], "ingest queue is full, retry later");

    // More than the queue can ever hold is 413 at once.
    let r = post_batch(&server, &batch("api", 0, 11)).await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let status = get_json(&server, "/api/status").await;
    assert_eq!(status["queue"]["capacity"], 10);
    assert_eq!(status["queue"]["depth"], 10);
    // The store never finishes, so the drain cannot succeed; dropping the
    // server aborts it.
}

/// A log store whose inserts panic, like a bug in a backend.
struct PanickingStore(Arc<MemoryStore>);

#[async_trait]
impl LogStore for PanickingStore {
    fn backend_name(&self) -> &'static str {
        "panicking"
    }
    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }
    async fn insert_batch(&self, _entries: &[LogEntry]) -> StoreResult<()> {
        panic!("test store panics on insert");
    }
    async fn query(&self, q: &LogQuery) -> StoreResult<Vec<LogRow>> {
        LogStore::query(self.0.as_ref(), q).await
    }
    async fn services(&self) -> StoreResult<Vec<String>> {
        self.0.services().await
    }
    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        self.0.stats(now).await
    }
    async fn metric_value(&self, s: &str, m: Metric, since: DateTime<Utc>) -> StoreResult<f64> {
        self.0.metric_value(s, m, since).await
    }
    async fn bucket_stats(&self, q: &BucketQuery) -> StoreResult<BucketStats> {
        self.0.bucket_stats(q).await
    }
    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        LogStore::delete_older_than(self.0.as_ref(), cutoff).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_ingest_worker_stops_serve_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let memory = MemoryStore::new();
    let logs: Arc<dyn LogStore> = Arc::new(PanickingStore(memory.clone()));
    let vectors: Arc<dyn VectorStore> = memory;
    let server = Server::start(
        dir.path(),
        &[],
        Overrides {
            stores: Some((logs, vectors)),
            ..Overrides::default()
        },
    )
    .await;
    let r = post_batch(&server, &batch("api", 0, 1)).await;
    assert_eq!(r.status(), StatusCode::OK);
    // The worker panics on the insert; serve must notice and stop by
    // itself with an error, so the process exits non-zero.
    let err = server
        .exited_by_itself(Duration::from_secs(30))
        .await
        .expect_err("serve must fail when the ingest worker dies");
    assert!(err.to_string().contains("ingest worker"), "{err}");
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

fn basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_key_everything_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &[], Overrides::default()).await;
    let r = client().get(server.url("/api/stats")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = client().get(server.url("/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_a_key_basic_auth_and_x_api_key_work_and_failures_are_limited() {
    let dir = tempfile::tempdir().unwrap();
    let key = "correct horse";
    let server = Server::start(dir.path(), &[("LOGAI_API_KEY", key)], Overrides::default()).await;
    let c = client();

    // /health is always open.
    let r = c.get(server.url("/health")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.text().await.unwrap(), "ok");

    // No credentials: 401 with a Basic challenge, for the API and for pages.
    for path in ["/api/stats", "/api/status", "/", "/logs/"] {
        let r = c.get(server.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
        let challenge = r.headers()[WWW_AUTHENTICATE].to_str().unwrap();
        assert!(
            challenge.starts_with("Basic realm=\"Stratum\""),
            "{challenge}"
        );
    }

    // X-API-Key and Basic (any user name) both work.
    let r = c
        .get(server.url("/api/stats"))
        .header("X-API-Key", key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    for user in ["admin", "", "anyone"] {
        let r = c
            .get(server.url("/api/stats"))
            .header("Authorization", basic(user, key))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "user {user:?}");
    }
    let r = c
        .post(server.url("/api/logs/batch"))
        .header("X-API-Key", key)
        .json(&batch("auth", 0, 1))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Wrong key: 401. Ten wrong attempts within a minute, then 429.
    for attempt in 1..=10 {
        let r = if attempt % 2 == 0 {
            c.get(server.url("/api/stats"))
                .header("X-API-Key", "wrong")
                .send()
                .await
                .unwrap()
        } else {
            c.get(server.url("/api/stats"))
                .header("Authorization", basic("admin", "wrong"))
                .send()
                .await
                .unwrap()
        };
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "attempt {attempt}");
        assert!(r.headers().contains_key(WWW_AUTHENTICATE));
    }
    let r = c
        .get(server.url("/api/stats"))
        .header("X-API-Key", "wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "11th failure");
    assert!(r.headers().contains_key(RETRY_AFTER));
    // While the address is blocked for wrong keys, the right key still
    // passes (a reverse proxy shares one address for every client), no
    // credentials still get the 401 prompt, and /health stays open.
    let r = c
        .get(server.url("/api/stats"))
        .header("X-API-Key", key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = c
        .get(server.url("/api/stats"))
        .header("Authorization", basic("admin", key))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = c.get(server.url("/api/stats")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = c
        .get(server.url("/api/stats"))
        .header("Authorization", basic("admin", "still wrong"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let r = c.get(server.url("/health")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_site_requests_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let web = fake_web_dir(dir.path());
    let server = Server::start(
        dir.path(),
        &[("STRATUM_WEB_DIR", web.to_str().unwrap())],
        Overrides::default(),
    )
    .await;
    let c = client();
    for site in ["cross-site", "same-site"] {
        let r = c
            .get(server.url("/api/stats"))
            .header("Sec-Fetch-Site", site)
            .header("Sec-Fetch-Mode", "cors")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{site}");
        let r = c
            .post(server.url("/api/logs/batch"))
            .header("Sec-Fetch-Site", site)
            .header("Sec-Fetch-Mode", "no-cors")
            .json(&batch("x", 0, 1))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{site} POST");
    }
    // Same origin and direct navigation are fine.
    for site in ["same-origin", "none"] {
        let r = c
            .get(server.url("/api/stats"))
            .header("Sec-Fetch-Site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{site}");
    }
    // A link from another site opens the dashboard page, but not the API
    // and not inside a frame.
    let nav = |path: &str, dest: &str| {
        c.get(server.url(path))
            .header("Sec-Fetch-Site", "cross-site")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Dest", dest)
    };
    assert_eq!(
        nav("/", "document").send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        nav("/", "iframe").send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        nav("/api/stats", "document").send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    // Scripts that send X-API-Key are not judged by Sec-Fetch-Site.
    let r = c
        .get(server.url("/api/stats"))
        .header("Sec-Fetch-Site", "cross-site")
        .header("X-API-Key", "anything")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "no key configured, so any key passes"
    );
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_allowlist_blocks_other_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(
        dir.path(),
        &[("STRATUM_ALLOWED_HOSTS", "stratum.lan, 127.0.0.1")],
        Overrides::default(),
    )
    .await;
    let c = client();
    let get = |host: String| c.get(server.url("/api/stats")).header(HOST, host);

    let r = get("evil.example".into()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: Value = r.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("host"));
    let r = get(format!("rebind.evil.example:{}", server.port))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    for host in [
        "stratum.lan".to_string(),
        format!("Stratum.LAN:{}", server.port),
        format!("127.0.0.1:{}", server.port),
        // localhost and IP addresses pass with any list.
        format!("localhost:{}", server.port),
        "192.168.1.20:3000".to_string(),
    ] {
        let r = get(host.clone()).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{host}");
    }
    // A list adds names; home-network names keep working next to it.
    let r = get("tower.lan".into()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // Docker probes /health with any host.
    let r = c
        .get(server.url("/health"))
        .header(HOST, "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_right_key_skips_the_host_rule() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(
        dir.path(),
        &[("LOGAI_API_KEY", "a-long-enough-test-key")],
        Overrides::default(),
    )
    .await;
    let c = client();
    let get = |host: &str| {
        c.get(server.url("/api/stats"))
            .header(HOST, host.to_string())
    };
    // A remote collector using a Tailscale or proxy name, with the key.
    for host in ["tower.tail1234.ts.net", "logs.example.com"] {
        let r = get(host)
            .header("X-API-Key", "a-long-enough-test-key")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{host}");
        let r = get(host)
            .basic_auth("stratum", Some("a-long-enough-test-key"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{host}");
    }
    // Without the key (what a DNS rebinding page has), the name is refused.
    let r = get("logs.example.com").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = get("logs.example.com")
        .header("X-API-Key", "wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_an_allowlist_only_local_host_names_are_served() {
    let dir = tempfile::tempdir().unwrap();
    let web = fake_web_dir(dir.path());
    let server = Server::start(
        dir.path(),
        &[("STRATUM_WEB_DIR", web.to_str().unwrap())],
        Overrides::default(),
    )
    .await;
    let c = client();
    let port = server.port;
    let get = |path: &str, host: String| c.get(server.url(path)).header(HOST, host);

    // The DNS rebinding attack: a page on evil.example whose name now
    // points at Stratum reads the API "same-origin".
    let r = get("/api/stats", format!("evil.example:{port}"))
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(
        r.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let body: Value = r.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("STRATUM_ALLOWED_HOSTS"),
        "{body}"
    );
    // Pages get a short HTML explanation.
    let r = get("/", "stratum.example.com".into()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(
        r.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(r.text().await.unwrap().contains("STRATUM_ALLOWED_HOSTS"));

    // Names a rebinding site cannot use are served.
    for host in [
        format!("127.0.0.1:{port}"),
        format!("[::1]:{port}"),
        format!("localhost:{port}"),
        "tower".to_string(),
        format!("unraid:{port}"),
        "nas.local".to_string(),
        "stratum.lan:3000".to_string(),
        "box.home.arpa".to_string(),
        "db.internal".to_string(),
    ] {
        let r = get("/api/stats", host.clone()).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{host}");
    }
    // /health stays open for any name.
    let r = get("/health", "evil.example".into()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    server.stop().await.unwrap();
}

// ---------------------------------------------------------------------------
// Static dashboard
// ---------------------------------------------------------------------------

/// The files a static dashboard build has, with marker contents.
fn fake_web_dir(base: &Path) -> PathBuf {
    let web = base.join("web");
    for (path, body) in [
        ("index.html", "<html>home page</html>"),
        ("logs/index.html", "<html>logs page</html>"),
        ("chat/index.html", "<html>chat page</html>"),
        ("404.html", "<html>custom not found page</html>"),
        ("_next/static/chunks/app-1234.js", "console.log(1)"),
        ("favicon.ico", "icon"),
    ] {
        let file = web.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    web
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn static_dashboard_is_served_with_cache_rules() {
    let dir = tempfile::tempdir().unwrap();
    let web = fake_web_dir(dir.path());
    let server = Server::start(
        dir.path(),
        &[("STRATUM_WEB_DIR", web.to_str().unwrap())],
        Overrides::default(),
    )
    .await;
    let c = client();

    let r = c.get(server.url("/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        r.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(r.headers()[CACHE_CONTROL], "no-cache");
    assert_eq!(r.text().await.unwrap(), "<html>home page</html>");

    let r = c.get(server.url("/logs")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(r.headers()[LOCATION], "/logs/");

    let r = c.get(server.url("/logs/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[CACHE_CONTROL], "no-cache");
    assert_eq!(r.text().await.unwrap(), "<html>logs page</html>");

    // No open redirect: `//logs` must not answer `Location: //logs/`,
    // which a browser reads as the site `logs`.
    for path in ["//logs", "///logs", "//logs?x=1"] {
        let r = c.get(server.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::TEMPORARY_REDIRECT, "{path}");
        let location = r.headers()[LOCATION].to_str().unwrap();
        assert!(location.starts_with("/logs/"), "{path} -> {location}");
    }
    let r = c.get(server.url("//evil.example")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert!(r.headers().get(LOCATION).is_none());

    let r = c
        .get(server.url("/_next/static/chunks/app-1234.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );

    let r = c.get(server.url("/favicon.ico")).send().await.unwrap();
    assert_eq!(r.headers()[CACHE_CONTROL], "no-cache");

    for path in ["/no-such-page", "/_next/static/missing.js"] {
        let r = c.get(server.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        assert!(
            r.headers()[CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert_eq!(r.headers()[CACHE_CONTROL], "no-cache", "{path}");
        assert_eq!(
            r.text().await.unwrap(),
            "<html>custom not found page</html>"
        );
    }

    for path in ["/api/x", "/api/logs/nothing", "/api", "//api/x"] {
        let r = c.get(server.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        assert!(
            r.headers()[CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json")
        );
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"], "Not found", "{path}");
    }

    server.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn symlinks_out_of_the_dashboard_folder_are_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let web = fake_web_dir(dir.path());
    let secret_dir = dir.path().join("secret");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("index.html"), "top secret").unwrap();
    std::fs::write(secret_dir.join("key.txt"), "top secret").unwrap();
    std::os::unix::fs::symlink(secret_dir.join("key.txt"), web.join("key.txt")).unwrap();
    std::os::unix::fs::symlink(&secret_dir, web.join("outside")).unwrap();
    // A symlink that stays inside the folder still works.
    std::os::unix::fs::symlink(web.join("favicon.ico"), web.join("icon.ico")).unwrap();
    let server = Server::start(
        dir.path(),
        &[("STRATUM_WEB_DIR", web.to_str().unwrap())],
        Overrides::default(),
    )
    .await;
    let c = client();
    for path in [
        "/key.txt",
        "/outside/key.txt",
        "/outside/",
        "/outside/index.html",
        "/%6Bey.txt",
    ] {
        let r = c.get(server.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        let body = r.text().await.unwrap();
        assert!(!body.contains("top secret"), "{path}");
    }
    let r = c.get(server.url("/icon.ico")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.text().await.unwrap(), "icon");
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_dashboard_files_show_a_notice_and_the_api_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &[], Overrides::default()).await;
    let r = client().get(server.url("/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        r.text()
            .await
            .unwrap()
            .contains("dashboard files were not found")
    );
    let r = client().get(server.url("/logs/")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = client().get(server.url("/api/stats")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    server.stop().await.unwrap();
}

// ---------------------------------------------------------------------------
// Startup checks
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_notifier_variable_stops_startup() {
    let dir = tempfile::tempdir().unwrap();
    let mut map: HashMap<String, String> = HashMap::from([
        ("STRATUM_DATA_DIR".into(), dir.path().display().to_string()),
        ("STRATUM_COLLECT".into(), "off".into()),
    ]);
    map.insert("STRATUM_WEB_DIR".into(), "/nonexistent".into());
    let cfg = ServeConfig::from_lookup(&|name| map.get(name).cloned()).unwrap();
    let overrides = Overrides {
        embedder: Some(Embedder::fake()),
        rag: Some(RagConfig::default()),
        listener: Some(TcpListener::bind("127.0.0.1:0").await.unwrap()),
        // Gotify needs both variables.
        notifier_env: Some(Arc::new(|name: &str| {
            (name == "STRATUM_GOTIFY_URL").then(|| "http://127.0.0.1:9".to_string())
        })),
        ..Overrides::default()
    };
    let err = tokio::time::timeout(
        Duration::from_secs(20),
        stratum::serve(cfg, overrides, CancellationToken::new()),
    )
    .await
    .expect("startup should fail fast")
    .unwrap_err();
    assert!(err.to_string().contains("notifier"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anomaly_rules_in_the_data_dir_are_used_and_must_parse() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("anomaly-rules.toml"),
        "this is = not [valid",
    )
    .unwrap();
    let mut map: HashMap<String, String> = HashMap::from([
        ("STRATUM_DATA_DIR".into(), dir.path().display().to_string()),
        ("STRATUM_COLLECT".into(), "off".into()),
    ]);
    map.insert("STRATUM_WEB_DIR".into(), "/nonexistent".into());
    let cfg = ServeConfig::from_lookup(&|name| map.get(name).cloned()).unwrap();
    let overrides = Overrides {
        embedder: Some(Embedder::fake()),
        rag: Some(RagConfig::default()),
        listener: Some(TcpListener::bind("127.0.0.1:0").await.unwrap()),
        notifier_env: Some(Arc::new(|_: &str| None)),
        ..Overrides::default()
    };
    let err = stratum::serve(cfg, overrides, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("anomaly-rules.toml"), "{err}");
}

#[test]
fn healthcheck_fails_when_nothing_listens() {
    // Port 9 (discard) is closed on test machines.
    assert!(stratum::health::check(9, Duration::from_secs(1)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healthcheck_passes_against_a_running_server() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(
        dir.path(),
        &[
            ("STRATUM_ALLOWED_HOSTS", "only.this.host"),
            ("LOGAI_API_KEY", "k"),
        ],
        Overrides::default(),
    )
    .await;
    let port = server.port;
    tokio::task::spawn_blocking(move || stratum::health::check(port, Duration::from_secs(3)))
        .await
        .unwrap()
        .unwrap();
    server.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_taken_port_stops_startup_and_closes_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let map: HashMap<String, String> = HashMap::from([
        ("STRATUM_DATA_DIR".into(), dir.path().display().to_string()),
        ("STRATUM_COLLECT".into(), "off".into()),
        ("STRATUM_WEB_DIR".into(), "/nonexistent".into()),
        ("STRATUM_BIND".into(), "127.0.0.1".into()),
        ("PORT".into(), port.clone()),
    ]);
    let cfg = ServeConfig::from_lookup(&|name| map.get(name).cloned()).unwrap();
    let overrides = Overrides {
        embedder: Some(Embedder::fake()),
        rag: Some(RagConfig::default()),
        notifier_env: Some(Arc::new(|_: &str| None)),
        ..Overrides::default()
    };
    let err = tokio::time::timeout(
        Duration::from_secs(30),
        stratum::serve(cfg, overrides, CancellationToken::new()),
    )
    .await
    .expect("startup should stop, not hang")
    .unwrap_err();
    assert!(err.to_string().contains(&port), "{err}");
    drop(taken);

    // The store was closed cleanly: the same directory opens again.
    let server = Server::start(dir.path(), &[], Overrides::default()).await;
    assert_eq!(get_json(&server, "/api/stats").await["total_logs"], 0);
    server.stop().await.unwrap();
}
