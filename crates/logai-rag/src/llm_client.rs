// LLM Client Abstraction - Supports multiple LLM providers

use async_trait::async_trait;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum LlmError {
    #[error("HTTP request failed: {0}")]
    RequestFailed(String),

    #[error("API error: {0}")]
    ApiError(String),

    #[error("Missing configuration: {0}")]
    MissingConfig(String),

    /// The provider cannot answer right now and the user can fix it: Ollama
    /// is down, the model is not pulled, or a cloud key is missing. The
    /// message says what to do, and the API returns it with HTTP 503.
    #[error("{0}")]
    Unavailable(String),
}

/// Common trait for all LLM clients
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Generate text from a prompt
    async fn generate(&self, prompt: &str) -> Result<String, LlmError>;

    /// Get the model name
    fn model(&self) -> &str;

    /// Get the provider name (e.g., "groq", "ollama")
    fn provider(&self) -> &str;
}

/// LLM Provider type. Ollama (runs locally) is the default; Groq is the
/// opt-in cloud provider.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum LlmProvider {
    Groq,
    #[default]
    Ollama,
}

impl LlmProvider {
    /// Parse an `LLM_PROVIDER` string (trimmed, case-insensitive). Only
    /// "groq" selects Groq. Anything else, including unset, empty or unknown
    /// values, falls back to Ollama so a fresh install never needs a cloud key.
    pub fn parse_env_value(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("groq") => LlmProvider::Groq,
            Some("ollama") => LlmProvider::Ollama,
            Some(other) if !other.is_empty() => {
                tracing::warn!(
                    value = other,
                    "Unknown LLM_PROVIDER, using ollama. Expected 'ollama' or 'groq'."
                );
                LlmProvider::Ollama
            }
            _ => LlmProvider::Ollama,
        }
    }

    pub fn from_env() -> Self {
        let value = std::env::var("LLM_PROVIDER").ok();
        Self::parse_env_value(value.as_deref())
    }

    /// True when `LLM_PROVIDER` was left unset (so Ollama is used by default)
    /// while a real-looking Groq key is configured. That is an install from
    /// before Ollama became the default, which silently switched provider.
    pub fn defaulted_despite_groq_key(provider_env: Option<&str>, groq_key: Option<&str>) -> bool {
        let provider_unset = provider_env.is_none_or(|v| v.trim().is_empty());
        let key_looks_real = groq_key
            .map(str::trim)
            .is_some_and(|k| k.starts_with("gsk_") && k != "gsk_your_api_key_here");
        provider_unset && key_looks_real
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            LlmProvider::Groq => "groq",
            LlmProvider::Ollama => "ollama",
        }
    }
}

/// Stand-in client for a provider that is selected but cannot work, such as
/// Groq without an API key. The API still starts (search and the dashboard
/// keep working) and every chat call returns the setup hint instead of the
/// process panicking at startup.
pub struct UnavailableClient {
    provider: &'static str,
    model: String,
    message: String,
}

impl UnavailableClient {
    pub fn new(
        provider: &'static str,
        model: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            model: model.into(),
            message: message.into(),
        }
    }
}

#[async_trait]
impl LlmClient for UnavailableClient {
    async fn generate(&self, _prompt: &str) -> Result<String, LlmError> {
        Err(LlmError::Unavailable(self.message.clone()))
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> &str {
        self.provider
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_env_value_handles_case_and_whitespace() {
        assert_eq!(
            LlmProvider::parse_env_value(Some("ollama")),
            LlmProvider::Ollama
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("Ollama")),
            LlmProvider::Ollama
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("OLLAMA")),
            LlmProvider::Ollama
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("  oLlAmA \t\n")),
            LlmProvider::Ollama
        );

        assert_eq!(
            LlmProvider::parse_env_value(Some("groq")),
            LlmProvider::Groq
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("GROQ")),
            LlmProvider::Groq
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("  Groq  ")),
            LlmProvider::Groq
        );
    }

    #[test]
    fn test_parse_env_value_defaults_to_ollama() {
        assert_eq!(LlmProvider::parse_env_value(Some("")), LlmProvider::Ollama);
        assert_eq!(
            LlmProvider::parse_env_value(Some("   ")),
            LlmProvider::Ollama
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("unknown")),
            LlmProvider::Ollama
        );
        assert_eq!(
            LlmProvider::parse_env_value(Some("openai")),
            LlmProvider::Ollama
        );
        assert_eq!(LlmProvider::parse_env_value(None), LlmProvider::Ollama);
        assert_eq!(LlmProvider::default(), LlmProvider::Ollama);
    }

    #[test]
    fn test_defaulted_despite_groq_key() {
        let f = LlmProvider::defaulted_despite_groq_key;
        assert!(f(None, Some("gsk_abc")));
        assert!(f(Some("  "), Some("gsk_abc")));
        assert!(!f(Some("ollama"), Some("gsk_abc")));
        assert!(!f(Some("groq"), Some("gsk_abc")));
        assert!(!f(None, None));
        assert!(!f(None, Some("")));
        assert!(!f(None, Some("gsk_your_api_key_here")));
    }

    #[tokio::test]
    async fn test_unavailable_client_returns_its_message() {
        let client = UnavailableClient::new("groq", "m", "set GROQ_API_KEY");
        match client.generate("hi").await {
            Err(LlmError::Unavailable(msg)) => assert_eq!(msg, "set GROQ_API_KEY"),
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
        assert_eq!(client.provider(), "groq");
        assert_eq!(client.model(), "m");
    }
}
