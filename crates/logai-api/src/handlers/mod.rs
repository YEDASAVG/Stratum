mod alerts;
mod chat;
mod ingest;
mod search;
mod stats;

pub use alerts::*;
pub use chat::*;
pub use ingest::*;
pub use search::*;
pub use stats::*;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use logai_embed::EmbedError;
use logai_store::{LogRow, StoreError, VectorPayload, level_str};

/// HTTP status for a storage error: 503 when the backend is busy or down
/// (try again later), 500 otherwise.
pub(crate) fn store_status(e: &StoreError) -> StatusCode {
    if e.is_retryable() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

pub(crate) fn store_error(e: StoreError) -> (StatusCode, String) {
    tracing::warn!(error = %e, "Storage call failed");
    (store_status(&e), e.to_string())
}

/// The model still loading or failing to load is 503 with its message.
pub(crate) fn embed_status(e: &EmbedError) -> StatusCode {
    match e {
        EmbedError::NotReady | EmbedError::LoadFailed(_) => StatusCode::SERVICE_UNAVAILABLE,
        EmbedError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn embed_error(e: EmbedError) -> (StatusCode, String) {
    (embed_status(&e), e.to_string())
}

/// A log as the JSON line the RAG engine and chat sources use. Same keys
/// and formats as v0.2.0 (RFC 3339 timestamp, `Error`-style level).
pub(crate) fn log_json(
    timestamp: DateTime<Utc>,
    level: &str,
    service: &str,
    message: &str,
) -> String {
    serde_json::json!({
        "timestamp": timestamp.to_rfc3339(),
        "level": level,
        "service": service,
        "message": message,
    })
    .to_string()
}

pub(crate) fn payload_json(p: &VectorPayload) -> String {
    log_json(p.timestamp, level_str(p.level), &p.service, &p.message)
}

pub(crate) fn row_json(r: &LogRow) -> String {
    log_json(r.timestamp, level_str(r.level), &r.service, &r.message)
}
