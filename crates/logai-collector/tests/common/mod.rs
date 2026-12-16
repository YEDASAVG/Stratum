//! Test helpers: a fake Docker Engine API on a unix socket and a recording
//! sink. The fake answers GET only; any other method is recorded as a
//! violation, and every test checks there were none (C9).

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::Response;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use logai_collector::{CollectMode, CollectorConfig, LogEntry, LogSink, SinkError};
use tokio::sync::{broadcast, mpsc};

/// A 64-hex container id built from a small number. Different numbers give
/// different 12-character short ids too.
pub fn cid(n: u32) -> String {
    format!("{n:08x}").repeat(8)
}

/// Docker's timestamp format: RFC 3339 with nine fraction digits.
pub fn docker_ts(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.9fZ").to_string()
}

pub fn base_time() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-16T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[derive(Clone, Debug)]
pub enum Chunk {
    /// One multiplexed frame: stream byte (1 stdout, 2 stderr) and payload.
    Frame(u8, Vec<u8>),
    /// Raw bytes (TTY containers).
    Raw(Vec<u8>),
}

impl Chunk {
    fn encode(&self) -> Bytes {
        match self {
            Chunk::Frame(stream, payload) => {
                let mut f = vec![*stream, 0, 0, 0];
                f.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                f.extend_from_slice(payload);
                Bytes::from(f)
            }
            Chunk::Raw(bytes) => Bytes::from(bytes.clone()),
        }
    }

    /// Whole-second Docker timestamp at the start of the payload, if any.
    fn ts_secs(&self) -> Option<i64> {
        let payload = match self {
            Chunk::Frame(_, p) | Chunk::Raw(p) => p,
        };
        let text = std::str::from_utf8(payload).ok()?;
        let token = text.split(' ').next()?;
        DateTime::parse_from_rfc3339(token)
            .ok()
            .map(|t| t.timestamp())
    }
}

#[derive(Clone, Debug)]
pub struct FakeContainer {
    pub id: String,
    pub name: String,
    pub labels: HashMap<String, String>,
    pub tty: bool,
    pub running: bool,
    pub started_at: DateTime<Utc>,
    pub chunks: Vec<Chunk>,
    /// Keep a `follow=true` stream open while the container runs.
    pub hold_open: bool,
}

impl FakeContainer {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            labels: HashMap::new(),
            tty: false,
            running: true,
            started_at: base_time() - chrono::Duration::seconds(60),
            chunks: Vec::new(),
            hold_open: true,
        }
    }

    pub fn label(mut self, k: &str, v: &str) -> Self {
        self.labels.insert(k.to_string(), v.to_string());
        self
    }

    pub fn tty(mut self) -> Self {
        self.tty = true;
        self
    }

    pub fn closed_stream(mut self) -> Self {
        self.hold_open = false;
        self
    }

    /// A full line `"<docker ts> <text>\n"` in one frame.
    pub fn line(mut self, stream: u8, ts: DateTime<Utc>, text: &str) -> Self {
        self.chunks.push(Chunk::Frame(
            stream,
            format!("{} {text}\n", docker_ts(ts)).into_bytes(),
        ));
        self
    }

    pub fn frame(mut self, stream: u8, payload: &str) -> Self {
        self.chunks
            .push(Chunk::Frame(stream, payload.as_bytes().to_vec()));
        self
    }

    pub fn raw(mut self, bytes: &str) -> Self {
        self.chunks.push(Chunk::Raw(bytes.as_bytes().to_vec()));
        self
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
}

impl Request {
    pub fn param(&self, key: &str) -> Option<String> {
        self.query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == key).then(|| v.to_string())
        })
    }
}

struct Live {
    id: String,
    tx: mpsc::UnboundedSender<Bytes>,
}

pub struct FakeState {
    containers: Mutex<BTreeMap<String, FakeContainer>>,
    live: Mutex<Vec<Live>>,
    requests: Mutex<Vec<Request>>,
    violations: Mutex<Vec<String>>,
    events: broadcast::Sender<String>,
    /// Answer /events with 403, like a socket proxy with EVENTS=0.
    reject_events: std::sync::atomic::AtomicBool,
}

/// The fake Docker daemon.
pub struct FakeDocker {
    pub sock: PathBuf,
    state: Arc<FakeState>,
    server: tokio::task::JoinHandle<()>,
}

