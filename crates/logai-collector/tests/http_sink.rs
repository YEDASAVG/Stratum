//! C11: `HttpSink` against a local fake of `POST /api/logs/batch`
//! (design doc section 6.6).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{TimeZone, Utc};
use logai_collector::{HttpSink, LogEntry, LogLevel, LogSink, SinkError};
use logai_core::RawLogEntry;

#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

#[derive(Default)]
struct Api {
    seen: Mutex<Vec<Seen>>,
    /// Status codes to answer, in order; 200 once empty.
    script: Mutex<VecDeque<(u16, Option<&'static str>)>>,
}

async fn handle(
    State(api): State<Arc<Api>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    api.seen.lock().unwrap().push(Seen {
        method,
        path: uri.path().to_string(),
        headers,
        body: body.clone(),
    });
    let next = api.script.lock().unwrap().pop_front();
    match next {
        Some((code, retry_after)) if code != 200 => {
            let mut resp = (
                StatusCode::from_u16(code).unwrap(),
                r#"{"error":"scripted failure"}"#,
            )
                .into_response();
            if let Some(after) = retry_after {
                resp.headers_mut()
                    .insert("retry-after", after.parse().unwrap());
            }
            resp
        }
        _ => {
            let n = serde_json::from_slice::<Vec<serde_json::Value>>(&body)
                .map(|v| v.len())
                .unwrap_or(0);
            (
                StatusCode::OK,
                axum::Json(serde_json::json!({ "accepted": n })),
            )
                .into_response()
        }
    }
}

async fn start_api(script: &[(u16, Option<&'static str>)]) -> (String, Arc<Api>) {
    let api = Arc::new(Api::default());
    api.script.lock().unwrap().extend(script.iter().copied());
    let app = Router::new().fallback(handle).with_state(api.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), api)
}

fn entry(i: usize, level: LogLevel) -> LogEntry {
    let mut fields = HashMap::new();
    fields.insert("container".to_string(), serde_json::json!("proj-web-1"));
    fields.insert("stream".to_string(), serde_json::json!("stderr"));
    LogEntry {
        id: uuid::Uuid::new_v4(),
        timestamp: Utc.timestamp_opt(1_765_879_200, 123_456_789).unwrap(),
        level,
        service: "web".to_string(),
        message: format!("message {i}"),
        raw: format!("message {i}"),
        trace_id: None,
        span_id: None,
        error_category: None,
        fields,
        ingested_at: Utc::now(),
    }
}

fn fast(sink: HttpSink, attempts: u32) -> HttpSink {
    sink.with_retry(
        attempts,
        Duration::from_millis(10),
        Duration::from_millis(40),
    )
}

#[tokio::test]
async fn c11_http_sink_posts_batch_shape_with_api_key() {
    let (url, api) = start_api(&[]).await;
    let sink = fast(HttpSink::new(&url, Some("secret-key".to_string())), 3);
    let batch = vec![
        entry(0, LogLevel::Error),
        entry(1, LogLevel::Info),
        entry(2, LogLevel::Warn),
    ];
    sink.send(batch).await.unwrap();

    let seen = api.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let req = &seen[0];
    assert_eq!(req.method, Method::POST);
    assert_eq!(req.path, "/api/logs/batch");
    assert_eq!(req.headers.get("x-api-key").unwrap(), "secret-key");
    assert_eq!(req.headers.get("content-type").unwrap(), "application/json");

    // A JSON array of RawLogEntry.
    let body: Vec<serde_json::Value> = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body.len(), 3);
    assert_eq!(
        body[0],
        serde_json::json!({
            "message": "message 0",
            "timestamp": "2025-12-16T10:00:00.123456789Z",
            "service": "web",
            "level": "error",
            "trace_id": null,
            "fields": {"container": "proj-web-1", "stream": "stderr"},
        })
    );
    let raw: Vec<RawLogEntry> = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(raw[2].level, Some(LogLevel::Warn));

    // No key: no header. An empty batch sends nothing.
    let (url, api) = start_api(&[]).await;
    let sink = fast(HttpSink::new(&url, None), 3);
    sink.send(vec![]).await.unwrap();
    assert!(api.seen.lock().unwrap().is_empty());
    sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap();
    assert!(
        api.seen.lock().unwrap()[0]
            .headers
            .get("x-api-key")
            .is_none()
    );
}

#[tokio::test]
async fn c11_http_sink_retries_on_503() {
    // Two 503s (one with Retry-After, capped by the max backoff), then 200.
    let (url, api) = start_api(&[(503, Some("5")), (503, None)]).await;
    let sink = fast(HttpSink::new(&url, Some("k".into())), 5);
    let started = std::time::Instant::now();
    sink.send(vec![entry(0, LogLevel::Info), entry(1, LogLevel::Info)])
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    let seen = api.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter().all(|s| s.body == seen[0].body),
        "same body on every attempt"
    );
    assert!(
        seen.iter()
            .all(|s| s.headers.get("x-api-key").unwrap() == "k")
    );

