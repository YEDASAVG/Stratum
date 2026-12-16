//! Shared text embedder (fastembed AllMiniLML6V2), message normalization and
//! the ids used to store vectors.
//!
//! One `Embedder` is shared by the API and the ingest worker. The model runs
//! on blocking threads, never on async worker threads.

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::Duration;

use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
use logai_core::LogLevel;
use regex::{Captures, Regex};
use tokio::sync::watch;
use uuid::Uuid;

/// Length of every vector the embedder returns.
pub const DIM: usize = 384; // asserted equal to logai_store::EMBEDDING_DIM in a test

/// Largest number of texts embedded under one lock in `embed_batch`, so
/// search queries can run between chunks of a big batch.
pub const MAX_TEXTS_PER_LOCK: usize = 64;

/// Wait between attempts when `spawn_load` fails to load the model.
pub const LOAD_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Messages are cut to this many bytes after normalization.
pub const MAX_NORMALIZED_BYTES: usize = 512;

/// Why an embedding could not be made.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EmbedError {
    /// The model is still loading (first start downloads about 90 MB).
    #[error("embedding model is still loading")]
    NotReady,
    /// The last load attempt failed. `spawn_load` keeps retrying.
    #[error("embedding model is not available: {0}")]
    LoadFailed(String),
    /// The model was loaded but embedding failed.
    #[error("embedding failed: {0}")]
    Failed(String),
}

/// Load state of an `Embedder`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedState {
    /// The first load attempt is running.
    Loading,
    /// The model is loaded; embedding works.
    Ready,
    /// The last load attempt failed with this message. `spawn_load` keeps
    /// this state while it waits to retry.
    Failed(String),
}

impl EmbedState {
    /// "loading", "ready" or "failed", for `/api/status`.
    pub fn as_str(&self) -> &'static str {
        match self {
            EmbedState::Loading => "loading",
            EmbedState::Ready => "ready",
            EmbedState::Failed(_) => "failed",
        }
    }

    /// The load error, if the state is `Failed`.
    pub fn error(&self) -> Option<&str> {
        match self {
            EmbedState::Failed(msg) => Some(msg),
            _ => None,
        }
    }
}

type SharedModel = Arc<Mutex<TextEmbedding>>;

enum Engine {
    Model(OnceLock<SharedModel>),
    #[cfg(feature = "test-util")]
    Fake,
}

/// Shared embedder: one model instance for the whole process.
pub struct Embedder {
    engine: Engine,
    state: watch::Sender<EmbedState>,
}

impl std::fmt::Debug for Embedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.engine {
            Engine::Model(_) => "model",
            #[cfg(feature = "test-util")]
            Engine::Fake => "fake",
        };
        f.debug_struct("Embedder")
            .field("engine", &kind)
            .field("state", &self.state())
            .finish()
    }
}

impl Embedder {
    fn unloaded() -> Self {
        Self {
            engine: Engine::Model(OnceLock::new()),
            state: watch::Sender::new(EmbedState::Loading),
        }
    }

    fn install(&self, model: TextEmbedding) {
        match &self.engine {
            Engine::Model(cell) => {
                // Only the loader sets the cell, and only once.
                let _ = cell.set(Arc::new(Mutex::new(model)));
            }
            #[cfg(feature = "test-util")]
            Engine::Fake => {}
        }
        self.state.send_replace(EmbedState::Ready);
    }

    /// Starts loading on a background thread and returns at once (Lite).
    /// A failed load is retried every 5 minutes. Needs no tokio runtime.
    pub fn spawn_load(cache_dir: Option<PathBuf>) -> Arc<Self> {
        let embedder = Arc::new(Self::unloaded());
        let weak = Arc::downgrade(&embedder);
        let spawned = std::thread::Builder::new()
            .name("embed-load".into())
            .spawn(move || {
                load_loop(
                    weak,
                    move || try_load(cache_dir.clone()),
                    LOAD_RETRY_INTERVAL,
                )
            });
        if let Err(e) = spawned {
            embedder.state.send_replace(EmbedState::Failed(format!(
                "could not start the model loader thread: {e}"
            )));
        }
        embedder
    }

