// RAG Engine - Routes queries to appropriate handler based on intent

use crate::causal::{CausalChain, CausalChainAnalyzer};
use crate::groq_client::GroqClient;
use crate::jev_client::JevClient;
use crate::llm_client::{LlmClient, LlmError, LlmProvider, UnavailableClient};
use crate::ollama_client::{
    keep_alive_from_env, num_ctx_from_env, redact_url, timeout_from_env, OllamaClient,
    DEFAULT_OLLAMA_KEEP_ALIVE, DEFAULT_OLLAMA_MODEL, DEFAULT_OLLAMA_NUM_CTX,
    DEFAULT_OLLAMA_TIMEOUT_SECS, DEFAULT_OLLAMA_URL,
};
use crate::query_analyzer::{AnalyzedQuery, QueryAnalyzer, QueryIntent};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum RagError {
    #[error("LLM error: {0}")]
    Llm(#[from] LlmError),

    #[error("Search failed: {0}")]
    SearchFailed(String),

    #[error("No relevant logs found")]
    NoLogsFound,

    #[error("Causal analysis failed: {0}")]
    CausalError(String),
}

impl RagError {
    /// The setup hint when the LLM provider is down or misconfigured (Ollama
    /// unreachable, model not pulled, Groq key missing). The API returns this
    /// with HTTP 503 instead of a generic 500.
    pub fn unavailable_message(&self) -> Option<&str> {
        match self {
            RagError::Llm(LlmError::Unavailable(msg)) => Some(msg),
            _ => None,
        }
    }
}

// RAG engine configuration
#[derive(Debug, Clone)]
pub struct RagConfig {
    pub provider: LlmProvider,
    pub groq_model: String,
    pub ollama_model: String,
    pub ollama_url: String,
    pub ollama_num_ctx: u32,
    /// Longest one Ollama answer may take before chat returns 503.
    pub ollama_timeout: Duration,
    /// Sent to Ollama as `keep_alive`, for example "30m".
    pub ollama_keep_alive: String,
    pub max_context_logs: usize,
}

impl Default for RagConfig {
    fn default() -> Self {
        Self {
            provider: LlmProvider::Ollama,
            groq_model: "openai/gpt-oss-20b".to_string(),
            ollama_model: DEFAULT_OLLAMA_MODEL.to_string(),
            ollama_url: DEFAULT_OLLAMA_URL.to_string(),
            ollama_num_ctx: DEFAULT_OLLAMA_NUM_CTX,
            ollama_timeout: Duration::from_secs(DEFAULT_OLLAMA_TIMEOUT_SECS),
            ollama_keep_alive: DEFAULT_OLLAMA_KEEP_ALIVE.to_string(),
            max_context_logs: 10,
        }
    }
}

impl RagConfig {
    /// Create config from environment variables
    ///
    /// Environment variables:
    /// - LLM_PROVIDER: "ollama" or "groq" (default: "ollama"; unknown values
    ///   also mean "ollama")
    /// - GROQ_MODEL: Groq model name (default: "openai/gpt-oss-20b")
    /// - OLLAMA_URL: Ollama base URL (default: "http://localhost:11434")
    /// - OLLAMA_MODEL: Ollama model name (default: "llama3.2:3b")
    /// - OLLAMA_NUM_CTX: Ollama context window in tokens (default: 8192)
    /// - OLLAMA_TIMEOUT_SECS: Longest one Ollama answer may take (default: 300)
    /// - OLLAMA_KEEP_ALIVE: How long Ollama keeps the model loaded (default: "30m")
    /// - LOGAI_MAX_CONTEXT_LOGS: Max logs in context (default: 10)
    pub fn from_env() -> Self {
        let provider = LlmProvider::from_env();

        let groq_model = std::env::var("GROQ_MODEL")
            .or_else(|_| std::env::var("LOGAI_GROQ_MODEL"))
            .unwrap_or_else(|_| "openai/gpt-oss-20b".to_string());

        let non_empty = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let ollama_url = non_empty("OLLAMA_URL").unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string());
        let ollama_model =
            non_empty("OLLAMA_MODEL").unwrap_or_else(|| DEFAULT_OLLAMA_MODEL.to_string());

        let max_context_logs = std::env::var("LOGAI_MAX_CONTEXT_LOGS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10);

        Self {
            provider,
            groq_model,
            ollama_model,
            ollama_url,
            ollama_num_ctx: num_ctx_from_env(),
            ollama_timeout: timeout_from_env(),
            ollama_keep_alive: keep_alive_from_env(),
            max_context_logs,
        }
    }

    /// Get the active model name
    pub fn active_model(&self) -> &str {
        match self.provider {
            LlmProvider::Groq => &self.groq_model,
            LlmProvider::Ollama => &self.ollama_model,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RagResponse {
    pub answer: String,
    pub query_analysis: QueryAnalysis,
    pub sources_count: usize,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub causal_chain: Option<CausalChain>, // Present when intent is Causal
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryAnalysis {
    pub original_query: String,
    pub search_query: String,
    pub time_filter: Option<String>,
    pub service_filter: Option<String>,
    pub level_filter: Option<String>,
    pub intent: String,
}

pub struct RagEngine {
    config: RagConfig,
    client: Arc<dyn LlmClient>,
    analyzer: QueryAnalyzer,
    causal_analyzer: CausalChainAnalyzer,
}

impl RagEngine {
    /// Never panics on missing configuration. A selected provider that cannot
    /// work (for example Groq without a key) is logged here, and chat calls
    /// return the same hint as a 503 so search and the dashboard keep working.
    pub fn new(config: RagConfig) -> Self {
        let client: Arc<dyn LlmClient> = match config.provider {
            LlmProvider::Ollama => {
                tracing::info!(
                    provider = "ollama",
                    model = %config.ollama_model,
                    url = %redact_url(&config.ollama_url),
                    num_ctx = config.ollama_num_ctx,
                    timeout_secs = config.ollama_timeout.as_secs(),
                    keep_alive = %config.ollama_keep_alive,
                    "Using Ollama LLM"
                );
                Arc::new(
                    OllamaClient::with_num_ctx(
                        &config.ollama_url,
                        &config.ollama_model,
                        config.ollama_num_ctx,
                    )
                    .with_timeout(config.ollama_timeout)
                    .with_keep_alive(&config.ollama_keep_alive),
                )
            }
            LlmProvider::Groq => match GroqClient::from_env(&config.groq_model) {
                Ok(c) => {
                    tracing::info!(
                        provider = "groq",
                        model = %config.groq_model,
                        "Using Groq LLM"
                    );
                    Arc::new(c)
                }
                Err(_) => {
                    let msg = "LLM_PROVIDER is groq but GROQ_API_KEY is not set. Add your key \
                               (from https://console.groq.com) to .env and restart, or set \
                               LLM_PROVIDER=ollama to use a local model.";
                    tracing::error!("{msg} Chat will answer with HTTP 503 until this is fixed.");
                    Arc::new(UnavailableClient::new("groq", &config.groq_model, msg))
                }
            },
        };
        let causal_client = Arc::clone(&client);

        let analyzer = QueryAnalyzer::new();
        let causal_analyzer = CausalChainAnalyzer::new(causal_client);

        Self {
            config,
            client,
            analyzer,
            causal_analyzer,
        }
    }

    /// Get the active provider name and model
    pub fn provider_info(&self) -> (&str, &str) {
        (self.client.provider(), self.client.model())
    }

    pub async fn query(
        &self,
        user_query: &str,
        logs: Vec<String>,
    ) -> Result<RagResponse, RagError> {
        self.query_with_intent(user_query, logs, None).await
    }

    /// Query with explicit intent override (for follow-up queries where intent was pre-analyzed)
    pub async fn query_with_intent(
        &self,
        user_query: &str,
        logs: Vec<String>,
        intent_override: Option<QueryIntent>,
    ) -> Result<RagResponse, RagError> {
        let analyzed = self.analyzer.analyze(user_query);

        // Use override intent if provided, otherwise use analyzed intent
        let intent = intent_override.clone().unwrap_or(analyzed.intent.clone());

        tracing::info!(
            override_provided = intent_override.is_some(),
            analyzed_intent = ?analyzed.intent,
            final_intent = ?intent,
            logs_count = logs.len(),
            "RAG engine routing query"
        );

        if logs.is_empty() {
            return Err(RagError::NoLogsFound);
        }

        // Route based on intent
        match intent {
            QueryIntent::Causal => {
                tracing::info!("Routing to CAUSAL handler");
                self.handle_causal_query(user_query, logs, &analyzed).await
            }
            _ => {
                tracing::info!("Routing to SEARCH handler");
                self.handle_search_query(user_query, logs, &analyzed).await
            }
        }
    }

    async fn handle_causal_query(
        &self,
        user_query: &str,
        logs: Vec<String>,
        analyzed: &AnalyzedQuery,
    ) -> Result<RagResponse, RagError> {
        let provider_name = format!("{} • {}", self.client.provider(), self.client.model());

        // Try causal analysis, but fall back to normal search if it fails (e.g., rate limit)
        // Note: Don't pass service filter - logs are already semantically filtered, and
        // for follow-up queries the analyzed.service may come from conversation context
        match self
            .causal_analyzer
            .analyze(user_query, logs.clone(), None)
            .await
        {
            Ok(chain) => Ok(RagResponse {
                answer: chain.summary.clone(),
                query_analysis: self.build_query_analysis(analyzed),
                sources_count: logs.len(),
                provider: provider_name,
                causal_chain: Some(chain),
            }),
            Err(e) => {
                // Log the error but fall back to normal search
                tracing::warn!(error = %e, "Causal analysis failed, falling back to search");
                self.handle_search_query(user_query, logs, analyzed).await
            }
        }
    }

    async fn handle_search_query(
        &self,
        user_query: &str,
        logs: Vec<String>,
        analyzed: &AnalyzedQuery,
    ) -> Result<RagResponse, RagError> {
        let context = self.build_context(&logs);
        let prompt = self.build_prompt(user_query, &context);
        let answer = self.client.generate(&prompt).await?;
        let provider_name = format!("{} • {}", self.client.provider(), self.client.model());

        Ok(RagResponse {
            answer,
            query_analysis: self.build_query_analysis(analyzed),
            sources_count: logs.len(),
            provider: provider_name,
            causal_chain: None,
        })
    }

    fn build_query_analysis(&self, analyzed: &AnalyzedQuery) -> QueryAnalysis {
        QueryAnalysis {
            original_query: analyzed.original.clone(),
            search_query: analyzed.search_query.clone(),
            time_filter: analyzed.from.map(|t| t.to_rfc3339()),
            service_filter: analyzed.service.clone(),
            level_filter: analyzed.level.clone(),
            intent: format!("{:?}", analyzed.intent),
        }
    }

    // get analyzed query (for API to use in search)
    pub fn analyze_query(&self, query: &str) -> AnalyzedQuery {
        self.analyzer.analyze(query)
    }

    /// Uses Jev when configured, otherwise the rules path. Empty
    /// `known_services` leaves service extraction to the regex.
    pub async fn analyze_query_with_jev(
        &self,
        query: &str,
        jev: Option<&JevClient>,
        known_services: &[String],
    ) -> AnalyzedQuery {
        match jev {
            Some(jev) => {
                self.analyzer
                    .analyze_with_jev(query, jev, known_services)
                    .await
            }
            None => self.analyzer.analyze(query),
        }
    }

    fn build_context(&self, logs: &[String]) -> String {
        let max_logs = self.config.max_context_logs.min(logs.len());
        logs[..max_logs].join("\n")
    }

    fn build_prompt(&self, query: &str, context: &str) -> String {
        format!(
            r#"You are LogAI, an expert SRE assistant. Analyze logs and answer questions directly.

LOGS:
```
{}
```

QUESTION: {}

RULES:
- Answer the specific question asked - don't follow a template
- Be concise. Skip sections that don't apply
- For "show me X" requests: summarize what you found, highlight patterns
- For "why" questions: give the root cause directly
- For "how to fix" questions: give actionable commands
- Quote specific log lines as evidence when relevant
- If you see the same error repeated, just mention the count, don't list all
- Vary your response structure based on what the user actually asked"#,
            context, query
        )
    }

    pub async fn classify(&self, prompt: &str) -> Result<String, RagError> {
        Ok(self.client.generate(prompt).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_uses_ollama() {
        let config = RagConfig::default();
        assert_eq!(config.provider, LlmProvider::Ollama);
        assert_eq!(config.active_model(), "llama3.2:3b");
    }

    #[tokio::test]
    async fn test_groq_without_key_does_not_panic_and_reports_503_hint() {
        // No other test in this crate reads GROQ_API_KEY.
        std::env::remove_var("GROQ_API_KEY");
        let engine = RagEngine::new(RagConfig {
            provider: LlmProvider::Groq,
            ..RagConfig::default()
        });
        assert_eq!(engine.provider_info().0, "groq");

        let err = engine
            .query("show me errors", vec![r#"{"message":"boom"}"#.to_string()])
            .await
            .unwrap_err();
        let msg = err.unavailable_message().expect("should be a setup hint");
        assert!(msg.contains("GROQ_API_KEY"), "{msg}");
    }

    #[tokio::test]
    async fn test_unreachable_ollama_reports_503_hint() {
        let engine = RagEngine::new(RagConfig {
            ollama_url: "http://127.0.0.1:1".to_string(),
            ..RagConfig::default()
        });
        let err = engine
            .query("show me errors", vec![r#"{"message":"boom"}"#.to_string()])
            .await
            .unwrap_err();
        let msg = err.unavailable_message().expect("should be a setup hint");
        assert!(msg.contains("Cannot reach Ollama"), "{msg}");
    }

    #[test]
    fn test_other_errors_are_not_unavailable() {
        assert!(RagError::NoLogsFound.unavailable_message().is_none());
        assert!(RagError::Llm(LlmError::ApiError("x".into()))
            .unavailable_message()
            .is_none());
    }
}
