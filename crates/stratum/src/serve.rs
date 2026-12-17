//! `stratum serve`: Lite all in one process (lite.md sections 2.2, 6.4, 6.5).
//!
//! Startup order: data directory and SQLite store, embedding model (in the
//! background), ingest queue and worker, API state, anomaly runner, Docker
//! collector, maintenance, and the HTTP server last.
//!
//! Shutdown (one token, cancelled by SIGTERM or Ctrl+C), within 28 s:
//! HTTP stops taking connections and in-flight requests get up to 15 s
//! while the collector hands over its last lines and saves checkpoints;
//! then the ingest worker drains the queue into the store (up to 10 s) and
//! gives embedding 5 s, with its own deadline; the anomaly runner and
//! maintenance stop; finally the SQLite store is closed (checkpoint,
//! optimize).
//!
//! While running, the ingest worker is watched: if it ends (an error or a
//! panic), `serve` shuts down and returns an error, so the process exits
//! non-zero and Docker restarts it. An anomaly runner or collector that
//! ends early shows in `/api/status` instead.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Request;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::get;
use logai_anomaly::config::load_config;
use logai_anomaly::{AnomalyConfig, AnomalyDetector, AnomalyRunner};
use logai_api::{AppState, DeploymentMode, protected_routes};
use logai_collector::{Collector, StatusHandle};
use logai_embed::Embedder;
use logai_pipeline::{
    CancellationToken, ChannelSink, HTTP_SINK_WAIT, IngestConfig, IngestWorker, ingest_channel,
};
use logai_rag::{JevClient, LlmProvider, OllamaClient, OllamaStatus, RagConfig, RagEngine};
use logai_store::{LogStore, VectorStore};
use logai_store_lite::{MaintenancePolicy, SqliteConfig, SqliteStore};
use tokio::net::TcpListener;
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{error, info, warn};

use crate::auth::Guard;
use crate::config::{
    AnomalySource, BUNDLED_ANOMALY_CONFIG, CollectSwitch, DATA_DIR_ANOMALY_CONFIG, ServeConfig,
};
use crate::status::{StatusState, TaskHealth, WatchedTask};
use crate::web::Web;
use crate::{BoxError, auth, status, web};

/// Shutdown budget for HTTP, the collector, the anomaly runner and
/// maintenance, from the signal.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(25);
/// How long the ingest worker may drain after it is told to stop: its own
/// store drain (10 s) and embedding grace (5 s, plus 1 s to stop), plus a
/// margin. Never past [`SHUTDOWN_HARD_LIMIT`].
pub const WORKER_GRACE: Duration = Duration::from_secs(17);
/// Nothing runs later than this after the signal (Compose waits 30 s
/// before it kills the container).
pub const SHUTDOWN_HARD_LIMIT: Duration = Duration::from_secs(28);
/// How long in-flight HTTP requests may run after the signal.
pub const HTTP_GRACE: Duration = Duration::from_secs(15);
/// Texts per embedding call in Lite. The model's working memory grows with
/// the batch (padded to its longest text), and the runtime keeps that memory
/// afterwards, so a smaller batch keeps memory low after a burst such as the
/// first collector backfill. Measured RSS peak on a first start with a large
/// backfill: about 490 MB with 64 texts, see lite.md "As built (P6b)".
pub const LITE_EMBED_BATCH: usize = 16;
/// How often maintenance (retention, vector cap, vacuum) runs.
pub const MAINTENANCE_EVERY: Duration = Duration::from_secs(3600);

/// Rules used when neither `ANOMALY_CONFIG`, the data directory nor the
/// bundled `config/anomaly-rules.toml` provides any (for example a binary
/// started outside the image). Same as the bundled default rule.
pub const BUILTIN_ANOMALY_RULES: &str = r#"
check_interval_seconds = 60

[[rules]]
name = "Error Spike"
enabled = true
services = ["*"]

[rules.detection]
type = "statistical"
metric = "error_count"
sensitivity = "medium"
baseline_window_minutes = 60

[rules.alert]
severity = "warning"
cooldown_minutes = 10
"#;

