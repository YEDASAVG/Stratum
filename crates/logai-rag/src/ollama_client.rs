// Ollama Local LLM client

use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::llm_client::{LlmClient, LlmError};

pub const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
pub const DEFAULT_OLLAMA_MODEL: &str = "llama3.2:3b";
/// Context window asked of Ollama. Its own default (2048 or 4096 tokens,
/// depending on the version) is smaller than a chat prompt with 25 JSON log
/// lines plus conversation history, and Ollama silently drops the start of
/// a prompt that does not fit. 8192 tokens costs llama3.2:3b about 1 GB of
/// extra RAM.
pub const DEFAULT_OLLAMA_NUM_CTX: u32 = 8192;

/// How long to wait for a TCP connection. Generation itself can take a
/// while on CPU, so there is no overall request timeout here.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct OllamaClient {
    client: Client,
    base_url: String,
    model: String,
    num_ctx: u32,
}

#[derive(Serialize)]
struct GenerateRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    stream: bool,
    options: GenerateOptions,
}

#[derive(Serialize)]
struct GenerateOptions {
    temperature: f32,
    num_predict: u32,
    num_ctx: u32,
}

#[derive(Deserialize)]
struct GenerateResponse {
    response: String,
}

#[derive(Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<TagEntry>,
}

#[derive(Deserialize)]
struct TagEntry {
    name: String,
}

/// Result of asking Ollama whether it is up and has the configured model.
#[derive(Debug, Clone, PartialEq)]
pub enum OllamaStatus {
    Ready,
    Unreachable {
        url: String,
        error: String,
    },
    ModelMissing {
        model: String,
        /// Installed models with the same name but a different tag, e.g.
        /// `llama3.2:1b` when `llama3.2:3b` was asked for.
        similar: Vec<String>,
    },
    BadResponse {
        url: String,
        error: String,
    },
}

impl OllamaStatus {
    /// What to tell the user, or `None` when everything is fine.
    pub fn message(&self) -> Option<String> {
        match self {
            OllamaStatus::Ready => None,
            OllamaStatus::Unreachable { url, error } => Some(unreachable_message(url, error)),
            OllamaStatus::ModelMissing { model, similar } => {
                Some(model_missing_message(model, similar))
            }
            OllamaStatus::BadResponse { url, error } => Some(format!(
                "Ollama at {url} gave an unexpected answer ({error}). Check that OLLAMA_URL points to an Ollama server."
            )),
        }
    }
}

/// Setup hint for when Ollama cannot be reached.
pub fn unreachable_message(url: &str, error: &str) -> String {
    format!(
        "Cannot reach Ollama at {url} ({error}). Start Ollama with `ollama serve`, \
         or use the bundled container: set COMPOSE_PROFILES=ollama and \
         OLLAMA_URL=http://ollama:11434 in .env, then run `docker compose up -d`. \
         On Linux, an Ollama installed on the host must listen on 0.0.0.0 \
         (OLLAMA_HOST=0.0.0.0) for Docker containers to reach it."
    )
}

/// Setup hint for when the configured model has not been pulled.
pub fn model_missing_message(model: &str, similar: &[String]) -> String {
    let mut msg = format!(
        "The Ollama model '{model}' is not installed. Run: ollama pull {model} \
         (bundled container: docker compose exec ollama ollama pull {model})."
    );
    if !similar.is_empty() {
        msg.push_str(&format!(
            " Installed models with the same name: {}. You can also set OLLAMA_MODEL to one of them.",
            similar.join(", ")
        ));
    }
    msg
}

/// Parse the body of `GET /api/tags` into model names.
pub fn parse_tags(body: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<TagsResponse>(body)
        .map(|r| r.models.into_iter().map(|m| m.name).collect())
        .map_err(|e| format!("could not parse /api/tags: {e}"))
}

