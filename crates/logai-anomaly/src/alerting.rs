//! Alert engine with deduplication

use crate::config::Severity;
use crate::detection::Anomaly;
use chrono::{DateTime, Duration, Utc};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

// unique key to identify an alert (rule + service)
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct AlertKey {
    pub rule_name: String,
    pub service: String,
}

// Current state of an alert
#[derive(Debug, Clone, PartialEq)]
pub enum AlertState {
    Firing,       // alert is active needs attention
    Acknowledged, // user has seen it
    Resolved,     // Problem fixed
}

// an active alert being tracked
#[derive(Debug, Clone)]
pub struct ActiveAlert {
    pub id: Uuid,
    pub key: AlertKey,
    pub state: AlertState,
    pub severity: Severity,
    pub message: String,
    // latest measured value and what was expected (average or threshold)
    pub current_value: f64,
    pub expected_value: f64,
    pub firing_at: DateTime<Utc>,
    pub last_notified_at: DateTime<Utc>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

// Main alert engine - manages all active alerts
pub struct AlertEngine {
    // Currently active alerts (key -> alert)
    active_alerts: HashMap<AlertKey, ActiveAlert>,

    // Last successful notification timestamp per active alert.
    // Absent while an alert is active means notification has not succeeded yet.
    notified_at: HashMap<AlertKey, DateTime<Utc>>,

    // cooldown periods per rule
    cooldowns: HashMap<String, u64>,
}

impl Default for AlertEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AlertEngine {
    // create new alert engine
    pub fn new() -> Self {
        Self {
            active_alerts: HashMap::new(),
            notified_at: HashMap::new(),
            cooldowns: HashMap::new(),
        }
    }

    // set cooldown for a rule called when loading config
    pub fn set_cooldown(&mut self, rule_name: &str, minutes: u64) {
        self.cooldowns.insert(rule_name.to_string(), minutes);
    }

    /// Evaluate detected anomalies and return alerts that are due to be sent,
    /// WITHOUT updating notification cooldowns yet.
    ///
    /// Call `mark_notified` once delivery succeeds (or is logged when external
    /// notifications are disabled) so transient delivery failures can retry on
    /// the next check cycle without burning the cooldown.
    pub fn evaluate_anomalies(&mut self, anomalies: Vec<Anomaly>) -> Vec<ActiveAlert> {
        self.evaluate_anomalies_at(anomalies, Utc::now())
    }

    pub(crate) fn evaluate_anomalies_at(
        &mut self,
        anomalies: Vec<Anomaly>,
        now: DateTime<Utc>,
    ) -> Vec<ActiveAlert> {
        let mut alerts_to_send = Vec::new();
        let mut seen_in_batch = HashSet::new();

        for anomaly in anomalies {
            let key = AlertKey {
                rule_name: anomaly.rule_name.clone(),
                service: anomaly.service.clone(),
            };

            if !seen_in_batch.insert(key.clone()) {
                continue;
            }

            if let Some(existing) = self.active_alerts.get(&key) {
                let should_send = self.should_alert(existing, &anomaly.rule_name, now);
                if let Some(existing_mut) = self.active_alerts.get_mut(&key) {
                    existing_mut.message = anomaly.message.clone();
                    existing_mut.severity = anomaly.severity;
                    existing_mut.current_value = anomaly.current_value;
                    existing_mut.expected_value = anomaly.expected_value;
                    if should_send {
                        alerts_to_send.push(existing_mut.clone());
                    }
                }
            } else {
                // New alert - track it; cooldown starts once `mark_notified` is called
                let alert = ActiveAlert {
                    id: anomaly.id,
                    key: key.clone(),
                    state: AlertState::Firing,
                    severity: anomaly.severity,
                    message: anomaly.message.clone(),
                    current_value: anomaly.current_value,
                    expected_value: anomaly.expected_value,
                    firing_at: now,
                    last_notified_at: now,
                    acknowledged_at: None,
                };
                self.active_alerts.insert(key, alert.clone());
                alerts_to_send.push(alert);
            }
        }
        alerts_to_send
    }

    /// Record that an alert notification succeeded (or was logged), starting its cooldown.
    pub fn mark_notified(&mut self, key: &AlertKey) {
        self.mark_notified_at(key, Utc::now());
    }