    // Still failing after the last attempt: Unavailable.
    let (url, api) = start_api(&[(503, None), (502, None), (500, None)]).await;
    let sink = fast(HttpSink::new(&url, None), 3);
    let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
    assert!(
        matches!(err, SinkError::Unavailable(ref m) if m.contains("HTTP 500")),
        "{err:?}"
    );
    assert_eq!(api.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn c11_http_sink_rejected_on_400() {
    let (url, api) = start_api(&[(400, None)]).await;
    let sink = fast(HttpSink::new(&url, None), 5);
    let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
    match err {
        SinkError::Rejected(m) => {
            assert!(m.contains("HTTP 400"), "{m}");
            assert!(m.contains("scripted failure"), "{m}");
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    assert_eq!(api.seen.lock().unwrap().len(), 1, "4xx is not retried");
}

#[tokio::test]
async fn c11_http_sink_network_error_is_unavailable_without_url() {
    // Bind and drop a listener to get a port nobody listens on.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let sink = fast(
        HttpSink::new(&format!("http://user:pw@127.0.0.1:{port}"), None),
        2,
    );
    let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
    match err {
        SinkError::Unavailable(m) => assert!(!m.contains("pw@"), "{m}"),
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn c11_http_sink_splits_more_than_1000_entries() {
    let (url, api) = start_api(&[]).await;
    let sink = fast(HttpSink::new(&url, None), 2);
    let batch: Vec<_> = (0..2001).map(|i| entry(i, LogLevel::Info)).collect();
    sink.send(batch).await.unwrap();
    let sizes: Vec<usize> = api
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            serde_json::from_slice::<Vec<serde_json::Value>>(&s.body)
                .unwrap()
                .len()
        })
        .collect();
    assert_eq!(sizes, vec![1000, 1000, 1]);
}

#[tokio::test]
async fn c11_http_sink_setup_errors_are_unavailable_not_rejected() {
    // A rotated key, a wrong URL or a size limit must not drop logs: the
    // caller keeps its position and retries. One request each, no fast retry.
    for (code, hint) in [
        (401, "LOGAI_API_KEY"),
        (403, "LOGAI_API_KEY"),
        (404, "/api/logs/batch"),
        (413, "size"),
    ] {
        let (url, api) = start_api(&[(code, None)]).await;
        let sink = fast(HttpSink::new(&url, Some("old-key".into())), 5);
        let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
        match err {
            SinkError::Unavailable(m) => {
                assert!(m.contains(hint), "{code}: {m}");
                assert!(m.contains(&format!("HTTP {code}")), "{code}: {m}");
                assert!(!m.contains("old-key"), "{m}");
            }
            other => panic!("{code}: expected Unavailable, got {other:?}"),
        }
        assert_eq!(api.seen.lock().unwrap().len(), 1, "{code}");
    }
    // 422 is bad data, like 400: Rejected.
    let (url, _api) = start_api(&[(422, None)]).await;
    let sink = fast(HttpSink::new(&url, None), 5);
    let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
    assert!(matches!(err, SinkError::Rejected(_)), "{err:?}");
}

#[tokio::test]
async fn c11_http_sink_does_not_follow_redirects() {
    // The "API" redirects to a second server; the key must never reach it.
    let (other_url, other) = start_api(&[]).await;
    let target = format!("{other_url}/api/logs/batch");
    let app = Router::new().fallback(move || {
        let target = target.clone();
        async move { (StatusCode::TEMPORARY_REDIRECT, [("location", target)]).into_response() }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sink = fast(
        HttpSink::new(&format!("http://{addr}"), Some("secret".into())),
        2,
    );
    let err = sink.send(vec![entry(0, LogLevel::Info)]).await.unwrap_err();
    assert!(
        matches!(err, SinkError::Unavailable(ref m) if m.contains("redirect")),
        "{err:?}"
    );
    assert!(
        other.seen.lock().unwrap().is_empty(),
        "redirect was followed"
    );
}
