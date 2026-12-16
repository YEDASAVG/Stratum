use logai_core::LogSink;
use logai_core::parser::ParserRegistry;
use logai_embed::Embedder;
use logai_rag::{JevClient, RagEngine, Reranker};
use logai_store::{LogStore, VectorStore};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::models::ChatMessage;

#[derive(Clone, Debug)]
pub struct ChatSession {
    pub history: Vec<ChatMessage>,
    pub last_logs: Vec<String>,
    pub last_query: String,
    pub created_at: std::time::Instant,
}

#[derive(Debug, PartialEq)]
pub enum QueryIntent {
    NewSearch,
    FollowUp,
}

/// Which runtime serves the API. Reported by `/api/stats` as `mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentMode {
    /// `logai-api` + `logai-worker` + `anomaly-runner` on ClickHouse, Qdrant and NATS.
    Full,
    /// `stratum serve`: one process on SQLite.
    Lite,
}

impl DeploymentMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeploymentMode::Full => "full",
            DeploymentMode::Lite => "lite",
        }
    }
}

pub struct AppState {
    pub mode: DeploymentMode,
    /// Where accepted logs go: NATS in Full, the in-process queue in Lite.
    pub sink: Arc<dyn LogSink>,
    pub logs: Arc<dyn LogStore>,
    pub vectors: Arc<dyn VectorStore>,
    pub embedder: Arc<Embedder>,
    pub parser_registry: ParserRegistry,
    pub rag_engine: RagEngine,
    pub reranker: Reranker,
    /// `None` when `TYPESAFE_API_KEY` is unset; callers fall back to rules.
    pub jev: Option<JevClient>,
    pub sessions: RwLock<HashMap<String, ChatSession>>,
    /// Option set for Jev's service question, so it matches services that
    /// actually exist rather than a hardcoded regex.
    pub service_cache: RwLock<ServiceCache>,
}

#[derive(Debug, Default)]
pub struct ServiceCache {
    pub services: Vec<String>,
    pub refreshed_at: Option<Instant>,
}

impl AppState {
    const SERVICE_CACHE_TTL: Duration = Duration::from_secs(300);

    /// State with the default parsers, a fresh reranker and no sessions.
    pub fn new(
        mode: DeploymentMode,
        logs: Arc<dyn LogStore>,
        vectors: Arc<dyn VectorStore>,
        sink: Arc<dyn LogSink>,
        embedder: Arc<Embedder>,
        rag_engine: RagEngine,
        jev: Option<JevClient>,
    ) -> Self {
        Self {
            mode,
            sink,
            logs,
            vectors,
            embedder,
            parser_registry: crate::default_parser_registry(),
            rag_engine,
            reranker: Reranker::new(),
            jev,
            sessions: RwLock::new(HashMap::new()),
            service_cache: RwLock::new(ServiceCache::default()),
        }
    }

    /// Cached for five minutes. Empty on failure, which leaves service
    /// extraction to the regex.
    pub async fn known_services(&self) -> Vec<String> {
        if let Ok(cache) = self.service_cache.read()
            && let Some(at) = cache.refreshed_at
            && at.elapsed() < Self::SERVICE_CACHE_TTL
        {
            return cache.services.clone();
        }

        let services = match self.logs.services().await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to refresh service list");
                Vec::new()
            }
        };

        if let Ok(mut cache) = self.service_cache.write() {
            cache.services = services.clone();
            cache.refreshed_at = Some(Instant::now());
        }
        services
    }
}
