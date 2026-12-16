//! Statistical anomaly detection logic

use crate::config::{Detection, Metric, Rule, Sensitivity, Severity};
use chrono::{DateTime, Utc};
use clickhouse::Client;
use uuid::Uuid;

const STATISTICAL_WINDOW_MINUTES: u64 = 5;
const ZERO_STDDEV_MIN_THRESHOLD: f64 = 15.0;
const ZERO_STDDEV_EPSILON: f64 = 1e-9;

/// Compute the statistical spike threshold and whether `current` breaches it.
///
/// When the baseline has variance (`stddev > ZERO_STDDEV_EPSILON`), the threshold is
/// `avg + sigma * stddev`. When the baseline is flat (`stddev <= ZERO_STDDEV_EPSILON`,
/// e.g. constant-rate traffic or a single bucket), require a relative increase over
/// the mean (`avg * sigma`) with a minimum floor (`ZERO_STDDEV_MIN_THRESHOLD`) so
/// steady services do not fire and quiet services do not alert on small noise.
pub fn evaluate_statistical_threshold(
    current: f64,
    avg: f64,
    stddev: f64,
    sensitivity: Sensitivity,
) -> (bool, f64) {
    if !current.is_finite() || !avg.is_finite() || !stddev.is_finite() {
        return (false, 0.0);
    }

    let sigma = sensitivity.to_sigma();
    let threshold = if stddev > ZERO_STDDEV_EPSILON {
        avg + (sigma * stddev)
    } else {
        (avg.max(0.0) * sigma).max(ZERO_STDDEV_MIN_THRESHOLD)
    };

    (current > threshold, threshold)
}

// represnts a detected anomaly
#[derive(Debug, Clone)]
pub struct Anomaly {
    pub id: Uuid,                   //unique id
    pub rule_name: String,          // which rule triggered
    pub service: String,            // which service
    pub severity: Severity,         // from rule config
    pub message: String,            // Human readable description
    pub current_value: f64,         // Actual value found
    pub expected_value: f64,        // what was expected like (avg or threshold)
    pub detected_at: DateTime<Utc>, // when detected
}

// mian anomaly detector
pub struct AnomalyDetector {
    clickhouse: Client,
}

impl AnomalyDetector {
    pub fn new(clickhouse: Client) -> Self {
        Self { clickhouse }
    }

    //check a single rule and return any detected anomalies
    pub async fn check_rule(
        &self,
        rule: &Rule,
    ) -> Result<Vec<Anomaly>, Box<dyn std::error::Error>> {
        // skip if disabled
        if !rule.enabled {
            return Ok(vec![]);
        }

        let mut anomalies = Vec::new();

        //get list of services from ClickHouese

        let services = self.get_services(&rule.services).await?;

        for service in services {
            //check based on detection type
            let anomaly = match &rule.detection {
                Detection::Statistical {
                    metric,
                    sensitivity,
                    baseline_window_minutes,
                } => {
                    self.check_statistical(
                        rule,
                        &service,
                        *metric,
                        *sensitivity,
                        *baseline_window_minutes,
                    )
                    .await?
                }
                Detection::Threshold {
                    metric,
                    operator,
                    value,
                    window_minutes,
                } => {
                    self.check_threshold(
                        rule,
                        &service,
                        *metric,
                        *operator,
                        *value,
                        *window_minutes,
                    )
                    .await?
                }
            };
            if let Some(a) = anomaly {
                anomalies.push(a);
            }
        }

        Ok(anomalies)
    }

    // Get list of services matching the patterns
    async fn get_services(
        &self,
        patterns: &[String],
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        //if pattern is * then get all services otherwise filter by pattern

        let has_wildcard = patterns.iter().any(|p| p == "*");

        if has_wildcard {
            // Get all unique services from logs
            let query = "SELECT DISTINCT service FROM logs";
            let services: Vec<String> = self.clickhouse.query(query).fetch_all::<String>().await?;
            Ok(services)
        } else {
            // Return the specific services listed
            Ok(patterns.to_vec())
        }
    }

    /// Statistical detection: check if current 5-minute value exceeds the baseline threshold
    async fn check_statistical(
        &self,
        rule: &Rule,
        service: &str,
        metric: Metric,
        sensitivity: Sensitivity,
        baseline_windows_minutes: u64,
    ) -> Result<Option<Anomaly>, Box<dyn std::error::Error>> {
        // Get current value (last 5 minutes, matching the 5-minute baseline buckets)
        let current = self
            .get_metric(service, metric, STATISTICAL_WINDOW_MINUTES)
            .await?;

        // get baseline (avg and stddev across 5-minute buckets)
        let (avg, stddev) = self
            .get_baseline(service, metric, baseline_windows_minutes)
            .await?;

        let (is_anomaly, threshold) =
            evaluate_statistical_threshold(current, avg, stddev, sensitivity);

        if is_anomaly {
            let message = format!(
                "{} spike detected: current={:.1}, expected={:.1} (threshold={:.1})",
                metric_name(metric),
                current,
                avg,
                threshold
            );

            Ok(Some(Anomaly {
                id: Uuid::new_v4(),
                rule_name: rule.name.clone(),
                service: service.to_string(),
                severity: rule.alert.severity,
                message,
                current_value: current,
                expected_value: avg,
                detected_at: Utc::now(),
            }))
        } else {
            Ok(None)
        }
    }