type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Parts that tests replace. `Default` is the production setup.
#[derive(Default)]
pub struct Overrides {
    /// Instead of loading the real model (tests: `Embedder::fake()`).
    pub embedder: Option<Arc<Embedder>>,
    /// Instead of the SQLite store in the data directory. Maintenance and
    /// `db_bytes` are off then.
    pub stores: Option<(Arc<dyn LogStore>, Arc<dyn VectorStore>)>,
    /// Instead of `RagConfig::from_env()`; also turns off Jev and the
    /// startup Ollama check.
    pub rag: Option<RagConfig>,
    /// Instead of `IngestConfig::lite()` (the dedup setting still comes
    /// from the config).
    pub ingest: Option<IngestConfig>,
    /// An already bound listener instead of binding `0.0.0.0:PORT`.
    pub listener: Option<TcpListener>,
    /// Where the notifier variables (`STRATUM_NTFY_URL`, ...) are read
    /// from, instead of the process environment.
    pub notifier_env: Option<EnvLookup>,
}

/// Runs until `shutdown` is cancelled, then shuts down in order. Returns an
/// error when startup fails or when acknowledged logs could not be stored.
pub async fn serve(
    cfg: ServeConfig,
    overrides: Overrides,
    shutdown: CancellationToken,
) -> Result<(), BoxError> {
    let started = Instant::now();
    let Overrides {
        embedder,
        stores,
        rag,
        ingest,
        listener,
        notifier_env,
    } = overrides;

    // 1. Data directory and store.
    std::fs::create_dir_all(&cfg.data_dir).map_err(|e| {
        format!(
            "cannot create the data directory {}: {e}",
            cfg.data_dir.display()
        )
    })?;
    let (logs, vectors, sqlite) = match stores {
        Some((logs, vectors)) => (logs, vectors, None),
        None => {
            let path = cfg.db_path();
            info!(path = %path.display(), "Opening the SQLite store");
            let store = SqliteStore::open(SqliteConfig {
                store_raw: cfg.store_raw,
                ..SqliteConfig::new(path.clone())
            })
            .await
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
            let logs: Arc<dyn LogStore> = store.clone();
            let vectors: Arc<dyn VectorStore> = store.clone();
            (logs, vectors, Some(store))
        }
    };
    LogStore::ensure_ready(logs.as_ref()).await?;
    VectorStore::ensure_ready(vectors.as_ref()).await?;

    // Rules and notifiers are checked now, before anything runs, so a bad
    // entry stops startup cleanly. The runner starts at step 5.
    let notifier_env: EnvLookup =
        notifier_env.unwrap_or_else(|| Arc::new(|name: &str| std::env::var(name).ok()));
    let mut runner = match build_anomaly_runner(&cfg, logs.clone(), notifier_env.as_ref()) {
        Ok(r) => r,
        Err(e) => {
            if let Some(store) = &sqlite {
                let _ = store.close().await;
            }
            return Err(e);
        }
    };

    // 2. Embedding model, in the background.
    let embedder = match embedder {
        Some(e) => e,
        None => {
            if let Err(e) = std::fs::create_dir_all(&cfg.model_cache_dir) {
                warn!(dir = %cfg.model_cache_dir.display(), error = %e, "Cannot create the model folder");
            }
            info!(dir = %cfg.model_cache_dir.display(), "Loading the embedding model in the background (downloaded once, about 90 MB)");
            Embedder::spawn_load(Some(cfg.model_cache_dir.clone()))
        }
    };

    // 3. Queue and ingest worker. The worker has its own token: it starts
    // draining only after HTTP and the collector have stopped sending.
    let (tx, rx) = ingest_channel(cfg.queue_capacity);
    let ingest_cfg = IngestConfig {
        dedup: cfg.embed_dedup,
        ..ingest.unwrap_or_else(|| IngestConfig {
            embed_batch: LITE_EMBED_BATCH,
            ..IngestConfig::lite()
        })
    };
    let worker = IngestWorker::new(logs.clone(), vectors.clone(), embedder.clone(), ingest_cfg);
    let metrics = worker.metrics();
    let metrics_probe = metrics.clone();
    let worker_stop = CancellationToken::new();
    let mut worker_task = tokio::spawn(worker.run(rx, worker_stop.clone()));

    // 4. API state.
    let http_sink = ChannelSink::new(tx.clone(), Some(HTTP_SINK_WAIT));
    let (rag_config, jev) = match rag {
        Some(rag) => (rag, None),
        None => {
            let rag = RagConfig::from_env();
            if LlmProvider::defaulted_despite_groq_key(
                std::env::var("LLM_PROVIDER").ok().as_deref(),
                std::env::var("GROQ_API_KEY").ok().as_deref(),
            ) {
                warn!(
                    "LLM_PROVIDER is not set, so Stratum uses Ollama. A GROQ_API_KEY is configured: \
                     to use Groq, set LLM_PROVIDER=groq and restart."
                );
            }
            if rag.provider == LlmProvider::Ollama {
                let client = OllamaClient::new(&rag.ollama_url, &rag.ollama_model);
                tokio::spawn(check_ollama_at_startup(client));
            }
            let jev = JevClient::from_env().ok();
            (rag, jev)
        }
    };
    info!(
        provider = rag_config.provider.as_str(),
        model = %rag_config.active_model(),
        "LLM for chat"
    );
    let app_state = Arc::new(AppState::new(
        DeploymentMode::Lite,
        logs.clone(),
        vectors.clone(),
        Arc::new(http_sink.clone()),
        embedder.clone(),
        RagEngine::new(rag_config),
        jev,
    ));

    // 5. Anomaly runner on the same store.
    let tasks = Arc::new(TaskHealth::default());
    let runner_token = shutdown.clone();
    let runner_task = spawn_watched(
        WatchedTask::Anomaly,
        tasks.clone(),
        shutdown.clone(),
        async move {
            runner
                .run_until(runner_token.cancelled_owned())
                .await
                .map_err(|e| {
                    error!(error = %e, "Anomaly runner stopped");
                    e.to_string()
                })
        },
    );

    // 6. Docker collector.
    let (collector_status, collector_task) = start_collector(
        &cfg,
        ChannelSink::new(tx.clone(), None),
        &shutdown,
        tasks.clone(),
    )
    .await;
    // Only the sinks hold the queue's sender from here on.
    drop(tx);

    // 7. Maintenance now and every hour (in the background, so a large
    // first cleanup does not delay the HTTP server).
    let maintenance_task = sqlite.clone().map(|store| {
        let policy = MaintenancePolicy {
            retention: chrono::Duration::days(i64::from(cfg.retention_days)),
            vector_cap: cfg.vector_max,
            ..MaintenancePolicy::default()
        };
        tokio::spawn(maintenance_loop(store, policy, shutdown.clone()))
    });

    // 8. HTTP server, last.
    let guard = Arc::new(Guard::new(cfg.api_key.clone(), cfg.allowed_hosts.clone()));
    log_auth_mode(&guard, &cfg);
    let web = Web::new(&cfg.web_dir);
    if web.has_files() {
        info!(dir = %cfg.web_dir.display(), "Serving the dashboard");
    } else {
        warn!(dir = %cfg.web_dir.display(), "Dashboard files not found; only the API is served (set STRATUM_WEB_DIR)");
    }
    let queue_probe = http_sink.clone();
    let status_state = Arc::new(StatusState {
        started,
        embedder: embedder.clone(),
        queue: http_sink,
        metrics,
        collector: collector_status,
        sqlite: sqlite.clone(),
        vectors: vectors.clone(),
        retention_days: cfg.retention_days,
        vector_cap: cfg.vector_max,
        tasks,
    });
    let app = router(app_state, status_state, guard, web);
    let listener = match listener {
        Some(l) => Ok(l),
        None => {
            let addr = SocketAddr::new(cfg.bind, cfg.port);
            TcpListener::bind(addr)
                .await
                .map_err(|e| format!("cannot listen on {addr}: {e}"))
        }
    };
    let mut result: Result<(), BoxError> = Ok(());
    let mut server_task = match listener {
        Ok(listener) => {
            let local = listener.local_addr().ok();
            info!(addr = ?local, "Stratum Lite is ready: dashboard and API on one port");
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.clone().cancelled_owned());
            Some(tokio::spawn(async move { server.await }))
        }
        Err(e) => {
            // Stop everything started above in the usual order.
            error!("{e}");
            result = Err(e.into());
            shutdown.cancel();
            None
        }
    };

    // Run until the signal, or until the server or the ingest worker dies
    // on its own (then shut down and exit non-zero, so Docker restarts us).
    let mut worker_ended_early = false;
    tokio::select! {
        r = async { server_task.as_mut().expect("checked by the guard").await }, if server_task.is_some() => {
            server_task = None;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => error!(error = %e, "HTTP server failed"),
                Err(e) => error!(error = %e, "HTTP server task failed"),
            }
            shutdown.cancel();
        }
        r = &mut worker_task => {
            worker_ended_early = true;
            let why = match r {
                Ok(Ok(())) => "it returned".to_string(),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
            error!(reason = %why, "The ingest worker stopped while Stratum was running; shutting down so the container restarts");
            if result.is_ok() {
                result = Err(format!("the ingest worker stopped unexpectedly: {why}").into());
            }
            shutdown.cancel();
        }
        _ = shutdown.cancelled() => {}
    }
    info!("Shutting down");
    let signal_at = tokio::time::Instant::now();
    let deadline = signal_at + SHUTDOWN_BUDGET;
    let hard_deadline = signal_at + SHUTDOWN_HARD_LIMIT;

    // 1 and 2. HTTP and collector stop together.
    let http_wait = async {
        let Some(task) = server_task.as_mut() else {
            return;
        };
        if tokio::time::timeout(HTTP_GRACE, &mut *task).await.is_err() {
            warn!("Requests still running after 15 s were cut off");
            task.abort();
        }
    };
    let collector_wait = async {
        if let Some(task) = collector_task {
            wait_until(task, deadline, "Docker collector").await;
        }
    };
    tokio::join!(http_wait, collector_wait);

    // 3. Ingest worker drains the queue, with its own deadline.
    if !worker_ended_early {
        worker_stop.cancel();
        let worker_deadline = (tokio::time::Instant::now() + WORKER_GRACE).min(hard_deadline);
        let drained: Result<(), BoxError> = match tokio::time::timeout_at(
            worker_deadline,
            &mut worker_task,
        )
        .await
        {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => {
                error!(error = %e, "Ingest worker stopped with logs not stored");
                Err(e.into())
            }
            Ok(Err(e)) => {
                error!(error = %e, "Ingest worker task failed");
                Err(e.into())
            }
            Err(_) => {
                worker_task.abort();
                let m = metrics_probe.snapshot();
                match unstored(m.received, m.stored, m.store_dropped, queue_probe.queued()) {
                    0 => {
                        warn!(
                            "Ingest worker did not finish in time, but every received log is stored; only vectors (best effort) were cut off"
                        );
                        Ok(())
                    }
                    lost => {
                        error!(
                            lost,
                            "Ingest worker did not finish within the shutdown time; these logs were not stored"
                        );
                        Err(
                            format!("ingest drain did not finish in time: {lost} logs not stored")
                                .into(),
                        )
                    }
                }
            }
        };
        if result.is_ok() {
            result = drained;
        }
    }
    let deadline = deadline.max(tokio::time::Instant::now() + Duration::from_secs(1));

    // 4. Anomaly runner and maintenance (both stop on the same token).
    wait_until(runner_task, deadline, "Anomaly runner").await;
    if let Some(task) = maintenance_task {
        wait_until(task, deadline, "Maintenance").await;
    }

    // 5. Close the store.
    if let Some(store) = sqlite {
        match store.close().await {
            Ok(()) => info!("SQLite store closed"),
            Err(e) => {
                error!(error = %e, "Closing the SQLite store failed");
                if result.is_ok() {
                    result = Err(e.into());
                }
            }
        }
    }
    if result.is_ok() {
        info!("Stratum shut down cleanly");
    }
    result
}