impl FakeDocker {
    pub async fn start(sock: &Path) -> Self {
        let _ = std::fs::remove_file(sock);
        let listener = tokio::net::UnixListener::bind(sock).expect("bind fake docker socket");
        let (events, _) = broadcast::channel(256);
        let state = Arc::new(FakeState {
            containers: Mutex::new(BTreeMap::new()),
            live: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            violations: Mutex::new(Vec::new()),
            events,
            reject_events: std::sync::atomic::AtomicBool::new(false),
        });
        let app = Router::new().fallback(handle).with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            sock: sock.to_path_buf(),
            state,
            server,
        }
    }

    pub fn host(&self) -> String {
        format!("unix://{}", self.sock.display())
    }

    pub fn add(&self, c: FakeContainer) {
        self.state
            .containers
            .lock()
            .unwrap()
            .insert(c.id.clone(), c);
    }

    /// Appends a chunk for later log requests and pushes it to open streams.
    pub fn push(&self, id: &str, chunk: Chunk) {
        if let Some(c) = self.state.containers.lock().unwrap().get_mut(id) {
            c.chunks.push(chunk.clone());
        }
        let bytes = chunk.encode();
        for live in self
            .state
            .live
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.id == id)
        {
            let _ = live.tx.send(bytes.clone());
        }
    }

    pub fn push_line(&self, id: &str, stream: u8, ts: DateTime<Utc>, text: &str) {
        self.push(
            id,
            Chunk::Frame(stream, format!("{} {text}\n", docker_ts(ts)).into_bytes()),
        );
    }

    fn event(&self, id: &str, action: &str) {
        let name = self
            .state
            .containers
            .lock()
            .unwrap()
            .get(id)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let now = Utc::now();
        let ev = serde_json::json!({
            "Type": "container", "Action": action, "scope": "local",
            "Actor": {"ID": id, "Attributes": {"name": name}},
            "time": now.timestamp(), "timeNano": now.timestamp_nanos_opt().unwrap(),
        });
        let _ = self.state.events.send(format!("{ev}\n"));
    }

    pub fn start_container(&self, id: &str) {
        if let Some(c) = self.state.containers.lock().unwrap().get_mut(id) {
            c.running = true;
        }
        self.event(id, "start");
    }

    /// Stops the container: open log streams end, then a `die` event.
    pub fn die(&self, id: &str) {
        if let Some(c) = self.state.containers.lock().unwrap().get_mut(id) {
            c.running = false;
        }
        self.state.live.lock().unwrap().retain(|l| l.id != id);
        self.event(id, "die");
    }

    pub fn destroy(&self, id: &str) {
        self.state.containers.lock().unwrap().remove(id);
        self.event(id, "destroy");
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.requests.lock().unwrap().clone()
    }

    pub fn log_requests(&self, id: &str) -> Vec<Request> {
        let path = format!("/containers/{id}/logs");
        self.requests()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }

    pub fn violations(&self) -> Vec<String> {
        self.state.violations.lock().unwrap().clone()
    }

    /// C9: the collector never sent anything but GET.
    pub fn assert_only_gets(&self) {
        let v = self.violations();
        assert!(
            v.is_empty(),
            "non-GET requests reached the fake Docker API: {v:?}"
        );
        assert!(self.requests().iter().all(|r| r.method == "GET"));
    }

    pub async fn wait_for_request(&self, path: &str, timeout: Duration) {
        wait_until(timeout, || self.requests().iter().any(|r| r.path == path))
            .await
            .unwrap_or_else(|_| panic!("no request to {path}; saw {:?}", self.requests()));
    }

    pub fn reject_events(&self, reject: bool) {
        self.state
            .reject_events
            .store(reject, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn count_requests(&self, path: &str) -> usize {
        self.requests().iter().filter(|r| r.path == path).count()
    }

    /// Waits until an `/events` stream is subscribed, so events are seen.
    pub async fn wait_events_subscribed(&self, timeout: Duration) {
        wait_until(timeout, || self.state.events.receiver_count() > 0)
            .await
            .expect("collector subscribed to /events");
    }

    pub fn stop_server(&self) {
        self.server.abort();
    }
}

/// Polls `cond` every 20 ms until it holds or `timeout` passes.
pub async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn strip_version(path: &str) -> &str {
    // Paths may carry an API version prefix such as /v1.57.
    if let Some(rest) = path.strip_prefix("/v")
        && let Some(slash) = rest.find('/')
        && rest[..slash]
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.')
    {
        return &rest[slash..];
    }
    path
}

fn json(status: StatusCode, value: serde_json::Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("api-version", "1.57")
        .body(Body::from(value.to_string()))
        .unwrap()
}

async fn handle(State(state): State<Arc<FakeState>>, method: Method, uri: Uri) -> Response {
    let path = strip_version(uri.path()).to_string();
    let query = uri.query().unwrap_or("").to_string();
    let req = Request {
        method: method.to_string(),
        path: path.clone(),
        query: query.clone(),
    };
    state.requests.lock().unwrap().push(req.clone());
    if method != Method::GET {
        state
            .violations
            .lock()
            .unwrap()
            .push(format!("{method} {path}?{query}"));
        return json(
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({"message": "the fake Docker API only answers GET"}),
        );
    }

    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match parts.as_slice() {
        ["_ping"] => Response::new(Body::from("OK")),
        ["version"] => json(
            StatusCode::OK,
            serde_json::json!({"Version": "29.10.1", "ApiVersion": "1.57", "MinAPIVersion": "1.24"}),
        ),
        ["containers", "json"] => {
            let all = req.param("all").as_deref() == Some("true");
            let list: Vec<_> = state
                .containers
                .lock()
                .unwrap()
                .values()
                .filter(|c| all || c.running)
                .map(|c| {
                    serde_json::json!({
                        "Id": c.id, "Names": [format!("/{}", c.name)], "Labels": c.labels,
                        "State": if c.running { "running" } else { "exited" },
                    })
                })
                .collect();
            json(StatusCode::OK, serde_json::Value::Array(list))
        }
        ["containers", id, "json"] => {
            let containers = state.containers.lock().unwrap();
            match containers.get(*id) {
                Some(c) => json(
                    StatusCode::OK,
                    serde_json::json!({
                        "Id": c.id, "Name": format!("/{}", c.name),
                        "Config": {"Tty": c.tty, "Labels": c.labels},
                        "State": {"Running": c.running,
                                  "Status": if c.running { "running" } else { "exited" },
                                  "StartedAt": c.started_at.to_rfc3339()},
                    }),
                ),
                None => json(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({"message": format!("No such container: {id}")}),
                ),
            }
        }
        ["containers", id, "logs"] => logs(&state, id, &req),
        ["events"]
            if state
                .reject_events
                .load(std::sync::atomic::Ordering::SeqCst) =>
        {
            json(
                StatusCode::FORBIDDEN,
                serde_json::json!({"message": "events are blocked by the proxy"}),
            )
        }
        ["events"] => {
            let rx = state.events.subscribe();
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(line) => return Some((Ok::<Bytes, Infallible>(Bytes::from(line)), rx)),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            });
            Response::builder()
                .header("content-type", "application/json")
                .header("api-version", "1.57")
                .body(Body::from_stream(stream))
                .unwrap()
        }
        _ => json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"message": "page not found"}),
        ),
    }
}

