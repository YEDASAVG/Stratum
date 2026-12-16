//! ntfy (<https://ntfy.sh> or self-hosted). Publishes JSON to the server root
//! so non-ASCII titles never go into headers.

use super::{AlertEvent, AlertMessage, Notifier, NotifyError, Scrubber, post_json};
use crate::config::{ConfigError, NtfyConfig, Severity};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Serialize;

const KIND: &str = "ntfy";

pub struct NtfyNotifier {
    name: String,
    url: String,
    topic: String,
    headers: HeaderMap,
    min_severity: Severity,
    notify_resolved: bool,
    client: Client,
    scrubber: Scrubber,
}

#[derive(Serialize)]
struct NtfyMessage<'a> {
    topic: &'a str,
    title: String,
    message: String,
    priority: u8,
    tags: Vec<&'static str>,
}

impl NtfyNotifier {
    pub fn new(name: String, config: &NtfyConfig, client: Client) -> Result<Self, ConfigError> {
        let raw_url = super::validate_url(KIND, &name, "url", &config.url)?;
        let (url, topic) = resolve_topic(&name, &raw_url, &config.topic)?;
        let mut scrubber = Scrubber::default().secret(&topic);
        let mut headers = HeaderMap::new();
        if let Some(token) = config
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                ConfigError::Invalid(format!(
                    "notifier {KIND} \"{name}\": token contains characters not allowed in a header"
                ))
            })?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
            scrubber = scrubber.secret(token);
        }
        Ok(Self {
            name,
            url,
            topic,
            headers,
            min_severity: config.min_severity,
            notify_resolved: config.notify_resolved,
            client,
            scrubber,
        })
    }

    fn build_message<'a>(&'a self, alert: &AlertMessage) -> NtfyMessage<'a> {
        let (priority, tags) = match (alert.event, alert.severity) {
            (AlertEvent::Resolved, _) => (3, vec!["white_check_mark"]),
            (AlertEvent::Firing, Severity::Critical) => (5, vec!["rotating_light"]),
            (AlertEvent::Firing, Severity::Warning) => (4, vec!["warning"]),
            (AlertEvent::Firing, Severity::Info) => (3, vec!["information_source"]),
        };
        NtfyMessage {
            topic: &self.topic,
            title: alert.title(),
            message: alert.body_text(),
            priority,
            tags,
        }
    }
}

/// Split the configured server URL and topic. JSON publishing must go to the
/// server root: posting JSON to `https://ntfy.sh/my-topic` would show the raw
/// JSON as the message text. So a URL with a path is read as a topic URL:
/// - no `topic`: the last path segment is the topic;
/// - `topic` equal to the last segment: it is stripped from the URL;
/// - any other `topic`: error (ntfy under a sub-path is not supported).
///
/// Errors never contain the URL or the topic.
fn resolve_topic(name: &str, url: &str, topic: &str) -> Result<(String, String), ConfigError> {
    let invalid =
        |reason: &str| ConfigError::Invalid(format!("notifier {KIND} \"{name}\": {reason}"));
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid("url is not a valid http(s) URL"))?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(invalid("url must not contain a query or fragment"));
    }
    let topic = topic.trim();
    let segments: Vec<&str> = parsed
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    let root = {
        let mut root = parsed.clone();
        root.set_path("");
        root.as_str().trim_end_matches('/').to_string()
    };

    match (segments.as_slice(), topic.is_empty()) {
        ([], true) => Err(invalid("topic is empty")),
        ([], false) => {
            if topic.contains('/') {
                Err(invalid("topic must not contain '/'"))
            } else {
                Ok((root, topic.to_string()))
            }
        }
        ([only], true) => Ok((root, (*only).to_string())),
        ([only], false) if *only == topic => Ok((root, topic.to_string())),
        _ => Err(invalid(
            "url must be the server address only (for example https://ntfy.sh) and the topic goes in `topic`; ntfy under a sub-path is not supported",
        )),
    }
}

