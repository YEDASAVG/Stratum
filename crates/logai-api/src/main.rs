mod handlers;
mod middleware;
mod models;
mod state;

use axum::{
    Router, middleware as axum_mw,
    routing::{get, post},
};
use clickhouse::Client as ClickHouseClient;
use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
use logai_core::parser::{ApacheParser, NginxParser, ParserRegistry, ProxmoxParser, SyslogParser};
use logai_rag::{
    JevClient, LlmProvider, OllamaClient, OllamaStatus, RagConfig, RagEngine, Reranker,
};
use qdrant_client::Qdrant;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tower_http::cors::{Any, CorsLayer};
use tracing::{info, warn};

use handlers::*;
use middleware::require_api_key;
use state::AppState;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load .env file
    dotenvy::dotenv().ok();

    //logging setup
    tracing_subscriber::fmt::init();

    // Read the LLM settings first so the Ollama check below runs while the
    // rest of startup (NATS, embedding model) is still going.
    let rag_config = RagConfig::from_env();
    if LlmProvider::defaulted_despite_groq_key(
        std::env::var("LLM_PROVIDER").ok().as_deref(),
        std::env::var("GROQ_API_KEY").ok().as_deref(),
    ) {
        warn!(
            "LLM_PROVIDER is not set, so Stratum uses Ollama, the default since this release. \
             A GROQ_API_KEY is configured: to keep using Groq, set LLM_PROVIDER=groq in .env \
             and restart."
        );
    }
    if rag_config.provider == LlmProvider::Ollama {
        let client = OllamaClient::new(&rag_config.ollama_url, &rag_config.ollama_model);
        tokio::spawn(check_ollama_at_startup(client));
    }

    // Read infrastructure URLs from environment
    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "localhost:4222".to_string());
    let qdrant_url =
        std::env::var("QDRANT_URL").unwrap_or_else(|_| "http://localhost:6334".to_string());
    let clickhouse_url =
        std::env::var("CLICKHOUSE_URL").unwrap_or_else(|_| "http://localhost:8123".to_string());

    // connect to NATS
    info!("Connecting to NATS at {}...", nats_url);
    let nats = async_nats::connect(&nats_url).await?;
    info!("Connected to NATS!");

    // Connect to Qdrant
    info!("Connecting to Qdrant at {}...", qdrant_url);
    let qdrant = Qdrant::from_url(&qdrant_url).build()?;
    info!("Connected to Qdrant!");

    // Connect to ClickHouse
    info!("Connecting to ClickHouse at {}...", clickhouse_url);
    let clickhouse = ClickHouseClient::default()
        .with_url(&clickhouse_url)
        .with_database("logai");
    info!("Connected to ClickHouse!");

    // Load embedding model
    info!("Loading embedding model...");
    let model = TextEmbedding::try_new(InitOptions::new(EmbeddingModel::AllMiniLML6V2))?;
    info!("Model loaded!");

    // Setup parser registry
    info!("Setting up parser registry...");
    let mut parser_registry = ParserRegistry::new();
    parser_registry.register(Box::new(ApacheParser::new()));
    parser_registry.register(Box::new(NginxParser::new()));
    parser_registry.register(Box::new(SyslogParser::new()));
    parser_registry.register(Box::new(ProxmoxParser::new()));
    info!("Parsers registered: apache, nginx, syslog, proxmox");

    // Setup RAG engine (LLM_PROVIDER picks ollama, the default, or groq)
    info!(
        provider = rag_config.provider.as_str(),
        model = %rag_config.active_model(),
        "Setting up RAG engine..."
    );
    let rag_engine = RagEngine::new(rag_config);
    let reranker = Reranker::new();
    info!("RAG engine ready!");

    let jev = match JevClient::from_env() {
        Ok(client) => {
            info!(model = %client.model(), "Jev classification enabled");
            Some(client)
        }
        Err(_) => {
            info!("TYPESAFE_API_KEY not set, using rules-based classification");
            None
        }
    };

    let state = Arc::new(AppState {
        nats,
        qdrant,
        clickhouse,
        model: Mutex::new(model),
        parser_registry,
        rag_engine,
        reranker,
        jev,
        sessions: RwLock::new(HashMap::new()),
        service_cache: RwLock::new(Default::default()),
    });

    //routes - protected routes with API key
    let protected_routes = Router::new()
        .route("/api/logs", post(ingest_log))
        .route("/api/logs/raw", post(ingest_raw_log))
        .route("/api/logs/recent", get(get_recent_logs))
        .route("/api/search", get(search_logs))
        .route("/api/ask", get(ask_logs))
        .route("/api/chat", post(chat_logs))
        .route("/api/session", get(get_session))
        .route("/api/stats", get(get_stats))
        .route("/api/alerts", get(get_alerts))
        .route("/api/anomalies", get(get_anomalies))
        .route("/api/services", get(get_services))
        .layer(axum_mw::from_fn(require_api_key));

    // Health endpoint without auth
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected_routes)
        .layer(cors)
        .with_state(state);

    // Log if API key is enabled
    if std::env::var("LOGAI_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .is_some()
    {
        info!("API key authentication ENABLED");
    } else {
        info!("API key authentication DISABLED (set LOGAI_API_KEY to enable)");
    }

    // Server start
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let addr = format!("0.0.0.0:{}", port);
    info!("Starting server on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await?;

    Ok(())
}

/// A quick look at Ollama so a missing server or model shows up in the logs
/// right away, not on the first chat. Runs in the background and never fails
/// startup. If Ollama is not reachable yet (the bundled container can start
/// a few seconds after the API) it tries again for about 30 seconds, then
/// logs the hint once.
async fn check_ollama_at_startup(client: OllamaClient) {
    const ATTEMPTS: u32 = 6;
    let mut status = client.check_model(Duration::from_secs(3)).await;
    for _ in 1..ATTEMPTS {
        if !matches!(status, OllamaStatus::Unreachable { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        status = client.check_model(Duration::from_secs(3)).await;
    }
    match status {
        OllamaStatus::Ready => {
            info!(url = %client.display_url(), "Ollama is reachable and the model is installed");
        }
        status => {
            if let Some(msg) = status.message() {
                warn!(
                    "{msg} The API keeps running; chat will answer with HTTP 503 until this is fixed."
                );
            }
        }
    }
}
