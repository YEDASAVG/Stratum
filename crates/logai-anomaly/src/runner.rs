use crate::alerting::AlertEngine;
use crate::config::{AnomalyConfig, load_config};
use crate::detection::{Anomaly, AnomalyDetector};
use crate::slack::SlackClient;
use clickhouse::Client;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{error, info, warn};

const RULE_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default, PartialEq, Eq)]
struct DispatchOutcome {
    notified: usize,
    failed: usize,
    resolved: usize,
}

// Main runner that orchestrates anomaly detection

pub struct AnomalyRunner {
    config: AnomalyConfig,
    detector: AnomalyDetector,
    alert_engine: AlertEngine,
    slack_client: SlackClient,
}

impl AnomalyRunner {
    // Create a new runner from a config file path
    pub fn new<P: AsRef<Path>>(
        config_path: P,
        clickhouse_url: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let config = load_config(config_path)?;
        Ok(Self::from_config(config, clickhouse_url))
    }

    // Create a new runner from an already-loaded config
    pub fn from_config(config: AnomalyConfig, clickhouse_url: &str) -> Self {
        // Create ClickHouse client scoped to the logai database (same as logai-api/logai-worker)
        let clickhouse = Client::default()
            .with_url(clickhouse_url)
            .with_database("logai");

        // Create components
        let detector = AnomalyDetector::new(clickhouse);
        let mut alert_engine = AlertEngine::new();

        // Set per-rule cooldowns from config
        for rule in &config.rules {
            alert_engine.set_cooldown(&rule.name, rule.alert.cooldown_minutes);
        }

        // Create Slack client
        let slack_client = SlackClient::new(config.slack.webhook_url.clone(), config.slack.enabled);

        Self {
            config,
            detector,
            alert_engine,
            slack_client,
        }
    }

    /// Evaluate every enabled rule once, logging errors without stopping the loop.
    pub async fn run_once(&mut self) {
        for idx in 0..self.config.rules.len() {
            if !self.config.rules[idx].enabled {
                continue;
            }

            let rule_name = self.config.rules[idx].name.clone();

            match timeout(
                RULE_CHECK_TIMEOUT,
                self.detector.check_rule(&self.config.rules[idx]),
            )
            .await
            {
                Ok(Ok(anomalies)) => {
                    self.handle_rule_anomalies(&rule_name, anomalies).await;
                }
                Ok(Err(e)) => {
                    warn!(
                        rule = %rule_name,
                        error = %e,
                        "Error checking rule; will retry next tick"
                    );
                }
                Err(_) => {
                    warn!(
                        rule = %rule_name,
                        timeout_seconds = RULE_CHECK_TIMEOUT.as_secs(),
                        "Timed out checking rule; will retry next tick"
                    );
                }
            }
        }
    }

    async fn handle_rule_anomalies(
        &mut self,
        rule_name: &str,
        anomalies: Vec<Anomaly>,
    ) -> DispatchOutcome {
        let mut outcome = DispatchOutcome::default();

        // Resolve active alerts for services that no longer fired on this successful check
        let firing_services: HashSet<String> =
            anomalies.iter().map(|a| a.service.clone()).collect();
        let resolved = self
            .alert_engine
            .resolve_cleared_for_rule(rule_name, &firing_services);
        outcome.resolved = resolved.len();
        for alert in resolved {
            info!(
                rule = %alert.key.rule_name,
                service = %alert.key.service,
                "Alert resolved"
            );
        }

        if anomalies.is_empty() {
            return outcome;
        }

        info!(
            rule = %rule_name,
            count = anomalies.len(),
            "Detected anomalies"
        );

        // Evaluate through alert engine deduplication and cooldown without marking notified yet
        let alerts = self.alert_engine.evaluate_anomalies(anomalies);

        for alert in alerts {
            if self.config.slack.enabled {
                if let Err(e) = self.slack_client.send_alert(&alert).await {
                    outcome.failed += 1;
                    error!(
                        rule = %alert.key.rule_name,
                        service = %alert.key.service,
                        error = %e,
                        "Failed to send Slack alert; will retry on next check"
                    );
                } else {
                    self.alert_engine.mark_notified(&alert.key);
                    outcome.notified += 1;
                    info!(
                        rule = %alert.key.rule_name,
                        service = %alert.key.service,
                        severity = ?alert.severity,
                        "Sent Slack alert"
                    );
                }
            } else {
                // Still apply cooldown to log-only alerts so they do not re-log every tick
                self.alert_engine.mark_notified(&alert.key);
                outcome.notified += 1;
                warn!(
                    rule = %alert.key.rule_name,
                    service = %alert.key.service,
                    severity = ?alert.severity,
                    message = %alert.message,
                    "Alert triggered (Slack notifications disabled)"
                );
            }
        }

        outcome
    }

