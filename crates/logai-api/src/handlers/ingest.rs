use axum::{
    Json,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use logai_core::{LogEntry, RawLogEntry, SinkError};
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::models::{
    ApiError, BatchIngestResponse, IngestResponse, RawIngestResponse, RawLogRequest,
};
use crate::state::AppState;

/// Most entries `POST /api/logs/batch` takes in one request, and the chunk
/// size raw ingest hands to the sink.
pub const MAX_BATCH_ENTRIES: usize = 1000;

/// Seconds a client should wait before retrying a 503 from ingest.
pub const INGEST_RETRY_AFTER_SECS: u32 = 5;

/// Why an ingest request was refused. Renders as a JSON `ApiError`.
#[derive(Debug)]
pub enum IngestError {
    /// The sink could not take the entries.
    Sink(SinkError),
    /// The request itself is invalid (for example an empty batch).
    BadRequest(String),
    /// More entries than one request may carry.
    TooMany(String),
}

impl From<SinkError> for IngestError {
    fn from(e: SinkError) -> Self {
        IngestError::Sink(e)
    }
}

impl IntoResponse for IngestError {
    fn into_response(self) -> Response {
        match self {
            IngestError::Sink(e) => sink_error_response(e),
            IngestError::BadRequest(msg) => {
                ApiError::new(StatusCode::BAD_REQUEST, msg).into_response()
            }
            IngestError::TooMany(msg) => {
                ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, msg).into_response()
            }
        }
    }
}

/// JSON error response for a sink failure. Busy or unavailable is 503 with
/// `Retry-After`, a batch the queue can never hold is 413, a rejected batch
/// is 400.
pub fn sink_error_response(e: SinkError) -> Response {
    let (status, message) = match &e {
        SinkError::Full => (
            StatusCode::SERVICE_UNAVAILABLE,
            "ingest queue is full, retry later".to_string(),
        ),
        SinkError::Closed => (
            StatusCode::SERVICE_UNAVAILABLE,
            "ingest is shutting down, retry later".to_string(),
        ),
        SinkError::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        SinkError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, e.to_string()),
        SinkError::Rejected(_) => (StatusCode::BAD_REQUEST, e.to_string()),
    };
    if status == StatusCode::SERVICE_UNAVAILABLE {
        warn!(error = %e, "Ingest refused");
    }
    let mut response = ApiError::new(status, message).into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from(INGEST_RETRY_AFTER_SECS),
        );
    }
    response
}

pub async fn ingest_log(
    State(state): State<Arc<AppState>>,
    Json(raw): Json<RawLogEntry>,
) -> Result<Json<IngestResponse>, IngestError> {
    let entry = LogEntry::from_raw(raw);
    let id = entry.id;

    debug!(
        id = %entry.id,
        level = ?entry.level,
        service = %entry.service,
        "Log accepted"
    );
    state.sink.send(vec![entry]).await?;

    Ok(Json(IngestResponse {
        id: id.to_string(),
        status: "accepted".to_string(),
    }))
}

pub async fn ingest_raw_log(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RawLogRequest>,
) -> Result<Json<RawIngestResponse>, IngestError> {
    let total = req.lines.len();
    let mut entries = Vec::with_capacity(total);
    let mut failed = 0;

    for line in &req.lines {
        match state.parser_registry.parse(&req.format, line) {
            Ok(mut raw) => {
                raw.service = Some(req.service.clone());
                entries.push(LogEntry::from_raw(raw));
            }
            Err(_) => {
                failed += 1;
            }
        }
    }
    let parsed = entries.len();

    // In chunks, so a very large request never needs one huge sink batch.
    let mut rest = entries;
    while !rest.is_empty() {
        let tail = rest.split_off(rest.len().min(MAX_BATCH_ENTRIES));
        state.sink.send(rest).await?;
        rest = tail;
    }

    info!(total, parsed, failed, format = %req.format, "Raw logs ingested");

    Ok(Json(RawIngestResponse {
        total,
        parsed,
        failed,
    }))
}

/// `POST /api/logs/batch`: a JSON array of 1 to 1000 log entries, queued
/// all or nothing. Used by `stratum collect` and other shippers.
pub async fn ingest_batch(
    State(state): State<Arc<AppState>>,
    Json(raws): Json<Vec<RawLogEntry>>,
) -> Result<Json<BatchIngestResponse>, IngestError> {
    if raws.is_empty() {
        return Err(IngestError::BadRequest("batch is empty".into()));
    }
    if raws.len() > MAX_BATCH_ENTRIES {
        return Err(IngestError::TooMany(format!(
            "batch has {} entries, at most {MAX_BATCH_ENTRIES} are accepted",
            raws.len()
        )));
    }
    let entries: Vec<LogEntry> = raws.into_iter().map(LogEntry::from_raw).collect();
    let accepted = entries.len();
    state.sink.send(entries).await?;
    debug!(accepted, "Log batch accepted");
    Ok(Json(BatchIngestResponse { accepted }))
}
