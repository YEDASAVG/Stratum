//! Generic JSON webhook (body version 1).

use super::{AlertEvent, AlertMessage, Notifier, NotifyError, Scrubber, post_json};
use crate::config::{ConfigError, Severity, WebhookConfig};
use async_trait::async_trait;
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use uuid::Uuid;

const KIND: &str = "webhook";

pub struct WebhookNotifier {
    name: String,
    url: String,
    headers: HeaderMap,
    min_severity: Severity,
    notify_resolved: bool,
    client: Client,
    scrubber: Scrubber,
}

/// Webhook body, version 1 (section 9.2 of `docs/design/lite.md`).
#[derive(Serialize)]
struct WebhookBody<'a> {
    version: u8,
    source: &'static str,
    event: &'static str,
    alert_id: Uuid,
    rule: &'a str,
    service: &'a str,
    severity: &'static str,
    message: &'a str,
    current_value: Option<f64>,
    expected_value: Option<f64>,
    fired_at: String,
}

impl WebhookNotifier {
    pub fn new(name: String, config: &WebhookConfig, client: Client) -> Result<Self, ConfigError> {
        let url = super::validate_url(KIND, &name, "url", &config.url)?;
        let mut scrubber = Scrubber::default().url(&url);
        let mut headers = HeaderMap::new();
        for (key, value) in &config.headers {
            let header_name = HeaderName::from_bytes(key.trim().as_bytes()).map_err(|_| {
                ConfigError::Invalid(format!(
                    "notifier {KIND} \"{name}\": header name {key:?} is not valid"
                ))
            })?;
            let mut header_value = HeaderValue::from_str(value.trim()).map_err(|_| {
                ConfigError::Invalid(format!(
                    "notifier {KIND} \"{name}\": value of header {key:?} contains characters not allowed in a header"
                ))
            })?;
            header_value.set_sensitive(true);
            scrubber = scrubber.header_value(value);
            // `insert` (not append): one value per header name, whatever its case.
            if headers.insert(header_name, header_value).is_some() {
                return Err(ConfigError::Invalid(format!(
                    "notifier {KIND} \"{name}\": header {key:?} is set twice"
                )));
            }
        }
        Ok(Self {
            name,
            url,
            headers,
            min_severity: config.min_severity,
            notify_resolved: config.notify_resolved,
            client,
            scrubber,
        })
    }

    fn build_body(alert: &AlertMessage) -> WebhookBody<'_> {
        WebhookBody {
            version: 1,
            source: "stratum",
            event: match alert.event {
                AlertEvent::Firing => "alert.firing",
                AlertEvent::Resolved => "alert.resolved",
            },
            alert_id: alert.alert_id,
            rule: &alert.rule,
            service: &alert.service,
            severity: alert.severity.as_str(),
            message: &alert.message,
            current_value: alert.current_value,
            expected_value: alert.expected_value,
            fired_at: alert
                .fired_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }
    }
}

#[async_trait]
impl Notifier for WebhookNotifier {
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
        let body = Self::build_body(alert);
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
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn posts_version_one_body_with_extra_headers() {
        let server = FakeServer::start(vec![200], "ok").await;
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer hook-token".to_string());
        headers.insert("X-Extra".to_string(), "yes".to_string());
        let notifier = WebhookNotifier::new(
            "hook".into(),
            &WebhookConfig {
                name: None,
                url: server.url("/hooks/stratum?src=1"),
                headers,
                min_severity: Severity::Info,
                notify_resolved: true,
            },
            default_client(),
        )
        .unwrap();
        let active = sample_active_alert(Severity::Warning);
        let msg = AlertMessage::firing(&active);
        notifier.send(&msg).await.unwrap();
        notifier
            .send(&AlertMessage::resolved(&active))
            .await
            .unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/hooks/stratum?src=1");
        assert_eq!(req.header("authorization"), Some("Bearer hook-token"));
        assert_eq!(req.header("x-extra"), Some("yes"));
        let json = req.json();
        assert_eq!(json["version"], 1);
        assert_eq!(json["source"], "stratum");
        assert_eq!(json["event"], "alert.firing");
        assert_eq!(json["alert_id"], active.id.to_string());
        assert_eq!(json["rule"], "Error Spike");
        assert_eq!(json["service"], "api");
        assert_eq!(json["severity"], "warning");
        assert_eq!(json["message"], "Error count spike detected: 30 errors");
        assert_eq!(json["current_value"], 30.0);
        assert_eq!(json["expected_value"], 5.0);
        assert_eq!(
            json["fired_at"],
            active
                .firing_at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        assert!(json["fired_at"].as_str().unwrap().ends_with('Z'));

        let resolved = reqs[1].json();
        assert_eq!(resolved["event"], "alert.resolved");
        assert!(resolved["current_value"].is_null());
        assert_eq!(resolved["alert_id"], active.id.to_string());
    }

    #[tokio::test]
    async fn custom_content_type_replaces_json_one() {
        let server = FakeServer::start(vec![200], "ok").await;
        let mut headers = BTreeMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "application/vnd.stratum+json".to_string(),
        );
        let notifier = WebhookNotifier::new(
            "hook".into(),
            &WebhookConfig {
                name: None,
                url: server.url("/hook"),
                headers,
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        )
        .unwrap();
        notifier
            .send(&sample_message(Severity::Info))
            .await
            .unwrap();
        let req = &server.requests()[0];
        let content_types: Vec<&str> = req
            .headers
            .iter()
            .filter(|(k, _)| k == "content-type")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(content_types, vec!["application/vnd.stratum+json"]);
        assert_eq!(req.json()["version"], 1);
    }

    #[test]
    fn same_header_twice_in_any_case_is_a_config_error() {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_string(), "a/b".to_string());
        headers.insert("Content-Type".to_string(), "c/d".to_string());
        let result = WebhookNotifier::new(
            "hook".into(),
            &WebhookConfig {
                name: None,
                url: "https://example.com/h".into(),
                headers,
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn invalid_header_name_is_a_config_error() {
        let mut headers = BTreeMap::new();
        headers.insert("Bad Header".to_string(), "v".to_string());
        let result = WebhookNotifier::new(
            "hook".into(),
            &WebhookConfig {
                name: None,
                url: "https://example.com/h".into(),
                headers,
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        );
        assert!(result.is_err());
    }
}
