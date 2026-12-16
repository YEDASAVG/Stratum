//! Endpoint tests on the trait-based API, with the in-memory store,
//! `Embedder::fake()`, a recording sink and a local fake Ollama (no real
//! LLM is called).
//!
//! The JSON tests check that every field name v0.2.0 returned is still
//! present, so the dashboard, the CLI and scripts keep working.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use logai_api::{AppState, DeploymentMode, full_router, protected_routes};
use logai_core::{LogEntry, LogLevel, LogSink, SinkError};
use logai_embed::{EmbedState, Embedder, embedding_text, point_id_for_log};
use logai_rag::{RagConfig, RagEngine};
use logai_store::memory::MemoryStore;
use logai_store::{LogStore, VectorPayload, VectorPoint, VectorStore};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Records every batch; can be switched to fail like a full queue.
#[derive(Default)]
struct TestSink {
    batches: Mutex<Vec<Vec<LogEntry>>>,
    full: Mutex<bool>,
}

impl TestSink {
    fn entries(&self) -> Vec<LogEntry> {
        self.batches
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .cloned()
            .collect()
    }
    fn batch_sizes(&self) -> Vec<usize> {
        self.batches.lock().unwrap().iter().map(Vec::len).collect()
    }
}

#[async_trait]
impl LogSink for TestSink {
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        if *self.full.lock().unwrap() {
            return Err(SinkError::Full);
        }
        self.batches.lock().unwrap().push(entries);
        Ok(())
    }
}