    /// Loads and waits (Full binaries, same startup behaviour as today).
    pub async fn load(cache_dir: Option<PathBuf>) -> Result<Arc<Self>, EmbedError> {
        let model = tokio::task::spawn_blocking(move || try_load(cache_dir))
            .await
            .map_err(|e| EmbedError::LoadFailed(format!("model loader stopped: {e}")))?
            .map_err(EmbedError::LoadFailed)?;
        let embedder = Self::unloaded();
        embedder.install(model);
        Ok(Arc::new(embedder))
    }

    /// Current load state.
    pub fn state(&self) -> EmbedState {
        self.state.borrow().clone()
    }

    fn not_ready(&self) -> EmbedError {
        match self.state() {
            EmbedState::Failed(msg) => EmbedError::LoadFailed(msg),
            _ => EmbedError::NotReady,
        }
    }

    /// Waits until the state is `Ready`. Dropping the future stops waiting.
    async fn wait_ready(&self) {
        let mut rx = self.state.subscribe();
        // The sender lives in `self`, so the channel cannot close here.
        let _ = rx.wait_for(|s| *s == EmbedState::Ready).await;
    }

    /// One vector for a search query. `NotReady` while loading,
    /// `LoadFailed` after a failed load. Runs on spawn_blocking.
    pub async fn embed_query(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        if self.state() != EmbedState::Ready {
            return Err(self.not_ready());
        }
        match &self.engine {
            Engine::Model(cell) => {
                let model = cell.get().cloned().ok_or_else(|| self.not_ready())?;
                let texts = vec![text.to_string()];
                let mut out = tokio::task::spawn_blocking(move || embed_locked(&model, &texts))
                    .await
                    .map_err(join_error)??;
                out.pop()
                    .ok_or_else(|| EmbedError::Failed("the model returned no vector".into()))
            }
            #[cfg(feature = "test-util")]
            Engine::Fake => Ok(fake_vector(text)),
        }
    }

    /// Vectors for many texts, in the same order. Waits until the model is
    /// ready (drop the future to give up). Runs on spawn_blocking, at most
    /// 64 texts per lock.
    pub async fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        self.wait_ready().await;
        match &self.engine {
            Engine::Model(cell) => {
                let model = cell.get().cloned().ok_or_else(|| self.not_ready())?;
                tokio::task::spawn_blocking(move || {
                    let mut out = Vec::with_capacity(texts.len());
                    for chunk in texts.chunks(MAX_TEXTS_PER_LOCK) {
                        out.extend(embed_locked(&model, chunk)?);
                    }
                    Ok(out)
                })
                .await
                .map_err(join_error)?
            }
            #[cfg(feature = "test-util")]
            Engine::Fake => Ok(texts.iter().map(|t| fake_vector(t)).collect()),
        }
    }

    /// Deterministic hash-based vectors, no model download. Feature "test-util".
    ///
    /// Vectors are unit length; texts that share words get similar vectors.
    /// The state starts as `Ready`.
    #[cfg(feature = "test-util")]
    pub fn fake() -> Arc<Self> {
        Arc::new(Self {
            engine: Engine::Fake,
            state: watch::Sender::new(EmbedState::Ready),
        })
    }

    /// Sets the state of a fake embedder, to test `NotReady` and `LoadFailed`
    /// handling. Feature "test-util". Does nothing on a real embedder.
    #[cfg(feature = "test-util")]
    pub fn fake_set_state(&self, state: EmbedState) {
        if matches!(self.engine, Engine::Fake) {
            self.state.send_replace(state);
        }
    }
}