    // Threshold detection check if current value matches operators condition

    async fn check_threshold(
        &self,
        rule: &Rule,
        service: &str,
        metric: Metric,
        operator: crate::config::Operator,
        value: f64,
        window_minutes: u64,
    ) -> Result<Option<Anomaly>, Box<dyn std::error::Error>> {
        // get current value
        let current = self.get_metric(service, metric, window_minutes).await?;

        // check using operator
        if operator.evaluate(current, value) {
            let message = format!(
                "{} threshold breached: current={:.1} {} {:.1}",
                metric_name(metric),
                current,
                operator_symbol(&operator),
                value,
            );
            Ok(Some(Anomaly {
                id: Uuid::new_v4(),
                rule_name: rule.name.clone(),
                service: service.to_string(),
                severity: rule.alert.severity,
                message,
                current_value: current,
                expected_value: value,
                detected_at: Utc::now(),
            }))
        } else {
            Ok(None)
        }
    }

    // get metric value from ClickHouse
    async fn get_metric(
        &self,
        service: &str,
        metric: Metric,
        minutes: u64,
    ) -> Result<f64, Box<dyn std::error::Error>> {
        let query = match metric {
            Metric::ErrorCount => {
                "SELECT toFloat64(count(*)) \
                 FROM logs \
                 WHERE service = ? AND level = 'Error' AND timestamp > now() - INTERVAL ? MINUTE"
            }
            Metric::ErrorRate => {
                "SELECT toFloat64(if(count(*) = 0, 0.0, countIf(level = 'Error') * 100.0 / count(*))) \
                 FROM logs \
                 WHERE service = ? AND timestamp > now() - INTERVAL ? MINUTE"
            }
            Metric::LogVolume => {
                "SELECT toFloat64(count(*)) \
                 FROM logs \
                 WHERE service = ? AND timestamp > now() - INTERVAL ? MINUTE"
            }
        };

        match self
            .clickhouse
            .query(query)
            .bind(service)
            .bind(minutes)
            .fetch_one::<f64>()
            .await
        {
            Ok(val) if val.is_finite() => Ok(val),
            Ok(_) => Ok(0.0),
            Err(clickhouse::error::Error::RowNotFound) => Ok(0.0),
            Err(e) => Err(e.into()),
        }
    }

    // Get baseline avg and std deviation from ClickHouse across 5-minute buckets
    async fn get_baseline(
        &self,
        service: &str,
        metric: Metric,
        minutes: u64,
    ) -> Result<(f64, f64), Box<dyn std::error::Error>> {
        let query = baseline_query(metric);

        match self
            .clickhouse
            .query(query)
            .bind(service)
            .bind(minutes)
            .fetch_one::<(f64, f64)>()
            .await
        {
            Ok((avg, stddev)) => Ok((
                if avg.is_finite() { avg } else { 0.0 },
                if stddev.is_finite() { stddev } else { 0.0 },
            )),
            Err(clickhouse::error::Error::RowNotFound) => Ok((0.0, 0.0)),
            Err(e) => Err(e.into()),
        }
    }
}

fn baseline_query(metric: Metric) -> &'static str {
    match metric {
        Metric::ErrorCount => {
            "SELECT toFloat64(avg(val)), toFloat64(stddevPop(val)) FROM ( \
                 SELECT toStartOfFiveMinutes(timestamp) AS bucket, countIf(level = 'Error') AS val \
                 FROM logs \
                 WHERE service = ? AND timestamp > now() - INTERVAL ? MINUTE \
                 GROUP BY bucket \
             )"
        }
        Metric::ErrorRate => {
            "SELECT toFloat64(avg(val)), toFloat64(stddevPop(val)) FROM ( \
                 SELECT toStartOfFiveMinutes(timestamp) AS bucket, \
                        if(count(*) = 0, 0.0, countIf(level = 'Error') * 100.0 / count(*)) AS val \
                 FROM logs \
                 WHERE service = ? AND timestamp > now() - INTERVAL ? MINUTE \
                 GROUP BY bucket \
             )"
        }
        Metric::LogVolume => {
            "SELECT toFloat64(avg(val)), toFloat64(stddevPop(val)) FROM ( \
                 SELECT toStartOfFiveMinutes(timestamp) AS bucket, count(*) AS val \
                 FROM logs \
                 WHERE service = ? AND timestamp > now() - INTERVAL ? MINUTE \
                 GROUP BY bucket \
             )"
        }
    }
}

