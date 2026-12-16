//! Alert notification channels (ntfy, Discord, Gotify, generic webhook, Slack).
//!
//! Every channel implements [`Notifier`]. [`build_notifiers`] turns the
//! `[slack]` and `[[notifiers]]` config into a list the runner sends to.
//! Errors never contain request URLs, tokens, topics or header values.

pub mod discord;
pub mod gotify;
pub mod ntfy;
pub mod slack;
pub mod webhook;

use crate::alerting::ActiveAlert;
use crate::config::{AnomalyConfig, ConfigError, NotifierConfig, Severity};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Client;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::error;
use uuid::Uuid;

pub use discord::DiscordNotifier;
pub use gotify::GotifyNotifier;
pub use ntfy::NtfyNotifier;
pub use slack::SlackNotifier;
pub use webhook::WebhookNotifier;

/// Total time allowed for one notification request.
pub const NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed to open the connection.
pub const NOTIFY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Error bodies are cut to this many characters.
const ERROR_BODY_LIMIT: usize = 200;
/// At most this many bytes of an error body are read from the network.
const ERROR_BODY_READ_LIMIT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertEvent {
    Firing,
    Resolved,
}

#[derive(Debug, Clone)]
pub struct AlertMessage {
    pub alert_id: Uuid,
    pub event: AlertEvent,
    pub rule: String,
    pub service: String,
    pub severity: Severity,
    pub message: String,
    pub current_value: Option<f64>,
    pub expected_value: Option<f64>,
    pub fired_at: DateTime<Utc>,
}

impl AlertMessage {
    /// Message for an alert that is firing.
    pub fn firing(alert: &ActiveAlert) -> Self {
        Self {
            alert_id: alert.id,
            event: AlertEvent::Firing,
            rule: alert.key.rule_name.clone(),
            service: alert.key.service.clone(),
            severity: alert.severity,
            message: alert.message.clone(),
            current_value: Some(alert.current_value),
            expected_value: Some(alert.expected_value),
            fired_at: alert.firing_at,
        }
    }

    /// Message for an alert that cleared. Values are left out because the
    /// last firing values no longer describe the service.
    pub fn resolved(alert: &ActiveAlert) -> Self {
        Self {
            event: AlertEvent::Resolved,
            current_value: None,
            expected_value: None,
            ..Self::firing(alert)
        }
    }

    /// Message text plus the measured values when known.
    pub(crate) fn body_text(&self) -> String {
        match (self.event, self.current_value, self.expected_value) {
            (AlertEvent::Resolved, _, _) => {
                format!("Resolved: {}", self.message)
            }
            (AlertEvent::Firing, Some(current), Some(expected)) => format!(
                "{}\nCurrent value: {current:.2}, expected: {expected:.2}",
                self.message
            ),
            _ => self.message.clone(),
        }
    }

