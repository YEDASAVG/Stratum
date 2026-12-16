//! Discord incoming webhook.

use super::{AlertEvent, AlertMessage, Notifier, NotifyError, Scrubber, post_json, truncate_chars};
use crate::config::{ConfigError, DiscordConfig, Severity};
use async_trait::async_trait;
use reqwest::Client;
use serde::Serialize;

const KIND: &str = "discord";
const TITLE_LIMIT: usize = 256;
const DESCRIPTION_LIMIT: usize = 4096;
const FIELD_LIMIT: usize = 1024;

pub struct DiscordNotifier {
    name: String,
    webhook_url: String,
    min_severity: Severity,
    notify_resolved: bool,
    client: Client,
    scrubber: Scrubber,
}

#[derive(Serialize)]
struct DiscordMessage {
    username: &'static str,
    embeds: Vec<DiscordEmbed>,
    /// `{"parse": []}`: never ping anyone, whatever the text says.
    allowed_mentions: AllowedMentions,
}

#[derive(Serialize)]
struct AllowedMentions {
    parse: [&'static str; 0],
}

/// Break `@everyone`, `@here`, `<@id>`, `<@&role>` and similar so text from
/// log content cannot mention anyone even if a client ignores
/// `allowed_mentions`. A zero-width space after each `@` keeps it readable.
fn defuse_mentions(text: &str) -> String {
    text.replace('@', "@\u{200B}")
}

#[derive(Serialize)]
struct DiscordEmbed {
    title: String,
    description: String,
    color: u32,
    fields: Vec<DiscordField>,
    timestamp: String,
    footer: DiscordFooter,
}

#[derive(Serialize)]
struct DiscordField {
    name: &'static str,
    value: String,
    inline: bool,
}

#[derive(Serialize)]
struct DiscordFooter {
    text: &'static str,
}

impl DiscordNotifier {
    pub fn new(name: String, config: &DiscordConfig, client: Client) -> Result<Self, ConfigError> {
        let webhook_url = super::validate_url(KIND, &name, "webhook_url", &config.webhook_url)?;
        let scrubber = Scrubber::default().url(&webhook_url);
        Ok(Self {
            name,
            webhook_url,
            min_severity: config.min_severity,
            notify_resolved: config.notify_resolved,
            client,
            scrubber,
        })
    }

    fn build_message(alert: &AlertMessage) -> DiscordMessage {
        let color = match (alert.event, alert.severity) {
            (AlertEvent::Resolved, _) => 0x2E7D32,
            (AlertEvent::Firing, Severity::Critical) => 0xD32F2F,
            (AlertEvent::Firing, Severity::Warning) => 0xF9A825,
            (AlertEvent::Firing, Severity::Info) => 0x1976D2,
        };
        DiscordMessage {
            username: "Stratum",
            embeds: vec![DiscordEmbed {
                title: truncate_chars(&defuse_mentions(&alert.title()), TITLE_LIMIT),
                description: truncate_chars(
                    &defuse_mentions(&alert.body_text()),
                    DESCRIPTION_LIMIT,
                ),
                color,
                fields: vec![
                    DiscordField {
                        name: "Service",
                        value: truncate_chars(&defuse_mentions(&alert.service), FIELD_LIMIT),
                        inline: true,
                    },
                    DiscordField {
                        name: "Severity",
                        value: alert.severity.label().to_string(),
                        inline: true,
                    },
                ],
                timestamp: alert.fired_at.to_rfc3339(),
                footer: DiscordFooter {
                    text: "Stratum Anomaly Detection",
                },
            }],
            allowed_mentions: AllowedMentions { parse: [] },
        }
    }
}

#[async_trait]
impl Notifier for DiscordNotifier {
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
    async fn posts_embed_to_webhook_path() {
        let server = FakeServer::start(vec![204], "").await;
        let notifier = DiscordNotifier::new(
            "ops".into(),
            &DiscordConfig {
                name: None,
                webhook_url: server.url("/api/webhooks/123/tok"),
                min_severity: Severity::Info,
                notify_resolved: false,
            },
            default_client(),
        )
        .unwrap();
        let msg = sample_message(Severity::Warning);
        notifier.send(&msg).await.unwrap();

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/webhooks/123/tok");
        assert!(req.header("authorization").is_none());
        let json = req.json();
        assert_eq!(json["username"], "Stratum");
        let embed = &json["embeds"][0];
        assert_eq!(embed["title"], "[Stratum] Warning: Error Spike on api");
        assert!(
            embed["description"]
                .as_str()
                .unwrap()
                .contains("Error count spike")
        );
        assert_eq!(embed["color"], 0xF9A825);
        assert_eq!(embed["fields"][0]["name"], "Service");
        assert_eq!(embed["fields"][0]["value"], "api");
        assert_eq!(embed["fields"][1]["name"], "Severity");
        assert_eq!(embed["fields"][1]["value"], "Warning");
        assert_eq!(embed["timestamp"], msg.fired_at.to_rfc3339());
        assert_eq!(embed["footer"]["text"], "Stratum Anomaly Detection");
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    #[test]
    fn mentions_in_log_text_are_defused() {
        let mut msg = sample_message(Severity::Critical);
        msg.message = "boom @everyone @here <@123> <@&456>".into();
        msg.rule = "rule @here".into();
        msg.service = "svc@everyone".into();
        let json = serde_json::to_value(DiscordNotifier::build_message(&msg)).unwrap();
        let text = json.to_string();
        for raw in ["@everyone", "@here", "<@123>", "<@&456>"] {
            assert!(!text.contains(raw), "{raw} left in {text}");
        }
        let embed = &json["embeds"][0];
        assert!(
            embed["description"]
                .as_str()
                .unwrap()
                .contains("@\u{200B}everyone")
        );
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    #[test]
    fn long_title_and_description_are_cut() {
        let mut msg = sample_message(Severity::Info);
        msg.rule = "r".repeat(400);
        msg.message = "é".repeat(5000);
        let built = DiscordNotifier::build_message(&msg);
        assert_eq!(built.embeds[0].title.chars().count(), TITLE_LIMIT);
        assert_eq!(
            built.embeds[0].description.chars().count(),
            DESCRIPTION_LIMIT
        );
    }
}