    pub async fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.run_until(std::future::pending()).await
    }

    /// Run the periodic check loop until `shutdown` resolves.
    pub async fn run_until<F>(&mut self, shutdown: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: Future<Output = ()>,
    {
        let interval_secs = self.config.check_interval_seconds.max(1);
        let mut ticker = interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let enabled_rules = self.config.rules.iter().filter(|r| r.enabled).count();
        info!(
            interval_seconds = interval_secs,
            enabled_rules,
            total_rules = self.config.rules.len(),
            slack_enabled = self.config.slack.enabled,
            "Starting anomaly detection loop"
        );

        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    info!("Shutdown signal received, stopping anomaly detection loop");
                    break;
                }
                _ = ticker.tick() => {}
            }

            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    info!("Shutdown signal received during check cycle, stopping");
                    break;
                }
                _ = self.run_once() => {}
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Severity;
    use chrono::Utc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    fn sample_anomaly(rule_name: &str, service: &str) -> Anomaly {
        Anomaly {
            id: Uuid::new_v4(),
            rule_name: rule_name.to_string(),
            service: service.to_string(),
            severity: Severity::Warning,
            message: "Error count spike".to_string(),
            current_value: 30.0,
            expected_value: 5.0,
            detected_at: Utc::now(),
        }
    }

    fn config_with_slack(enabled: bool, webhook_url: &str, cooldown_minutes: u64) -> AnomalyConfig {
        let toml_content = format!(
            r#"
check_interval_seconds = 60

[slack]
enabled = {enabled}
webhook_url = "{webhook_url}"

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
cooldown_minutes = {cooldown_minutes}
"#
        );
        toml::from_str(&toml_content).unwrap()
    }

    #[tokio::test]
    async fn test_runner_shuts_down_cleanly_without_clickhouse() {
        let toml_content = r#"
check_interval_seconds = 60

[slack]
enabled = false
webhook_url = ""
"#;
        let config: AnomalyConfig = toml::from_str(toml_content).unwrap();
        let mut runner = AnomalyRunner::from_config(config, "http://127.0.0.1:1");
        runner.run_until(std::future::ready(())).await.unwrap();
    }

    #[tokio::test]
    async fn test_failed_slack_send_retries_next_tick_then_applies_cooldown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = Arc::clone(&requests);

        let server = tokio::spawn(async move {
            // Serve two requests: 1st returns 503, 2nd returns 200
            for expected_attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let attempt = server_requests.fetch_add(1, Ordering::SeqCst);
                assert_eq!(attempt, expected_attempt);

                let response = if attempt == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                socket.write_all(response.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });

        let webhook = format!("http://{addr}/webhook");
        let config = config_with_slack(true, &webhook, 10);
        let mut runner = AnomalyRunner::from_config(config, "http://127.0.0.1:1");

        // Tick 1: Slack returns 503 -> failure recorded, cooldown NOT burned
        let tick1 = runner
            .handle_rule_anomalies("Error Spike", vec![sample_anomaly("Error Spike", "api")])
            .await;
        assert_eq!(
            tick1,
            DispatchOutcome {
                notified: 0,
                failed: 1,
                resolved: 0,
            }
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Tick 2 (immediately, well within 10m cooldown): retries and succeeds
        let tick2 = runner
            .handle_rule_anomalies("Error Spike", vec![sample_anomaly("Error Spike", "api")])
            .await;
        assert_eq!(
            tick2,
            DispatchOutcome {
                notified: 1,
                failed: 0,
                resolved: 0,
            }
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        // Tick 3 (immediately): now suppressed by cooldown; no third request sent
        let tick3 = runner
            .handle_rule_anomalies("Error Spike", vec![sample_anomaly("Error Spike", "api")])
            .await;
        assert_eq!(
            tick3,
            DispatchOutcome {
                notified: 0,
                failed: 0,
                resolved: 0,
            }
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_disabled_slack_applies_cooldown_and_resolves_when_cleared() {
        let config = config_with_slack(false, "", 10);
        let mut runner = AnomalyRunner::from_config(config, "http://127.0.0.1:1");

        // Tick 1: logs alert and marks notified
        let tick1 = runner
            .handle_rule_anomalies("Error Spike", vec![sample_anomaly("Error Spike", "api")])
            .await;
        assert_eq!(
            tick1,
            DispatchOutcome {
                notified: 1,
                failed: 0,
                resolved: 0,
            }
        );
        assert_eq!(runner.alert_engine.get_active_alerts().len(), 1);

        // Tick 2: suppressed by cooldown so log-only alerts do not spam every tick
        let tick2 = runner
            .handle_rule_anomalies("Error Spike", vec![sample_anomaly("Error Spike", "api")])
            .await;
        assert_eq!(
            tick2,
            DispatchOutcome {
                notified: 0,
                failed: 0,
                resolved: 0,
            }
        );

        // Tick 3: outage clears -> alert resolved and removed from active_alerts
        let tick3 = runner.handle_rule_anomalies("Error Spike", vec![]).await;
        assert_eq!(
            tick3,
            DispatchOutcome {
                notified: 0,
                failed: 0,
                resolved: 1,
            }
        );
        assert!(runner.alert_engine.get_active_alerts().is_empty());
    }
}