/// Every route behind the guard: `/health`, the API, `/api/status`, and the
/// static dashboard as the fallback.
pub fn router(
    app_state: Arc<AppState>,
    status_state: Arc<StatusState>,
    guard: Arc<Guard>,
    web: Web,
) -> Router {
    let api = protected_routes().with_state(app_state);
    let status_routes = Router::new()
        .route("/api/status", get(status::get_status))
        .with_state(status_state);
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(api)
        .merge(status_routes)
        .fallback(move |req: Request| {
            let web = web.clone();
            async move { web.handle(req).await }
        })
        .layer(from_fn(web::cache_headers))
        .layer(from_fn_with_state(guard, auth::guard))
}

async fn wait_until<T>(task: JoinHandle<T>, deadline: tokio::time::Instant, what: &str) {
    let abort = task.abort_handle();
    if tokio::time::timeout_at(deadline, task).await.is_err() {
        warn!("{what} did not stop within the shutdown time");
        abort.abort();
    }
}

/// Received logs that are neither stored nor counted as dropped, plus what
/// is still in the queue: what a cut-off drain loses.
pub fn unstored(received: u64, stored: u64, store_dropped: u64, queued: usize) -> u64 {
    received
        .saturating_sub(stored)
        .saturating_sub(store_dropped)
        .saturating_add(queued as u64)
}

