//! `HttpSink`: sends entries to a Stratum API with `POST /api/logs/batch`.

use std::time::Duration;

use async_trait::async_trait;
use logai_core::{LogEntry, LogSink, RawLogEntry, SinkError};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use tracing::{debug, warn};

/// Most items the API takes in one request (design doc section 6.6).
pub const MAX_BATCH_ENTRIES: usize = 1000;
/// Request bodies are kept under this size, well below axum's default 2 MB
/// body limit, by splitting large batches into several requests.
pub const MAX_BATCH_BODY_BYTES: usize = 1024 * 1024;

const API_KEY_HEADER: &str = "X-API-Key";

/// POSTs batches to `{api_url}/api/logs/batch` with `X-API-Key`.
///
/// How answers are handled:
///
/// - 2xx: delivered.
/// - 5xx, 408, 429 and network errors: retried here with backoff, blocking the
///   caller (that is the backpressure). `Retry-After` (whole seconds) is
///   honoured but capped at the maximum backoff (10 s by default), so a server
///   asking for a long wait cannot stall the collector past that; the caller
///   retries again later anyway. After the last attempt: `SinkError::Unavailable`.
/// - 400 and 422 (the API refused the data itself): `SinkError::Rejected`. The
///   collector drops that batch.
/// - Any other answer, such as 401/403 (wrong or rotated API key), 404 (an
///   API without `/api/logs/batch`), 413 or a redirect: `SinkError::Unavailable`
///   at once, with a message saying what to fix. The collector keeps its
///   position and retries, so nothing is lost while the setup is fixed.
///
/// Redirects are never followed, so the API key is only sent to `api_url`.
///
/// The body is a JSON array of `RawLogEntry` (message, timestamp, service,
/// level, trace_id, fields); the API answers `200 {"accepted": n}`. A batch
/// over 1000 entries or 1 MiB is sent as several requests in order. If a
/// later request fails, the earlier ones are already stored, so a retry of
/// the whole batch may store those entries twice (delivery is at least once).
#[derive(Debug, Clone)]
pub struct HttpSink {
    client: reqwest::Client,
    url: String,
    api_key: Option<HeaderValue>,
    max_attempts: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl HttpSink {
    /// `api_url` is the API base, for example `http://api:3000`. An empty
    /// `api_key` means none. Defaults: 6 attempts, backoff 500 ms doubling to
    /// 10 s (about 20 s before `Unavailable`), 30 s per request.
    pub fn new(api_url: &str, api_key: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            // Never forward X-API-Key to another place.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        let api_key = api_key
            .filter(|k| !k.is_empty())
            .and_then(|k| HeaderValue::from_str(&k).ok())
            .map(|mut v| {
                v.set_sensitive(true);
                v
            });
        Self {
            client,
            url: format!("{}/api/logs/batch", api_url.trim_end_matches('/')),
            api_key,
            max_attempts: 6,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(10),
        }
    }

    /// Changes the retry schedule (`max_attempts` is at least 1). `max_backoff`
    /// also caps how long a `Retry-After` answer is waited for.
    pub fn with_retry(
        mut self,
        max_attempts: u32,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        self.max_attempts = max_attempts.max(1);
        self.initial_backoff = initial_backoff;
        self.max_backoff = max_backoff.max(initial_backoff);
        self
    }

    /// The full URL batches are posted to.
    pub fn endpoint(&self) -> &str {
        &self.url
    }

    async fn post_with_retry(&self, body: Vec<u8>, count: usize) -> Result<(), SinkError> {
        let mut backoff = self.initial_backoff;
        let mut last_error = String::new();
        for attempt in 1..=self.max_attempts {
            let mut req = self
                .client
                .post(&self.url)
                .header(CONTENT_TYPE, "application/json")
                .body(body.clone());
            if let Some(key) = &self.api_key {
                req = req.header(API_KEY_HEADER, key.clone());
            }
            let mut wait = backoff;
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        check_accepted(resp, count).await;
                        return Ok(());
                    }
                    let retry_after = resp
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let text = short_body(resp).await;
                    let message = format!("HTTP {}: {}", status.as_u16(), text);
                    match classify(status) {
                        Answer::Retry => {}
                        Answer::Rejected => return Err(SinkError::Rejected(message)),
                        Answer::Setup(hint) => {
                            return Err(SinkError::Unavailable(format!("{hint} ({message})")));
                        }
                    }
                    if let Some(after) = retry_after {
                        wait = after;
                    }
                    last_error = message;
                }
                Err(e) => last_error = e.without_url().to_string(),
            }
            if attempt < self.max_attempts {
                let wait = wait.min(self.max_backoff);
                debug!(attempt, error = %last_error, ?wait, "log batch POST failed, retrying");
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(self.max_backoff);
            }
        }
        Err(SinkError::Unavailable(last_error))
    }
}