/// A local server that answers Ollama's `/api/generate` with a fixed text.
async fn fake_ollama() -> String {
    use axum::routing::post;
    let app = Router::new().route(
        "/api/generate",
        post(|| async { axum::Json(json!({ "response": "Fake answer from the test LLM." })) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Harness {
    app: Router,
    store: Arc<MemoryStore>,
    sink: Arc<TestSink>,
    embedder: Arc<Embedder>,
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

impl Harness {
    async fn new() -> Self {
        let ollama_url = fake_ollama().await;
        let store = MemoryStore::new();
        let sink = Arc::new(TestSink::default());
        let embedder = Embedder::fake();
        let rag = RagEngine::new(RagConfig {
            ollama_url,
            ..RagConfig::default()
        });
        let state = Arc::new(AppState::new(
            DeploymentMode::Full,
            store.clone(),
            store.clone(),
            sink.clone(),
            embedder.clone(),
            rag,
            None,
        ));
        // Without the env-based auth layer, so a LOGAI_API_KEY in the
        // developer's shell does not change the results.
        let app = protected_routes().with_state(state);
        Self {
            app,
            store,
            sink,
            embedder,
        }
    }

    /// Stores logs and their vectors the way the worker does (one point per log).
    async fn seed(&self, entries: &[LogEntry]) {
        self.store.insert_batch(entries).await.unwrap();
        let texts = entries
            .iter()
            .map(|e| embedding_text(&e.service, e.level, &e.message))
            .collect();
        let vectors = self.embedder.embed_batch(texts).await.unwrap();
        let points = entries
            .iter()
            .zip(vectors)
            .map(|(e, vector)| VectorPoint {
                id: point_id_for_log(e.id),
                vector,
                payload: VectorPayload {
                    log_id: e.id,
                    service: e.service.clone(),
                    level: e.level,
                    message: e.message.clone(),
                    timestamp: e.timestamp,
                    occurrences: 1,
                },
            })
            .collect();
        self.store.upsert(points).await.unwrap();
    }

    async fn seed_default(&self) -> Vec<LogEntry> {
        let now = Utc::now();
        let entries = vec![
            entry(
                now - Duration::minutes(2),
                LogLevel::Error,
                "payment-api",
                "payment failed: connection refused by database",
            ),
            entry(
                now - Duration::minutes(3),
                LogLevel::Warn,
                "payment-api",
                "slow query on orders table",
            ),
            entry(
                now - Duration::minutes(4),
                LogLevel::Info,
                "auth",
                "user login succeeded",
            ),
            entry(
                now - Duration::hours(3),
                LogLevel::Error,
                "auth",
                "token validation failed critical",
            ),
        ];
        self.seed(&entries).await;
        entries
    }

    async fn call(&self, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, headers, value)
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .call(Request::get(uri).body(Body::empty()).unwrap())
            .await;
        (status, body)
    }

    async fn post(&self, uri: &str, body: Value) -> (StatusCode, axum::http::HeaderMap, Value) {
        self.call(
            Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }
}

/// Panics unless every name in `fields` is a key of `value`.
fn assert_fields(value: &Value, fields: &[&str], what: &str) {
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("{what}: expected an object, got {value}"));
    for f in fields {
        assert!(
            obj.contains_key(*f),
            "{what}: missing field {f:?} in {value}"
        );
    }
}

fn raw_entries(n: usize) -> Value {
    Value::Array(
        (0..n)
            .map(|i| json!({ "message": format!("line {i}"), "service": "batch", "level": "warn" }))
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// v0.2.0 JSON compatibility, one test per endpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn recent_logs_json_is_compatible() {
    let h = Harness::new().await;
    let entries = h.seed_default().await;

    let (status, body) = h.get("/api/logs/recent").await;
    assert_eq!(status, StatusCode::OK);
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for row in rows {
        assert_fields(
            row,
            &["log_id", "service", "level", "message", "timestamp"],
            "recent",
        );
    }
    // Newest first, ClickHouse-style timestamp text, Debug-style level.
    assert_eq!(rows[0]["log_id"], entries[0].id.to_string());
    assert_eq!(rows[0]["level"], "Error");
    let expected_ts = DateTime::from_timestamp_millis(entries[0].timestamp.timestamp_millis())
        .unwrap()
        .format("%Y-%m-%d %H:%M:%S%.3f")
        .to_string();
    assert_eq!(rows[0]["timestamp"], expected_ts);

    // Filters: service, case-insensitive level, keyword text, limit.
    let (_, body) = h.get("/api/logs/recent?service=auth&level=error").await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    let (_, body) = h.get("/api/logs/recent?q=connection%20refused").await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    let (_, body) = h.get("/api/logs/recent?limit=2").await;
    assert_eq!(body.as_array().unwrap().len(), 2);
    // An unknown level matches nothing, as before.
    let (status, body) = h.get("/api/logs/recent?level=bogus").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));
}

#[tokio::test]
async fn search_json_is_compatible_and_applies_level() {
    let h = Harness::new().await;
    let entries = h.seed_default().await;

    let (status, body) = h
        .get("/api/search?q=payment%20failed%20connection&limit=3")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hits = body.as_array().unwrap();
    assert_eq!(hits.len(), 3);
    for hit in hits {
        assert_fields(
            hit,
            &[
                "score",
                "log_id",
                "service",
                "level",
                "message",
                "timestamp",
            ],
            "search",
        );
    }
    assert_eq!(hits[0]["log_id"], entries[0].id.to_string());
    // RFC 3339, as the Qdrant payload stored it.
    let ts = hits[0]["timestamp"].as_str().unwrap();
    assert!(DateTime::parse_from_rfc3339(ts).is_ok(), "{ts}");

    // `level` is applied now (the dashboard always sent it).
    let (_, body) = h.get("/api/search?q=payment&level=Warn").await;
    let hits = body.as_array().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h["level"] == "Warn"), "{body}");
    let (_, body) = h.get("/api/search?q=payment&service=auth").await;
    assert!(
        body.as_array()
            .unwrap()
            .iter()
            .all(|h| h["service"] == "auth")
    );
    let (_, body) = h.get("/api/search?q=payment&level=bogus").await;
    assert_eq!(body, json!([]));

    // Time bounds in Unix seconds.
    let from = (Utc::now() - Duration::minutes(10)).timestamp();
    let (_, body) = h
        .get(&format!("/api/search?q=failed&limit=10&from={from}"))
        .await;
    assert_eq!(body.as_array().unwrap().len(), 3, "{body}");
}

#[tokio::test]
async fn search_answers_503_while_the_model_loads() {
    let h = Harness::new().await;
    h.embedder.fake_set_state(EmbedState::Loading);
    let (status, body) = h.get("/api/search?q=x").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.as_str().unwrap().contains("loading"), "{body}");
}

#[tokio::test]
async fn ask_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;

    let (status, body) = h.get("/api/ask?q=show%20me%20payment%20errors").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_fields(
        &body,
        &[
            "answer",
            "sources_count",
            "response_time_ms",
            "provider",
            "query_analysis",
        ],
        "ask",
    );
    assert_fields(
        &body["query_analysis"],
        &["search_query", "time_filter", "service_filter"],
        "ask.query_analysis",
    );
    assert_eq!(body["answer"], "Fake answer from the test LLM.");
}

