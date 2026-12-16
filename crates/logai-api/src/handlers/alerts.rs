use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{Duration, Utc};
use logai_core::LogLevel;
use logai_store::{BucketQuery, LogQuery, Metric, level_str};
use std::sync::Arc;
use tracing::info;

use crate::models::{
    AlertItem, AlertsQuery, AlertsResponse, AnomaliesQuery, AnomaliesResponse, AnomalyItem,
};
use crate::state::AppState;

/// At most this many services are checked by `/api/anomalies`.
const MAX_ANOMALY_SERVICES: usize = 20;

/// The first 97 characters plus "..." when longer than 100 bytes, as
/// before, but never cut inside a multi-byte character.
fn shorten(message: String) -> String {
    if message.len() <= 100 {
        return message;
    }
    let mut end = 97;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &message[..end])
}

pub async fn get_alerts(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AlertsQuery>,
) -> Result<Json<AlertsResponse>, (StatusCode, String)> {
    info!(status = ?params.status, "Alerts request");

    let (window, limit) = match &params.status {
        Some(status) if status == "firing" => (Duration::hours(1), 20),
        _ => (Duration::hours(24), 50),
    };
    let query = LogQuery {
        level: Some(LogLevel::Error),
        since: Some(Utc::now() - window),
        limit,
        ..Default::default()
    };
    // As before, a failing backend gives an empty list, not an error.
    let rows = state.logs.query(&query).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Alerts query failed");
        Vec::new()
    });

    let alerts: Vec<AlertItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let lower = row.message.to_lowercase();
            let severity = if lower.contains("critical") || lower.contains("fatal") {
                "critical"
            } else if level_str(row.level) == "Error" {
                "warning"
            } else {
                "info"
            };

            AlertItem {
                id: format!("alert-{}", i),
                service: row.service,
                severity: severity.to_string(),
                message: shorten(row.message),
                status: "firing".to_string(),
                fired_at: row.timestamp.format("%H:%M:%S").to_string(),
            }
        })
        .collect();

    info!(count = alerts.len(), "Alerts returned");

    Ok(Json(AlertsResponse { alerts }))
}

pub async fn get_anomalies(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AnomaliesQuery>,
) -> Result<Json<AnomaliesResponse>, (StatusCode, String)> {
    info!(service = ?params.service, "Anomalies request");

    let mut anomalies = Vec::new();
    let now = Utc::now();
    let current_since = now - Duration::minutes(5);
    let baseline_since = now - Duration::hours(1);

    let mut services = state.logs.services().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Anomalies service list failed");
        Vec::new()
    });
    if let Some(wanted) = &params.service {
        services.retain(|s| s == wanted);
    }
    services.truncate(MAX_ANOMALY_SERVICES);

    // Baseline: mean per 5-minute bucket over the last hour. Buckets without
    // errors are left out, as the v0.2.0 SQL (`WHERE level = 'Error' GROUP BY
    // bucket`) did.
    let baseline = |service: &str, metric: Metric| BucketQuery {
        service: service.to_string(),
        metric,
        since: baseline_since,
        bucket_secs: 300,
        skip_zero_buckets: true,
    };

    for service in services {
        let current_errors = state
            .logs
            .metric_value(&service, Metric::ErrorCount, current_since)
            .await
            .unwrap_or(0.0);

        let baseline_errors = state
            .logs
            .bucket_stats(&baseline(&service, Metric::ErrorCount))
            .await
            .map(|b| b.avg)
            .unwrap_or(0.0);

        if baseline_errors > 0.0 && current_errors > baseline_errors * 2.0 {
            let severity = if current_errors > baseline_errors * 5.0 {
                "critical"
            } else {
                "warning"
            };

            anomalies.push(AnomalyItem {
                service: service.clone(),
                rule: "Error Spike".to_string(),
                severity: severity.to_string(),
                message: format!(
                    "Error count spike: {} errors in last 5 min (baseline: {:.1})",
                    current_errors, baseline_errors
                ),
                current_value: current_errors,
                expected_value: baseline_errors,
            });
        }

        let current_volume = state
            .logs
            .metric_value(&service, Metric::LogVolume, current_since)
            .await
            .unwrap_or(0.0);

        let baseline_volume = state
            .logs
            .bucket_stats(&baseline(&service, Metric::LogVolume))
            .await
            .map(|b| b.avg)
            .unwrap_or(0.0);

        if baseline_volume > 10.0 && current_volume < baseline_volume * 0.1 {
            anomalies.push(AnomalyItem {
                service: service.clone(),
                rule: "Volume Drop".to_string(),
                severity: "warning".to_string(),
                message: format!(
                    "Log volume dropped: {} logs in last 5 min (baseline: {:.1})",
                    current_volume, baseline_volume
                ),
                current_value: current_volume,
                expected_value: baseline_volume,
            });
        }
    }

    info!(count = anomalies.len(), "Anomalies detected");

    Ok(Json(AnomaliesResponse {
        anomalies,
        checked_at: now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_keeps_short_messages_and_char_boundaries() {
        assert_eq!(shorten("short".into()), "short");
        let long = "a".repeat(150);
        assert_eq!(shorten(long), format!("{}...", "a".repeat(97)));
        // 96 ASCII bytes then a 4-byte emoji across byte 97.
        let tricky = format!("{}{}{}", "a".repeat(96), "\u{1F600}", "b".repeat(20));
        assert_eq!(shorten(tricky), format!("{}...", "a".repeat(96)));
    }
}
