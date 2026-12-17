use logai_api::{AppState, DeploymentMode, NatsSink, full_router};
use logai_embed::Embedder;
use logai_rag::{JevClient, LlmProvider, OllamaClient, OllamaStatus, RagConfig, RagEngine};
use logai_store_full::{
    ClickHouseLogStore, DEFAULT_COLLECTION, DEFAULT_DATABASE, QdrantVectorStore, redact_urls,
};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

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
    info!("Connecting to NATS at {}...", redact_urls(&nats_url));
    // The worker gate: ingest answers 503 until a worker heartbeat arrives
    // (NATS drops logs published while no worker is subscribed).
    let sink = NatsSink::connect(&nats_url)
        .await?
        .watch_worker_heartbeat()
        .await?;
    info!("Connected to NATS! Accepting logs once the ingest worker sends its heartbeat");

    // The stores connect on first use. The worker creates the table and the
    // collection (ensure_ready); the API never did.
    let vectors = QdrantVectorStore::new(&qdrant_url, DEFAULT_COLLECTION)?;
    info!(url = %redact_urls(&qdrant_url), collection = DEFAULT_COLLECTION, "Qdrant vector store configured");
    let logs = ClickHouseLogStore::new(&clickhouse_url, DEFAULT_DATABASE);
    info!(url = %redact_urls(&clickhouse_url), database = DEFAULT_DATABASE, "ClickHouse log store configured");

    // Load embedding model (blocks startup in Full, as before)
    info!("Loading embedding model...");
    let embedder = Embedder::load(None).await?;
    info!("Model loaded!");

    // Setup RAG engine (LLM_PROVIDER picks ollama, the default, or groq)
    info!(
        provider = rag_config.provider.as_str(),
        model = %rag_config.active_model(),
        "Setting up RAG engine..."
    );
    let rag_engine = RagEngine::new(rag_config);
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

    let state = Arc::new(AppState::new(
        DeploymentMode::Full,
        Arc::new(logs),
        Arc::new(vectors),
        Arc::new(sink),
        embedder,
        rag_engine,
        jev,
    ));
    info!("Parsers registered: apache, nginx, syslog, proxmox");

    let app = full_router(state);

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

    let listener = tokio::net::TcpListener::bind(&addr).await?;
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
