//! Configuration parsing for anomaly detection rules

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

// Main config structure
#[derive(Debug, Deserialize)]
pub struct AnomalyConfig {
    // frequency of cheking anomalies (in secs)
    pub check_interval_seconds: u64,

    // Legacy Slack config (optional since v0.3; disabled when missing)
    #[serde(default)]
    pub slack: SlackConfig,

    // Notification channels (ntfy, Discord, Gotify, webhook, Slack)
    #[serde(default)]
    pub notifiers: Vec<NotifierConfig>,

    // list of anomaly detection rules
    #[serde(default)]
    pub rules: Vec<Rule>,
}

// Slack webhook config

#[derive(Deserialize, Default, Clone)]
pub struct SlackConfig {
    // check slack notifications are enabled
    pub enabled: bool,

    // webhook url
    pub webhook_url: String,
}

impl fmt::Debug for SlackConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = if self.webhook_url.trim().is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("SlackConfig")
            .field("enabled", &self.enabled)
            .field("webhook_url", &redacted)
            .finish()
    }
}

/// Error in the notifier configuration. Messages name a notifier by kind and
/// name only and never contain URLs, tokens or topics.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Invalid(String),
}

/// One `[[notifiers]]` entry in `anomaly-rules.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum NotifierConfig {
    Ntfy(NtfyConfig),
    Discord(DiscordConfig),
    Gotify(GotifyConfig),
    Webhook(WebhookConfig),
    Slack(SlackNotifierConfig),
}

impl NotifierConfig {
    /// Kind of the notifier: "ntfy", "discord", "gotify", "webhook" or "slack".
    pub fn kind(&self) -> &'static str {
        match self {
            NotifierConfig::Ntfy(_) => "ntfy",
            NotifierConfig::Discord(_) => "discord",
            NotifierConfig::Gotify(_) => "gotify",
            NotifierConfig::Webhook(_) => "webhook",
            NotifierConfig::Slack(_) => "slack",
        }
    }

    /// Name given in the config, if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            NotifierConfig::Ntfy(c) => c.name.as_deref(),
            NotifierConfig::Discord(c) => c.name.as_deref(),
            NotifierConfig::Gotify(c) => c.name.as_deref(),
            NotifierConfig::Webhook(c) => c.name.as_deref(),
            NotifierConfig::Slack(c) => c.name.as_deref(),
        }
    }
}

fn default_ntfy_url() -> String {
    "https://ntfy.sh".to_string()
}

/// `type = "ntfy"`
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtfyConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_ntfy_url")]
    pub url: String,
    /// May be left out when `url` is a full topic URL (`https://ntfy.sh/my-topic`).
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub min_severity: Severity,
    #[serde(default)]
    pub notify_resolved: bool,
}

/// `type = "discord"`
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    #[serde(default)]
    pub name: Option<String>,
    pub webhook_url: String,
    #[serde(default)]
    pub min_severity: Severity,
    #[serde(default)]
    pub notify_resolved: bool,
}

/// `type = "gotify"`
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GotifyConfig {
    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    pub token: String,
    #[serde(default)]
    pub min_severity: Severity,
    #[serde(default)]
    pub notify_resolved: bool,
}

/// `type = "webhook"`
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    #[serde(default)]
    pub name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub min_severity: Severity,
    #[serde(default)]
    pub notify_resolved: bool,
}

/// `type = "slack"`
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlackNotifierConfig {
    #[serde(default)]
    pub name: Option<String>,
    pub webhook_url: String,
    #[serde(default)]
    pub min_severity: Severity,
    #[serde(default)]
    pub notify_resolved: bool,
}

/// Show a URL as scheme and host (and port) only, so paths, queries and user
/// info never reach logs.
pub(crate) fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "<empty>".to_string();
    }
    match reqwest::Url::parse(trimmed) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("");
            let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            let has_more = url.path() != "/" || url.query().is_some() || url.fragment().is_some();
            let tail = if has_more { "/<redacted>" } else { "" };
            format!("{}://{host}{port}{tail}", url.scheme())
        }
        Err(_) => "<invalid url>".to_string(),
    }
}

