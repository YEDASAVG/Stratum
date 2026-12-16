use crate::alerting::{ActiveAlert, AlertEngine, AlertKey};
use crate::config::{AnomalyConfig, load_config};
use crate::detection::{Anomaly, AnomalyDetector};
use crate::notify::{AlertMessage, Notifier, build_notifiers};
use clickhouse::Client;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::{error, info, warn};

const RULE_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default, PartialEq, Eq)]
struct DispatchOutcome {
    /// Alerts whose cooldown started this tick (delivered to at least one
    /// notifier, or logged when no notifier takes them).
    notified: usize,
    /// Failed sends this tick, counted per notifier (first tries and retries).
    failed: usize,
    /// Alerts that cleared this tick.
    resolved: usize,
}

/// Delivery state of one active alert across ticks.
struct Delivery {
    /// Last firing message, resent to `pending` notifiers.
    message: AlertMessage,
    /// Notifier indices that failed while others succeeded; retried each tick.
    pending: Vec<usize>,
    /// Notifier indices that received a firing message; they get the
    /// resolved message if they opted in.
    delivered: HashSet<usize>,
}

// Main runner that orchestrates anomaly detection

pub struct AnomalyRunner {
    config: AnomalyConfig,
    detector: AnomalyDetector,
    alert_engine: AlertEngine,
    notifiers: Vec<Arc<dyn Notifier>>,
    deliveries: HashMap<AlertKey, Delivery>,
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
        let notifiers = build_notifiers(&config);
        Self::with_parts(config, detector, notifiers)
    }

    /// Create a runner from its parts. An empty `notifiers` list means alerts
    /// are only logged.
    pub fn with_parts(
        config: AnomalyConfig,
        detector: AnomalyDetector,
        notifiers: Vec<Arc<dyn Notifier>>,
    ) -> Self {
        let mut alert_engine = AlertEngine::new();

        // Set per-rule cooldowns from config
        for rule in &config.rules {
            alert_engine.set_cooldown(&rule.name, rule.alert.cooldown_minutes);
        }

        Self {
            config,
            detector,
            alert_engine,
            notifiers,
            deliveries: HashMap::new(),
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
                    // Channels that missed an alert do not depend on the store.
                    self.retry_pending(&rule_name, &HashSet::new()).await;
                }
                Err(_) => {
                    warn!(
                        rule = %rule_name,
                        timeout_seconds = RULE_CHECK_TIMEOUT.as_secs(),
                        "Timed out checking rule; will retry next tick"
                    );
                    self.retry_pending(&rule_name, &HashSet::new()).await;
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
            outcome.failed += self.send_resolved(&alert).await;
        }

        let mut sent_now = HashSet::new();
        if !anomalies.is_empty() {
            info!(
                rule = %rule_name,
                count = anomalies.len(),
                "Detected anomalies"
            );

            // Evaluate through alert engine deduplication and cooldown without marking notified yet
            let alerts = self.alert_engine.evaluate_anomalies(anomalies);

            for alert in alerts {
                sent_now.insert(alert.key.clone());
                self.deliver_firing(&alert, &mut outcome).await;
            }
        }

        // Retry channels that missed an alert another channel already got
        outcome.failed += self.retry_pending(rule_name, &sent_now).await;

        outcome
    }

    /// Send a due alert to every notifier whose `min_severity` it meets.
    async fn deliver_firing(&mut self, alert: &ActiveAlert, outcome: &mut DispatchOutcome) {
        let eligible: Vec<usize> = self
            .notifiers
            .iter()
            .enumerate()
            .filter(|(_, n)| alert.severity >= n.min_severity())
            .map(|(i, _)| i)
            .collect();

        if eligible.is_empty() {
            // Still apply cooldown to log-only alerts so they do not re-log every tick
            self.alert_engine.mark_notified(&alert.key);
            outcome.notified += 1;
            let reason = if self.notifiers.is_empty() {
                "no notifiers configured"
            } else {
                "below every notifier's min_severity"
            };
            warn!(
                rule = %alert.key.rule_name,
                service = %alert.key.service,
                severity = ?alert.severity,
                message = %alert.message,
                reason,
                "Alert triggered (not sent)"
            );
            return;
        }

        let message = AlertMessage::firing(alert);
        let (succeeded, failed) = self.send_to(&eligible, &message).await;
        outcome.failed += failed.len();

        if succeeded.is_empty() {
            // Nobody got it: cooldown not started, every channel retried next tick.
            if let Some(delivery) = self.deliveries.get_mut(&alert.key) {
                delivery.pending.clear();
                delivery.message = message;
            }
            return;
        }

        self.alert_engine.mark_notified(&alert.key);
        outcome.notified += 1;
        let delivery = self
            .deliveries
            .entry(alert.key.clone())
            .or_insert_with(|| Delivery {
                message: message.clone(),
                pending: Vec::new(),
                delivered: HashSet::new(),
            });
        delivery.message = message;
        delivery.delivered.extend(succeeded);
        delivery.pending = failed;
    }

    /// Resend the last firing message of this rule's alerts to the notifiers
    /// that failed, skipping alerts sent in full this tick. Returns the
    /// number of failed sends.
    async fn retry_pending(&mut self, rule_name: &str, skip: &HashSet<AlertKey>) -> usize {
        let keys: Vec<AlertKey> = self
            .deliveries
            .iter()
            .filter(|(k, d)| k.rule_name == rule_name && !d.pending.is_empty() && !skip.contains(k))
            .map(|(k, _)| k.clone())
            .collect();

        let mut failures = 0;
        for key in keys {
            let Some(delivery) = self.deliveries.get(&key) else {
                continue;
            };
            let pending = delivery.pending.clone();
            let message = delivery.message.clone();
            let (succeeded, failed) = self.send_to(&pending, &message).await;
            failures += failed.len();
            if let Some(delivery) = self.deliveries.get_mut(&key) {
                delivery.delivered.extend(succeeded);
                delivery.pending = failed;
            }
        }
        failures
    }

    /// Tell opted-in notifiers that received the firing message that the
    /// alert cleared, and forget its delivery state (including retries).
    /// Returns the number of failed sends; they are not retried.
    async fn send_resolved(&mut self, alert: &ActiveAlert) -> usize {
        let Some(delivery) = self.deliveries.remove(&alert.key) else {
            return 0;
        };
        let mut targets: Vec<usize> = delivery
            .delivered
            .into_iter()
            .filter(|&i| self.notifiers[i].notify_resolved())
            .collect();
        if targets.is_empty() {
            return 0;
        }
        targets.sort_unstable();
        let (_, failed) = self.send_to(&targets, &AlertMessage::resolved(alert)).await;
        failed.len()
    }

    /// Send `message` to the notifiers at `indices` concurrently. Returns the
    /// indices that succeeded and those that failed, each in ascending order.
    async fn send_to(&self, indices: &[usize], message: &AlertMessage) -> (Vec<usize>, Vec<usize>) {
        let mut set = JoinSet::new();
        for &idx in indices {
            let notifier = Arc::clone(&self.notifiers[idx]);
            let message = message.clone();
            set.spawn(async move {
                let result = notifier.send(&message).await;
                (idx, result)
            });
        }

        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        while let Some(joined) = set.join_next().await {
            let (idx, result) = match joined {
                Ok(pair) => pair,
                Err(e) => {
                    error!(error = %e, "Notifier task failed");
                    continue;
                }
            };
            let notifier = &self.notifiers[idx];
            match result {
                Ok(()) => {
                    succeeded.push(idx);
                    info!(
                        notifier_kind = notifier.kind(),
                        notifier_name = notifier.name(),
                        rule = %message.rule,
                        service = %message.service,
                        severity = ?message.severity,
                        event = ?message.event,
                        "Sent alert notification"
                    );
                }
                Err(e) => {
                    failed.push(idx);
                    error!(
                        notifier_kind = notifier.kind(),
                        notifier_name = notifier.name(),
                        rule = %message.rule,
                        service = %message.service,
                        event = ?message.event,
                        error = %e,
                        "Failed to send alert notification"
                    );
                }
            }
        }
        // A panicked task counts as failed so it is retried.
        for &idx in indices {
            if !succeeded.contains(&idx) && !failed.contains(&idx) {
                failed.push(idx);
            }
        }
        succeeded.sort_unstable();
        failed.sort_unstable();
        (succeeded, failed)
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
            notifiers = self.notifiers.len(),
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
    use crate::notify::test_support::FakeServer;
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

    // ---- Notifier dispatch (P4) ----

    /// All P4 tests build their runner here (one place for P1 to update).
    fn test_runner(config: AnomalyConfig) -> AnomalyRunner {
        AnomalyRunner::from_config(config, "http://127.0.0.1:1")
    }

    fn anomaly_with(service: &str, severity: Severity) -> Anomaly {
        Anomaly {
            severity,
            ..sample_anomaly("Error Spike", service)
        }
    }

    fn config_with_notifiers(notifiers_toml: &str) -> AnomalyConfig {
        let toml_content = format!(
            r#"
check_interval_seconds = 60

{notifiers_toml}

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
"#
        );
        toml::from_str(&toml_content).unwrap()
    }

    fn outcome(notified: usize, failed: usize, resolved: usize) -> DispatchOutcome {
        DispatchOutcome {
            notified,
            failed,
            resolved,
        }
    }

    #[tokio::test]
    async fn test_partial_failure_retries_only_failed_notifier_until_resolved() {
        let ntfy = FakeServer::start(vec![200], "{}").await;
        let discord = FakeServer::start(vec![503], "busy").await;
        let config = config_with_notifiers(&format!(
            r#"
[[notifiers]]
type = "ntfy"
url = "{}"
topic = "alerts-topic"

[[notifiers]]
type = "discord"
webhook_url = "{}"
"#,
            ntfy.url(""),
            discord.url("/api/webhooks/1/abc")
        ));
        let mut runner = test_runner(config);
        let firing = || vec![sample_anomaly("Error Spike", "api")];

        // Tick 1: ntfy 200, Discord 503 -> cooldown starts, Discord owed a retry
        let tick1 = runner.handle_rule_anomalies("Error Spike", firing()).await;
        assert_eq!(tick1, outcome(1, 1, 0));
        assert_eq!((ntfy.count(), discord.count()), (1, 1));

        // Tick 2: inside the cooldown; only Discord is called again
        let tick2 = runner.handle_rule_anomalies("Error Spike", firing()).await;
        assert_eq!(tick2, outcome(0, 1, 0));
        assert_eq!((ntfy.count(), discord.count()), (1, 2));

        // A failed rule check still retries the missed channel
        runner.retry_pending("Error Spike", &HashSet::new()).await;
        assert_eq!((ntfy.count(), discord.count()), (1, 3));

        // Resolve: the retry set is cleared (no notifier opted into resolved)
        let tick3 = runner.handle_rule_anomalies("Error Spike", vec![]).await;
        assert_eq!(tick3, outcome(0, 0, 1));
        assert!(runner.deliveries.is_empty());
        assert_eq!((ntfy.count(), discord.count()), (1, 3));

        // Later ticks send nothing
        let tick4 = runner.handle_rule_anomalies("Error Spike", vec![]).await;
        assert_eq!(tick4, outcome(0, 0, 0));
        assert_eq!((ntfy.count(), discord.count()), (1, 3));

        // The retried request is the same alert as the first one
        let first = discord.requests()[0].json();
        let retried = discord.requests()[2].json();
        assert_eq!(first["embeds"][0]["title"], retried["embeds"][0]["title"]);
        assert_eq!(
            first["embeds"][0]["timestamp"],
            retried["embeds"][0]["timestamp"]
        );
    }

    #[tokio::test]
    async fn test_partial_failure_stops_retrying_after_success() {
        let ntfy = FakeServer::start(vec![200], "{}").await;
        let discord = FakeServer::start(vec![503, 204], "").await;
        let config = config_with_notifiers(&format!(
            r#"
[[notifiers]]
type = "ntfy"
url = "{}"
topic = "alerts-topic"

[[notifiers]]
type = "discord"
webhook_url = "{}"
"#,
            ntfy.url(""),
            discord.url("/api/webhooks/1/abc")
        ));
        let mut runner = test_runner(config);
        let firing = || vec![sample_anomaly("Error Spike", "api")];

        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(1, 1, 0)
        );
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(0, 0, 0)
        );
        assert_eq!((ntfy.count(), discord.count()), (1, 2));
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(0, 0, 0)
        );
        assert_eq!((ntfy.count(), discord.count()), (1, 2));
    }

    #[tokio::test]
    async fn test_all_notifiers_failing_retries_everything_and_sends_no_resolved() {
        let ntfy = FakeServer::start(vec![503], "down").await;
        let discord = FakeServer::start(vec![503], "down").await;
        let config = config_with_notifiers(&format!(
            r#"
[[notifiers]]
type = "ntfy"
url = "{}"
topic = "alerts-topic"
notify_resolved = true

[[notifiers]]
type = "discord"
webhook_url = "{}"
notify_resolved = true
"#,
            ntfy.url(""),
            discord.url("/api/webhooks/1/abc")
        ));
        let mut runner = test_runner(config);
        let firing = || vec![sample_anomaly("Error Spike", "api")];

        // Nobody got it: cooldown not started, both retried next tick
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(0, 2, 0)
        );
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(0, 2, 0)
        );
        assert_eq!((ntfy.count(), discord.count()), (2, 2));

        // It clears before anyone got the firing message: no resolved message
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", vec![]).await,
            outcome(0, 0, 1)
        );
        assert_eq!((ntfy.count(), discord.count()), (2, 2));
    }

    #[tokio::test]
    async fn test_min_severity_and_notify_resolved_filters() {
        let ntfy = FakeServer::start(vec![200], "{}").await;
        let discord = FakeServer::start(vec![204], "").await;
        let hook = FakeServer::start(vec![200], "ok").await;
        let config = config_with_notifiers(&format!(
            r#"
[[notifiers]]
type = "ntfy"
url = "{}"
topic = "alerts-topic"
min_severity = "critical"
notify_resolved = true

[[notifiers]]
type = "discord"
webhook_url = "{}"
notify_resolved = true

[[notifiers]]
type = "webhook"
url = "{}"
"#,
            ntfy.url(""),
            discord.url("/api/webhooks/1/abc"),
            hook.url("/hook")
        ));
        let mut runner = test_runner(config);

        // Warning goes to Discord and the webhook; Critical goes to all three
        let tick1 = runner
            .handle_rule_anomalies(
                "Error Spike",
                vec![
                    anomaly_with("api", Severity::Warning),
                    anomaly_with("db", Severity::Critical),
                ],
            )
            .await;
        assert_eq!(tick1, outcome(2, 0, 0));
        assert_eq!((ntfy.count(), discord.count(), hook.count()), (1, 2, 2));
        assert_eq!(
            ntfy.requests()[0].json()["title"],
            "[Stratum] Critical: Error Spike on db"
        );

        // Both clear: resolved goes to opted-in notifiers that got the firing message
        let tick2 = runner.handle_rule_anomalies("Error Spike", vec![]).await;
        assert_eq!(tick2, outcome(0, 0, 2));
        assert_eq!((ntfy.count(), discord.count(), hook.count()), (2, 4, 2));
        assert_eq!(
            ntfy.requests()[1].json()["title"],
            "[Stratum] Resolved: Error Spike on db"
        );
        let mut resolved_titles: Vec<String> = discord.requests()[2..]
            .iter()
            .map(|r| r.json()["embeds"][0]["title"].as_str().unwrap().to_string())
            .collect();
        resolved_titles.sort();
        assert_eq!(
            resolved_titles,
            vec![
                "[Stratum] Resolved: Error Spike on api".to_string(),
                "[Stratum] Resolved: Error Spike on db".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_alert_below_every_min_severity_is_logged_with_cooldown() {
        let ntfy = FakeServer::start(vec![200], "{}").await;
        let config = config_with_notifiers(&format!(
            r#"
[[notifiers]]
type = "ntfy"
url = "{}"
topic = "alerts-topic"
min_severity = "critical"
"#,
            ntfy.url("")
        ));
        let mut runner = test_runner(config);
        let firing = || vec![anomaly_with("api", Severity::Warning)];
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(1, 0, 0)
        );
        assert_eq!(
            runner.handle_rule_anomalies("Error Spike", firing()).await,
            outcome(0, 0, 0)
        );
        assert_eq!(ntfy.count(), 0);
    }
}