/// Normalise a model name the way Ollama does: lowercase, the default
/// registry prefix dropped, and `:latest` added when no tag is given.
pub fn normalize_model_name(name: &str) -> String {
    let mut name = name.trim().to_ascii_lowercase();
    for prefix in ["registry.ollama.ai/library/", "registry.ollama.ai/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            name = rest.to_string();
            break;
        }
    }
    // The tag lives in the last path segment. A ':' before a '/' is a
    // registry port, not a tag.
    let last_segment = name.rsplit('/').next().unwrap_or(&name);
    if !last_segment.contains(':') {
        name.push_str(":latest");
    }
    name
}

/// Name without its tag, after normalising.
fn base_name(normalized: &str) -> &str {
    match normalized.rfind(':') {
        Some(i) if !normalized[i..].contains('/') => &normalized[..i],
        _ => normalized,
    }
}

/// Check whether `wanted` is among `installed`. Tags must match exactly,
/// because Ollama treats `llama3.2:3b` and `llama3.2:3b-instruct-q4_K_M` as
/// different models. Returns installed tags of the same model as hints.
pub fn find_model(installed: &[String], wanted: &str) -> Result<(), Vec<String>> {
    let wanted_norm = normalize_model_name(wanted);
    let mut similar = Vec::new();
    for name in installed {
        let norm = normalize_model_name(name);
        if norm == wanted_norm {
            return Ok(());
        }
        if base_name(&norm) == base_name(&wanted_norm) {
            similar.push(name.clone());
        }
    }
    Err(similar)
}

impl OllamaClient {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self::with_num_ctx(base_url, model, DEFAULT_OLLAMA_NUM_CTX)
    }

    pub fn with_num_ctx(
        base_url: impl Into<String>,
        model: impl Into<String>,
        num_ctx: u32,
    ) -> Self {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        let base_url: String = base_url.into();
        Self {
            client,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            model: model.into(),
            num_ctx,
        }
    }

    /// Create from environment variables
    /// - OLLAMA_URL: Base URL (default: http://localhost:11434)
    /// - OLLAMA_MODEL: Model name (default: llama3.2:3b)
    /// - OLLAMA_NUM_CTX: Context window in tokens (default: 8192)
    pub fn from_env() -> Result<Self, LlmError> {
        Ok(Self::with_num_ctx(
            env_or("OLLAMA_URL", DEFAULT_OLLAMA_URL),
            env_or("OLLAMA_MODEL", DEFAULT_OLLAMA_MODEL),
            num_ctx_from_env(),
        ))
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Ask `/api/tags` whether Ollama is up and has the model. Never panics;
    /// gives up after `timeout`.
    pub async fn check_model(&self, timeout: Duration) -> OllamaStatus {
        let url = format!("{}/api/tags", self.base_url);
        let response = match self.client.get(&url).timeout(timeout).send().await {
            Ok(r) => r,
            Err(e) => {
                return OllamaStatus::Unreachable {
                    url: self.base_url.clone(),
                    error: describe_reqwest_error(&e),
                };
            }
        };
        if !response.status().is_success() {
            return OllamaStatus::BadResponse {
                url: self.base_url.clone(),
                error: format!("HTTP {}", response.status()),
            };
        }
        let body = match response.text().await {
            Ok(b) => b,
            Err(e) => {
                return OllamaStatus::BadResponse {
                    url: self.base_url.clone(),
                    error: describe_reqwest_error(&e),
                };
            }
        };
        match parse_tags(&body) {
            Ok(installed) => match find_model(&installed, &self.model) {
                Ok(()) => OllamaStatus::Ready,
                Err(similar) => OllamaStatus::ModelMissing {
                    model: self.model.clone(),
                    similar,
                },
            },
            Err(error) => OllamaStatus::BadResponse {
                url: self.base_url.clone(),
                error,
            },
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

pub fn num_ctx_from_env() -> u32 {
    std::env::var("OLLAMA_NUM_CTX")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_OLLAMA_NUM_CTX)
}

fn describe_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".to_string()
    } else if e.is_connect() {
        "connection failed".to_string()
    } else {
        e.to_string()
    }
}

