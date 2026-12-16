//! Stratum HTTP API as a library: the router, its state and handlers on the
//! storage traits. Full (`logai-api` binary) and Lite (`stratum serve`)
//! serve the same routes with different stores and sinks.

pub mod handlers;
pub mod middleware;
pub mod models;
#[cfg(feature = "full")]
pub mod nats_sink;
pub mod state;

use axum::{
    Router, middleware as axum_mw,
    routing::{get, post},
};
use logai_core::parser::{ApacheParser, NginxParser, ParserRegistry, ProxmoxParser, SyslogParser};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};

use handlers::*;
pub use middleware::require_api_key;
#[cfg(feature = "full")]
pub use nats_sink::NatsSink;
pub use state::{AppState, DeploymentMode};

/// Parsers for `POST /api/logs/raw`: apache, nginx, syslog, proxmox.
pub fn default_parser_registry() -> ParserRegistry {
    let mut registry = ParserRegistry::new();
    registry.register(Box::new(ApacheParser::new()));
    registry.register(Box::new(NginxParser::new()));
    registry.register(Box::new(SyslogParser::new()));
    registry.register(Box::new(ProxmoxParser::new()));
    registry
}

/// Every `/api` route, without auth. The caller adds its own auth layer:
/// `full_router` uses `require_api_key`; Lite adds Basic auth and host checks.
pub fn protected_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/logs", post(ingest_log))
        .route("/api/logs/raw", post(ingest_raw_log))
        .route("/api/logs/batch", post(ingest_batch))
        .route("/api/logs/recent", get(get_recent_logs))
        .route("/api/search", get(search_logs))
        .route("/api/ask", get(ask_logs))
        .route("/api/chat", post(chat_logs))
        .route("/api/session", get(get_session))
        .route("/api/stats", get(get_stats))
        .route("/api/alerts", get(get_alerts))
        .route("/api/anomalies", get(get_anomalies))
        .route("/api/services", get(get_services))
}

/// The Full API exactly as v0.2.0 served it: `/health` without auth, the
/// `/api` routes behind `X-API-Key` (when `LOGAI_API_KEY` is set), CORS open.
pub fn full_router(state: Arc<AppState>) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected_routes().layer(axum_mw::from_fn(require_api_key)))
        .layer(cors)
        .with_state(state)
}