fn join_error(e: tokio::task::JoinError) -> EmbedError {
    EmbedError::Failed(format!("embedding task stopped: {e}"))
}

fn try_load(cache_dir: Option<PathBuf>) -> Result<TextEmbedding, String> {
    let mut options =
        InitOptions::new(EmbeddingModel::AllMiniLML6V2).with_show_download_progress(true);
    // None keeps fastembed's default, which honours FASTEMBED_CACHE_DIR.
    if let Some(dir) = cache_dir {
        options = options.with_cache_dir(dir);
    }
    TextEmbedding::try_new(options).map_err(|e| format!("{e:#}"))
}

/// Text of a panic payload, for the `Failed` message.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Calls `load` until it succeeds, waiting `retry` after each failure. A
/// panic in `load` counts as a failure. Stops once the embedder is dropped.
fn load_loop<F>(weak: Weak<Embedder>, mut load: F, retry: Duration)
where
    F: FnMut() -> Result<TextEmbedding, String>,
{
    loop {
        if weak.strong_count() == 0 {
            return;
        }
        tracing::info!("loading embedding model (the first start downloads about 90 MB)");
        let result = std::panic::catch_unwind(AssertUnwindSafe(&mut load))
            .unwrap_or_else(|p| Err(format!("model loader panicked: {}", panic_message(&*p))));
        let Some(embedder) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(model) => {
                embedder.install(model);
                tracing::info!("embedding model loaded");
                return;
            }
            Err(msg) => {
                tracing::warn!(
                    error = %msg,
                    retry_in_secs = retry.as_secs(),
                    "embedding model failed to load; search and chat answer 503 until it loads"
                );
                embedder.state.send_replace(EmbedState::Failed(msg));
            }
        }
        drop(embedder);
        std::thread::sleep(retry);
    }
}

fn embed_locked(
    model: &Mutex<TextEmbedding>,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, EmbedError> {
    // A panic inside fastembed poisons the lock; the model itself is still usable.
    let mut guard = model.lock().unwrap_or_else(|e| e.into_inner());
    let out = guard
        .embed(texts, None)
        .map_err(|e| EmbedError::Failed(format!("{e:#}")))?;
    if out.len() != texts.len() {
        return Err(EmbedError::Failed(format!(
            "the model returned {} vectors for {} texts",
            out.len(),
            texts.len()
        )));
    }
    if let Some(bad) = out.iter().find(|v| v.len() != DIM) {
        return Err(EmbedError::Failed(format!(
            "the model returned a vector of {} values, expected {DIM}",
            bad.len()
        )));
    }
    Ok(out)
}

#[cfg(feature = "test-util")]
fn fake_vector(text: &str) -> Vec<f32> {
    use xxhash_rust::xxh3::xxh3_64;

    // Feature hashing: every word adds its own pseudo-random direction.
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut v = vec![0.0f32; DIM];
    let mut add = |seed: u64| {
        let mut state = seed;
        for x in v.iter_mut() {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            *x += (z >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0;
        }
    };
    if words.is_empty() {
        add(xxh3_64(text.as_bytes()));
    } else {
        for w in &words {
            add(xxh3_64(w.as_bytes()));
        }
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    } else {
        v[0] = 1.0;
    }
    v
}

/// The text that is embedded for a log: `"service:{} level:{:?} {}"`, the
/// same format the v0.2.0 worker used.
pub fn embedding_text(service: &str, level: LogLevel, message: &str) -> String {
    format!("service:{service} level:{level:?} {message}")
}

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap()
});
static TS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b[0-9]{4}-[0-9]{2}-[0-9]{2}(?:[T ][0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:[.,][0-9]+)?)?(?:Z|[+-][0-9]{2}(?::?[0-9]{2})?)?)?",
    )
    .unwrap()
});
static IP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[0-9]{1,5})?\b").unwrap());
static HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:0[xX])?[0-9a-fA-F]{8,}\b").unwrap());
static NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(?:\.[0-9]+)?").unwrap());

