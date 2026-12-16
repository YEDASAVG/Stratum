//! Slack incoming webhook, today's message format behind [`Notifier`].

use super::{AlertEvent, AlertMessage, Notifier, NotifyError, Scrubber, post_json};
use crate::config::{ConfigError, Severity, SlackNotifierConfig};
use async_trait::async_trait;
use reqwest::Client;
use serde::Serialize;

const KIND: &str = "slack";

pub struct SlackNotifier {
    name: String,
    webhook_url: String,
    min_severity: Severity,
    notify_resolved: bool,
    client: Client,
    scrubber: Scrubber,
}

// slack message payload
#[derive(Serialize)]
pub(crate) struct SlackMessage {
    pub(crate) text: String,
    pub(crate) attachments: Vec<SlackAttachment>,
}

// slack attachment (colored sidebar with details)
#[derive(Serialize)]
pub(crate) struct SlackAttachment {
    pub(crate) color: String,
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) fields: Vec<SlackField>,
    pub(crate) footer: String,
    pub(crate) ts: i64,
}

// slack field (key value in attachment)
#[derive(Serialize)]
pub(crate) struct SlackField {
    pub(crate) title: String,
    pub(crate) value: String,
    pub(crate) short: bool,
}

impl SlackNotifier {
    /// A `[[notifiers]]` entry with `type = "slack"`.
    pub fn new(
        name: String,
        config: &SlackNotifierConfig,
        client: Client,
    ) -> Result<Self, ConfigError> {
        let webhook_url = super::validate_url(KIND, &name, "webhook_url", &config.webhook_url)?;
        Ok(Self::unchecked(
            name,
            webhook_url,
            config.min_severity,
            config.notify_resolved,
            client,
        ))
    }

    /// Legacy `[slack]` section. Like v0.2.0, the URL is only checked at send
    /// time, so an empty URL fails each send instead of stopping startup.
    pub fn legacy(name: String, webhook_url: &str, client: Client) -> Self {
        Self::unchecked(
            name,
            webhook_url.trim().to_string(),
            Severity::Info,
            false,
            client,
        )
    }

    fn unchecked(
        name: String,
        webhook_url: String,
        min_severity: Severity,
        notify_resolved: bool,
        client: Client,
    ) -> Self {
        let scrubber = Scrubber::default().url(&webhook_url);
        Self {
            name,
            webhook_url,
            min_severity,
            notify_resolved,
            client,
            scrubber,
        }
    }
}

/// Build today's Slack message (v0.2.0 format for firing alerts).
pub(crate) fn build_message(alert: &AlertMessage) -> SlackMessage {
    let (text, color) = match alert.event {
        AlertEvent::Firing => {
            let emoji = match alert.severity {
                Severity::Critical => "🚨",
                Severity::Warning => "⚠️",
                Severity::Info => "ℹ️",
            };
            (
                format!("{} Alert: {}", emoji, alert.rule),
                severity_to_color(&alert.severity),
            )
        }
        AlertEvent::Resolved => (format!("✅ Resolved: {}", alert.rule), "good".to_string()),
    };

    SlackMessage {
        text,
        attachments: vec![SlackAttachment {
            color,
            title: alert.message.clone(),
            text: format!(
                "Detected at {}",
                alert.fired_at.format("%Y-%m-%d %H:%M:%S UTC")
            ),
            fields: vec![
                SlackField {
                    title: "Service".to_string(),
                    value: alert.service.clone(),
                    short: true,
                },
                SlackField {
                    title: "Severity".to_string(),
                    value: format!("{:?}", alert.severity),
                    short: true,
                },
            ],
            footer: "Stratum Anomaly Detection".to_string(),
            ts: alert.fired_at.timestamp(),
        }],
    }
}

// Convert severity to slack color
fn severity_to_color(severity: &Severity) -> String {
    match severity {
        Severity::Critical => "danger".to_string(),
        Severity::Warning => "warning".to_string(),
        Severity::Info => "good".to_string(),
    }
}

#[async_trait]
impl Notifier for SlackNotifier {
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
        if self.webhook_url.is_empty() {
            return Err(NotifyError::NotConfigured {
                kind: KIND,
                reason: "Slack is enabled but webhook_url is empty",
            });
        }
        let body = build_message(alert);
        post_json(
            &self.client,
            KIND,
            &self.webhook_url,
            &reqwest::header::HeaderMap::new(),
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
    async fn posts_v020_format_to_webhook_path() {
        let server = FakeServer::start(vec![200], "ok").await;
        let notifier = SlackNotifier::new(
            "team".into(),
            &SlackNotifierConfig {
                name: None,
                webhook_url: server.url("/services/T0/B0/XYZ"),
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        )
        .unwrap();
        let msg = sample_message(Severity::Critical);
        notifier.send(&msg).await.unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/services/T0/B0/XYZ");
        let json = req.json();
        assert_eq!(json["text"], "🚨 Alert: Error Spike");
        let att = &json["attachments"][0];
        assert_eq!(att["color"], "danger");
        assert_eq!(att["title"], "Error count spike detected: 30 errors");
        assert_eq!(att["fields"][0]["value"], "api");
        assert_eq!(att["fields"][1]["value"], "Critical");
        assert_eq!(att["footer"], "Stratum Anomaly Detection");
        assert_eq!(att["ts"], msg.fired_at.timestamp());
    }

    #[tokio::test]
    async fn legacy_with_empty_url_fails_at_send_time() {
        let notifier = SlackNotifier::legacy("slack".into(), "  ", default_client());
        let err = notifier
            .send(&sample_message(Severity::Info))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("webhook_url is empty"));
    }
}