enum Answer {
    /// Temporary: retry here with backoff.
    Retry,
    /// The data itself was refused: do not retry.
    Rejected,
    /// A setup problem (key, URL, limits): keep the position and wait.
    Setup(&'static str),
}

fn classify(status: StatusCode) -> Answer {
    match status {
        s if s.is_server_error() => Answer::Retry,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => Answer::Retry,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => Answer::Rejected,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Answer::Setup("the API refused the API key; check LOGAI_API_KEY")
        }
        StatusCode::NOT_FOUND => Answer::Setup(
            "the API has no /api/logs/batch; check STRATUM_API_URL and the API version",
        ),
        StatusCode::PAYLOAD_TOO_LARGE => {
            Answer::Setup("the API refused the request size; check its body size limit")
        }
        s if s.is_redirection() => Answer::Setup(
            "the API answered with a redirect, which is not followed; check STRATUM_API_URL",
        ),
        _ => Answer::Setup("unexpected answer from the API"),
    }
}

async fn short_body(resp: reqwest::Response) -> String {
    let text = resp.text().await.unwrap_or_default();
    text.chars().take(200).collect()
}

async fn check_accepted(resp: reqwest::Response, sent: usize) {
    #[derive(serde::Deserialize)]
    struct Accepted {
        accepted: usize,
    }
    match resp.json::<Accepted>().await {
        Ok(a) if a.accepted != sent => {
            warn!(
                sent,
                accepted = a.accepted,
                "API accepted a different number of log entries than sent"
            );
        }
        Ok(_) => {}
        Err(e) => debug!(error = %e.without_url(), "unexpected /api/logs/batch answer body"),
    }
}

fn to_raw(entry: LogEntry) -> RawLogEntry {
    RawLogEntry {
        message: entry.message,
        timestamp: Some(entry.timestamp),
        service: Some(entry.service),
        level: Some(entry.level),
        trace_id: entry.trace_id,
        fields: entry.fields,
    }
}

/// Serializes entries and groups them into request bodies that respect
/// `MAX_BATCH_ENTRIES` and `MAX_BATCH_BODY_BYTES` (a single larger entry
/// still gets a body of its own).
fn bodies(entries: Vec<LogEntry>) -> Result<Vec<(Vec<u8>, usize)>, SinkError> {
    let mut out = Vec::new();
    let mut body = Vec::with_capacity(4096);
    let mut count = 0usize;
    for entry in entries {
        let item = serde_json::to_vec(&to_raw(entry))
            .map_err(|e| SinkError::Rejected(format!("cannot encode log entry: {e}")))?;
        let full = count == MAX_BATCH_ENTRIES || body.len() + item.len() + 2 > MAX_BATCH_BODY_BYTES;
        if count > 0 && full {
            body.push(b']');
            out.push((std::mem::take(&mut body), count));
            count = 0;
        }
        body.push(if count == 0 { b'[' } else { b',' });
        body.extend_from_slice(&item);
        count += 1;
    }
    if count > 0 {
        body.push(b']');
        out.push((body, count));
    }
    Ok(out)
}

#[async_trait]
impl LogSink for HttpSink {
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        if entries.is_empty() {
            return Ok(());
        }
        for (body, count) in bodies(entries)? {
            self.post_with_retry(body, count).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use logai_core::LogLevel;

    fn entry(msg: &str) -> LogEntry {
        LogEntry::from_raw(RawLogEntry {
            message: msg.to_string(),
            timestamp: Some(Utc::now()),
            service: Some("svc".into()),
            level: Some(LogLevel::Warn),
            trace_id: None,
            fields: Default::default(),
        })
    }

    #[test]
    fn bodies_split_by_count_and_size() {
        let many: Vec<_> = (0..2500).map(|i| entry(&format!("m{i}"))).collect();
        let parts = bodies(many).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.1).collect::<Vec<_>>(),
            vec![1000, 1000, 500]
        );
        for (body, n) in &parts {
            let v: Vec<RawLogEntry> = serde_json::from_slice(body).unwrap();
            assert_eq!(v.len(), *n);
        }

        let big = "x".repeat(300 * 1024);
        let parts = bodies((0..7).map(|_| entry(&big)).collect()).unwrap();
        assert!(parts.len() >= 3);
        assert_eq!(parts.iter().map(|p| p.1).sum::<usize>(), 7);
        assert!(parts.iter().all(|(b, _)| b.len() <= MAX_BATCH_BODY_BYTES));
    }

    #[test]
    fn endpoint_and_empty_key() {
        let s = HttpSink::new("http://api:3000/", Some(String::new()));
        assert_eq!(s.endpoint(), "http://api:3000/api/logs/batch");
        assert!(s.api_key.is_none());
        // The key never shows in Debug output.
        let s = HttpSink::new("http://api:3000", Some("secret-marker".into()));
        assert!(!format!("{s:?}").contains("secret-marker"));
    }
}