/// Aborts the task when dropped.
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawns `fut` and records in `tasks` when it ends before shutdown (an
/// error, a panic, or an early return). Aborting the returned handle also
/// aborts `fut`.
fn spawn_watched<F>(
    which: WatchedTask,
    tasks: Arc<TaskHealth>,
    shutdown: CancellationToken,
    fut: F,
) -> JoinHandle<()>
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let inner = tokio::spawn(fut);
    let guard = AbortOnDrop(inner.abort_handle());
    tokio::spawn(async move {
        let _guard = guard;
        let why = match inner.await {
            Ok(Ok(())) => "stopped unexpectedly".to_string(),
            Ok(Err(e)) => e,
            Err(e) if e.is_panic() => {
                let why = format!("panicked: {}", panic_message(e.into_panic()));
                error!(task = ?which, reason = %why, "Background task panicked");
                why
            }
            Err(e) => e.to_string(),
        };
        if !shutdown.is_cancelled() {
            warn!(task = ?which, reason = %why, "Background task ended while Stratum keeps running; see /api/status");
            tasks.mark_ended(which, why);
        }
    })
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

fn log_auth_mode(guard: &Guard, cfg: &ServeConfig) {
    if guard.auth_enabled() {
        info!(
            "API key authentication ENABLED: browsers log in with any user name and the key as password; scripts send X-API-Key"
        );
        if guard.key_is_short() {
            warn!(
                "LOGAI_API_KEY is shorter than {} characters. A wrong key never locks out the right one, so a short key can be guessed; use a long random key (for example: openssl rand -hex 24).",
                auth::MIN_KEY_LEN
            );
        }
    } else {
        warn!(
            "API key authentication DISABLED (set LOGAI_API_KEY to enable): anyone who can reach this port can read and send logs"
        );
    }
    if cfg.allowed_hosts.is_empty() {
        info!(
            "STRATUM_ALLOWED_HOSTS is empty: only IP addresses, localhost, single-label names and local names (.lan, .local, .home, .home.arpa, .internal, .localdomain) are served. Add any other name you open Stratum with to STRATUM_ALLOWED_HOSTS."
        );
    } else {
        info!(hosts = ?cfg.allowed_hosts, "Host names allowed (plus IP addresses, localhost and local names)");
    }
}

/// Finds the rules file, applies the notifier variables and checks every
/// notifier, so a bad entry stops startup.
fn build_anomaly_runner(
    cfg: &ServeConfig,
    store: Arc<dyn LogStore>,
    env: &(dyn Fn(&str) -> Option<String> + Send + Sync),
) -> Result<AnomalyRunner, BoxError> {
    let (mut config, source) = load_anomaly_config(cfg)?;
    info!(source = %source, rules = config.rules.len(), "Anomaly rules loaded");

    let from_env = config
        .apply_env_overrides_from(env)
        .map_err(|e| format!("invalid notifier environment variables: {e}"))?;
    if from_env.slack {
        info!("Slack notifications enabled (SLACK_WEBHOOK_URL)");
    }
    for (set, kind, variable) in [
        (from_env.ntfy, "ntfy", "STRATUM_NTFY_URL"),
        (from_env.discord, "discord", "STRATUM_DISCORD_WEBHOOK_URL"),
        (from_env.gotify, "gotify", "STRATUM_GOTIFY_URL"),
        (from_env.webhook, "webhook", "STRATUM_WEBHOOK_URL"),
    ] {
        if set {
            info!(
                notifier_kind = kind,
                variable, "Notifier configured from the environment"
            );
        }
    }
    let notifiers = logai_anomaly::notify::try_build_notifiers(&config)
        .map_err(|e| format!("invalid notifier configuration: {e}"))?;
    if notifiers.is_empty() {
        info!(
            "No notifiers configured; anomaly alerts are only logged (set STRATUM_NTFY_URL, STRATUM_DISCORD_WEBHOOK_URL, STRATUM_GOTIFY_URL + STRATUM_GOTIFY_TOKEN, STRATUM_WEBHOOK_URL or SLACK_WEBHOOK_URL)"
        );
    }
    for n in &notifiers {
        info!(
            notifier_kind = n.kind(),
            notifier_name = n.name(),
            min_severity = n.min_severity().as_str(),
            "Notifier enabled"
        );
    }
    Ok(AnomalyRunner::with_parts(
        config,
        AnomalyDetector::new(store),
        notifiers,
    ))
}

/// `ANOMALY_CONFIG` if set (must exist), else `<data_dir>/anomaly-rules.toml`
/// if present, else the bundled `config/anomaly-rules.toml`, else the
/// built-in rules.
fn load_anomaly_config(cfg: &ServeConfig) -> Result<(AnomalyConfig, String), BoxError> {
    let load = |path: &Path| -> Result<(AnomalyConfig, String), BoxError> {
        let config = load_config(path)
            .map_err(|e| format!("cannot load anomaly rules from {}: {e}", path.display()))?;
        Ok((config, path.display().to_string()))
    };
    match &cfg.anomaly {
        AnomalySource::Explicit(path) => load(path),
        AnomalySource::Default => {
            let in_data_dir = cfg.data_dir.join(DATA_DIR_ANOMALY_CONFIG);
            if in_data_dir.is_file() {
                return load(&in_data_dir);
            }
            let bundled = PathBuf::from(BUNDLED_ANOMALY_CONFIG);
            if bundled.is_file() {
                return load(&bundled);
            }
            let config: AnomalyConfig = toml::from_str(BUILTIN_ANOMALY_RULES)?;
            Ok((config, "built-in default rules".to_string()))
        }
    }
}

/// Starts the collector when `STRATUM_COLLECT` and the Docker endpoint say so.
async fn start_collector(
    cfg: &ServeConfig,
    sink: ChannelSink,
    shutdown: &CancellationToken,
    tasks: Arc<TaskHealth>,
) -> (Option<StatusHandle>, Option<JoinHandle<()>>) {
    let host = cfg
        .collector
        .effective_docker_host(std::env::var("DOCKER_HOST").ok().filter(|v| !v.is_empty()));
    match cfg.collect {
        CollectSwitch::Off => {
            info!("Docker collector off (STRATUM_COLLECT=off)");
            return (None, None);
        }
        CollectSwitch::Auto => {
            if let Err(why) = probe_docker(&host).await {
                info!(
                    docker_host = %host,
                    reason = %why,
                    "Docker collector off: the Docker endpoint cannot be opened. Mount /var/run/docker.sock; if it is mounted, the app user (uid 10001) may lack permission to read and write it. Or set STRATUM_COLLECT=on to keep retrying"
                );
                return (None, None);
            }
        }
        CollectSwitch::On => {}
    }
    let collector = Collector::new(
        cfg.collector.collector_config(&cfg.data_dir),
        Arc::new(sink),
    );
    let status = collector.status();
    info!(docker_host = %host, mode = ?cfg.collector.mode, "Docker collector on");
    let token = shutdown.clone();
    let task = spawn_watched(
        WatchedTask::Collector,
        tasks,
        shutdown.clone(),
        async move {
            collector.run(token).await.map_err(|e| {
                error!(error = %e, "Docker collector stopped");
                e.to_string()
            })
        },
    );
    (Some(status), Some(task))
}

/// True when something accepts a connection at the Docker endpoint within
/// 2 s. Endpoints this check cannot open (TLS, named pipes) count as
/// reachable and are left to the collector.
pub async fn docker_reachable(host: &str) -> bool {
    probe_docker(host).await.is_ok()
}

/// Like [`docker_reachable`], with the reason when the endpoint cannot be
/// opened (for example a socket the app user has no permission for).
pub async fn probe_docker(host: &str) -> Result<(), String> {
    const PROBE: Duration = Duration::from_secs(2);
    let host = host.trim();
    let unix_path = host
        .strip_prefix("unix://")
        .or_else(|| host.starts_with('/').then_some(host));
    if let Some(path) = unix_path {
        #[cfg(unix)]
        {
            return match tokio::time::timeout(PROBE, tokio::net::UnixStream::connect(path)).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(format!(
                    "permission denied on {path}: the socket is there but this user cannot open it"
                )),
                Ok(Err(e)) => Err(format!("{path}: {e}")),
                Err(_) => Err(format!("{path}: no answer within 2 s")),
            };
        }
        #[cfg(not(unix))]
        {
            return Err(format!("{path}: unix sockets are not supported here"));
        }
    }
    let addr = host
        .strip_prefix("tcp://")
        .or_else(|| host.strip_prefix("http://"));
    if let Some(addr) = addr {
        let addr = addr.trim_end_matches('/');
        return match tokio::time::timeout(PROBE, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(format!("{addr}: {e}")),
            Err(_) => Err(format!("{addr}: no answer within 2 s")),
        };
    }
    Ok(())
}