fn redact_secret(value: &str) -> &'static str {
    if value.trim().is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

impl fmt::Debug for NtfyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NtfyConfig")
            .field("name", &self.name)
            .field("url", &redact_url(&self.url))
            .field("topic", &redact_secret(&self.topic))
            .field("token", &self.token.as_deref().map(redact_secret))
            .field("min_severity", &self.min_severity)
            .field("notify_resolved", &self.notify_resolved)
            .finish()
    }
}

impl fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordConfig")
            .field("name", &self.name)
            .field("webhook_url", &redact_url(&self.webhook_url))
            .field("min_severity", &self.min_severity)
            .field("notify_resolved", &self.notify_resolved)
            .finish()
    }
}

impl fmt::Debug for GotifyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GotifyConfig")
            .field("name", &self.name)
            .field("url", &redact_url(&self.url))
            .field("token", &redact_secret(&self.token))
            .field("min_severity", &self.min_severity)
            .field("notify_resolved", &self.notify_resolved)
            .finish()
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: BTreeMap<&str, &str> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), redact_secret(v)))
            .collect();
        f.debug_struct("WebhookConfig")
            .field("name", &self.name)
            .field("url", &redact_url(&self.url))
            .field("headers", &headers)
            .field("min_severity", &self.min_severity)
            .field("notify_resolved", &self.notify_resolved)
            .finish()
    }
}

impl fmt::Debug for SlackNotifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackNotifierConfig")
            .field("name", &self.name)
            .field("webhook_url", &redact_url(&self.webhook_url))
            .field("min_severity", &self.min_severity)
            .field("notify_resolved", &self.notify_resolved)
            .finish()
    }
}

/// Which notifier types were set from environment variables.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnvOverrides {
    /// `SLACK_WEBHOOK_URL`
    pub slack: bool,
    /// `STRATUM_NTFY_URL` (+ `STRATUM_NTFY_TOKEN`)
    pub ntfy: bool,
    /// `STRATUM_DISCORD_WEBHOOK_URL`
    pub discord: bool,
    /// `STRATUM_GOTIFY_URL` + `STRATUM_GOTIFY_TOKEN`
    pub gotify: bool,
    /// `STRATUM_WEBHOOK_URL` (+ `STRATUM_WEBHOOK_AUTH_HEADER`)
    pub webhook: bool,
}

impl EnvOverrides {
    pub fn any(&self) -> bool {
        self.slack || self.ntfy || self.discord || self.gotify || self.webhook
    }
}

/// Split a full ntfy topic URL such as `https://ntfy.sh/my-topic` at the last
/// `/` into the server URL and the topic.
fn split_ntfy_topic_url(raw: &str) -> Result<(String, String), ConfigError> {
    let invalid = || {
        ConfigError::Invalid(
            "STRATUM_NTFY_URL must be a full topic URL such as https://ntfy.sh/my-topic".into(),
        )
    };
    let trimmed = raw.trim().trim_end_matches('/');
    let after_scheme = trimmed.find("://").map(|i| i + 3).ok_or_else(invalid)?;
    let slash = trimmed.rfind('/').ok_or_else(invalid)?;
    if slash < after_scheme {
        return Err(invalid());
    }
    let (server, topic) = (&trimmed[..slash], &trimmed[slash + 1..]);
    if server.len() <= after_scheme || topic.is_empty() || topic.contains(['?', '#']) {
        return Err(invalid());
    }
    Ok((server.to_string(), topic.to_string()))
}

