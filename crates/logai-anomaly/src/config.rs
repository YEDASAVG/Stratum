//! Configuration parsing for anomaly detection rules

use serde::Deserialize;
use std::fmt;
use std::fs;
use std::path::Path;

// Main config structure
#[derive(Debug, Deserialize)]
pub struct AnomalyConfig {
    // frequency of cheking anomalies (in secs)
    pub check_interval_seconds: u64,

    // Slack config
    pub slack: SlackConfig,

    // list of anomaly detection rules
    #[serde(default)]
    pub rules: Vec<Rule>,
}

// Slack webhook config

#[derive(Deserialize)]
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

impl AnomalyConfig {
    /// Override Slack settings when a non-empty webhook URL is provided
    /// (for example from the `SLACK_WEBHOOK_URL` environment variable).
    /// Returns `true` when the override was applied.
    pub fn apply_slack_webhook_override(&mut self, webhook_url: Option<&str>) -> bool {
        if let Some(url) = webhook_url.map(str::trim).filter(|u| !u.is_empty()) {
            self.slack.webhook_url = url.to_string();
            self.slack.enabled = true;
            true
        } else {
            false
        }
    }

    /// Apply environment variable overrides (`SLACK_WEBHOOK_URL`).
    /// Returns `true` when Slack settings were overridden from the environment.
    pub fn apply_env_overrides(&mut self) -> bool {
        let webhook = std::env::var("SLACK_WEBHOOK_URL").ok();
        self.apply_slack_webhook_override(webhook.as_deref())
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

// alerrt severity levels
#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
    Critical,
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
}
