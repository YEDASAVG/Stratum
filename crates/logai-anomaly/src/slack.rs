//! Slack webhook integration (v0.2.0 API).
//!
//! `SlackClient` is kept for existing callers; it sends through
//! [`crate::notify::SlackNotifier`], which the runner uses directly.

use crate::alerting::ActiveAlert;
#[cfg(test)]
use crate::notify::slack::{SlackMessage, build_message};
use crate::notify::{AlertMessage, Notifier, SlackNotifier, client_with_timeout};
use std::time::Duration;

const DEFAULT_SLACK_TIMEOUT: Duration = Duration::from_secs(10);

// Slack client for sending alerts
pub struct SlackClient {
    notifier: SlackNotifier,
    enabled: bool,
}

impl SlackClient {
    // create a new Slack client with a default HTTP timeout
    pub fn new(webhook_url: String, enabled: bool) -> Self {
        Self::with_timeout(webhook_url, enabled, DEFAULT_SLACK_TIMEOUT)
    }

    // create a Slack client with an explicit HTTP timeout
    pub fn with_timeout(webhook_url: String, enabled: bool, timeout: Duration) -> Self {
        Self {
            notifier: SlackNotifier::legacy(
                "slack".to_string(),
                &webhook_url,
                client_with_timeout(timeout),
            ),
            enabled,
        }
    }

    // send an alert to Slack
    pub async fn send_alert(&self, alert: &ActiveAlert) -> Result<(), Box<dyn std::error::Error>> {
        // skip if disabled
        if !self.enabled {
            return Ok(());
        }
        // Errors never contain the webhook URL (see `crate::notify`).
        self.notifier
            .send(&AlertMessage::firing(alert))
            .await
            .map_err(Into::into)
    }

    // Build Slack message form alert
    #[cfg(test)]
    fn build_message(&self, alert: &ActiveAlert) -> SlackMessage {
        build_message(&AlertMessage::firing(alert))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerting::{AlertKey, AlertState};
    use crate::config::Severity;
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
            current_value: 30.0,
            expected_value: 5.0,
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