fn logs(state: &Arc<FakeState>, id: &str, req: &Request) -> Response {
    let since: i64 = req.param("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    let follow = req.param("follow").as_deref() == Some("true");
    let containers = state.containers.lock().unwrap();
    let Some(c) = containers.get(id) else {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"message": format!("No such container: {id}")}),
        );
    };
    let initial: Vec<Bytes> = c
        .chunks
        .iter()
        .filter(|ch| ch.ts_secs().is_none_or(|t| t >= since))
        .map(Chunk::encode)
        .collect();
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    if follow && c.running && c.hold_open {
        state.live.lock().unwrap().push(Live {
            id: id.to_string(),
            tx,
        });
    } else {
        drop(tx);
    }
    let content_type = if c.tty {
        "application/vnd.docker.raw-stream"
    } else {
        "application/vnd.docker.multiplexed-stream"
    };
    let live =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (b, rx)) });
    let stream = futures_util::stream::iter(initial)
        .chain(live)
        .map(Ok::<Bytes, Infallible>);
    Response::builder()
        .header("content-type", content_type)
        .header("api-version", "1.57")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// A sink that keeps everything it is given.
#[derive(Default)]
pub struct RecordingSink {
    entries: Mutex<Vec<LogEntry>>,
}

impl RecordingSink {
    pub fn entries(&self) -> Vec<LogEntry> {
        self.entries.lock().unwrap().clone()
    }

    pub fn messages(&self) -> Vec<String> {
        self.entries().into_iter().map(|e| e.message).collect()
    }

    pub async fn wait_for(&self, n: usize, timeout: Duration) -> Vec<LogEntry> {
        let _ = wait_until(timeout, || self.entries.lock().unwrap().len() >= n).await;
        self.entries()
    }
}

#[async_trait]
impl LogSink for RecordingSink {
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        self.entries.lock().unwrap().extend(entries);
        Ok(())
    }
}

pub fn config(host: &str, state_file: PathBuf) -> CollectorConfig {
    CollectorConfig {
        docker_host: Some(host.to_string()),
        mode: CollectMode::All,
        state_file,
        self_container_id: None,
        // Large enough that StartedAt (fixture time) decides `since`.
        backfill: Duration::from_secs(20 * 365 * 24 * 3600),
        rate_per_sec: 0,
        burst: 2000,
        max_line_bytes: 16_384,
        batch_max: 500,
        batch_linger: Duration::from_millis(20),
    }
}

pub fn field<'a>(e: &'a LogEntry, key: &str) -> Option<&'a str> {
    e.fields.get(key).and_then(|v| v.as_str())
}