#[tokio::test]
async fn chat_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;

    let (status, _, body) = h
        .post(
            "/api/chat",
            json!({ "session_id": "s1", "message": "show me payment errors" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_fields(
        &body,
        &[
            "answer",
            "sources_count",
            "response_time_ms",
            "provider",
            "context_logs",
            "conversation_turn",
            "source_logs",
        ],
        "chat",
    );
    let sources = body["source_logs"].as_array().unwrap();
    assert!(!sources.is_empty());
    // Each source is the same JSON line as before.
    let first: Value = serde_json::from_str(sources[0].as_str().unwrap()).unwrap();
    assert_fields(
        &first,
        &["timestamp", "level", "service", "message"],
        "chat source log",
    );

    // The greeting path answers without the LLM, same shape.
    let (status, _, body) = h
        .post("/api/chat", json!({ "session_id": "s2", "message": "hi" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["provider"], "system");
}

#[tokio::test]
async fn causal_chat_reads_the_time_window_from_the_log_store() {
    let h = Harness::new().await;
    let now = Utc::now();
    let effect = entry(
        now - Duration::minutes(1),
        LogLevel::Error,
        "payment-api",
        "payment crashed with timeout",
    );
    h.seed(std::slice::from_ref(&effect)).await;
    // In the log store only (no vector), two minutes before the error.
    let cause = entry(
        now - Duration::minutes(3),
        LogLevel::Warn,
        "db",
        "disk almost full on primary",
    );
    h.store
        .insert_batch(std::slice::from_ref(&cause))
        .await
        .unwrap();

    let (status, _, body) = h
        .post(
            "/api/chat",
            json!({ "session_id": "c1", "message": "why did the payment crash" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sources: Vec<String> = body["source_logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        sources.iter().any(|s| s.contains("disk almost full")),
        "window log missing: {sources:?}"
    );
}

#[tokio::test]
async fn session_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;
    h.post(
        "/api/chat",
        json!({ "session_id": "sess", "message": "show me payment errors" }),
    )
    .await;

    let (status, body) = h.get("/api/session?session_id=sess").await;
    assert_eq!(status, StatusCode::OK);
    assert_fields(
        &body,
        &["session_id", "turns", "last_logs_count", "age_seconds"],
        "session",
    );
    assert_eq!(body["turns"], 1);

    let (status, body) = h.get("/api/session?session_id=missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_fields(&body, &["error", "code"], "session 404");
}

#[tokio::test]
async fn stats_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;

    let (status, body) = h.get("/api/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert_fields(
        &body,
        &[
            "total_logs",
            "logs_24h",
            "error_count",
            "services_count",
            "embeddings_count",
            "storage_mb",
            "llm_provider",
            // New in this release.
            "mode",
            "log_backend",
            "vector_backend",
        ],
        "stats",
    );
    assert_eq!(body["total_logs"], 4);
    assert_eq!(body["logs_24h"], 4);
    assert_eq!(body["error_count"], 2);
    assert_eq!(body["services_count"], 2);
    assert_eq!(body["embeddings_count"], 4);
    assert_eq!(body["mode"], "full");
    assert_eq!(body["log_backend"], "memory");
    // v0.2.0's estimate when the backend reports no size.
    assert_eq!(body["storage_mb"], json!(4.0 * 0.5 / 1024.0));
}

#[tokio::test]
async fn alerts_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;

    let (status, body) = h.get("/api/alerts").await;
    assert_eq!(status, StatusCode::OK);
    let alerts = body["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 2, "{body}");
    for a in alerts {
        assert_fields(
            a,
            &["id", "service", "severity", "message", "status", "fired_at"],
            "alert",
        );
    }
    assert_eq!(alerts[0]["id"], "alert-0");
    assert_eq!(alerts[0]["severity"], "warning");
    assert_eq!(alerts[1]["severity"], "critical");
    assert_eq!(
        alerts[0]["fired_at"].as_str().unwrap().len(),
        "12:00:00".len()
    );

    // "firing" only looks at the last hour.
    let (_, body) = h.get("/api/alerts?status=firing").await;
    assert_eq!(body["alerts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn anomalies_json_is_compatible() {
    let h = Harness::new().await;
    let now = Utc::now();
    // One error in each of several older 5-minute buckets, then a burst.
    let mut entries: Vec<LogEntry> = [12, 22, 32, 42]
        .iter()
        .map(|m| {
            entry(
                now - Duration::minutes(*m),
                LogLevel::Error,
                "checkout",
                "boom",
            )
        })
        .collect();
    entries.extend((0..10).map(|_| {
        entry(
            now - Duration::minutes(1),
            LogLevel::Error,
            "checkout",
            "boom",
        )
    }));
    entries.push(entry(
        now - Duration::minutes(1),
        LogLevel::Info,
        "quiet",
        "ok",
    ));
    h.store.insert_batch(&entries).await.unwrap();

    let (status, body) = h.get("/api/anomalies").await;
    assert_eq!(status, StatusCode::OK);
    assert_fields(&body, &["anomalies", "checked_at"], "anomalies");
    let list = body["anomalies"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{body}");
    assert_fields(
        &list[0],
        &[
            "service",
            "rule",
            "severity",
            "message",
            "current_value",
            "expected_value",
        ],
        "anomaly",
    );
    assert_eq!(list[0]["service"], "checkout");
    assert_eq!(list[0]["rule"], "Error Spike");
    assert_eq!(list[0]["current_value"], 10.0);
    assert!(
        list[0]["message"]
            .as_str()
            .unwrap()
            .starts_with("Error count spike: 10 errors in last 5 min"),
        "{body}"
    );

    let (_, body) = h.get("/api/anomalies?service=quiet").await;
    assert_eq!(body["anomalies"], json!([]));
}

#[tokio::test]
async fn services_json_is_compatible() {
    let h = Harness::new().await;
    h.seed_default().await;
    let (status, body) = h.get("/api/services").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!(["auth", "payment-api"]));
}

#[tokio::test]
async fn single_and_raw_ingest_json_is_compatible() {
    let h = Harness::new().await;

    let (status, _, body) = h
        .post(
            "/api/logs",
            json!({ "message": "hello", "service": "svc", "level": "error" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_fields(&body, &["id", "status"], "ingest");
    assert_eq!(body["status"], "accepted");
    let sent = h.sink.entries();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].id.to_string(), body["id"]);
    assert_eq!(sent[0].level, LogLevel::Error);

    let (status, _, body) = h
        .post(
            "/api/logs/raw",
            json!({
                "format": "syslog",
                "service": "router",
                "lines": [
                    "<34>Oct 11 22:14:15 mymachine su: 'su root' failed for lonvick on /dev/pts/8",
                    "not a syslog line at all"
                ]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_fields(&body, &["total", "parsed", "failed"], "raw ingest");
    assert_eq!(body["total"], 2);
    assert_eq!(
        body["parsed"].as_u64().unwrap() + body["failed"].as_u64().unwrap(),
        2
    );
    assert_eq!(
        h.sink.entries().len() as u64,
        1 + body["parsed"].as_u64().unwrap()
    );
}

#[tokio::test]
async fn health_is_open_on_the_full_router() {
    let h = Harness::new().await;
    let state = Arc::new(AppState::new(
        DeploymentMode::Full,
        h.store.clone() as Arc<dyn LogStore>,
        h.store.clone() as Arc<dyn VectorStore>,
        h.sink.clone(),
        h.embedder.clone(),
        RagEngine::new(RagConfig::default()),
        None,
    ));
    let response = full_router(state)
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"ok");
}

// ---------------------------------------------------------------------------
// POST /api/logs/batch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn batch_of_one_is_accepted() {
    let h = Harness::new().await;
    let (status, _, body) = h.post("/api/logs/batch", raw_entries(1)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "accepted": 1 }));
    let sent = h.sink.entries();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].service, "batch");
    assert_eq!(sent[0].level, LogLevel::Warn);
}

#[tokio::test]
async fn batch_of_1000_is_one_sink_batch() {
    let h = Harness::new().await;
    let (status, _, body) = h.post("/api/logs/batch", raw_entries(1000)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "accepted": 1000 }));
    assert_eq!(h.sink.batch_sizes(), vec![1000]);
}

#[tokio::test]
async fn empty_batch_is_400() {
    let h = Harness::new().await;
    let (status, _, body) = h.post("/api/logs/batch", json!([])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_fields(&body, &["error"], "empty batch");
    assert!(h.sink.entries().is_empty());
}

#[tokio::test]
async fn batch_of_1001_is_413() {
    let h = Harness::new().await;
    let (status, _, body) = h.post("/api/logs/batch", raw_entries(1001)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_fields(&body, &["error"], "large batch");
    assert!(h.sink.entries().is_empty());
}

#[tokio::test]
async fn full_queue_is_503_with_retry_after() {
    let h = Harness::new().await;
    *h.sink.full.lock().unwrap() = true;

    let (status, headers, body) = h.post("/api/logs/batch", raw_entries(5)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get(header::RETRY_AFTER).unwrap(), "5");
    assert_eq!(body["error"], "ingest queue is full, retry later");

    // The single-entry endpoint answers the same way.
    let (status, headers, _) = h.post("/api/logs", json!({ "message": "x" })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(headers.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn batch_rejects_bad_json() {
    let h = Harness::new().await;
    let (status, _, _) = h
        .post("/api/logs/batch", json!({ "message": "not an array" }))
        .await;
    assert!(status.is_client_error(), "{status}");
    let (status, _, _) = h
        .post("/api/logs/batch", json!([{ "no_message": 1 }]))
        .await;
    assert!(status.is_client_error(), "{status}");
    assert!(h.sink.entries().is_empty());
}