    /// `[Stratum] Warning: Error Spike on api`, or `[Stratum] Resolved: ...`.
    pub(crate) fn title(&self) -> String {
        let label = match self.event {
            AlertEvent::Firing => self.severity.label(),
            AlertEvent::Resolved => "Resolved",
        };
        format!("[Stratum] {label}: {} on {}", self.rule, self.service)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    /// Network error, already stripped of the URL.
    #[error("request failed: {0}")]
    Transport(String),
    /// Non-2xx answer; body cut to 200 characters.
    #[error("{kind} answered HTTP {status}: {body}")]
    Status {
        kind: &'static str,
        status: u16,
        body: String,
    },
    /// The channel cannot send at all (for example legacy `[slack]` enabled
    /// with an empty `webhook_url`).
    #[error("{kind} is not configured: {reason}")]
    NotConfigured {
        kind: &'static str,
        reason: &'static str,
    },
}

#[async_trait]
pub trait Notifier: Send + Sync {
    /// "ntfy", "discord", "gotify", "webhook" or "slack".
    fn kind(&self) -> &'static str;
    /// From config; never contains secrets.
    fn name(&self) -> &str;
    /// Alerts below this severity are not sent. Default Info.
    fn min_severity(&self) -> Severity;
    /// Whether cleared alerts are sent too. Default false.
    fn notify_resolved(&self) -> bool;
    async fn send(&self, alert: &AlertMessage) -> Result<(), NotifyError>;
}

/// The shared HTTP client: 10 s total, 5 s connect, redirects not followed
/// (a redirect could carry `X-Gotify-Key` or custom webhook headers to
/// another host, and a 307 would replay the POST there).
pub fn default_client() -> Client {
    client_with_timeout(NOTIFY_TIMEOUT)
}

pub(crate) fn client_with_timeout(timeout: Duration) -> Client {
    Client::builder()
        .connect_timeout(NOTIFY_CONNECT_TIMEOUT.min(timeout))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// Build every configured notifier. Invalid entries are logged (by kind and
/// name only) and skipped; call [`try_build_notifiers`] at startup to turn
/// them into an error instead.
pub fn build_notifiers(config: &AnomalyConfig) -> Vec<Arc<dyn Notifier>> {
    let client = default_client();
    planned(config)
        .into_iter()
        .filter_map(|plan| match plan.build(client.clone()) {
            Ok(n) => Some(n),
            Err(e) => {
                error!(error = %e, "Skipping invalid notifier");
                None
            }
        })
        .collect()
}

/// Build every configured notifier, failing on the first invalid entry.
/// Legacy `[slack]` enabled with an empty URL is not an error (v0.2.0
/// behaviour: it fails at send time and the caller warns at startup).
pub fn try_build_notifiers(config: &AnomalyConfig) -> Result<Vec<Arc<dyn Notifier>>, ConfigError> {
    let client = default_client();
    planned(config)
        .into_iter()
        .map(|plan| plan.build(client.clone()))
        .collect()
}

enum Plan<'a> {
    LegacySlack {
        name: String,
        url: &'a str,
    },
    Entry {
        name: String,
        config: &'a NotifierConfig,
    },
}

impl Plan<'_> {
    fn build(self, client: Client) -> Result<Arc<dyn Notifier>, ConfigError> {
        Ok(match self {
            Plan::LegacySlack { name, url } => Arc::new(SlackNotifier::legacy(name, url, client)),
            Plan::Entry { name, config } => match config {
                NotifierConfig::Ntfy(c) => Arc::new(NtfyNotifier::new(name, c, client)?),
                NotifierConfig::Discord(c) => Arc::new(DiscordNotifier::new(name, c, client)?),
                NotifierConfig::Gotify(c) => Arc::new(GotifyNotifier::new(name, c, client)?),
                NotifierConfig::Webhook(c) => Arc::new(WebhookNotifier::new(name, c, client)?),
                NotifierConfig::Slack(c) => Arc::new(SlackNotifier::new(name, c, client)?),
            },
        })
    }
}

/// Decide names: the configured name, else the kind, numbered from the second
/// unnamed notifier of the same kind ("ntfy", "ntfy-2", ...).
fn planned(config: &AnomalyConfig) -> Vec<Plan<'_>> {
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    let mut default_name = |kind: &'static str| {
        let n = counts.entry(kind).or_insert(0);
        *n += 1;
        if *n == 1 {
            kind.to_string()
        } else {
            format!("{kind}-{n}")
        }
    };

    let mut plans = Vec::new();
    if config.slack.enabled {
        plans.push(Plan::LegacySlack {
            name: default_name("slack"),
            url: &config.slack.webhook_url,
        });
    }
    for entry in &config.notifiers {
        let name = match entry.name().map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => n.to_string(),
            None => default_name(entry.kind()),
        };
        plans.push(Plan::Entry {
            name,
            config: entry,
        });
    }
    plans
}

/// Check that `raw` is an absolute http(s) URL with a host. Returns the
/// trimmed string. Errors never contain the URL.
pub(crate) fn validate_url(
    kind: &str,
    name: &str,
    field: &str,
    raw: &str,
) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Invalid(format!(
            "notifier {kind} \"{name}\": {field} is empty"
        )));
    }
    match reqwest::Url::parse(trimmed) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            Ok(trimmed.to_string())
        }
        _ => Err(ConfigError::Invalid(format!(
            "notifier {kind} \"{name}\": {field} is not a valid http(s) URL"
        ))),
    }
}

pub(crate) fn require_non_empty(
    kind: &str,
    name: &str,
    field: &str,
    value: &str,
) -> Result<String, ConfigError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        Err(ConfigError::Invalid(format!(
            "notifier {kind} \"{name}\": {field} is empty"
        )))
    } else {
        Ok(trimmed.to_string())
    }
}

/// Removes known secrets from text before it goes into an error.
#[derive(Clone, Default)]
pub(crate) struct Scrubber {
    secrets: Vec<String>,
}

