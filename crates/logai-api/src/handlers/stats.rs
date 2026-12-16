use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::Utc;
use logai_store::{LogQuery, LogRow, level_str};
use std::sync::Arc;
use tracing::info;

use crate::handlers::search::level_param;
use crate::handlers::store_error;
use crate::models::{RecentLogRow, RecentLogsQuery, StatsResponse};
use crate::state::AppState;

pub async fn get_stats(
    State(state): State<Arc<AppState>>,
) -> Result<Json<StatsResponse>, (StatusCode, String)> {
    info!("Stats request");

    // As before, a backend that cannot answer shows zeros instead of an error.
    let stats = state.logs.stats(Utc::now()).await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Log stats failed");
        Default::default()
    });
    let embeddings_count = state.vectors.count().await.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Vector count failed");
        0
    });

    let storage_mb = match stats.storage_bytes {
        Some(bytes) => bytes as f64 / (1024.0 * 1024.0),
        // Estimate, unchanged from v0.2.0, when the backend does not report a size.
        None => (stats.total_logs as f64 * 0.5) / 1024.0,
    };

    Ok(Json(StatsResponse {
        total_logs: stats.total_logs,
        logs_24h: stats.logs_24h,
        error_count: stats.error_count,
        services_count: stats.services_count,
        embeddings_count,
        storage_mb,
        llm_provider: {
            let (provider, model) = state.rag_engine.provider_info();
            format!("{provider} • {model}")
        },
        mode: state.mode.as_str().to_string(),
        log_backend: state.logs.backend_name().to_string(),
        vector_backend: state.vectors.backend_name().to_string(),
    }))
}

pub async fn get_services(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<String>>, (StatusCode, String)> {
    info!("Services request");

    let services = state.logs.services().await.map_err(store_error)?;
    Ok(Json(services))
}

pub async fn get_recent_logs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RecentLogsQuery>,
) -> Result<Json<Vec<RecentLogRow>>, (StatusCode, String)> {
    let limit = clamp_recent_logs_limit(params.limit);
    info!(limit, service = ?params.service, level = ?params.level, "Recent logs request");

    // An unknown level matches no row, as the exact SQL compare did before.
    let Ok(level) = level_param(params.level.as_deref()) else {
        return Ok(Json(Vec::new()));
    };
    let query = LogQuery {
        service: params.service.clone(),
        level,
        text: params.q.clone(),
        limit,
        ..Default::default()
    };
    let rows = state.logs.query(&query).await.map_err(store_error)?;

    Ok(Json(rows.into_iter().map(recent_row).collect()))
}

/// Same text as ClickHouse `toString(DateTime64(3))` in UTC, which v0.2.0
/// returned, for example `2026-06-01 12:00:00.250`.
pub(crate) fn recent_timestamp(ts: chrono::DateTime<Utc>) -> String {
    ts.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
}

fn recent_row(r: LogRow) -> RecentLogRow {
    RecentLogRow {
        log_id: r.id.to_string(),
        service: r.service,
        level: level_str(r.level).to_string(),
        message: r.message,
        timestamp: recent_timestamp(r.timestamp),
    }
}

const DEFAULT_RECENT_LOGS_LIMIT: u32 = 100;
const MAX_RECENT_LOGS_LIMIT: u32 = 500;

fn clamp_recent_logs_limit(limit: Option<u32>) -> u32 {
    limit
        .unwrap_or(DEFAULT_RECENT_LOGS_LIMIT)
        .min(MAX_RECENT_LOGS_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn recent_logs_limit_defaults_and_clamps() {
        assert_eq!(clamp_recent_logs_limit(None), 100);
        assert_eq!(clamp_recent_logs_limit(Some(25)), 25);
        assert_eq!(clamp_recent_logs_limit(Some(9999)), 500);
    }

    #[test]
    fn recent_timestamp_matches_clickhouse_text() {
        let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        assert_eq!(recent_timestamp(ts), "2026-06-01 12:00:00.000");
        assert_eq!(
            recent_timestamp(ts + chrono::Duration::milliseconds(250)),
            "2026-06-01 12:00:00.250"
        );
    }
}