#[async_trait]
impl LlmClient for OllamaClient {
    async fn generate(&self, prompt: &str) -> Result<String, LlmError> {
        let url = format!("{}/api/generate", self.base_url);

        let request = GenerateRequest {
            model: &self.model,
            prompt: &format!(
                "You are a log analysis expert. Be concise and actionable.\n\n{}",
                prompt
            ),
            stream: false,
            options: GenerateOptions {
                temperature: 0.3,
                num_predict: 1024,
                num_ctx: self.num_ctx,
            },
        };

        let response = self
            .client
            .post(&url)
            .json(&request)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() || e.is_timeout() {
                    LlmError::Unavailable(unreachable_message(
                        &self.base_url,
                        &describe_reqwest_error(&e),
                    ))
                } else {
                    LlmError::RequestFailed(e.to_string())
                }
            })?;

        // Ollama answers 404 {"error":"model '...' not found"} when the model
        // has not been pulled.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(LlmError::Unavailable(model_missing_message(
                &self.model,
                &[],
            )));
        }

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(LlmError::ApiError(error_text));
        }

        let result: GenerateResponse = response
            .json()
            .await
            .map_err(|e| LlmError::ApiError(format!("Failed to parse response: {}", e)))?;

        Ok(result.response)
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> &str {
        "ollama"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_client_creation() {
        let client = OllamaClient::new("http://localhost:11434/", "llama3.2:3b");
        assert_eq!(client.model(), "llama3.2:3b");
        assert_eq!(client.provider(), "ollama");
        assert_eq!(client.base_url(), "http://localhost:11434");
    }

    #[test]
    fn test_normalize_model_name() {
        assert_eq!(normalize_model_name("llama3.2"), "llama3.2:latest");
        assert_eq!(normalize_model_name("llama3.2:3b"), "llama3.2:3b");
        assert_eq!(normalize_model_name(" Llama3.2:3B "), "llama3.2:3b");
        assert_eq!(
            normalize_model_name("registry.ollama.ai/library/llama3.2:3b"),
            "llama3.2:3b"
        );
        assert_eq!(
            normalize_model_name("hf.co/org/model"),
            "hf.co/org/model:latest"
        );
        // A registry port is not a tag.
        assert_eq!(
            normalize_model_name("myregistry:5000/team/model"),
            "myregistry:5000/team/model:latest"
        );
    }

    #[test]
    fn test_find_model_exact_and_latest() {
        let installed = vec![
            "llama3.2:3b".to_string(),
            "mistral:latest".to_string(),
            "qwen2.5-coder:7b".to_string(),
        ];
        assert_eq!(find_model(&installed, "llama3.2:3b"), Ok(()));
        // Untagged means :latest, both ways.
        assert_eq!(find_model(&installed, "mistral"), Ok(()));
        assert_eq!(
            find_model(&["mistral".to_string()], "mistral:latest"),
            Ok(())
        );
        assert_eq!(find_model(&installed, "LLAMA3.2:3b"), Ok(()));
    }

    #[test]
    fn test_find_model_tags_must_match() {
        let installed = vec![
            "llama3.2:3b-instruct-q4_K_M".to_string(),
            "llama3.2:1b".to_string(),
            "llama3.1:8b".to_string(),
        ];
        // A longer tag of the same size is still a different model to Ollama.
        assert_eq!(
            find_model(&installed, "llama3.2:3b"),
            Err(vec![
                "llama3.2:3b-instruct-q4_K_M".to_string(),
                "llama3.2:1b".to_string()
            ])
        );
        // Untagged asks for :latest, which is not installed.
        assert_eq!(
            find_model(&installed, "llama3.2"),
            Err(vec![
                "llama3.2:3b-instruct-q4_K_M".to_string(),
                "llama3.2:1b".to_string()
            ])
        );
        assert_eq!(find_model(&[], "llama3.2:3b"), Err(vec![]));
    }

    #[test]
    fn test_parse_tags() {
        let body = r#"{"models":[{"name":"llama3.2:3b","model":"llama3.2:3b","size":2019393189,"details":{"family":"llama"}},{"name":"mistral:latest","model":"mistral:latest"}]}"#;
        assert_eq!(
            parse_tags(body).unwrap(),
            vec!["llama3.2:3b".to_string(), "mistral:latest".to_string()]
        );
        assert_eq!(
            parse_tags(r#"{"models":[]}"#).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(parse_tags("{}").unwrap(), Vec::<String>::new());
        assert!(parse_tags("<html>not ollama</html>").is_err());
    }

    #[test]
    fn test_messages_are_actionable() {
        let msg = model_missing_message("llama3.2:3b", &["llama3.2:1b".to_string()]);
        assert!(msg.contains("ollama pull llama3.2:3b"));
        assert!(msg.contains("docker compose exec ollama ollama pull llama3.2:3b"));
        assert!(msg.contains("llama3.2:1b"));

        let msg = unreachable_message("http://host.docker.internal:11434", "connection failed");
        assert!(msg.contains("OLLAMA_HOST=0.0.0.0"));
        assert!(msg.contains("COMPOSE_PROFILES=ollama"));
        assert!(msg.contains("http://ollama:11434"));
    }

    /// Serve one canned HTTP response on a random local port.
    async fn serve_once(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        });
        format!("http://{addr}")
    }

    fn http_ok(body: &str) -> &'static str {
        let s = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        Box::leak(s.into_boxed_str())
    }

    #[tokio::test]
    async fn test_check_model_ready() {
        let url = serve_once(http_ok(r#"{"models":[{"name":"llama3.2:3b"}]}"#)).await;
        let client = OllamaClient::new(url, "llama3.2:3b");
        assert_eq!(
            client.check_model(Duration::from_secs(2)).await,
            OllamaStatus::Ready
        );
    }

    #[tokio::test]
    async fn test_check_model_missing() {
        let url = serve_once(http_ok(r#"{"models":[{"name":"llama3.2:1b"}]}"#)).await;
        let client = OllamaClient::new(url, "llama3.2:3b");
        let status = client.check_model(Duration::from_secs(2)).await;
        assert_eq!(
            status,
            OllamaStatus::ModelMissing {
                model: "llama3.2:3b".to_string(),
                similar: vec!["llama3.2:1b".to_string()],
            }
        );
        assert!(status
            .message()
            .unwrap()
            .contains("ollama pull llama3.2:3b"));
    }

    #[tokio::test]
    async fn test_check_model_unreachable() {
        // Bind then drop, so nothing listens on the port.
        let addr = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let client = OllamaClient::new(format!("http://{addr}"), "llama3.2:3b");
        let status = client.check_model(Duration::from_secs(2)).await;
        assert!(
            matches!(status, OllamaStatus::Unreachable { .. }),
            "got {status:?}"
        );
        assert!(status.message().unwrap().contains("OLLAMA_HOST=0.0.0.0"));
    }

    #[tokio::test]
    async fn test_check_model_not_ollama() {
        let url = serve_once(http_ok("<html>hello</html>")).await;
        let client = OllamaClient::new(url, "llama3.2:3b");
        assert!(matches!(
            client.check_model(Duration::from_secs(2)).await,
            OllamaStatus::BadResponse { .. }
        ));
    }

    #[tokio::test]
    async fn test_generate_unreachable_is_unavailable() {
        let addr = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let client = OllamaClient::new(format!("http://{addr}"), "llama3.2:3b");
        match client.generate("hi").await {
            Err(LlmError::Unavailable(msg)) => assert!(msg.contains("Cannot reach Ollama")),
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn test_generate_missing_model_is_unavailable() {
        let body = r#"{"error":"model 'llama3.2:3b' not found"}"#;
        let response = Box::leak(
            format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_boxed_str(),
        );
        let url = serve_once(response).await;
        let client = OllamaClient::new(url, "llama3.2:3b");
        match client.generate("hi").await {
            Err(LlmError::Unavailable(msg)) => {
                assert!(msg.contains("ollama pull llama3.2:3b"), "{msg}")
            }
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn test_generate_ok() {
        let url = serve_once(http_ok(r#"{"response":"all good","done":true}"#)).await;
        let client = OllamaClient::new(url, "llama3.2:3b");
        assert_eq!(client.generate("hi").await.unwrap(), "all good");
    }
}