impl Scrubber {
    /// Add a secret value. Very short values are ignored so that ordinary
    /// words are not mangled.
    pub(crate) fn secret(mut self, value: &str) -> Self {
        let v = value.trim();
        if v.len() >= 3 && !self.secrets.iter().any(|s| s == v) {
            self.secrets.push(v.to_string());
        }
        self
    }

    /// Add a header value: the whole value and each long word in it (so the
    /// token of `Bearer <token>` is caught on its own too).
    pub(crate) fn header_value(self, value: &str) -> Self {
        let mut this = self.secret(value);
        for word in value.split_whitespace() {
            if word.len() >= 8 {
                this = this.secret(word);
            }
        }
        this
    }

    /// Add a URL: the whole URL and its path plus query are secrets.
    pub(crate) fn url(self, raw: &str) -> Self {
        let mut this = self.secret(raw);
        if let Ok(url) = reqwest::Url::parse(raw.trim()) {
            let mut tail = url.path().to_string();
            if let Some(q) = url.query() {
                tail.push('?');
                tail.push_str(q);
            }
            if tail != "/" {
                this = this.secret(&tail);
            }
            // Long path segments are usually tokens; short ones ("api") are not.
            for segment in url.path_segments().into_iter().flatten() {
                if segment.len() >= 8 {
                    this = this.secret(segment);
                }
            }
            if let Some(q) = url.query() {
                this = this.secret(q);
            }
            if let Some(p) = url.password() {
                this = this.secret(p);
            }
        }
        this
    }

    pub(crate) fn scrub(&self, text: &str) -> String {
        // Longest first so a full URL is replaced before its parts.
        let mut secrets: Vec<&String> = self.secrets.iter().collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = text.to_string();
        for s in secrets {
            if out.contains(s.as_str()) {
                out = out.replace(s.as_str(), "<redacted>");
            }
        }
        out
    }
}

/// Network error without the URL, with its causes, scrubbed.
pub(crate) fn transport_error(err: reqwest::Error, scrubber: &Scrubber) -> NotifyError {
    let err = err.without_url();
    let mut text = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    NotifyError::Transport(scrubber.scrub(&text))
}

/// Turn a response into `Ok` (2xx) or a scrubbed [`NotifyError::Status`].
pub(crate) async fn check_response(
    kind: &'static str,
    response: reqwest::Response,
    scrubber: &Scrubber,
) -> Result<(), NotifyError> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    if status.is_redirection() {
        return Err(NotifyError::Status {
            kind,
            status: status.as_u16(),
            body: "redirects are not followed; set the URL to the final address".to_string(),
        });
    }
    let body = read_capped(response, ERROR_BODY_READ_LIMIT).await;
    let body = scrubber.scrub(&body);
    Err(NotifyError::Status {
        kind,
        status: status.as_u16(),
        body: truncate_chars(&body, ERROR_BODY_LIMIT),
    })
}

