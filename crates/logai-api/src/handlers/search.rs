use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use logai_core::LogLevel;
use logai_store::{VectorFilter, level_str};
use std::sync::Arc;
use std::time::Instant;
use tracing::info;

use crate::handlers::{embed_error, payload_json, store_error};
use crate::models::{
    AskQuery, AskResponse, CausalChainResponse, QueryAnalysisResponse, SearchQuery, SearchResult,
};
use crate::state::AppState;

const MAX_SEARCH_LIMIT: u64 = logai_store::MAX_SEARCH_LIMIT as u64;

fn clamp_search_limit(limit: u64) -> u64 {
    limit.min(MAX_SEARCH_LIMIT)
}

/// A Unix-seconds query parameter as a time bound.
fn unix_param(
    name: &str,
    secs: Option<i64>,
) -> Result<Option<DateTime<Utc>>, (StatusCode, String)> {
    secs.map(|s| {
        DateTime::from_timestamp(s, 0)
            .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("{name} is out of range")))
    })
    .transpose()
}

/// Parses an optional level filter. `Ok(None)` means no filter; `Err(())`
/// means a level that exists nowhere, so the answer is empty.
pub(crate) fn level_param(level: Option<&str>) -> Result<Option<LogLevel>, ()> {
    match level.map(str::trim).filter(|l| !l.is_empty()) {
        None => Ok(None),
        Some(l) => LogLevel::from_str(l).map(Some).ok_or(()),
    }
}

pub async fn search_logs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchQuery>,
) -> Result<Json<Vec<SearchResult>>, (StatusCode, String)> {
    let limit = clamp_search_limit(params.limit);
    info!(query = %params.q, limit, "Search request");

    let Ok(level) = level_param(params.level.as_deref()) else {
        return Ok(Json(Vec::new()));
    };
    let filter = VectorFilter {
        service: params.service.clone(),
        level,
        since: unix_param("from", params.from)?,
        until: unix_param("to", params.to)?,
    };

    let query_vector = state
        .embedder
        .embed_query(&params.q)
        .await
        .map_err(embed_error)?;

    let hits = state
        .vectors
        .search(&query_vector, &filter, limit as usize)
        .await
        .map_err(store_error)?;

    let search_results: Vec<SearchResult> = hits
        .into_iter()
        .map(|hit| SearchResult {
            score: hit.score,
            log_id: hit.payload.log_id.to_string(),
            service: hit.payload.service,
            level: level_str(hit.payload.level).to_string(),
            message: hit.payload.message,
            timestamp: hit.payload.timestamp.to_rfc3339(),
        })
        .collect();

    info!(results = search_results.len(), "Search Complete");
    Ok(Json(search_results))
}

pub async fn ask_logs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AskQuery>,
) -> Result<Json<AskResponse>, (StatusCode, String)> {
    let start = Instant::now();
    info!(query = %params.q, "ASK request");

    let known_services = state.known_services().await;
    let analyzed = state
        .rag_engine
        .analyze_query_with_jev(&params.q, state.jev.as_ref(), &known_services)
        .await;

    let query_vector = state
        .embedder
        .embed_query(&analyzed.search_query)
        .await
        .map_err(embed_error)?;

    // Note: service/level filters left out on purpose - semantic search handles relevance
    let filter = VectorFilter {
        since: analyzed.from,
        ..Default::default()
    };
    let hits = state
        .vectors
        .search(&query_vector, &filter, 30)
        .await
        .map_err(store_error)?;

    // Build JSON log strings with full metadata for causal analysis
    let logs_with_scores: Vec<(String, f32)> = hits
        .iter()
        .map(|hit| (payload_json(&hit.payload), hit.score))
        .collect();

    info!(
        logs_found = logs_with_scores.len(),
        "Logs retrieved from the vector store"
    );

    if logs_with_scores.is_empty() {
        return Err((StatusCode::NOT_FOUND, "No relevant logs found".to_string()));
    }

    let reranked = state.reranker.rerank(&params.q, logs_with_scores, 10);
    let logs: Vec<String> = reranked.into_iter().map(|r| r.message).collect();

    info!(reranked_count = logs.len(), "Logs reranked");

    let rag_response = state.rag_engine.query(&params.q, logs).await.map_err(|e| {
        match e.unavailable_message() {
            Some(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg.to_string()),
            None => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    })?;

    let elapsed = start.elapsed().as_millis();
    info!(sources = rag_response.sources_count, provider = %rag_response.provider, time_ms = elapsed, "ASK complete");

    Ok(Json(AskResponse {
        answer: rag_response.answer,
        sources_count: rag_response.sources_count,
        response_time_ms: elapsed,
        provider: rag_response.provider,
        query_analysis: QueryAnalysisResponse {
            search_query: rag_response.query_analysis.search_query,
            time_filter: rag_response.query_analysis.time_filter,
            service_filter: rag_response.query_analysis.service_filter,
        },
        causal_chain: rag_response.causal_chain.map(CausalChainResponse::from),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_limit_is_clamped() {
        assert_eq!(clamp_search_limit(5), 5);
        assert_eq!(clamp_search_limit(500), 500);
        assert_eq!(clamp_search_limit(u64::MAX), 500);
    }

    #[test]
    fn level_param_is_case_insensitive_and_strict() {
        assert_eq!(level_param(None), Ok(None));
        assert_eq!(level_param(Some("")), Ok(None));
        assert_eq!(level_param(Some("Error")), Ok(Some(LogLevel::Error)));
        assert_eq!(level_param(Some("warning")), Ok(Some(LogLevel::Warn)));
        assert_eq!(level_param(Some("nope")), Err(()));
    }
}
