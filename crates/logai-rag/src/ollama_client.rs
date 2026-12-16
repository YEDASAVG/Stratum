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
/// Longest one model call may take. A chat usually makes one call (a causal
/// "why" question can make a few). Kept below the dashboard proxy's 300
/// second limit, so a single stalled call returns the 503 hint before the
/// proxy gives up, and a stalled Ollama never hangs a request forever.
pub const DEFAULT_OLLAMA_TIMEOUT_SECS: u64 = 240;
/// How long Ollama keeps the model in memory after a request. Its own
/// default is 5 minutes, which makes the first question after a short break
/// wait for the model to load again.
pub const DEFAULT_OLLAMA_KEEP_ALIVE: &str = "30m";

/// How long to wait for a TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const SMALLER_MODEL_HINT: &str = "Try a smaller model (for example OLLAMA_MODEL=llama3.2:1b), \
     a lower OLLAMA_NUM_CTX (for example 4096), or a GPU.";

#[derive(Debug, Clone)]
pub struct OllamaClient {
    client: Client,
    base_url: String,
    /// `base_url` without any user:password, safe for logs and messages.
    display_url: String,
    model: String,
    num_ctx: u32,
    timeout: Duration,
    keep_alive: serde_json::Value,
}

#[derive(Serialize)]
struct GenerateRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    stream: bool,
    keep_alive: &'a serde_json::Value,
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
struct ErrorResponse {
    error: String,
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

/// Drop any `user:password@` from a URL so it can be logged or shown.
pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.find("://") {
        Some(i) => (&url[..i + 3], &url[i + 3..]),
        None => ("", url),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Setup hint for when Ollama cannot be reached.
pub fn unreachable_message(url: &str, error: &str) -> String {
    let url = redact_url(url);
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

fn timeout_message(timeout: Duration) -> String {
    format!(
        "Ollama did not finish answering within {} seconds. {SMALLER_MODEL_HINT} \
         You can also raise OLLAMA_TIMEOUT_SECS, keeping it at or below \
         API_PROXY_TIMEOUT_MS / 1000 so the dashboard waits long enough.",
        timeout.as_secs()
    )
}

fn crashed_message(url: &str, detail: &str) -> String {
    format!(
        "Ollama at {} stopped answering in the middle of a request ({detail}). It may have \
         crashed or run out of memory; check `docker compose logs ollama` or the Ollama \
         server log. {SMALLER_MODEL_HINT}",
        redact_url(url)
    )
}

/// Turn a non-success answer from `/api/generate` into an error. Problems
/// the user can fix (model missing, wrong URL, out of memory, busy, crashed)
/// become `Unavailable` (HTTP 503 with a hint); anything else stays an
/// `ApiError` (HTTP 500).
pub fn classify_generate_error(status: u16, body: &str, model: &str, url: &str) -> LlmError {
    let detail = serde_json::from_str::<ErrorResponse>(body)
        .map(|e| e.error)
        .unwrap_or_else(|_| body.trim().chars().take(300).collect());
    let lower = detail.to_ascii_lowercase();
    let url = redact_url(url);

    if lower.contains("not found") && lower.contains("model") {
        return LlmError::Unavailable(model_missing_message(model, &[]));
    }
    if status == 404 {
        return LlmError::Unavailable(format!(
            "{url}/api/generate answered 404 Not Found. Check OLLAMA_URL: it should be the \
             server address only, such as http://localhost:11434, without /api at the end."
        ));
    }
    if lower.contains("memory") {
        return LlmError::Unavailable(format!(
            "Ollama does not have enough memory to run '{model}' ({detail}). {SMALLER_MODEL_HINT}"
        ));
    }
    if status == 503 || lower.contains("busy") {
        return LlmError::Unavailable(format!(
            "Ollama is busy with other requests ({detail}). Try again in a moment."
        ));
    }
    if lower.contains("does not support") {
        return LlmError::Unavailable(format!(
            "The model '{model}' cannot answer chat prompts ({detail}). Set OLLAMA_MODEL to a \
             chat model such as llama3.2:3b."
        ));
    }
    if lower.contains("runner")
        || lower.contains("terminated")
        || lower.contains("signal: killed")
        || lower.contains("exit status")
    {
        return LlmError::Unavailable(crashed_message(&url, &detail));
    }
    LlmError::ApiError(format!("Ollama returned HTTP {status}: {detail}"))
}

/// Parse the body of `GET /api/tags` into model names.
pub fn parse_tags(body: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<TagsResponse>(body)
        .map(|r| r.models.into_iter().map(|m| m.name).collect())
        .map_err(|e| format!("could not parse /api/tags: {e}"))
}

/// Normalise a model name the way Ollama does: lowercase, the default
/// registry and `library/` prefixes dropped, and `:latest` added when no
/// tag is given.
pub fn normalize_model_name(name: &str) -> String {
    let mut name = name.trim().to_ascii_lowercase();
    for prefix in [
        "registry.ollama.ai/library/",
        "registry.ollama.ai/",
        "library/",
    ] {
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

/// Ollama takes `keep_alive` as a duration string ("30m") or a number of
/// seconds (-1 keeps the model loaded forever). A bare number is sent as a
/// number, because Ollama rejects "-1" as a string.
pub fn keep_alive_value(raw: &str) -> serde_json::Value {
    let raw = raw.trim();
    if raw.is_empty() {
        return serde_json::Value::String(DEFAULT_OLLAMA_KEEP_ALIVE.to_string());
    }
    match raw.parse::<i64>() {
        Ok(n) => serde_json::Value::from(n),
        Err(_) => serde_json::Value::String(raw.to_string()),
    }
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
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        Self {
            client,
            display_url: redact_url(&base_url),
            base_url,
            model: model.into(),
            num_ctx,
            timeout: Duration::from_secs(DEFAULT_OLLAMA_TIMEOUT_SECS),
            keep_alive: keep_alive_value(DEFAULT_OLLAMA_KEEP_ALIVE),
        }
    }

    /// Total time one generate request may take, from connect to the last byte.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Value sent as `keep_alive`, for example "30m" or "-1".
    pub fn with_keep_alive(mut self, keep_alive: &str) -> Self {
        self.keep_alive = keep_alive_value(keep_alive);
        self
    }

    /// Create from environment variables
    /// - OLLAMA_URL: Base URL (default: http://localhost:11434)
    /// - OLLAMA_MODEL: Model name (default: llama3.2:3b)
    /// - OLLAMA_NUM_CTX: Context window in tokens (default: 8192)
    /// - OLLAMA_TIMEOUT_SECS: Longest one model call may take (default: 240)
    /// - OLLAMA_KEEP_ALIVE: How long Ollama keeps the model loaded (default: 30m)
    pub fn from_env() -> Result<Self, LlmError> {
        Ok(Self::with_num_ctx(
            env_or("OLLAMA_URL", DEFAULT_OLLAMA_URL),
            env_or("OLLAMA_MODEL", DEFAULT_OLLAMA_MODEL),
            num_ctx_from_env(),
        )
        .with_timeout(timeout_from_env())
        .with_keep_alive(&env_or("OLLAMA_KEEP_ALIVE", DEFAULT_OLLAMA_KEEP_ALIVE)))
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The base URL without any user:password, for logs.
    pub fn display_url(&self) -> &str {
        &self.display_url
    }

    /// Ask `/api/tags` whether Ollama is up and has the model. Never panics;
    /// gives up after `timeout`.
    pub async fn check_model(&self, timeout: Duration) -> OllamaStatus {
        let url = format!("{}/api/tags", self.base_url);
        let response = match self.client.get(&url).timeout(timeout).send().await {
            Ok(r) => r,
            Err(e) => {
                return OllamaStatus::Unreachable {
                    url: self.display_url.clone(),
                    error: describe_reqwest_error(&e),
                };
            }
        };
        if !response.status().is_success() {
            return OllamaStatus::BadResponse {
                url: self.display_url.clone(),
                error: format!("HTTP {}", response.status()),
            };
        }
        let body = match response.text().await {
            Ok(b) => b,
            Err(e) => {
                return OllamaStatus::BadResponse {
                    url: self.display_url.clone(),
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
                url: self.display_url.clone(),
                error,
            },
        }
    }

    /// Map a transport error (no HTTP status) to a user-facing error.
    fn transport_error(&self, e: &reqwest::Error) -> LlmError {
        if e.is_builder() {
            // A malformed OLLAMA_URL or a bug, not something Ollama did.
            LlmError::RequestFailed(e.to_string())
        } else if e.is_connect() {
            LlmError::Unavailable(unreachable_message(
                &self.display_url,
                &describe_reqwest_error(e),
            ))
        } else if e.is_timeout() {
            LlmError::Unavailable(timeout_message(self.timeout))
        } else {
            // Connection reset or closed mid-request: Ollama crashed or was killed.
            LlmError::Unavailable(crashed_message(
                &self.display_url,
                &describe_reqwest_error(e),
            ))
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

pub fn timeout_from_env() -> Duration {
    let secs = std::env::var("OLLAMA_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &u64| *n > 0)
        .unwrap_or(DEFAULT_OLLAMA_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

pub fn keep_alive_from_env() -> String {
    env_or("OLLAMA_KEEP_ALIVE", DEFAULT_OLLAMA_KEEP_ALIVE)
}

fn describe_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".to_string()
    } else if e.is_connect() {
        "connection failed".to_string()
    } else {
        // The innermost cause ("connection reset by peer" and so on). The
        // top-level text would include the URL, which may hold a password.
        let mut cause = std::error::Error::source(e);
        let mut innermost = None;
        while let Some(c) = cause {
            innermost = Some(c);
            cause = c.source();
        }
        innermost
            .map(|c| c.to_string())
            .unwrap_or_else(|| "request failed".to_string())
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
            keep_alive: &self.keep_alive,
            options: GenerateOptions {
                temperature: 0.3,
                num_predict: 1024,
                num_ctx: self.num_ctx,
            },
        };

        let response = self
            .client
            .post(&url)
            .timeout(self.timeout)
            .json(&request)
            .send()
            .await
            .map_err(|e| self.transport_error(&e))?;

        let status = response.status();
        // Reading the body can fail too: the timeout still applies, and
        // Ollama can die after sending the headers.
        let body = response
            .text()
            .await
            .map_err(|e| self.transport_error(&e))?;

        if !status.is_success() {
            return Err(classify_generate_error(
                status.as_u16(),
                &body,
                &self.model,
                &self.display_url,
            ));
        }

        let result: GenerateResponse = serde_json::from_str(&body)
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
        assert_eq!(normalize_model_name("library/llama3.2:3b"), "llama3.2:3b");
        assert_eq!(normalize_model_name("library/mistral"), "mistral:latest");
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

    fn http_response(status_line: &str, body: &str) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }

    fn expect_unavailable(result: Result<String, LlmError>) -> String {
        match result {
            Err(LlmError::Unavailable(msg)) => msg,
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn test_redact_url() {
        assert_eq!(
            redact_url("http://user:secret@ollama.example.com:11434/x"),
            "http://ollama.example.com:11434/x"
        );
        assert_eq!(redact_url("https://tok@host"), "https://host");
        assert_eq!(
            redact_url("http://localhost:11434"),
            "http://localhost:11434"
        );
        // An @ in the path is not userinfo.
        assert_eq!(redact_url("http://host/a@b"), "http://host/a@b");
        let client = OllamaClient::new("http://u:p@host:11434", "m");
        assert_eq!(client.display_url(), "http://host:11434");
        assert!(!unreachable_message("http://u:p@host:11434", "x").contains("u:p"));
    }

    #[test]
    fn test_keep_alive_value() {
        assert_eq!(keep_alive_value("30m"), serde_json::json!("30m"));
        assert_eq!(keep_alive_value("-1"), serde_json::json!(-1));
        assert_eq!(keep_alive_value("600"), serde_json::json!(600));
        assert_eq!(keep_alive_value(" "), serde_json::json!("30m"));
    }

    #[test]
    fn test_classify_generate_error() {
        let url = "http://user:pw@localhost:11434";
        let unavailable =
            |status, body: &str| match classify_generate_error(status, body, "llama3.2:3b", url) {
                LlmError::Unavailable(msg) => {
                    assert!(!msg.contains("user:pw"), "{msg}");
                    Some(msg)
                }
                _ => None,
            };

        // Model missing: only when Ollama says so.
        let msg = unavailable(404, r#"{"error":"model 'llama3.2:3b' not found"}"#).unwrap();
        assert!(msg.contains("ollama pull llama3.2:3b"), "{msg}");
        let msg = unavailable(
            404,
            r#"{"error":"model \"llama3.2:3b\" not found, try pulling it first"}"#,
        )
        .unwrap();
        assert!(msg.contains("ollama pull"), "{msg}");

        // A plain 404 means OLLAMA_URL has a wrong path.
        let msg = unavailable(404, "404 page not found").unwrap();
        assert!(msg.contains("without /api"), "{msg}");
        assert!(!msg.contains("ollama pull"), "{msg}");

        let msg = unavailable(
            500,
            r#"{"error":"model requires more system memory (5.6 GiB) than is available (3.1 GiB)"}"#,
        )
        .unwrap();
        assert!(
            msg.contains("OLLAMA_NUM_CTX") && msg.contains("smaller model"),
            "{msg}"
        );

        let msg = unavailable(
            503,
            r#"{"error":"server busy, please try again.  maximum pending requests exceeded"}"#,
        )
        .unwrap();
        assert!(msg.contains("busy"), "{msg}");

        let msg = unavailable(
            500,
            r#"{"error":"llama runner process has terminated: signal: killed"}"#,
        )
        .unwrap();
        assert!(msg.contains("crashed or run out of memory"), "{msg}");

        let msg = unavailable(
            400,
            r#"{"error":"\"nomic-embed-text\" does not support generate"}"#,
        )
        .unwrap();
        assert!(msg.contains("chat model"), "{msg}");

        // Anything else is a genuine error and stays a 500.
        assert!(matches!(
            classify_generate_error(400, r#"{"error":"invalid options"}"#, "m", url),
            LlmError::ApiError(_)
        ));
        assert!(matches!(
            classify_generate_error(500, "", "m", url),
            LlmError::ApiError(_)
        ));
    }

    #[tokio::test]
    async fn test_generate_plain_404_is_wrong_url() {
        let url = serve_once(http_response("404 Not Found", "404 page not found")).await;
        let client = OllamaClient::new(format!("{url}/api"), "llama3.2:3b");
        let msg = expect_unavailable(client.generate("hi").await);
        assert!(msg.contains("Check OLLAMA_URL"), "{msg}");
    }

    #[tokio::test]
    async fn test_generate_out_of_memory_is_unavailable() {
        let url = serve_once(http_response(
            "500 Internal Server Error",
            r#"{"error":"model requires more system memory (5.6 GiB) than is available (3.1 GiB)"}"#,
        ))
        .await;
        let client = OllamaClient::new(url, "llama3.1:8b");
        let msg = expect_unavailable(client.generate("hi").await);
        assert!(msg.contains("enough memory"), "{msg}");
    }

    #[tokio::test]
    async fn test_generate_stalled_server_times_out() {
        // Accepts the connection and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(socket);
        });
        let client = OllamaClient::new(format!("http://{addr}"), "llama3.2:3b")
            .with_timeout(Duration::from_millis(500));
        let started = std::time::Instant::now();
        let msg = expect_unavailable(client.generate("hi").await);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(msg.contains("did not finish answering"), "{msg}");
        assert!(msg.contains("API_PROXY_TIMEOUT_MS"), "{msg}");
    }

    #[tokio::test]
    async fn test_generate_connection_dropped_is_unavailable() {
        // Reads the request, then closes the socket without answering, like
        // an Ollama that crashed or was killed by the OOM killer.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            drop(socket);
        });
        let client = OllamaClient::new(format!("http://u:p@{addr}"), "llama3.2:3b");
        let msg = expect_unavailable(client.generate("hi").await);
        assert!(msg.contains("stopped answering"), "{msg}");
        assert!(!msg.contains("u:p"), "{msg}");
    }

    #[tokio::test]
    async fn test_generate_sends_keep_alive_and_options() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 8192];
            // Read until the JSON body is complete.
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                if n == 0 || request.ends_with(b"}") {
                    break;
                }
            }
            socket
                .write_all(http_ok(r#"{"response":"ok","done":true}"#).as_bytes())
                .await
                .unwrap();
            String::from_utf8_lossy(&request).to_string()
        });
        let client = OllamaClient::with_num_ctx(format!("http://{addr}"), "llama3.2:3b", 4096)
            .with_keep_alive("-1");
        assert_eq!(client.generate("hi").await.unwrap(), "ok");
        let request = server.await.unwrap();
        let body = &request[request.find("\r\n\r\n").unwrap() + 4..];
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["keep_alive"], serde_json::json!(-1));
        assert_eq!(json["options"]["num_ctx"], serde_json::json!(4096));
        assert_eq!(json["stream"], serde_json::json!(false));
    }
}