/// Read at most `limit` bytes of the body (lossy UTF-8). Read errors end
/// the read early; the error body is only informational.
async fn read_capped(mut response: reqwest::Response, limit: usize) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(limit - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Cut `text` to at most `max` characters (not bytes).
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// POST `body` as JSON with `headers`, mapping every failure to a scrubbed
/// [`NotifyError`].
pub(crate) async fn post_json<T: serde::Serialize + ?Sized>(
    client: &Client,
    kind: &'static str,
    url: &str,
    headers: &reqwest::header::HeaderMap,
    body: &T,
    scrubber: &Scrubber,
) -> Result<(), NotifyError> {
    // Headers first: `json()` only sets Content-Type when none is present, so
    // a configured Content-Type replaces the JSON one instead of duplicating it.
    let response = client
        .post(url)
        .headers(headers.clone())
        .json(body)
        .send()
        .await
        .map_err(|e| transport_error(e, scrubber))?;
    check_response(kind, response, scrubber).await
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A tiny HTTP/1.1 server on a local TCP port that records requests.

    use super::*;
    use crate::alerting::{AlertKey, AlertState};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Debug, Clone)]
    pub struct Recorded {
        pub method: String,
        pub path: String,
        /// Lowercase header names.
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Recorded {
        pub fn header(&self, name: &str) -> Option<&str> {
            let name = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.as_str())
        }

        pub fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("request body should be JSON")
        }
    }

    pub struct FakeServer {
        pub addr: std::net::SocketAddr,
        requests: Arc<Mutex<Vec<Recorded>>>,
        task: tokio::task::JoinHandle<()>,
    }

    enum Answer {
        /// Statuses in order (the last one repeats), extra header lines, body.
        Statuses(Vec<u16>, String, String),
        /// Write these bytes, then keep the connection open.
        RawThenHold(String),
        /// Never answer.
        Silent,
    }

    impl FakeServer {
        /// Answer with `statuses` in order (the last one repeats) and `body`.
        pub async fn start(statuses: Vec<u16>, body: &str) -> Self {
            Self::start_with_headers(statuses, "", body).await
        }

        /// Like `start`, with extra response header lines (each ending in `\r\n`).
        pub async fn start_with_headers(statuses: Vec<u16>, headers: &str, body: &str) -> Self {
            Self::spawn(Answer::Statuses(
                statuses,
                headers.to_string(),
                body.to_string(),
            ))
            .await
        }

        /// Write `raw` as the whole answer so far, then never finish it.
        pub async fn raw_then_hold(raw: String) -> Self {
            Self::spawn(Answer::RawThenHold(raw)).await
        }

        /// Accept connections and read requests but never answer.
        pub async fn silent() -> Self {
            Self::spawn(Answer::Silent).await
        }

        async fn spawn(answers: Answer) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let task = tokio::spawn(async move {
                let mut held = Vec::new();
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let Some(request) = read_request(&mut socket).await else {
                        continue;
                    };
                    let attempt = {
                        let mut list = recorded.lock().unwrap();
                        list.push(request);
                        list.len() - 1
                    };
                    match &answers {
                        Answer::Statuses(statuses, headers, body) => {
                            let status = statuses
                                .get(attempt)
                                .or(statuses.last())
                                .copied()
                                .unwrap_or(200);
                            let response = format!(
                                "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(response.as_bytes()).await;
                            let _ = socket.shutdown().await;
                        }
                        Answer::RawThenHold(raw) => {
                            let _ = socket.write_all(raw.as_bytes()).await;
                            held.push(socket);
                        }
                        Answer::Silent => held.push(socket),
                    }
                }
            });
            Self {
                addr,
                requests,
                task,
            }
        }

        pub fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }

        pub fn requests(&self) -> Vec<Recorded> {
            self.requests.lock().unwrap().clone()
        }

        pub fn count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_request(socket: &mut TcpStream) -> Option<Recorded> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_string();
        let path = first.next()?.to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let length: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + length {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
        Some(Recorded {
            method,
            path,
            headers,
            body,
        })
    }

    pub fn sample_active_alert(severity: Severity) -> ActiveAlert {
        let now = Utc::now();
        ActiveAlert {
            id: Uuid::new_v4(),
            key: AlertKey {
                rule_name: "Error Spike".to_string(),
                service: "api".to_string(),
            },
            state: AlertState::Firing,
            severity,
            message: "Error count spike detected: 30 errors".to_string(),
            current_value: 30.0,
            expected_value: 5.0,
            firing_at: now,
            last_notified_at: now,
            acknowledged_at: None,
        }
    }

    pub fn sample_message(severity: Severity) -> AlertMessage {
        AlertMessage::firing(&sample_active_alert(severity))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::config::{
        DiscordConfig, GotifyConfig, NtfyConfig, SlackNotifierConfig, WebhookConfig,
    };
    use std::collections::BTreeMap;
    use std::time::Instant;

    const MARKER: &str = "SECRETMARKER42";

    fn ntfy_cfg(url: String, topic: &str, token: Option<&str>) -> NtfyConfig {
        NtfyConfig {
            name: None,
            url,
            topic: topic.to_string(),
            token: token.map(str::to_string),
            min_severity: Severity::Info,
            notify_resolved: false,
        }
    }

    /// One notifier of every kind, all pointed at `base` (a server root URL),
    /// with the secret marker in every secret field.
    fn all_notifiers(base: &str, client: Client) -> Vec<Arc<dyn Notifier>> {
        let topic = format!("topic-{MARKER}");
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), format!("Bearer {MARKER}"));
        vec![
            Arc::new(
                NtfyNotifier::new(
                    "phone".into(),
                    &ntfy_cfg(base.to_string(), &topic, Some(MARKER)),
                    client.clone(),
                )
                .unwrap(),
            ),
            Arc::new(
                DiscordNotifier::new(
                    "discord".into(),
                    &DiscordConfig {
                        name: None,
                        webhook_url: format!("{base}/api/webhooks/1/{MARKER}"),
                        min_severity: Severity::Info,
                        notify_resolved: false,
                    },
                    client.clone(),
                )
                .unwrap(),
            ),
            Arc::new(
                GotifyNotifier::new(
                    "gotify".into(),
                    &GotifyConfig {
                        name: None,
                        url: base.to_string(),
                        token: MARKER.to_string(),
                        min_severity: Severity::Info,
                        notify_resolved: false,
                    },
                    client.clone(),
                )
                .unwrap(),
            ),
            Arc::new(
                WebhookNotifier::new(
                    "webhook".into(),
                    &WebhookConfig {
                        name: None,
                        url: format!("{base}/hooks/{MARKER}?key={MARKER}"),
                        headers,
                        min_severity: Severity::Info,
                        notify_resolved: false,
                    },
                    client.clone(),
                )
                .unwrap(),
            ),
            Arc::new(
                SlackNotifier::new(
                    "slack".into(),
                    &SlackNotifierConfig {
                        name: None,
                        webhook_url: format!("{base}/services/T0/B0/{MARKER}"),
                        min_severity: Severity::Info,
                        notify_resolved: false,
                    },
                    client,
                )
                .unwrap(),
            ),
        ]
    }

    #[tokio::test]
    async fn transport_errors_contain_no_secrets() {
        let client = client_with_timeout(Duration::from_secs(2));
        for notifier in all_notifiers("http://127.0.0.1:1", client) {
            let err = notifier
                .send(&sample_message(Severity::Critical))
                .await
                .unwrap_err();
            let text = err.to_string();
            assert!(matches!(err, NotifyError::Transport(_)), "{text}");
            assert!(!text.contains(MARKER), "{}: {text}", notifier.kind());
            assert!(!text.contains("topic-"), "{}: {text}", notifier.kind());
        }
    }

    #[tokio::test]
    async fn status_errors_contain_no_secrets_and_are_cut() {
        // The server echoes every secret back in a long error body.
        let echo = format!(
            "bad request for topic-{MARKER} key {MARKER} /api/webhooks/1/{MARKER} {}",
            "x".repeat(400)
        );
        let server = FakeServer::start(vec![500], &echo).await;
        let base = server.url("");
        for notifier in all_notifiers(&base, default_client()) {
            let err = notifier
                .send(&sample_message(Severity::Critical))
                .await
                .unwrap_err();
            let text = err.to_string();
            match &err {
                NotifyError::Status { kind, status, body } => {
                    assert_eq!(*kind, notifier.kind());
                    assert_eq!(*status, 500);
                    assert!(body.chars().count() <= 200);
                }
                other => panic!("expected status error, got {other:?}"),
            }
            assert!(!text.contains(MARKER), "{}: {text}", notifier.kind());
            assert!(!format!("{err:?}").contains(MARKER));
        }
    }

    #[tokio::test]
    async fn never_answering_server_fails_within_eleven_seconds() {
        let server = FakeServer::silent().await;
        let base = server.url("");
        let notifiers = all_notifiers(&base, default_client());
        let started = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for notifier in notifiers {
            set.spawn(async move {
                let result = notifier.send(&sample_message(Severity::Warning)).await;
                (notifier.kind(), result)
            });
        }
        let mut done = 0;
        while let Some(joined) = set.join_next().await {
            let (kind, result) = joined.unwrap();
            let err = result.expect_err("silent server must time out");
            assert!(matches!(err, NotifyError::Transport(_)), "{kind}: {err}");
            done += 1;
        }
        assert_eq!(done, 5);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(11), "took {elapsed:?}");
        assert!(server.count() >= 5);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let target = FakeServer::start(vec![200], "ok").await;
        let location = format!("Location: {}\r\n", target.url("/stolen"));
        let redirector = FakeServer::start_with_headers(vec![307], &location, "").await;
        let base = redirector.url("");
        for notifier in all_notifiers(&base, default_client()) {
            let err = notifier
                .send(&sample_message(Severity::Critical))
                .await
                .unwrap_err();
            match &err {
                NotifyError::Status { status, body, .. } => {
                    assert_eq!(*status, 307);
                    assert!(body.contains("redirects are not followed"), "{body}");
                }
                other => panic!("{}: expected status error, got {other:?}", notifier.kind()),
            }
            assert!(!err.to_string().contains(MARKER));
        }
        assert_eq!(redirector.count(), 5);
        assert_eq!(
            target.count(),
            0,
            "no request may reach the redirect target"
        );
    }

    #[tokio::test]
    async fn error_body_read_is_capped() {
        // Claims 10 MB, sends 8 KB, then stalls. Reading it all would hang
        // until the 10 s timeout; the capped read returns at once.
        let raw = format!(
            "HTTP/1.1 500 X\r\nContent-Length: 10000000\r\n\r\n{}",
            "e".repeat(8192)
        );
        let server = FakeServer::raw_then_hold(raw).await;
        let notifier = &all_notifiers(&server.url(""), default_client())[0];
        let started = Instant::now();
        let err = notifier
            .send(&sample_message(Severity::Info))
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        match err {
            NotifyError::Status { status, body, .. } => {
                assert_eq!(status, 500);
                assert_eq!(body, "e".repeat(200));
            }
            other => panic!("expected status error, got {other:?}"),
        }
    }

    #[test]
    fn scrubber_replaces_url_parts_and_ignores_tiny_values() {
        let s = Scrubber::default()
            .url("https://hooks.example.com/services/T1/B2/abcdefgh12?x=yz9")
            .secret("ab");
        let out = s.scrub(
            "failed https://hooks.example.com/services/T1/B2/abcdefgh12?x=yz9 and abcdefgh12 ab",
        );
        assert!(!out.contains("abcdefgh12"));
        assert!(!out.contains("services/T1"));
        assert!(
            out.contains(" ab"),
            "two-character values are not scrubbed: {out}"
        );
    }

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate_chars("héllo", 2), "hé");
        assert_eq!(truncate_chars("hi", 10), "hi");
    }

    #[test]
    fn build_notifiers_names_and_skips_invalid_entries() {
        let toml_content = r#"
check_interval_seconds = 60

[slack]
enabled = true
webhook_url = "https://hooks.slack.com/services/T/B/X"

[[notifiers]]
type = "ntfy"
topic = "one"

[[notifiers]]
type = "ntfy"
name = "phone"
topic = "two"

[[notifiers]]
type = "ntfy"
topic = "three"

[[notifiers]]
type = "gotify"
url = "https://gotify.example.com"
token = "   "
"#;
        let config: AnomalyConfig = toml::from_str(toml_content).unwrap();
        let built = build_notifiers(&config);
        let names: Vec<(&str, &str)> = built.iter().map(|n| (n.kind(), n.name())).collect();
        assert_eq!(
            names,
            vec![
                ("slack", "slack"),
                ("ntfy", "ntfy"),
                ("ntfy", "phone"),
                ("ntfy", "ntfy-2"),
            ]
        );
        let err = try_build_notifiers(&config)
            .err()
            .expect("empty gotify token");
        assert_eq!(
            err.to_string(),
            "notifier gotify \"gotify\": token is empty"
        );
    }

    #[test]
    fn invalid_urls_are_rejected_without_echoing_them() {
        let toml_content = format!(
            r#"
check_interval_seconds = 60

[[notifiers]]
type = "discord"
webhook_url = "ftp://example.com/{MARKER}"
"#
        );
        let config: AnomalyConfig = toml::from_str(&toml_content).unwrap();
        let err = try_build_notifiers(&config).err().unwrap().to_string();
        assert!(err.contains("not a valid http(s) URL"), "{err}");
        assert!(!err.contains(MARKER));
    }

    #[test]
    fn legacy_slack_with_empty_url_is_not_a_startup_error() {
        let toml_content = r#"
check_interval_seconds = 60

[slack]
enabled = true
webhook_url = ""
"#;
        let config: AnomalyConfig = toml::from_str(toml_content).unwrap();
        let built = try_build_notifiers(&config).unwrap();
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].kind(), "slack");
    }

    #[test]
    fn titles_and_body_text() {
        let msg = sample_message(Severity::Critical);
        assert_eq!(msg.title(), "[Stratum] Critical: Error Spike on api");
        assert!(
            msg.body_text()
                .contains("Current value: 30.00, expected: 5.00")
        );
        let resolved = AlertMessage::resolved(&sample_active_alert(Severity::Critical));
        assert_eq!(resolved.title(), "[Stratum] Resolved: Error Spike on api");
        assert_eq!(resolved.current_value, None);
        assert_eq!(resolved.event, AlertEvent::Resolved);
    }
}
