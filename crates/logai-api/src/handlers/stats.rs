use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use std::sync::Arc;
use tracing::info;

use crate::models::{RecentLogRow, RecentLogsQuery, StatsResponse};
use crate::state::{AppState, COLLECTION_NAME};

pub async fn get_stats(
    State(state): State<Arc<AppState>>,
) -> Result<Json<StatsResponse>, (StatusCode, String)> {
    info!("Stats request");

    let total_logs: u64 = state
        .clickhouse
        .query("SELECT count(*) FROM logs")
        .fetch_one()
        .await
        .unwrap_or(0);

    let logs_24h: u64 = state
        .clickhouse
        .query("SELECT count(*) FROM logs WHERE timestamp > now() - INTERVAL 1 DAY")
        .fetch_one()
        .await
        .unwrap_or(0);

    let error_count: u64 = state
        .clickhouse
        .query("SELECT count(*) FROM logs WHERE level = 'Error'")
        .fetch_one()
        .await
        .unwrap_or(0);

    let services_count: u64 = state
        .clickhouse
        .query("SELECT count(DISTINCT service) FROM logs")
        .fetch_one()
        .await
        .unwrap_or(0);

    let embeddings_count = match state.qdrant.collection_info(COLLECTION_NAME).await {
        Ok(info) => info
            .result
            .map(|r| r.points_count.unwrap_or(0))
            .unwrap_or(0),
        Err(_) => 0,
    };

    let storage_mb = (total_logs as f64 * 0.5) / 1024.0;

    Ok(Json(StatsResponse {
        total_logs,
        logs_24h,
        error_count,
        services_count,
        embeddings_count,
        storage_mb,
        llm_provider: {
            let (provider, model) = state.rag_engine.provider_info();
            format!("{provider} • {model}")
        },
    }))
}

pub async fn get_services(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
    info!("Services request");

    let services: Vec<String> = state
        .clickhouse
        .query("SELECT DISTINCT service FROM logs ORDER BY service")
        .fetch_all()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(services))
}

pub async fn get_recent_logs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RecentLogsQuery>,
) -> Result<Json<Vec<RecentLogRow>>, (StatusCode, String)> {
    let limit = clamp_recent_logs_limit(params.limit);
    info!(limit, service = ?params.service, level = ?params.level, "Recent logs request");

    let logs: Vec<RecentLogRow> = build_recent_logs_query(
        &state.clickhouse,
        params.service.as_deref(),
        params.level.as_deref(),
        limit,
    )
    .fetch_all()
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(logs))
}

const DEFAULT_RECENT_LOGS_LIMIT: u32 = 100;
const MAX_RECENT_LOGS_LIMIT: u32 = 500;

fn clamp_recent_logs_limit(limit: Option<u32>) -> u32 {
    limit
        .unwrap_or(DEFAULT_RECENT_LOGS_LIMIT)
        .min(MAX_RECENT_LOGS_LIMIT)
}

fn build_recent_logs_query(
    client: &clickhouse::Client,
    service: Option<&str>,
    level: Option<&str>,
    limit: u32,
) -> clickhouse::query::Query {
    let limit = limit.min(MAX_RECENT_LOGS_LIMIT);
    let mut conditions = vec!["1=1"];
    if service.is_some() {
        conditions.push("service = ?");
    }
    if level.is_some() {
        conditions.push("level = ?");
    }

    let sql = format!(
        "SELECT toString(id) as log_id, service, level, message, toString(timestamp) as timestamp \
         FROM logs \
         WHERE {} \
         ORDER BY timestamp DESC \
         LIMIT ?",
        conditions.join(" AND ")
    );

    let mut query = client.query(&sql);
    if let Some(service) = service {
        query = query.bind(service);
    }
    if let Some(level) = level {
        query = query.bind(level);
    }
    query.bind(limit)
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
    fn recent_logs_query_defaults_and_clamps_limit() {
        let client = clickhouse::Client::default();

        assert_eq!(clamp_recent_logs_limit(None), 100);
        assert_eq!(clamp_recent_logs_limit(Some(25)), 25);
        assert_eq!(clamp_recent_logs_limit(Some(9999)), 500);

        let sql = build_recent_logs_query(&client, None, None, 9999)
            .sql_display()
            .to_string();
        assert_eq!(
            sql,
            "SELECT toString(id) as log_id, service, level, message, toString(timestamp) as timestamp FROM logs WHERE 1=1 ORDER BY timestamp DESC LIMIT 500"
        );
    }

    #[test]
    fn recent_logs_query_blocks_quote_and_backslash_sql_injection() {
        let client = clickhouse::Client::default();

        let sql =
            build_recent_logs_query(&client, Some("x' OR 1=1 --"), Some(r"x\' OR 1=1 --"), 50)
                .sql_display()
                .to_string();

        assert_eq!(
            sql,
            r"SELECT toString(id) as log_id, service, level, message, toString(timestamp) as timestamp FROM logs WHERE 1=1 AND service = 'x\' OR 1=1 --' AND level = 'x\\\' OR 1=1 --' ORDER BY timestamp DESC LIMIT 50"
        );
        assert_eq!(count_single_quoted_literals(&sql), Some(2));
    }

    #[test]
    fn recent_logs_query_handles_question_marks_in_bound_values() {
        let client = clickhouse::Client::default();

        let sql = build_recent_logs_query(&client, Some("svc?injected"), Some("Error"), 10)
            .sql_display()
            .to_string();

        assert_eq!(
            sql,
            "SELECT toString(id) as log_id, service, level, message, toString(timestamp) as timestamp FROM logs WHERE 1=1 AND service = 'svc?injected' AND level = 'Error' ORDER BY timestamp DESC LIMIT 10"
        );
        assert_eq!(count_single_quoted_literals(&sql), Some(2));
    }
}