impl AnomalyConfig {
    /// Override Slack settings when a non-empty webhook URL is provided
    /// (for example from the `SLACK_WEBHOOK_URL` environment variable).
    /// The override also replaces any `[[notifiers]]` entries of type `slack`,
    /// so exactly one Slack channel is used.
    /// Returns `true` when the override was applied.
    pub fn apply_slack_webhook_override(&mut self, webhook_url: Option<&str>) -> bool {
        if let Some(url) = webhook_url.map(str::trim).filter(|u| !u.is_empty()) {
            self.slack.webhook_url = url.to_string();
            self.slack.enabled = true;
            self.notifiers
                .retain(|n| !matches!(n, NotifierConfig::Slack(_)));
            true
        } else {
            false
        }
    }

    /// Apply environment variable overrides (section 9.3 of `docs/design/lite.md`).
    /// A non-empty variable replaces all `[[notifiers]]` of that type with one
    /// built from the environment. `SLACK_WEBHOOK_URL` keeps its v0.2.0 meaning
    /// (enables legacy `[slack]`).
    pub fn apply_env_overrides(&mut self) -> Result<EnvOverrides, ConfigError> {
        self.apply_env_overrides_from(|key| std::env::var(key).ok())
    }

    /// Same as [`apply_env_overrides`](Self::apply_env_overrides) with a custom
    /// variable lookup (used by tests). On error the config is left unchanged.
    pub fn apply_env_overrides_from<F>(&mut self, get: F) -> Result<EnvOverrides, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let var = |key: &str| {
            get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        // Validate everything before changing the config.
        let ntfy = match var("STRATUM_NTFY_URL") {
            Some(url) => {
                let (server, topic) = split_ntfy_topic_url(&url)?;
                Some(NtfyConfig {
                    name: None,
                    url: server,
                    topic,
                    token: var("STRATUM_NTFY_TOKEN"),
                    min_severity: Severity::default(),
                    notify_resolved: false,
                })
            }
            None => None,
        };
        let discord = var("STRATUM_DISCORD_WEBHOOK_URL").map(|webhook_url| DiscordConfig {
            name: None,
            webhook_url,
            min_severity: Severity::default(),
            notify_resolved: false,
        });
        let gotify = match (var("STRATUM_GOTIFY_URL"), var("STRATUM_GOTIFY_TOKEN")) {
            (Some(url), Some(token)) => Some(GotifyConfig {
                name: None,
                url,
                token,
                min_severity: Severity::default(),
                notify_resolved: false,
            }),
            (None, None) => None,
            (Some(_), None) => {
                return Err(ConfigError::Invalid(
                    "STRATUM_GOTIFY_URL is set but STRATUM_GOTIFY_TOKEN is not; set both or neither"
                        .into(),
                ));
            }
            (None, Some(_)) => {
                return Err(ConfigError::Invalid(
                    "STRATUM_GOTIFY_TOKEN is set but STRATUM_GOTIFY_URL is not; set both or neither"
                        .into(),
                ));
            }
        };
        let webhook = var("STRATUM_WEBHOOK_URL").map(|url| {
            let mut headers = BTreeMap::new();
            if let Some(auth) = var("STRATUM_WEBHOOK_AUTH_HEADER") {
                headers.insert("Authorization".to_string(), auth);
            }
            WebhookConfig {
                name: None,
                url,
                headers,
                min_severity: Severity::default(),
                notify_resolved: false,
            }
        });

        let mut applied = EnvOverrides {
            slack: self.apply_slack_webhook_override(var("SLACK_WEBHOOK_URL").as_deref()),
            ..EnvOverrides::default()
        };
        if let Some(cfg) = ntfy {
            self.replace_notifiers(NotifierConfig::Ntfy(cfg));
            applied.ntfy = true;
        }
        if let Some(cfg) = discord {
            self.replace_notifiers(NotifierConfig::Discord(cfg));
            applied.discord = true;
        }
        if let Some(cfg) = gotify {
            self.replace_notifiers(NotifierConfig::Gotify(cfg));
            applied.gotify = true;
        }
        if let Some(cfg) = webhook {
            self.replace_notifiers(NotifierConfig::Webhook(cfg));
            applied.webhook = true;
        }
        Ok(applied)
    }