async fn maintenance_loop(
    store: Arc<SqliteStore>,
    policy: MaintenancePolicy,
    shutdown: CancellationToken,
) {
    let mut tick = tokio::time::interval(MAINTENANCE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let run = store.maintenance(&policy);
        let report = tokio::select! {
            _ = shutdown.cancelled() => return,
            r = run => r,
        };
        match report {
            Ok(r) => {
                if r.logs_deleted + r.vectors_deleted + r.vectors_evicted + r.pages_freed > 0 {
                    info!(
                        logs_deleted = r.logs_deleted,
                        vectors_deleted = r.vectors_deleted,
                        vectors_evicted = r.vectors_evicted,
                        vectors_moved = r.vectors_moved,
                        pages_freed = r.pages_freed,
                        "Maintenance done"
                    );
                }
            }
            Err(e) => warn!(error = %e, "Maintenance failed; retrying in an hour"),
        }
    }
}

/// A quick look at Ollama so a missing server or model shows up in the logs
/// right away, not on the first chat. Never fails startup; retries for
/// about 30 seconds while Ollama is not reachable.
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
                    "{msg} Stratum keeps running; chat answers with HTTP 503 until this is fixed."
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::unstored;

    #[test]
    fn a_cut_off_drain_reports_loss_only_for_logs_not_stored() {
        // Everything stored, only embeddings were pending: no loss.
        assert_eq!(unstored(5_000, 5_000, 0, 0), 0);
        // Rows the store rejected earlier were already counted as dropped.
        assert_eq!(unstored(5_000, 4_998, 2, 0), 0);
        // Received but not stored yet, or still in the queue: lost.
        assert_eq!(unstored(5_000, 4_000, 0, 0), 1_000);
        assert_eq!(unstored(5_000, 5_000, 0, 7), 7);
        // Counters read at slightly different moments never underflow.
        assert_eq!(unstored(10, 12, 0, 0), 0);
    }
}
