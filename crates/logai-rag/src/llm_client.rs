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

/// LLM Provider type
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LlmProvider {
    Groq,
    Ollama,
}

impl LlmProvider {
    /// Parse an `LLM_PROVIDER` string (trimmed, case-insensitive), defaulting to Groq.
    pub fn parse_env_value(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("ollama") => LlmProvider::Ollama,
            _ => LlmProvider::Groq, // Default to Groq
        }
    }

    pub fn from_env() -> Self {
        let value = std::env::var("LLM_PROVIDER").ok();
        Self::parse_env_value(value.as_deref())
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            LlmProvider::Groq => "groq",
            LlmProvider::Ollama => "ollama",
        }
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
        assert_eq!(LlmProvider::parse_env_value(Some("")), LlmProvider::Groq);
        assert_eq!(LlmProvider::parse_env_value(Some("   ")), LlmProvider::Groq);
        assert_eq!(
            LlmProvider::parse_env_value(Some("unknown")),
            LlmProvider::Groq
        );
        assert_eq!(LlmProvider::parse_env_value(None), LlmProvider::Groq);
    }
}