/// Replaces the parts of a message that change between repeats of the same
/// event, so repeats share one dedup id. In this order: UUIDs become
/// `<uuid>`; ISO-8601 dates and timestamps `<ts>`; IPv4 addresses (optional
/// port) `<ip>`; hex runs of 8+ characters `<hex>` (only with a `0x` prefix
/// or a mix of digits and letters, so plain words and plain numbers are not
/// hex); remaining digit runs (with decimals) `<n>`. Then whitespace is
/// collapsed to single spaces and trimmed, and the result is cut at 512
/// bytes on a char boundary.
///
/// Part of the storage format: a change only creates new points.
pub fn normalize_message(message: &str) -> String {
    let s = UUID_RE.replace_all(message, "<uuid>");
    let s = TS_RE.replace_all(&s, "<ts>");
    let s = IP_RE.replace_all(&s, "<ip>");
    let s = HEX_RE.replace_all(&s, |caps: &Captures| {
        let m = &caps[0];
        let is_hex = m.starts_with("0x")
            || m.starts_with("0X")
            || (m.bytes().any(|b| b.is_ascii_digit())
                && m.bytes().any(|b| b.is_ascii_alphabetic()));
        if is_hex {
            "<hex>".to_string()
        } else {
            m.to_string()
        }
    });
    let s = NUM_RE.replace_all(&s, "<n>");

    let mut out = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.len() > MAX_NORMALIZED_BYTES {
        let mut end = MAX_NORMALIZED_BYTES;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.truncate(out.trim_end().len());
    }
    out
}

/// Same string as `logai_store::level_str` (checked in a test); kept here so
/// this crate does not depend on the store crate.
fn level_str(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Trace => "Trace",
        LogLevel::Debug => "Debug",
        LogLevel::Info => "Info",
        LogLevel::Warn => "Warn",
        LogLevel::Error => "Error",
        LogLevel::Fatal => "Fatal",
    }
}

/// Point id shared by all repeats of one event: `xxh3_64` (seed 0) of
/// `service + "\x1f" + level_str + "\x1f" + normalize_message(message)`.
///
/// Part of the storage format: a change only creates new points.
pub fn dedup_id(service: &str, level: LogLevel, message: &str) -> u64 {
    let normalized = normalize_message(message);
    let level = level_str(level);
    let mut key = String::with_capacity(service.len() + level.len() + normalized.len() + 2);
    key.push_str(service);
    key.push('\x1f');
    key.push_str(level);
    key.push('\x1f');
    key.push_str(&normalized);
    xxhash_rust::xxh3::xxh3_64(key.as_bytes())
}