#[async_trait]
impl Notifier for NtfyNotifier {
    fn kind(&self) -> &'static str {
        KIND
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn min_severity(&self) -> Severity {
        self.min_severity
    }
    fn notify_resolved(&self) -> bool {
        self.notify_resolved
    }
    async fn send(&self, alert: &AlertMessage) -> Result<(), NotifyError> {
        let body = self.build_message(alert);
        post_json(
            &self.client,
            KIND,
            &self.url,
            &self.headers,
            &body,
            &self.scrubber,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::notify::default_client;

    fn config(url: String, token: Option<&str>) -> NtfyConfig {
        NtfyConfig {
            name: None,
            url,
            topic: "my-topic".to_string(),
            token: token.map(str::to_string),
            min_severity: Severity::Info,
            notify_resolved: false,
        }
    }

    #[tokio::test]
    async fn posts_json_to_server_root_with_bearer_token() {
        let server = FakeServer::start(vec![200], "{}").await;
        let notifier = NtfyNotifier::new(
            "phone".into(),
            &config(server.url("/"), Some("tk_abc")),
            default_client(),
        )
        .unwrap();
        notifier
            .send(&sample_message(Severity::Critical))
            .await
            .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/");
        assert_eq!(req.header("authorization"), Some("Bearer tk_abc"));
        assert!(
            req.header("content-type")
                .unwrap()
                .starts_with("application/json")
        );
        let json = req.json();
        assert_eq!(json["topic"], "my-topic");
        assert_eq!(json["title"], "[Stratum] Critical: Error Spike on api");
        assert_eq!(json["priority"], 5);
        assert_eq!(json["tags"][0], "rotating_light");
        assert!(
            json["message"]
                .as_str()
                .unwrap()
                .contains("Error count spike")
        );
    }

    #[tokio::test]
    async fn no_token_means_no_authorization_and_priorities_follow_severity() {
        let server = FakeServer::start(vec![200], "{}").await;
        let notifier = NtfyNotifier::new(
            "phone".into(),
            &config(server.url(""), None),
            default_client(),
        )
        .unwrap();
        notifier
            .send(&sample_message(Severity::Warning))
            .await
            .unwrap();
        notifier
            .send(&sample_message(Severity::Info))
            .await
            .unwrap();
        let resolved = AlertMessage::resolved(&sample_active_alert(Severity::Critical));
        notifier.send(&resolved).await.unwrap();

        let reqs = server.requests();
        assert!(reqs[0].header("authorization").is_none());
        assert_eq!(reqs[0].path, "/");
        assert_eq!(reqs[0].json()["priority"], 4);
        assert_eq!(reqs[1].json()["priority"], 3);
        assert_eq!(
            reqs[2].json()["title"],
            "[Stratum] Resolved: Error Spike on api"
        );
        assert_eq!(reqs[2].json()["tags"][0], "white_check_mark");
    }

    #[test]
    fn topic_in_url_is_detected() {
        let build = |url: &str, topic: &str| {
            let mut cfg = config(url.to_string(), None);
            cfg.topic = topic.to_string();
            NtfyNotifier::new("x".into(), &cfg, default_client())
        };
        // Full topic URL, no topic field: the path is the topic
        let n = build("https://ntfy.sh/alerts-SECRET/", "").unwrap();
        assert_eq!(
            (n.url.as_str(), n.topic.as_str()),
            ("https://ntfy.sh", "alerts-SECRET")
        );
        // Topic repeated in both places: stripped from the URL
        let n = build("https://ntfy.sh/alerts-SECRET", "alerts-SECRET").unwrap();
        assert_eq!(
            (n.url.as_str(), n.topic.as_str()),
            ("https://ntfy.sh", "alerts-SECRET")
        );
        // Plain server URL keeps its port
        let n = build("http://127.0.0.1:8080/", "t1").unwrap();
        assert_eq!(
            (n.url.as_str(), n.topic.as_str()),
            ("http://127.0.0.1:8080", "t1")
        );
        // Different topics, sub-paths and queries are clear errors without the secret
        for (url, topic) in [
            ("https://ntfy.sh/alerts-SECRET", "other-SECRET"),
            ("https://push.example.com/ntfy/alerts-SECRET", ""),
            ("https://ntfy.sh/?t=SECRET", "abc"),
        ] {
            let err = build(url, topic).err().expect(url).to_string();
            assert!(err.contains("notifier ntfy \"x\""), "{err}");
            assert!(!err.contains("SECRET"), "{err}");
        }
    }

    #[tokio::test]
    async fn topic_url_posts_json_to_server_root() {
        let server = FakeServer::start(vec![200], "{}").await;
        let mut cfg = config(server.url("/my-topic"), None);
        cfg.topic = String::new();
        let notifier = NtfyNotifier::new("phone".into(), &cfg, default_client()).unwrap();
        notifier
            .send(&sample_message(Severity::Warning))
            .await
            .unwrap();
        let req = &server.requests()[0];
        assert_eq!(req.path, "/");
        assert_eq!(req.json()["topic"], "my-topic");
    }

    #[test]
    fn rejects_empty_topic() {
        let mut cfg = config("https://ntfy.sh".into(), None);
        cfg.topic = " ".into();
        assert!(NtfyNotifier::new("x".into(), &cfg, default_client()).is_err());
    }
}