    pub(crate) fn mark_notified_at(&mut self, key: &AlertKey, now: DateTime<Utc>) {
        if let Some(alert) = self.active_alerts.get_mut(key) {
            alert.last_notified_at = now;
            self.notified_at.insert(key.clone(), now);
        }
    }

    // process detected anomalies and immediately mark returned alerts as notified
    pub fn process_anomalies(&mut self, anomalies: Vec<Anomaly>) -> Vec<ActiveAlert> {
        let now = Utc::now();
        let alerts = self.evaluate_anomalies_at(anomalies, now);
        for alert in &alerts {
            self.mark_notified_at(&alert.key, now);
        }
        alerts
    }

    // check if we should send alert (cooldown check)
    fn should_alert(&self, alert: &ActiveAlert, rule_name: &str, now: DateTime<Utc>) -> bool {
        // if acknowledged, don't re-alert
        if alert.state == AlertState::Acknowledged {
            return false;
        }

        // If never successfully notified yet, allow retry on the next tick
        let Some(&last_notified_at) = self.notified_at.get(&alert.key) else {
            return true;
        };

        // get cooldown for this rule (default 5 minutes)
        let cooldown_minutes = self.cooldowns.get(rule_name).copied().unwrap_or(5);
        let cooldown = Duration::minutes(cooldown_minutes as i64);

        // check if enough time has passed since last successful notification
        now - last_notified_at >= cooldown
    }

    // Acknowledge an alert (user clicked "acknowledge" in Slack)
    pub fn acknowledge(&mut self, key: &AlertKey) -> bool {
        if let Some(alert) = self.active_alerts.get_mut(key) {
            alert.state = AlertState::Acknowledged;
            alert.acknowledged_at = Some(Utc::now());
            true
        } else {
            false
        }
    }

    // Resolve and remove an alert
    pub fn resolve(&mut self, key: &AlertKey) -> Option<ActiveAlert> {
        self.notified_at.remove(key);
        self.active_alerts.remove(key)
    }

    /// Resolve active alerts for `rule_name` whose services did not fire on the
    /// latest successful check. Returns the resolved alerts.
    pub fn resolve_cleared_for_rule(
        &mut self,
        rule_name: &str,
        firing_services: &HashSet<String>,
    ) -> Vec<ActiveAlert> {
        let cleared_keys: Vec<AlertKey> = self
            .active_alerts
            .keys()
            .filter(|k| k.rule_name == rule_name && !firing_services.contains(&k.service))
            .cloned()
            .collect();

        let mut resolved = Vec::with_capacity(cleared_keys.len());
        for key in cleared_keys {
            if let Some(mut alert) = self.resolve(&key) {
                alert.state = AlertState::Resolved;
                resolved.push(alert);
            }
        }
        resolved
    }