/// Point id for one log when dedup is off: `xxh3_64` (seed 0) of the 16
/// bytes of the UUID, in the order `Uuid::as_bytes` gives them. Hashing all
/// bytes keeps ids spread out for UUID versions whose first bytes are a
/// timestamp (v7). Also the id a v0.2.0 Qdrant point (UUID id) reports.
///
/// Part of the storage format: a change only creates new points.
pub fn point_id_for_log(id: Uuid) -> u64 {
    xxhash_rust::xxh3::xxh3_64(id.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_LEVELS: [LogLevel; 6] = [
        LogLevel::Trace,
        LogLevel::Debug,
        LogLevel::Info,
        LogLevel::Warn,
        LogLevel::Error,
        LogLevel::Fatal,
    ];

    #[test]
    fn dim_matches_store() {
        assert_eq!(DIM, logai_store::EMBEDDING_DIM);
    }

    #[test]
    fn level_str_matches_store() {
        for level in ALL_LEVELS {
            assert_eq!(level_str(level), logai_store::level_str(level));
        }
    }

    #[test]
    fn embedding_text_keeps_the_v020_format() {
        assert_eq!(
            embedding_text("api", LogLevel::Error, "boom happened"),
            "service:api level:Error boom happened"
        );
        assert_eq!(
            embedding_text("db", LogLevel::Warn, ""),
            "service:db level:Warn "
        );
    }

    #[test]
    fn normalize_fixed_examples() {
        let cases = [
            (
                "User 42 logged in from 10.0.0.12:5432 at 2026-12-16T10:00:00.123Z",
                "User <n> logged in from <ip> at <ts>",
            ),
            (
                "request 550e8400-E29B-41d4-a716-446655440000 failed",
                "request <uuid> failed",
            ),
            (
                "commit deadbeef12 pushed, sha 0x7fff5fbff8ac, num 0x12345678",
                "commit <hex> pushed, sha <hex>, num <hex>",
            ),
            (
                "took 12.5ms after 3 retries",
                "took <n>ms after <n> retries",
            ),
            (
                "  lots   of\twhitespace \n here ",
                "lots of whitespace here",
            ),
            (
                "accepted feedface deadbeefcafe words stay",
                "accepted feedface deadbeefcafe words stay",
            ),
            ("id 12345678901 is numeric", "id <n> is numeric"),
            ("backup 2026-12-16 done", "backup <ts> done"),
            ("2026-12-16 10:00:00,123 ERROR x", "<ts> ERROR x"),
            ("2026-12-16T10:00:00+05:30 boot", "<ts> boot"),
            ("2026-12-16T10:00Z short", "<ts> short"),
            (
                "GET /users/981/orders/7 took 0.25s",
                "GET /users/<n>/orders/<n> took <n>s",
            ),
            (
                "worker-3 on host 192.168.1.20 ready",
                "worker-<n> on host <ip> ready",
            ),
            ("pid=4121 port=8080", "pid=<n> port=<n>"),
            ("", ""),
            ("   ", ""),
            (
                "plain text without variables",
                "plain text without variables",
            ),
            ("日本語 1 ログ", "日本語 <n> ログ"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_message(input), expected, "input {input:?}");
            assert_eq!(
                normalize_message(expected),
                expected,
                "normalizing twice changes nothing: {expected:?}"
            );
        }
    }

    #[test]
    fn repeats_of_one_event_normalize_equal() {
        let a = "Timeout calling 10.1.2.3:443 after 5000ms (request 3f2b1c4d-0000-4000-8000-00000000abcd)";
        let b = "Timeout calling 10.9.8.7:443 after 30000ms (request 9e8d7c6b-1111-4111-9111-11111111ffff)";
        assert_eq!(normalize_message(a), normalize_message(b));
        assert_eq!(
            normalize_message(a),
            "Timeout calling <ip> after <n>ms (request <uuid>)"
        );
    }

    #[test]
    fn normalize_cuts_at_512_bytes_on_a_char_boundary() {
        let long = format!("a{}", "é".repeat(600));
        let out = normalize_message(&long);
        assert_eq!(out.len(), 511, "1 + 255 two-byte chars");
        assert!(out.ends_with('é'));

        let ascii = "word ".repeat(200);
        let out = normalize_message(&ascii);
        assert!(out.len() <= MAX_NORMALIZED_BYTES);
        assert!(!out.ends_with(' '), "no trailing space after the cut");
    }

    #[test]
    fn xxh3_is_the_standard_algorithm() {
        // Published XXH3-64 value of the empty input with seed 0.
        assert_eq!(xxhash_rust::xxh3::xxh3_64(b""), 0x2D06_8005_38D3_94C2);
    }

    #[test]
    fn dedup_id_golden_values() {
        // These values are stored on disk. If this test fails, the storage
        // format changed: fix the code, do not update the numbers.
        let cases: [(&str, LogLevel, &str, u64); 4] = [
            ("api", LogLevel::Error, "connection refused", GOLDEN[0]),
            (
                "api",
                LogLevel::Error,
                "User 42 logged in from 10.0.0.12:5432 at 2026-12-16T10:00:00Z",
                GOLDEN[1],
            ),
            ("db", LogLevel::Warn, "slow query took 1200ms", GOLDEN[2]),
            ("服务", LogLevel::Info, "", GOLDEN[3]),
        ];
        for (service, level, message, expected) in cases {
            assert_eq!(
                dedup_id(service, level, message),
                expected,
                "dedup_id({service:?}, {level:?}, {message:?})"
            );
        }
    }

    // Cross-checked with the reference C tool: printf 'api\x1fError\x1fconnection refused' | xxhsum -H3
    const GOLDEN: [u64; 4] = [
        0x96FA_639A_3D51_27CF,
        0xC69B_C0A5_48E9_9EB4,
        0x8F53_294B_EC25_D2A5,
        0x347A_B87A_CC4A_F7A5,
    ];

    #[test]
    fn dedup_id_groups_repeats_and_separates_the_rest() {
        let a = dedup_id("api", LogLevel::Error, "user 1 failed from 10.0.0.1");
        let b = dedup_id("api", LogLevel::Error, "user 22 failed from 10.0.0.99");
        assert_eq!(a, b, "repeats of one event share an id");
        assert_ne!(
            a,
            dedup_id("web", LogLevel::Error, "user 1 failed from 10.0.0.1")
        );
        assert_ne!(
            a,
            dedup_id("api", LogLevel::Warn, "user 1 failed from 10.0.0.1")
        );
        assert_ne!(
            a,
            dedup_id("api", LogLevel::Error, "user 1 passed from 10.0.0.1")
        );
        // The separator keeps service and message apart.
        assert_ne!(
            dedup_id("ab", LogLevel::Info, "c"),
            dedup_id("a", LogLevel::Info, "bc")
        );
    }

    #[test]
    fn point_id_golden_values() {
        // Stored on disk. Cross-checked with the reference C tool:
        // printf '\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10' | xxhsum -H3
        let id = Uuid::from_bytes([
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
            0x0f, 0x10,
        ]);
        assert_eq!(point_id_for_log(id), POINT_GOLDEN[0]);
        let parsed = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        assert_eq!(point_id_for_log(parsed), POINT_GOLDEN[1]);
        assert_eq!(point_id_for_log(Uuid::nil()), POINT_GOLDEN[2]);
        // Two UUIDs that share their first 8 bytes still get different ids.
        let mut other = *id.as_bytes();
        other[15] ^= 1;
        assert_ne!(
            point_id_for_log(id),
            point_id_for_log(Uuid::from_bytes(other))
        );
    }

    const POINT_GOLDEN: [u64; 3] = [
        0xEB5A_EB9A_3245_0F6A,
        0xF25F_3467_EB84_D6E6,
        0xD0A6_6A65_C752_8968,
    ];

    #[test]
    fn embed_state_strings() {
        assert_eq!(EmbedState::Loading.as_str(), "loading");
        assert_eq!(EmbedState::Ready.as_str(), "ready");
        let failed = EmbedState::Failed("no network".into());
        assert_eq!(failed.as_str(), "failed");
        assert_eq!(failed.error(), Some("no network"));
        assert_eq!(EmbedState::Ready.error(), None);
    }

    #[tokio::test]
    async fn unloaded_model_is_not_ready_and_batch_waits() {
        let e = Embedder::unloaded();
        assert_eq!(e.state(), EmbedState::Loading);
        assert!(matches!(
            e.embed_query("x").await,
            Err(EmbedError::NotReady)
        ));
        e.state
            .send_replace(EmbedState::Failed("download failed".into()));
        match e.embed_query("x").await {
            Err(EmbedError::LoadFailed(msg)) => assert_eq!(msg, "download failed"),
            other => panic!("expected LoadFailed, got {other:?}"),
        }
        let waited =
            tokio::time::timeout(Duration::from_millis(100), e.embed_batch(vec!["x".into()])).await;
        assert!(
            waited.is_err(),
            "embed_batch waits while the model is missing"
        );
        assert!(e.embed_batch(Vec::new()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn fake_vectors_are_deterministic_unit_vectors() {
        let e = Embedder::fake();
        assert_eq!(e.state(), EmbedState::Ready);
        let a = e.embed_query("connection refused by db").await.unwrap();
        let again = e.embed_query("connection refused by db").await.unwrap();
        assert_eq!(a.len(), DIM);
        assert_eq!(a, again, "deterministic");
        let norm = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "unit length, got {norm}");

        let cos = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(a, b)| a * b).sum::<f32>();
        let similar = e.embed_query("connection refused by cache").await.unwrap();
        let other = e.embed_query("payment declined for order").await.unwrap();
        assert!(
            cos(&a, &similar) > cos(&a, &other) + 0.3,
            "shared words make vectors closer"
        );

        let empty = e.embed_query("").await.unwrap();
        assert_eq!(empty.len(), DIM);
    }

    #[tokio::test]
    async fn fake_batch_matches_queries_in_order() {
        let e = Embedder::fake();
        let texts: Vec<String> = (0..150).map(|i| format!("message {i} word{i}")).collect();
        let batch = e.embed_batch(texts.clone()).await.unwrap();
        assert_eq!(batch.len(), 150);
        for (text, v) in texts.iter().zip(&batch) {
            assert_eq!(v, &e.embed_query(text).await.unwrap());
        }
    }

    #[tokio::test]
    async fn fake_state_drives_errors_and_waiting() {
        let e = Embedder::fake();
        e.fake_set_state(EmbedState::Loading);
        assert!(matches!(
            e.embed_query("x").await,
            Err(EmbedError::NotReady)
        ));
        e.fake_set_state(EmbedState::Failed("offline".into()));
        assert!(matches!(
            e.embed_query("x").await,
            Err(EmbedError::LoadFailed(_))
        ));

        let waiter = {
            let e = e.clone();
            tokio::spawn(async move { e.embed_batch(vec!["a".into(), "b".into()]).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "embed_batch waits until ready");
        e.fake_set_state(EmbedState::Ready);
        let out = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("finishes once ready")
            .unwrap()
            .unwrap();
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn fake_set_state_ignores_real_embedders() {
        let e = Embedder::unloaded();
        e.fake_set_state(EmbedState::Ready);
        assert_eq!(e.state(), EmbedState::Loading);
    }

    #[test]
    fn load_loop_survives_a_panicking_loader_and_stops_when_dropped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::Instant;

        let embedder = Arc::new(Embedder::unloaded());
        let calls = Arc::new(AtomicUsize::new(0));
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let loader = {
            let calls = calls.clone();
            move || -> Result<TextEmbedding, String> {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    panic!("boom in loader");
                }
                // Later attempts wait for the test, so it can see each state.
                match go_rx.recv() {
                    Ok(()) => Err(format!("attempt {n} failed")),
                    Err(_) => Err("test finished".into()),
                }
            }
        };
        let weak = Arc::downgrade(&embedder);
        let handle = std::thread::spawn(move || load_loop(weak, loader, Duration::from_millis(5)));

        let wait_for = |pred: &dyn Fn(&EmbedState) -> bool, what: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !pred(&embedder.state()) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait_for(
            &|s| s.error() == Some("model loader panicked: boom in loader"),
            "the panic to become Failed",
        );
        go_tx.send(()).unwrap();
        wait_for(
            &|s| s.error() == Some("attempt 1 failed"),
            "the retry after the panic",
        );
        assert!(calls.load(Ordering::SeqCst) >= 2, "retried after the panic");

        drop(embedder);
        drop(go_tx);
        handle
            .join()
            .expect("load_loop thread ends once the embedder is dropped");
    }
}
