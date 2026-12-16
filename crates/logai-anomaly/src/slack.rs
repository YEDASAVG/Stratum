//! Slack webhook integration

use crate::alerting::ActiveAlert;
use crate::config::Severity;
use reqwest::Client;
use serde::Serialize;
use std::time::Duration;

const DEFAULT_SLACK_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SLACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

// Slack client for sending alerts
pub struct SlackClient {
    client: Client,
    webhook_url: String,
    enabled: bool,
}

// slack message payload
#[derive(Serialize)]
struct SlackMessage {
    text: String,
    attachments: Vec<SlackAttachment>,
}

// slack attachment (colored sidebar with details)
#[derive(Serialize)]
struct SlackAttachment {
    color: String,
    title: String,
    text: String,
    fields: Vec<SlackField>,
    footer: String,
    ts: i64,
}

// slack field (key value in attachment)
#[derive(Serialize)]
struct SlackField {
    title: String,
    value: String,
    short: bool,
}

impl SlackClient {
    // create a new Slack client with a default HTTP timeout
    pub fn new(webhook_url: String, enabled: bool) -> Self {
        Self::with_timeout(webhook_url, enabled, DEFAULT_SLACK_TIMEOUT)
    }

    // create a Slack client with an explicit HTTP timeout
    pub fn with_timeout(webhook_url: String, enabled: bool, timeout: Duration) -> Self {
        let client = Client::builder()
            .connect_timeout(DEFAULT_SLACK_CONNECT_TIMEOUT.min(timeout))
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            client,
            webhook_url,
            enabled,
        }
    }

    // send an alert to Slack
    pub async fn send_alert(&self, alert: &ActiveAlert) -> Result<(), Box<dyn std::error::Error>> {
        // skip if disabled
        if !self.enabled {
            return Ok(());
        }

        if self.webhook_url.trim().is_empty() {
            return Err("Slack is enabled but webhook_url is empty".into());
        }

        // build the message
        let message = self.build_message(alert);

        // send to slack (strip webhook URL from any transport error so secrets are never logged)
        let response = self
            .client
            .post(&self.webhook_url)
            .json(&message)
            .send()
            .await
            .map_err(|e| e.without_url())?;

        // Check response
        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let error_text = response.text().await.unwrap_or_default();
            Err(format!("Slack API error ({}): {}", status, error_text).into())
        }
    }

    // Build Slack message form alert
    fn build_message(&self, alert: &ActiveAlert) -> SlackMessage {
        let emoji = match alert.severity {
            Severity::Critical => "🚨",
            Severity::Warning => "⚠️",
            Severity::Info => "ℹ️",
        };

        let color = self.severity_to_color(&alert.severity);
        SlackMessage {
            text: format!("{} Alert: {}", emoji, alert.key.rule_name),
            attachments: vec![SlackAttachment {
                color,
                title: alert.message.clone(),
                text: format!(
                    "Detected at {}",
                    alert.firing_at.format("%Y-%m-%d %H:%M:%S UTC")
                ),
                fields: vec![
                    SlackField {
                        title: "Service".to_string(),
                        value: alert.key.service.clone(),
                        short: true,
                    },
                    SlackField {
                        title: "Severity".to_string(),
                        value: format!("{:?}", alert.severity),
                        short: true,
                    },
                ],
                footer: "Stratum Anomaly Detection".to_string(),
                ts: alert.firing_at.timestamp(),
            }],
        }
    }

    // Convert severity to slack color
    fn severity_to_color(&self, severity: &Severity) -> String {
        match severity {
            Severity::Critical => "danger".to_string(),
            Severity::Warning => "warning".to_string(),
            Severity::Info => "good".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerting::{AlertKey, AlertState};
    use chrono::Utc;
    use uuid::Uuid;

    fn sample_alert() -> ActiveAlert {
        ActiveAlert {
            id: Uuid::new_v4(),
            key: AlertKey {
                rule_name: "Error Spike".to_string(),
                service: "payment-api".to_string(),
            },
            state: AlertState::Firing,
            severity: Severity::Warning,
            message: "Error count spike".to_string(),
            firing_at: Utc::now(),
            last_notified_at: Utc::now(),
            acknowledged_at: None,
        }
    }

    #[tokio::test]
    async fn test_disabled_slack_client_is_noop() {
        let client = SlackClient::new(String::new(), false);
        assert!(client.send_alert(&sample_alert()).await.is_ok());
    }

    #[tokio::test]
    async fn test_enabled_slack_client_empty_url_errors() {
        let client = SlackClient::new("   ".to_string(), true);
        let err = client.send_alert(&sample_alert()).await.unwrap_err();
        assert!(err.to_string().contains("webhook_url is empty"));
    }

    #[tokio::test]
    async fn test_transport_error_redacts_webhook_url() {
        let secret = "SECRET_TOKEN_98765";
        let client = SlackClient::with_timeout(
            format!("http://127.0.0.1:1/services/{secret}"),
            true,
            Duration::from_secs(2),
        );
        let err = client.send_alert(&sample_alert()).await.unwrap_err();
        assert!(!err.to_string().contains(secret));
    }

    #[test]
    fn test_slack_message_uses_stratum_footer() {
        let client = SlackClient::new(String::new(), false);
        let msg = client.build_message(&sample_alert());
        assert_eq!(msg.attachments.len(), 1);
        assert_eq!(msg.attachments[0].footer, "Stratum Anomaly Detection");
    }
}
