//! `full_router` with `LOGAI_API_KEY` set: `/api/logs/batch` needs the key,
//! `/health` does not. Its own test binary, because it sets an environment
//! variable the middleware reads on every request.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use logai_api::{AppState, DeploymentMode, full_router};
use logai_core::{LogEntry, LogSink, SinkError};
use logai_embed::Embedder;
use logai_rag::{RagConfig, RagEngine};
use logai_store::memory::MemoryStore;
use tower::ServiceExt;

#[derive(Default)]
struct CountingSink(Mutex<usize>);

#[async_trait]
impl LogSink for CountingSink {
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        *self.0.lock().unwrap() += entries.len();
        Ok(())
    }
}

fn batch(key: Option<&str>) -> Request<Body> {
    let mut req = Request::post("/api/logs/batch").header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        req = req.header("X-API-Key", key);
    }
    req.body(Body::from(r#"[{"message":"hello","service":"svc"}]"#))
        .unwrap()
}

#[tokio::test]
async fn batch_needs_the_api_key_when_one_is_set() {
    // SAFETY: the only test in this binary, so no other thread reads or
    // writes the environment at the same time.
    unsafe { std::env::set_var("LOGAI_API_KEY", "test-key-123") };

    let store = MemoryStore::new();
    let sink = Arc::new(CountingSink::default());
    let state = Arc::new(AppState::new(
        DeploymentMode::Full,
        store.clone(),
        store,
        sink.clone(),
        Embedder::fake(),
        RagEngine::new(RagConfig::default()),
        None,
    ));
    let app = full_router(state);

    let status = |req: Request<Body>| {
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };

    assert_eq!(status(batch(None)).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        status(batch(Some("wrong-key"))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        *sink.0.lock().unwrap(),
        0,
        "nothing accepted without the key"
    );

    assert_eq!(status(batch(Some("test-key-123"))).await, StatusCode::OK);
    assert_eq!(*sink.0.lock().unwrap(), 1);

    let health = Request::get("/health").body(Body::empty()).unwrap();
    assert_eq!(status(health).await, StatusCode::OK);
}