// Helper get human readable metric name

fn metric_name(metric: Metric) -> &'static str {
    match metric {
        Metric::ErrorCount => "Error count",
        Metric::ErrorRate => "Error rate",
        Metric::LogVolume => "Log volume",
    }
}

// Helper get operator symbol for message
fn operator_symbol(op: &crate::config::Operator) -> &'static str {
    use crate::config::Operator;
    match op {
        Operator::GreaterThan => ">",
        Operator::LessThan => "<",
        Operator::GreaterOrEqual => ">=",
        Operator::LessOrEqual => "<=",
        Operator::Equal => "==",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_statistical_threshold_with_positive_stddev() {
        // avg=10, stddev=2 -> thresholds: High=13, Medium=14, Low=16
        assert_eq!(
            evaluate_statistical_threshold(14.0, 10.0, 2.0, Sensitivity::Medium),
            (false, 14.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(14.1, 10.0, 2.0, Sensitivity::Medium),
            (true, 14.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(13.5, 10.0, 2.0, Sensitivity::High),
            (true, 13.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(15.5, 10.0, 2.0, Sensitivity::Low),
            (false, 16.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(16.5, 10.0, 2.0, Sensitivity::Low),
            (true, 16.0)
        );
    }

    #[test]
    fn test_statistical_zero_stddev_constant_rate_does_not_fire() {
        // Steady 20/5m service should not alert at 20 or even 40 (Medium requires > 2x = 40)
        assert_eq!(
            evaluate_statistical_threshold(20.0, 20.0, 0.0, Sensitivity::Medium),
            (false, 40.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(40.0, 20.0, 0.0, Sensitivity::Medium),
            (false, 40.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(41.0, 20.0, 0.0, Sensitivity::Medium),
            (true, 40.0)
        );

        // Drops below a constant baseline should never fire as a spike
        assert_eq!(
            evaluate_statistical_threshold(50.0, 100.0, 0.0, Sensitivity::Medium),
            (false, 200.0)
        );

        // Sensitivity scales relative multiplier: High=1.5x, Low=3.0x
        assert_eq!(
            evaluate_statistical_threshold(151.0, 100.0, 0.0, Sensitivity::High),
            (true, 150.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(250.0, 100.0, 0.0, Sensitivity::Low),
            (false, 300.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(301.0, 100.0, 0.0, Sensitivity::Low),
            (true, 300.0)
        );
    }

    #[test]
    fn test_statistical_zero_stddev_uses_minimum_floor_for_quiet_services() {
        // Baseline of 0 errors: small counts stay below the floor (15), real spike fires
        assert_eq!(
            evaluate_statistical_threshold(0.0, 0.0, 0.0, Sensitivity::Medium),
            (false, 15.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(15.0, 0.0, 0.0, Sensitivity::Medium),
            (false, 15.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(16.0, 0.0, 0.0, Sensitivity::Medium),
            (true, 15.0)
        );

        // Very low constant baseline (avg=1) also uses the minimum floor so 1 -> 3 does not spam
        assert_eq!(
            evaluate_statistical_threshold(3.0, 1.0, 0.0, Sensitivity::Medium),
            (false, 15.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(16.0, 1.0, 0.0, Sensitivity::Medium),
            (true, 15.0)
        );
    }

    #[test]
    fn test_statistical_near_zero_stddev_floating_point_noise_treated_as_flat() {
        assert_eq!(
            evaluate_statistical_threshold(100.5, 100.0, 1e-12, Sensitivity::Medium),
            (false, 200.0)
        );
    }

    #[test]
    fn test_statistical_non_finite_inputs_do_not_fire() {
        assert_eq!(
            evaluate_statistical_threshold(f64::NAN, 10.0, 2.0, Sensitivity::Medium),
            (false, 0.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(50.0, f64::INFINITY, 2.0, Sensitivity::Medium),
            (false, 0.0)
        );
        assert_eq!(
            evaluate_statistical_threshold(50.0, 10.0, f64::NAN, Sensitivity::Medium),
            (false, 0.0)
        );
    }

    #[test]
    fn test_baseline_queries_use_five_minute_buckets() {
        for metric in [Metric::ErrorCount, Metric::ErrorRate, Metric::LogVolume] {
            let query = baseline_query(metric);
            assert!(
                query.contains("toStartOfFiveMinutes(timestamp)"),
                "expected 5-minute buckets for {metric:?}, got: {query}"
            );
            assert!(
                !query.contains("toStartOfMinute("),
                "unexpected 1-minute bucket for {metric:?}, got: {query}"
            );
        }
    }
}