    /// Remove every notifier of the same type as `entry`, then add `entry`.
    fn replace_notifiers(&mut self, entry: NotifierConfig) {
        let kind = entry.kind();
        self.notifiers.retain(|n| n.kind() != kind);
        self.notifiers.push(entry);
    }
}

// A single anomaly detection rule
#[derive(Debug, Deserialize)]
pub struct Rule {
    // unique name for this rule
    pub name: String,

    // whether this rule is active
    #[serde(default = "default_true")]
    pub enabled: bool,

    // Services to monitor (supports "*" for all, or "payment-*" patterns)
    pub services: Vec<String>,

    // Detection configuration
    pub detection: Detection,

    pub alert: AlertSettings,
}

// Detection type and parameters
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Detection {
    // Statistical detection using standard deviation
    Statistical {
        // which metric to monitor
        metric: Metric,
        sensitivity: Sensitivity,
        baseline_window_minutes: u64,
    },
    Threshold {
        metric: Metric,      // which metric to monitor
        operator: Operator,  // comparison operator
        value: f64,          // threshold value
        window_minutes: u64, // time window in minutes
    },
}

// Metrics that can be monitored

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    ErrorCount, // count of errror-level logs
    ErrorRate,  // % of logs that are errors
    LogVolume,  // total log volume
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Sensitivity {
    Low,    // 3 standard deviation means fewer alerts
    Medium, // balanced
    High,   // More alerts
}

impl Sensitivity {
    // convert sensitivity to standard deviation multiplier
    pub fn to_sigma(&self) -> f64 {
        match self {
            Sensitivity::Low => 3.0,
            Sensitivity::Medium => 2.0,
            Sensitivity::High => 1.5,
        }
    }
}

// comparison operators for threshold detection
#[derive(Debug, Deserialize, Clone, Copy)]
pub enum Operator {
    #[serde(rename = ">")]
    GreaterThan,
    #[serde(rename = "<")]
    LessThan,
    #[serde(rename = ">=")]
    GreaterOrEqual,
    #[serde(rename = "<=")]
    LessOrEqual,
    #[serde(rename = "==")]
    Equal,
}

impl Operator {
    // evaluate comparison
    pub fn evaluate(&self, current: f64, threshold: f64) -> bool {
        match self {
            Operator::GreaterThan => current > threshold,
            Operator::LessThan => current < threshold,
            Operator::GreaterOrEqual => current >= threshold,
            Operator::LessOrEqual => current <= threshold,
            Operator::Equal => (current - threshold).abs() < f64::EPSILON,
        }
    }
}

// alerrt severity levels, ordered Info < Warning < Critical
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Info,
    Warning,
    Critical,
}

impl Severity {
    /// Lowercase name as used in config and the webhook body.
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
    }

    /// Capitalized name for message titles.
    pub fn label(&self) -> &'static str {
        match self {
            Severity::Info => "Info",
            Severity::Warning => "Warning",
            Severity::Critical => "Critical",
        }
    }
}

// alert config for a rule
#[derive(Debug, Deserialize)]
pub struct AlertSettings {
    // severity level of alerts from this rule
    pub severity: Severity,

    // cooldown period in minutes
    pub cooldown_minutes: u64,
}

// defualt value helper for serde
fn default_true() -> bool {
    true
}

// Load configuration from a TOML file

