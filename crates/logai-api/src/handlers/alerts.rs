use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use std::sync::Arc;
use tracing::info;

use crate::models::{
    AlertItem, AlertsQuery, AlertsResponse, AnomaliesQuery, AnomaliesResponse, AnomalyItem,
};
use crate::state::AppState;

pub async fn get_alerts(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AlertsQuery>,
) -> Result<Json<AlertsResponse>, (StatusCode, String)> {
    info!(status = ?params.status, "Alerts request");

    let query = match &params.status {
        Some(status) if status == "firing" => {
            "SELECT service, level, message, timestamp 
             FROM logs 
             WHERE level = 'Error' 
             AND timestamp > now() - INTERVAL 1 HOUR
             ORDER BY timestamp DESC
             LIMIT 20"
        }
        _ => {
            "SELECT service, level, message, timestamp 
             FROM logs 
             WHERE level = 'Error' 
             AND timestamp > now() - INTERVAL 24 HOUR
             ORDER BY timestamp DESC
             LIMIT 50"
        }
    };

    let rows: Vec<(String, String, String, i64)> = state
        .clickhouse
        .query(query)
        .fetch_all()
        .await
        .unwrap_or_default();

    let alerts: Vec<AlertItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, (service, level, message, ts))| {
            let severity = if message.to_lowercase().contains("critical")
                || message.to_lowercase().contains("fatal")
            {
                "critical"
            } else if level == "Error" {
                "warning"
            } else {
                "info"
            };

            AlertItem {
                id: format!("alert-{}", i),
                service,
                severity: severity.to_string(),
                message: if message.len() > 100 {
                    format!("{}...", &message[..97])
                } else {
                    message
                },
                status: "firing".to_string(),
                fired_at: chrono::DateTime::from_timestamp(ts / 1000, 0)
                    .map(|dt| dt.format("%H:%M:%S").to_string())
                    .unwrap_or_default(),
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
    let now = chrono::Utc::now();

    let services: Vec<String> =
        build_anomalies_services_query(&state.clickhouse, params.service.as_deref())
            .fetch_all()
            .await
            .unwrap_or_default();

    for service in services {
        let current_errors: u64 = build_current_errors_query(&state.clickhouse, &service)
            .fetch_one()
            .await
            .unwrap_or(0);

        let baseline_errors: f64 = build_baseline_errors_query(&state.clickhouse, &service)
            .fetch_one()
            .await
            .unwrap_or(0.0);

        if baseline_errors > 0.0 && (current_errors as f64) > baseline_errors * 2.0 {
            let severity = if (current_errors as f64) > baseline_errors * 5.0 {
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
                current_value: current_errors as f64,
                expected_value: baseline_errors,
            });
        }

        let current_volume: u64 = build_current_volume_query(&state.clickhouse, &service)
            .fetch_one()
            .await
            .unwrap_or(0);

        let baseline_volume: f64 = build_baseline_volume_query(&state.clickhouse, &service)
            .fetch_one()
            .await
            .unwrap_or(0.0);

        if baseline_volume > 10.0 && (current_volume as f64) < baseline_volume * 0.1 {
            anomalies.push(AnomalyItem {
                service: service.clone(),
                rule: "Volume Drop".to_string(),
                severity: "warning".to_string(),
                message: format!(
                    "Log volume dropped: {} logs in last 5 min (baseline: {:.1})",
                    current_volume, baseline_volume
                ),
                current_value: current_volume as f64,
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

fn build_anomalies_services_query(
    client: &clickhouse::Client,
    service: Option<&str>,
) -> clickhouse::query::Query {
    match service {
        Some(s) => client
            .query("SELECT DISTINCT service FROM logs WHERE service = ? LIMIT 20")
            .bind(s),
        None => client.query("SELECT DISTINCT service FROM logs LIMIT 20"),
    }
}

fn build_current_errors_query(
    client: &clickhouse::Client,
    service: &str,
) -> clickhouse::query::Query {
    client
        .query(
            "SELECT count(*) FROM logs WHERE service = ? AND level = 'Error' AND timestamp > now() - INTERVAL 5 MINUTE",
        )
        .bind(service)
}

fn build_baseline_errors_query(
    client: &clickhouse::Client,
    service: &str,
) -> clickhouse::query::Query {
    client
        .query(
            "SELECT avg(error_count) FROM (
                SELECT count(*) as error_count
                FROM logs
                WHERE service = ? AND level = 'Error'
                AND timestamp > now() - INTERVAL 1 HOUR
                GROUP BY toStartOfFiveMinutes(timestamp)
            )",
        )
        .bind(service)
}

fn build_current_volume_query(
    client: &clickhouse::Client,
    service: &str,
) -> clickhouse::query::Query {
    client
        .query(
            "SELECT count(*) FROM logs WHERE service = ? AND timestamp > now() - INTERVAL 5 MINUTE",
        )
        .bind(service)
}

fn build_baseline_volume_query(
    client: &clickhouse::Client,
    service: &str,
) -> clickhouse::query::Query {
    client
        .query(
            "SELECT avg(log_count) FROM (
                SELECT count(*) as log_count
                FROM logs
                WHERE service = ?
                AND timestamp > now() - INTERVAL 1 HOUR
                GROUP BY toStartOfFiveMinutes(timestamp)
            )",
        )
        .bind(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts ClickHouse single-quoted string literals while respecting backslash escapes.
    /// Returns `None` if a string literal is left unclosed.
    fn count_single_quoted_literals(sql: &str) -> Option<usize> {
        let mut chars = sql.chars();
        let mut in_string = false;
        let mut count = 0;

        while let Some(c) = chars.next() {
            if in_string {
                if c == '\\' {
                    chars.next()?;
                } else if c == '\'' {
                    in_string = false;
                }
            } else if c == '\'' {
                in_string = true;
                count += 1;
            }
        }

        if in_string { None } else { Some(count) }
    }

    #[test]
    fn anomalies_services_query_without_filter_is_static() {
        let client = clickhouse::Client::default();
        let sql = build_anomalies_services_query(&client, None)
            .sql_display()
            .to_string();

        assert_eq!(sql, "SELECT DISTINCT service FROM logs LIMIT 20");
    }

    #[test]
    fn anomalies_services_query_escapes_quote_and_backslash_injections() {
        let client = clickhouse::Client::default();

        let quote_payload = "x' OR 1=1 --";
        let sql = build_anomalies_services_query(&client, Some(quote_payload))
            .sql_display()
            .to_string();
        assert_eq!(
            sql,
            r"SELECT DISTINCT service FROM logs WHERE service = 'x\' OR 1=1 --' LIMIT 20"
        );
        assert_eq!(count_single_quoted_literals(&sql), Some(1));

        let backslash_payload = r"x\' OR 1=1 --";
        let sql = build_anomalies_services_query(&client, Some(backslash_payload))
            .sql_display()
            .to_string();
        assert_eq!(
            sql,
            r"SELECT DISTINCT service FROM logs WHERE service = 'x\\\' OR 1=1 --' LIMIT 20"
        );
        assert_eq!(count_single_quoted_literals(&sql), Some(1));
    }

    #[test]
    fn per_service_anomaly_queries_escape_second_order_injection_payloads() {
        let client = clickhouse::Client::default();
        let payloads = [
            "x' OR 1=1 --",
            r"x\' OR 1=1 --",
            r"x\\' OR 1=1 --",
            "svc?foo'bar",
        ];

        for payload in payloads {
            let current_errors = build_current_errors_query(&client, payload)
                .sql_display()
                .to_string();
            // 2 literals: bound service + static 'Error'
            assert_eq!(count_single_quoted_literals(&current_errors), Some(2));
            assert!(
                current_errors
                    .ends_with(" AND level = 'Error' AND timestamp > now() - INTERVAL 5 MINUTE")
            );

            let baseline_errors = build_baseline_errors_query(&client, payload)
                .sql_display()
                .to_string();
            assert_eq!(count_single_quoted_literals(&baseline_errors), Some(2));
            assert!(baseline_errors.contains(" AND level = 'Error'"));

            let current_volume = build_current_volume_query(&client, payload)
                .sql_display()
                .to_string();
            // 1 literal: bound service
            assert_eq!(count_single_quoted_literals(&current_volume), Some(1));
            assert!(current_volume.ends_with(" AND timestamp > now() - INTERVAL 5 MINUTE"));

            let baseline_volume = build_baseline_volume_query(&client, payload)
                .sql_display()
                .to_string();
            assert_eq!(count_single_quoted_literals(&baseline_volume), Some(1));
            assert!(baseline_volume.contains("GROUP BY toStartOfFiveMinutes(timestamp)"));
        }
    }
}
