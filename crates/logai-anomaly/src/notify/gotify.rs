//! Gotify. The token goes in the `X-Gotify-Key` header, never in the URL.

use super::{AlertEvent, AlertMessage, Notifier, NotifyError, Scrubber, post_json};
use crate::config::{ConfigError, GotifyConfig, Severity};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;

const KIND: &str = "gotify";

pub struct GotifyNotifier {
    name: String,
    endpoint: String,
    headers: HeaderMap,
    min_severity: Severity,
    notify_resolved: bool,
    client: Client,
    scrubber: Scrubber,
}

#[derive(Serialize)]
struct GotifyMessage {
    title: String,
    message: String,
    priority: u8,
}

impl GotifyNotifier {
    pub fn new(name: String, config: &GotifyConfig, client: Client) -> Result<Self, ConfigError> {
        let url = super::validate_url(KIND, &name, "url", &config.url)?;
        let token = super::require_non_empty(KIND, &name, "token", &config.token)?;
        let mut value = HeaderValue::from_str(&token).map_err(|_| {
            ConfigError::Invalid(format!(
                "notifier {KIND} \"{name}\": token contains characters not allowed in a header"
            ))
        })?;
        value.set_sensitive(true);
        let scrubber = Scrubber::default().secret(&token);
        let mut headers = HeaderMap::new();
        headers.insert(HeaderName::from_static("x-gotify-key"), value);
        Ok(Self {
            name,
            endpoint: format!("{}/message", url.trim_end_matches('/')),
            headers,
            min_severity: config.min_severity,
            notify_resolved: config.notify_resolved,
            client,
            scrubber,
        })
    }

    fn build_message(alert: &AlertMessage) -> GotifyMessage {
        let priority = match (alert.event, alert.severity) {
            (AlertEvent::Resolved, _) => 2,
            (AlertEvent::Firing, Severity::Critical) => 8,
            (AlertEvent::Firing, Severity::Warning) => 5,
            (AlertEvent::Firing, Severity::Info) => 2,
        };
        GotifyMessage {
            title: alert.title(),
            message: alert.body_text(),
            priority,
        }
    }
}

#[async_trait]
impl Notifier for GotifyNotifier {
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
        let body = Self::build_message(alert);
        post_json(
            &self.client,
            KIND,
            &self.endpoint,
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

    #[tokio::test]
    async fn posts_to_message_with_key_header_not_query() {
        let server = FakeServer::start(vec![200], "{}").await;
        let notifier = GotifyNotifier::new(
            "home".into(),
            &GotifyConfig {
                name: None,
                url: server.url("/gotify/"),
                token: "A1b2C3".into(),
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        )
        .unwrap();
        notifier
            .send(&sample_message(Severity::Critical))
            .await
            .unwrap();
        notifier
            .send(&sample_message(Severity::Warning))
            .await
            .unwrap();
        notifier
            .send(&sample_message(Severity::Info))
            .await
            .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 3);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/gotify/message");
        assert!(!req.path.contains("token"));
        assert_eq!(req.header("x-gotify-key"), Some("A1b2C3"));
        let json = req.json();
        assert_eq!(json["title"], "[Stratum] Critical: Error Spike on api");
        assert!(
            json["message"]
                .as_str()
                .unwrap()
                .contains("Error count spike")
        );
        assert_eq!(json["priority"], 8);
        assert_eq!(reqs[1].json()["priority"], 5);
        assert_eq!(reqs[2].json()["priority"], 2);
    }
}