pub fn load_config<P: AsRef<Path>>(path: P) -> Result<AnomalyConfig, Box<dyn std::error::Error>> {
    let content = fs::read_to_string(path)?;
    let config: AnomalyConfig = toml::from_str(&content)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r#"
check_interval_seconds = 60

[slack]
enabled = false
webhook_url = ""

[[rules]]
name = "Error Spike"
enabled = true
services = ["*"]

[rules.detection]
type = "statistical"
metric = "error_count"
sensitivity = "medium"
baseline_window_minutes = 60

[rules.alert]
severity = "warning"
cooldown_minutes = 10
"#;

    #[test]
    fn test_load_config() {
        let config: AnomalyConfig = toml::from_str(SAMPLE_TOML).unwrap();
        assert_eq!(config.check_interval_seconds, 60);
        assert_eq!(config.rules.len(), 1);
        assert_eq!(config.rules[0].name, "Error Spike");
        assert!(!config.slack.enabled);
        assert!(config.slack.webhook_url.is_empty());
    }

    #[test]
    fn test_slack_override_enables_slack_when_webhook_present() {
        let mut config: AnomalyConfig = toml::from_str(SAMPLE_TOML).unwrap();
        let applied = config
            .apply_slack_webhook_override(Some("https://hooks.slack.com/services/T00/B00/XXX"));

        assert!(applied);
        assert!(config.slack.enabled);
        assert_eq!(
            config.slack.webhook_url,
            "https://hooks.slack.com/services/T00/B00/XXX"
        );
    }

    #[test]
    fn test_slack_override_replaces_existing_toml_webhook_and_trims() {
        let toml_content = r#"
check_interval_seconds = 30

[slack]
enabled = true
webhook_url = "https://hooks.slack.com/services/OLD/URL"
"#;
        let mut config: AnomalyConfig = toml::from_str(toml_content).unwrap();
        let applied = config
            .apply_slack_webhook_override(Some("  https://hooks.slack.com/services/NEW/URL  "));

        assert!(applied);
        assert!(config.slack.enabled);
        assert_eq!(
            config.slack.webhook_url,
            "https://hooks.slack.com/services/NEW/URL"
        );
    }

    #[test]
    fn test_slack_override_empty_or_missing_leaves_toml_values() {
        let mut disabled_cfg: AnomalyConfig = toml::from_str(SAMPLE_TOML).unwrap();
        assert!(!disabled_cfg.apply_slack_webhook_override(None));
        assert!(!disabled_cfg.apply_slack_webhook_override(Some("")));
        assert!(!disabled_cfg.apply_slack_webhook_override(Some("   ")));
        assert!(!disabled_cfg.slack.enabled);
        assert!(disabled_cfg.slack.webhook_url.is_empty());

        let enabled_toml = r#"
check_interval_seconds = 30

[slack]
enabled = true
webhook_url = "https://hooks.slack.com/services/FROM/TOML"
"#;
        let mut enabled_cfg: AnomalyConfig = toml::from_str(enabled_toml).unwrap();
        assert!(!enabled_cfg.apply_slack_webhook_override(None));
        assert!(!enabled_cfg.apply_slack_webhook_override(Some("")));
        assert!(!enabled_cfg.apply_slack_webhook_override(Some("  \t ")));
        assert!(enabled_cfg.slack.enabled);
        assert_eq!(
            enabled_cfg.slack.webhook_url,
            "https://hooks.slack.com/services/FROM/TOML"
        );
    }

    #[test]
    fn test_slack_config_debug_redacts_webhook_url() {
        let mut config: AnomalyConfig = toml::from_str(SAMPLE_TOML).unwrap();
        let secret = "https://hooks.slack.com/services/T123/B456/SUPERSECRET";
        config.apply_slack_webhook_override(Some(secret));

        let rendered = format!("{config:?}");
        assert!(!rendered.contains("SUPERSECRET"));
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn test_default_repo_config_disables_demo_service_down_rule() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("config")
            .join("anomaly-rules.toml");
        let config = load_config(&config_path).expect("default anomaly-rules.toml should load");

        let error_spike = config
            .rules
            .iter()
            .find(|r| r.name == "Error Spike")
            .expect("Error Spike rule should exist");
        assert!(error_spike.enabled);

        let service_down = config
            .rules
            .iter()
            .find(|r| r.name == "Service Down")
            .expect("Service Down rule should exist");
        assert!(
            !service_down.enabled,
            "Service Down rule monitors placeholder services and must be disabled by default"
        );
    }

    // ---- Notifiers (P4) ----

    use std::collections::HashMap;

    const MARKER: &str = "SECRETMARKER42";

    /// `config/anomaly-rules.toml` exactly as shipped in v0.2.0.
    const V020_RULES_TOML: &str = r#"# LogAI Anomaly Detection Configuration

check_interval_seconds = 60

[slack]
enabled = false
webhook_url = ""

[[rules]]
# Rules will go here

#example rule 1: Error Spike Detection (statistical method)
name = "Error Spike"
enabled = true
services = ["*"]

[rules.detection]
type = "statistical"
metric = "error_count"
sensitivity = "medium"
baseline_window_minutes = 60

[rules.alert]
severity = "warning"
cooldown_minutes = 10

# Example rule 2: Service Down Detection (threshold-based)
# Disabled by default because it monitors placeholder service names.
# Replace `services` with your own service names before setting `enabled = true`.
[[rules]]
name = "Service Down"
enabled = false
services = ["payment-service", "auth-service"]

[rules.detection]
type = "threshold"
metric = "log_volume"
operator = "<"
value = 5.0
window_minutes = 5

[rules.alert]
severity = "critical"
cooldown_minutes = 5
"#;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn all_types_toml() -> String {
        format!(
            r#"
check_interval_seconds = 60

[slack]
enabled = true
webhook_url = "https://hooks.slack.com/services/T0/B0/{MARKER}"

[[notifiers]]
type = "ntfy"
name = "phone"
url = "https://ntfy.example.com"
topic = "topic-{MARKER}"
token = "tk_{MARKER}"
min_severity = "warning"
notify_resolved = true

[[notifiers]]
type = "ntfy"
topic = "second-{MARKER}"

[[notifiers]]
type = "discord"
webhook_url = "https://discord.com/api/webhooks/123/{MARKER}"

[[notifiers]]
type = "gotify"
url = "https://gotify.example.com"
token = "{MARKER}"

[[notifiers]]
type = "webhook"
url = "https://example.com/hooks/{MARKER}?key={MARKER}"
headers = {{ Authorization = "Bearer {MARKER}" }}

[[notifiers]]
type = "slack"
webhook_url = "https://hooks.slack.com/services/T1/B1/{MARKER}"
"#
        )
    }

    fn kinds(config: &AnomalyConfig) -> Vec<&'static str> {
        config.notifiers.iter().map(NotifierConfig::kind).collect()
    }

    #[test]
    fn test_v020_rules_file_parses_unchanged() {
        let config: AnomalyConfig = toml::from_str(V020_RULES_TOML).unwrap();
        assert_eq!(config.check_interval_seconds, 60);
        assert!(!config.slack.enabled);
        assert!(config.notifiers.is_empty());
        assert_eq!(config.rules.len(), 2);
        assert!(crate::notify::build_notifiers(&config).is_empty());
    }

    #[test]
    fn test_slack_section_is_optional() {
        let config: AnomalyConfig = toml::from_str("check_interval_seconds = 30").unwrap();
        assert!(!config.slack.enabled);
        assert!(config.notifiers.is_empty());
    }

    #[test]
    fn test_notifier_entries_parse_with_defaults() {
        let config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
        assert_eq!(
            kinds(&config),
            vec!["ntfy", "ntfy", "discord", "gotify", "webhook", "slack"]
        );
        let NotifierConfig::Ntfy(first) = &config.notifiers[0] else {
            panic!("ntfy expected");
        };
        assert_eq!(first.name.as_deref(), Some("phone"));
        assert_eq!(first.min_severity, Severity::Warning);
        assert!(first.notify_resolved);
        let NotifierConfig::Ntfy(second) = &config.notifiers[1] else {
            panic!("ntfy expected");
        };
        assert_eq!(second.url, "https://ntfy.sh");
        assert_eq!(second.min_severity, Severity::Info);
        assert!(!second.notify_resolved);
        assert!(second.token.is_none());
    }

    #[test]
    fn test_unknown_notifier_fields_are_rejected() {
        let toml_content = r#"
check_interval_seconds = 60

[[notifiers]]
type = "ntfy"
topic = "x"
min_severty = "critical"
"#;
        assert!(toml::from_str::<AnomalyConfig>(toml_content).is_err());
    }

    #[test]
    fn test_severity_order() {
        assert!(Severity::Info < Severity::Warning);
        assert!(Severity::Warning < Severity::Critical);
        assert_eq!(Severity::default(), Severity::Info);
    }

    #[test]
    fn test_debug_of_full_config_redacts_every_secret() {
        let config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
        let rendered = format!("{config:?}");
        assert!(!rendered.contains(MARKER), "{rendered}");
        assert!(!rendered.contains("topic-"), "{rendered}");
        assert!(!rendered.contains("/services/"), "{rendered}");
        assert!(!rendered.contains("/api/webhooks"), "{rendered}");
        // Hosts and names stay visible for debugging
        assert!(rendered.contains("https://ntfy.example.com"), "{rendered}");
        assert!(
            rendered.contains("https://discord.com/<redacted>"),
            "{rendered}"
        );
        assert!(rendered.contains("Authorization"), "{rendered}");
        assert!(rendered.contains("phone"), "{rendered}");
        let pretty = format!("{config:#?}");
        assert!(!pretty.contains(MARKER));
    }

    #[test]
    fn test_env_overrides_replace_toml_entries_of_the_same_type() {
        let mut config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
        let applied = config
            .apply_env_overrides_from(env(&[
                ("STRATUM_NTFY_URL", " https://ntfy.env.example/env-topic/ "),
                ("STRATUM_NTFY_TOKEN", "tk_env"),
                (
                    "STRATUM_DISCORD_WEBHOOK_URL",
                    "https://discord.com/api/webhooks/9/env",
                ),
                ("STRATUM_GOTIFY_URL", "https://gotify.env.example"),
                ("STRATUM_GOTIFY_TOKEN", "envtoken"),
                ("STRATUM_WEBHOOK_URL", "https://hooks.env.example/x"),
                ("STRATUM_WEBHOOK_AUTH_HEADER", "Bearer env"),
            ]))
            .unwrap();
        assert_eq!(
            applied,
            EnvOverrides {
                slack: false,
                ntfy: true,
                discord: true,
                gotify: true,
                webhook: true,
            }
        );
        // One of each overridden type; the TOML slack entry stays
        assert_eq!(
            kinds(&config),
            vec!["slack", "ntfy", "discord", "gotify", "webhook"]
        );
        for entry in &config.notifiers {
            match entry {
                NotifierConfig::Ntfy(c) => {
                    assert_eq!(c.url, "https://ntfy.env.example");
                    assert_eq!(c.topic, "env-topic");
                    assert_eq!(c.token.as_deref(), Some("tk_env"));
                }
                NotifierConfig::Discord(c) => {
                    assert_eq!(c.webhook_url, "https://discord.com/api/webhooks/9/env")
                }
                NotifierConfig::Gotify(c) => {
                    assert_eq!(c.url, "https://gotify.env.example");
                    assert_eq!(c.token, "envtoken");
                }
                NotifierConfig::Webhook(c) => {
                    assert_eq!(c.url, "https://hooks.env.example/x");
                    assert_eq!(
                        c.headers.get("Authorization").map(String::as_str),
                        Some("Bearer env")
                    );
                }
                NotifierConfig::Slack(c) => assert!(c.webhook_url.contains(MARKER)),
            }
        }
        assert!(crate::notify::try_build_notifiers(&config).is_ok());
    }

    #[test]
    fn test_slack_env_override_replaces_slack_entries_and_keeps_legacy_meaning() {
        let mut config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
        let applied = config
            .apply_env_overrides_from(env(&[(
                "SLACK_WEBHOOK_URL",
                "https://hooks.slack.com/services/ENV/URL",
            )]))
            .unwrap();
        assert!(applied.slack && !applied.ntfy);
        assert!(config.slack.enabled);
        assert_eq!(
            config.slack.webhook_url,
            "https://hooks.slack.com/services/ENV/URL"
        );
        assert_eq!(
            kinds(&config),
            vec!["ntfy", "ntfy", "discord", "gotify", "webhook"]
        );
        let built = crate::notify::build_notifiers(&config);
        assert_eq!(built.iter().filter(|n| n.kind() == "slack").count(), 1);
    }

    #[test]
    fn test_empty_env_vars_change_nothing() {
        let mut config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
        let applied = config
            .apply_env_overrides_from(env(&[
                ("SLACK_WEBHOOK_URL", ""),
                ("STRATUM_NTFY_URL", "  "),
                ("STRATUM_GOTIFY_URL", ""),
                ("STRATUM_GOTIFY_TOKEN", " "),
                ("STRATUM_WEBHOOK_AUTH_HEADER", "Bearer x"),
            ]))
            .unwrap();
        assert!(!applied.any());
        assert_eq!(
            kinds(&config),
            vec!["ntfy", "ntfy", "discord", "gotify", "webhook", "slack"]
        );
    }

    #[test]
    fn test_gotify_needs_both_variables() {
        for pairs in [
            &[("STRATUM_GOTIFY_URL", "https://gotify.example.com")][..],
            &[("STRATUM_GOTIFY_TOKEN", MARKER)][..],
        ] {
            let mut config: AnomalyConfig = toml::from_str(&all_types_toml()).unwrap();
            // Also set ntfy to check that nothing is applied on error
            let mut all = pairs.to_vec();
            all.push(("STRATUM_NTFY_URL", "https://ntfy.sh/other"));
            let err = config.apply_env_overrides_from(env(&all)).unwrap_err();
            let text = err.to_string();
            assert!(text.contains("STRATUM_GOTIFY_URL"), "{text}");
            assert!(text.contains("STRATUM_GOTIFY_TOKEN"), "{text}");
            assert!(!text.contains(MARKER));
            assert_eq!(
                kinds(&config),
                vec!["ntfy", "ntfy", "discord", "gotify", "webhook", "slack"]
            );
        }
    }

    #[test]
    fn test_ntfy_env_url_must_include_a_topic() {
        for bad in [
            "https://ntfy.sh",
            "https://ntfy.sh/",
            "ntfy.sh/topic",
            "https://",
        ] {
            let mut config: AnomalyConfig = toml::from_str("check_interval_seconds = 1").unwrap();
            let err = config
                .apply_env_overrides_from(env(&[("STRATUM_NTFY_URL", bad)]))
                .unwrap_err();
            assert!(err.to_string().contains("full topic URL"), "{bad}");
            assert!(config.notifiers.is_empty());
        }
        assert_eq!(
            split_ntfy_topic_url("https://push.example.com/ntfy/my-topic").unwrap(),
            (
                "https://push.example.com/ntfy".to_string(),
                "my-topic".to_string()
            )
        );
    }

    #[test]
    fn test_redact_url_shows_scheme_and_host_only() {
        assert_eq!(redact_url("https://ntfy.sh"), "https://ntfy.sh");
        assert_eq!(redact_url("https://ntfy.sh/"), "https://ntfy.sh");
        assert_eq!(
            redact_url("https://user:pw@hooks.example.com:8443/a/b?c=d"),
            "https://hooks.example.com:8443/<redacted>"
        );
        assert_eq!(redact_url(""), "<empty>");
        assert_eq!(redact_url("not a url"), "<invalid url>");
    }
}