    // Get all active alerts
    pub fn get_active_alerts(&self) -> Vec<&ActiveAlert> {
        self.active_alerts.values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_anomaly(rule_name: &str, service: &str) -> Anomaly {
        Anomaly {
            id: Uuid::new_v4(),
            rule_name: rule_name.to_string(),
            service: service.to_string(),
            severity: Severity::Warning,
            message: "Spike detected".to_string(),
            current_value: 25.0,
            expected_value: 5.0,
            detected_at: Utc::now(),
        }
    }

    #[test]
    fn test_cooldown_suppresses_duplicate_alerts() {
        let mut engine = AlertEngine::new();
        engine.set_cooldown("Error Spike", 10);

        let first = engine.process_anomalies(vec![make_anomaly("Error Spike", "api")]);
        assert_eq!(first.len(), 1);

        let duplicate = engine.process_anomalies(vec![make_anomaly("Error Spike", "api")]);
        assert!(duplicate.is_empty());

        let other_service = engine.process_anomalies(vec![make_anomaly("Error Spike", "worker")]);
        assert_eq!(other_service.len(), 1);
    }

    #[test]
    fn test_zero_cooldown_allows_immediate_realert_unless_acknowledged() {
        let mut engine = AlertEngine::new();
        engine.set_cooldown("Error Spike", 0);

        let first = engine.process_anomalies(vec![make_anomaly("Error Spike", "api")]);
        assert_eq!(first.len(), 1);

        let second = engine.process_anomalies(vec![make_anomaly("Error Spike", "api")]);
        assert_eq!(second.len(), 1);

        let key = AlertKey {
            rule_name: "Error Spike".to_string(),
            service: "api".to_string(),
        };
        assert!(engine.acknowledge(&key));

        let after_ack = engine.process_anomalies(vec![make_anomaly("Error Spike", "api")]);
        assert!(after_ack.is_empty());
    }

    #[test]
    fn test_unnotified_alert_retries_without_burning_cooldown() {
        let mut engine = AlertEngine::new();
        engine.set_cooldown("Error Spike", 10);

        let t1 = Utc::now();
        let t2 = t1 + Duration::minutes(1);
        let t3 = t2 + Duration::minutes(1);
        let t4 = t2 + Duration::minutes(9);
        let t5 = t2 + Duration::minutes(10);

        // First evaluation: delivery fails so mark_notified is NOT called
        let first = engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "api")], t1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].firing_at, t1);

        // Next tick (1 min later, inside 10 min cooldown): should retry and preserve firing_at
        let retry = engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "api")], t2);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].firing_at, t1);

        // Delivery succeeds at t2 -> cooldown now starts at t2
        engine.mark_notified_at(&retry[0].key, t2);

        // 1 min after successful delivery -> suppressed by cooldown
        let suppressed = engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "api")], t3);
        assert!(suppressed.is_empty());

        // 9 min after t2 -> still suppressed; 10 min after t2 (t5 = t2 + 10m) -> re-alerts
        let still_suppressed =
            engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "api")], t4);
        assert!(still_suppressed.is_empty());

        let realert = engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "api")], t5);
        assert_eq!(realert.len(), 1);

        // If re-alert delivery fails (no mark_notified), the very next minute retries again
        let retry_realert = engine.evaluate_anomalies_at(
            vec![make_anomaly("Error Spike", "api")],
            t5 + Duration::minutes(1),
        );
        assert_eq!(retry_realert.len(), 1);
    }

    #[test]
    fn test_resolve_cleared_for_rule_clears_only_recovered_services_and_resets_firing_at() {
        let mut engine = AlertEngine::new();
        engine.set_cooldown("Error Spike", 10);
        engine.set_cooldown("Service Down", 5);

        let monday = Utc::now();
        let friday = monday + Duration::days(4);

        // Trigger two services on "Error Spike" and one on "Service Down"
        let alerts = engine.evaluate_anomalies_at(
            vec![
                make_anomaly("Error Spike", "api"),
                make_anomaly("Error Spike", "worker"),
                make_anomaly("Service Down", "billing"),
            ],
            monday,
        );
        for alert in &alerts {
            engine.mark_notified_at(&alert.key, monday);
        }
        assert_eq!(engine.get_active_alerts().len(), 3);

        // Only "api" is still firing for "Error Spike"; "worker" recovered
        let firing = HashSet::from(["api".to_string()]);
        let resolved = engine.resolve_cleared_for_rule("Error Spike", &firing);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].key.rule_name, "Error Spike");
        assert_eq!(resolved[0].key.service, "worker");
        assert_eq!(resolved[0].state, AlertState::Resolved);

        // "api" (Error Spike) and "billing" (Service Down) remain active
        assert_eq!(engine.get_active_alerts().len(), 2);

        // When "worker" fires again later, it starts a fresh alert with the new firing_at
        let retriggered =
            engine.evaluate_anomalies_at(vec![make_anomaly("Error Spike", "worker")], friday);
        assert_eq!(retriggered.len(), 1);
        assert_eq!(retriggered[0].firing_at, friday);

        // When no services fire for "Error Spike", both alerts for that rule resolve
        let resolved_all = engine.resolve_cleared_for_rule("Error Spike", &HashSet::new());
        assert_eq!(resolved_all.len(), 2);
        // Only "billing" from the other rule remains
        assert_eq!(engine.get_active_alerts().len(), 1);
        assert_eq!(engine.get_active_alerts()[0].key.rule_name, "Service Down");
    }

    #[test]
    fn test_duplicate_anomalies_in_same_batch_emit_once() {
        let mut engine = AlertEngine::new();
        let now = Utc::now();
        let alerts = engine.evaluate_anomalies_at(
            vec![
                make_anomaly("Error Spike", "api"),
                make_anomaly("Error Spike", "api"),
            ],
            now,
        );
        assert_eq!(alerts.len(), 1);
    }
}
