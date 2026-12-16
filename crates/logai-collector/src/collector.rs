//! The collector: Docker connection, discovery, events and follower
//! supervision.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bollard::Docker;
use bollard::models::ContainerInspectResponse;
use bollard::query_parameters::{EventsOptions, ListContainersOptions};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use logai_core::LogSink;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::batcher::{BatchMsg, Batcher};
use crate::checkpoint::Checkpoints;
use crate::follower::{FollowerCtx, FollowerExit, follow};
use crate::mountinfo::{detect_self_container_id, same_container};
use crate::status::StatusHandle;
use crate::{
    CollectMode, CollectorConfig, CollectorError, DEFAULT_DOCKER_HOST, LABEL_COLLECT,
    LABEL_COMPOSE_SERVICE, LABEL_IGNORE, LABEL_SERVICE,
};

/// Checkpoints are written this often when they changed (and on shutdown and
/// whenever a follower stops).
const CHECKPOINT_SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// Reconnect backoff when Docker cannot be reached.
const RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// A session that lasted this long counts as healthy and resets the backoff.
const STABLE_SESSION: Duration = Duration::from_secs(30);
/// Follower restart backoff after a stream error.
const RESTART_INITIAL: Duration = Duration::from_secs(1);
const RESTART_MAX: Duration = Duration::from_secs(30);
/// Timeout for single Docker calls (version, list, inspect).
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// On shutdown: time for followers to hand over their last lines, then for
/// the batcher to deliver them. Undelivered lines are read again next start.
const FOLLOWER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(10);
/// After `die`, how long a follower may keep reading before it is stopped.
const DIE_GRACE: Duration = Duration::from_secs(2);

/// Follows Docker container logs and sends them to a [`LogSink`].
pub struct Collector {
    cfg: CollectorConfig,
    sink: Arc<dyn LogSink>,
    status: StatusHandle,
}

impl Collector {
    pub fn new(cfg: CollectorConfig, sink: Arc<dyn LogSink>) -> Self {
        Self {
            cfg,
            sink,
            status: StatusHandle::new(),
        }
    }

    /// Live status; stays valid after `run` returns.
    pub fn status(&self) -> StatusHandle {
        self.status.clone()
    }

    /// Runs until `shutdown` is cancelled (returns `Ok`), the sink closes, or
    /// the configuration turns out to be unusable. Docker being unreachable is
    /// not an error: the state becomes `Unavailable` and the collector retries
    /// with backoff up to 60 s.
    ///
    /// On shutdown, followers hand over their last complete and partial lines,
    /// the batcher delivers them (up to 10 s) and checkpoints are saved.
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), CollectorError> {
        let stop = shutdown.child_token();
        let checkpoints = Arc::new(Checkpoints::load(self.cfg.state_file.clone()));
        let sink_closed = Arc::new(AtomicBool::new(false));
        let save_now = Arc::new(Notify::new());

        let mut self_ids: Vec<String> = Vec::new();
        if let Some(id) = self.cfg.self_container_id.as_deref().map(str::trim)
            && !id.is_empty()
        {
            self_ids.push(id.to_ascii_lowercase());
        }
        if let Some(id) = detect_self_container_id() {
            debug!(id = %id, "collector runs in a container; it will not read its own logs");
            self_ids.push(id);
        }

        let (tx, rx) = mpsc::channel(self.cfg.batch_max.max(1) * 2);
        let batcher = tokio::spawn(
            Batcher {
                sink: self.sink.clone(),
                checkpoints: checkpoints.clone(),
                status: self.status.clone(),
                batch_max: self.cfg.batch_max,
                linger: self.cfg.batch_linger,
                stop: stop.clone(),
                sink_closed: sink_closed.clone(),
                save_now: save_now.clone(),
            }
            .run(rx),
        );
        let saver_stop = CancellationToken::new();
        let saver = tokio::spawn(run_saver(
            checkpoints.clone(),
            save_now.clone(),
            saver_stop.clone(),
        ));

        let shared = Shared {
            cfg: self.cfg,
            status: self.status.clone(),
            checkpoints: checkpoints.clone(),
            tx,
            stop: stop.clone(),
            self_ids,
        };
        let result = supervise(&shared).await;
        drop(shared);

        // Every sender is gone once the followers have stopped, so the
        // batcher drains what is left and ends.
        let mut batcher = batcher;
        if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, &mut batcher)
            .await
            .is_err()
        {
            warn!(
                "collector shutdown: the log sink did not take the last lines in time; they will be read again next start"
            );
            batcher.abort();
        }
        saver_stop.cancel();
        let _ = saver.await;
        if let Err(e) = checkpoints.save_if_dirty().await {
            warn!(error = %e, "could not save collector checkpoints");
        }
        self.status.set_containers(0);
        self.status.set_stopped();

        if sink_closed.load(Ordering::SeqCst) {
            return Err(CollectorError::SinkClosed);
        }
        result
    }
}

async fn run_saver(checkpoints: Arc<Checkpoints>, save_now: Arc<Notify>, done: CancellationToken) {
    let mut tick = tokio::time::interval(CHECKPOINT_SAVE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = done.cancelled() => return,
            _ = tick.tick() => {}
            _ = save_now.notified() => {}
        }
        if let Err(e) = checkpoints.save_if_dirty().await {
            warn!(error = %e, "could not save collector checkpoints");
        }
    }
}

/// Things every part of a session needs.
struct Shared {
    cfg: CollectorConfig,
    status: StatusHandle,
    checkpoints: Arc<Checkpoints>,
    tx: mpsc::Sender<BatchMsg>,
    stop: CancellationToken,
    self_ids: Vec<String>,
}

fn docker_host(cfg: &CollectorConfig) -> String {
    let host = cfg
        .docker_host
        .clone()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::env::var("DOCKER_HOST")
                .ok()
                .filter(|h| !h.trim().is_empty())
        })
        .unwrap_or_else(|| DEFAULT_DOCKER_HOST.to_string());
    let host = host.trim().to_string();
    if host.starts_with('/') {
        format!("unix://{host}")
    } else {
        host
    }
}

/// Connect, run a session, and reconnect with backoff whenever Docker goes
/// away. Returns when `stop` is cancelled or the config cannot work.
async fn supervise(shared: &Shared) -> Result<(), CollectorError> {
    let host = docker_host(&shared.cfg);
    let mut backoff = RECONNECT_INITIAL;
    // A failure was warned about and no session has been stable since.
    let mut failing = false;
    // "Reachable again" was logged during this failure streak.
    let mut told_reachable = false;
    loop {
        if shared.stop.is_cancelled() {
            return Ok(());
        }
        let error = match Docker::connect_with_host(&host) {
            Err(bollard::errors::Error::UnsupportedURISchemeError { uri }) => {
                return Err(CollectorError::Config(format!(
                    "unsupported Docker endpoint {uri:?} (use unix:// or tcp://)"
                )));
            }
            Err(e) => e.to_string(),
            Ok(docker) => match tokio::time::timeout(CALL_TIMEOUT, docker.version()).await {
                Err(_) => "Docker did not answer /version in time".to_string(),
                Ok(Err(e)) => e.to_string(),
                Ok(Ok(version)) => {
                    let v = version.version.unwrap_or_default();
                    let api = version.api_version.unwrap_or_default();
                    if !failing {
                        info!(version = %v, api = %api, "connected to Docker");
                    } else if !told_reachable {
                        info!(version = %v, api = %api, "Docker answers again");
                        told_reachable = true;
                    }
                    let started = tokio::time::Instant::now();
                    match Session::new(shared, docker).run().await {
                        Ok(()) => return Ok(()),
                        Err(e) => {
                            // Only a session that stayed up for a while resets
                            // the backoff; one that fails right away (a proxy
                            // that blocks /events, say) keeps backing off.
                            if started.elapsed() >= STABLE_SESSION {
                                backoff = RECONNECT_INITIAL;
                                failing = false;
                                told_reachable = false;
                            }
                            e
                        }
                    }
                }
            },
        };
        shared.status.set_unavailable(error.clone());
        if failing {
            debug!(error = %error, retry_in = ?backoff, "Docker still unavailable");
        } else {
            warn!(error = %error, "Docker is unavailable; the collector keeps retrying");
            failing = true;
            told_reachable = false;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shared.stop.cancelled() => return Ok(()),
        }
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

enum Ctl {
    Event {
        id: String,
        action: String,
    },
    EventsEnded(String),
    Exited {
        id: String,
        generation: u64,
        exit: FollowerExit,
    },
    Restart(String),
}

struct FollowerHandle {
    generation: u64,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    /// Cancelled, waiting for it to hand over its last lines.
    stopping: bool,
    /// A start event came while it was stopping: start again once it is gone.
    restart_after_stop: bool,
}

struct Session<'a> {
    shared: &'a Shared,
    docker: Docker,
    followers: HashMap<String, FollowerHandle>,
    restart_backoff: HashMap<String, Duration>,
    /// Containers whose logging driver cannot be read; skipped until restarted.
    unsupported: HashSet<String>,
    next_generation: u64,
    ctl_tx: mpsc::UnboundedSender<Ctl>,
    ctl_rx: mpsc::UnboundedReceiver<Ctl>,
}

impl<'a> Session<'a> {
    fn new(shared: &'a Shared, docker: Docker) -> Self {
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        Self {
            shared,
            docker,
            followers: HashMap::new(),
            restart_backoff: HashMap::new(),
            unsupported: HashSet::new(),
            next_generation: 0,
            ctl_tx,
            ctl_rx,
        }
    }

    /// Ok when stopped on request, Err(reason) when Docker went away.
    async fn run(mut self) -> Result<(), String> {
        let events = self.subscribe_events();
        let result = self.discover_and_watch().await;
        events.abort();
        self.stop_all().await;
        result
    }

    /// Events first (replaying from one second before now), then the list,
    /// so no container that starts in between is missed. A container seen
    /// both ways is started once.
    fn subscribe_events(&self) -> JoinHandle<()> {
        let since = (Utc::now().timestamp() - 1).to_string();
        let filters = HashMap::from([
            ("type".to_string(), vec!["container".to_string()]),
            (
                "event".to_string(),
                vec![
                    "start".to_string(),
                    "die".to_string(),
                    "destroy".to_string(),
                ],
            ),
        ]);
        let opts = EventsOptions {
            since: Some(since),
            until: None,
            filters: Some(filters),
        };
        let docker = self.docker.clone();
        let ctl = self.ctl_tx.clone();
        tokio::spawn(async move {
            let mut stream = docker.events(Some(opts));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(msg) => {
                        let id = msg.actor.and_then(|a| a.id);
                        if let (Some(id), Some(action)) = (id, msg.action) {
                            let _ = ctl.send(Ctl::Event { id, action });
                        }
                    }
                    Err(e) => {
                        let _ =
                            ctl.send(Ctl::EventsEnded(format!("Docker event stream failed: {e}")));
                        return;
                    }
                }
            }
            let _ = ctl.send(Ctl::EventsEnded("Docker event stream ended".to_string()));
        })
    }

    async fn discover_and_watch(&mut self) -> Result<(), String> {
        // Forget checkpoints of containers that no longer exist.
        let all = self.list(true).await?;
        let existing: HashSet<String> = all.iter().filter_map(|c| c.id.clone()).collect();
        self.shared.checkpoints.retain(&existing);

        let running = self.list(false).await?;
        for c in running {
            if let Some(id) = c.id {
                self.start(&id).await;
            }
        }
        self.shared.status.set_running();

        loop {
            let ctl = tokio::select! {
                biased;
                _ = self.shared.stop.cancelled() => return Ok(()),
                ctl = self.ctl_rx.recv() => ctl,
            };
            // The session holds a sender, so the channel never closes here.
            let Some(ctl) = ctl else { return Ok(()) };
            match ctl {
                Ctl::Event { id, action } => match action.as_str() {
                    "start" => {
                        self.unsupported.remove(&id);
                        self.start(&id).await;
                    }
                    "die" => self.stop_follower(&id, DIE_GRACE),
                    "destroy" => {
                        self.stop_follower(&id, Duration::ZERO);
                        self.unsupported.remove(&id);
                        self.restart_backoff.remove(&id);
                        self.shared.checkpoints.forget(&id);
                    }
                    _ => {}
                },
                Ctl::EventsEnded(reason) => return Err(reason),
                Ctl::Exited {
                    id,
                    generation,
                    exit,
                } => self.on_exit(id, generation, exit).await,
                Ctl::Restart(id) => self.start(&id).await,
            }
        }
    }

    async fn list(&self, all: bool) -> Result<Vec<bollard::models::ContainerSummary>, String> {
        let opts = ListContainersOptions {
            all,
            ..Default::default()
        };
        match tokio::time::timeout(CALL_TIMEOUT, self.docker.list_containers(Some(opts))).await {
            Ok(Ok(list)) => Ok(list),
            Ok(Err(e)) => Err(format!("listing containers failed: {e}")),
            Err(_) => Err("listing containers timed out".to_string()),
        }
    }

    fn is_self(&self, id: &str) -> bool {
        self.shared.self_ids.iter().any(|s| same_container(id, s))
    }

    fn update_count(&self) {
        let n = self.followers.values().filter(|f| !f.stopping).count();
        self.shared.status.set_containers(n);
    }

    /// Starts following `id` if it should be read and is not followed yet.
    async fn start(&mut self, id: &str) {
        if let Some(handle) = self.followers.get_mut(id) {
            if handle.stopping {
                handle.restart_after_stop = true;
            }
            return;
        }
        if self.is_self(id) {
            debug!(id = %short(id), "skipping the collector's own container");
            return;
        }
        if self.unsupported.contains(id) {
            return;
        }
        let inspect =
            match tokio::time::timeout(CALL_TIMEOUT, self.docker.inspect_container(id, None)).await
            {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    debug!(id = %short(id), error = %e, "cannot inspect container");
                    return;
                }
                Err(_) => {
                    debug!(id = %short(id), "inspect timed out");
                    return;
                }
            };
        let Some(target) = Target::from_inspect(id, &inspect) else {
            return;
        };
        if !target.running {
            return;
        }
        if !wanted(self.shared.cfg.mode, &target.labels) {
            debug!(container = %target.name, "container not collected (labels)");
            return;
        }

        let now = Utc::now();
        let now_ns = now.timestamp_nanos_opt().unwrap_or(i64::MAX);
        let (since_secs, skip_through_ns) = match self.shared.checkpoints.resume_point(id) {
            // A checkpoint ahead of the clock (the clock jumped back): asking
            // Docker for a future `since` or skipping every line up to the
            // checkpoint would lose logs. Start at now and skip nothing; a
            // few lines may be sent twice instead.
            Some(ns) if ns > now_ns => {
                warn!(id = %short(id), "collector checkpoint is ahead of the clock; resuming from now");
                (now.timestamp(), None)
            }
            Some(ns) => (ns.div_euclid(1_000_000_000), Some(ns)),
            None => {
                let window_start = chrono::Duration::from_std(self.shared.cfg.backfill)
                    .ok()
                    .and_then(|d| now.checked_sub_signed(d))
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
                let start = target
                    .started_at
                    .map_or(window_start, |s| s.max(window_start));
                (start.timestamp().min(now.timestamp()), None)
            }
        };

        self.next_generation += 1;
        let generation = self.next_generation;
        let cancel = self.shared.stop.child_token();
        let ctx = FollowerCtx {
            docker: self.docker.clone(),
            id: Arc::from(id),
            name: target.name.clone(),
            service: target.service.clone(),
            since_secs,
            skip_through_ns,
            tx: self.shared.tx.clone(),
            cancel: cancel.clone(),
            max_line_bytes: self.shared.cfg.max_line_bytes,
            rate_per_sec: self.shared.cfg.rate_per_sec,
            burst: self.shared.cfg.burst,
            status: self.shared.status.clone(),
            checkpoints: self.shared.checkpoints.clone(),
        };
        let ctl = self.ctl_tx.clone();
        let id_owned = id.to_string();
        let task = tokio::spawn(async move {
            let exit = follow(ctx).await;
            let _ = ctl.send(Ctl::Exited {
                id: id_owned,
                generation,
                exit,
            });
        });
        debug!(container = %target.name, service = %target.service, since = since_secs, "following container");
        self.followers.insert(
            id.to_string(),
            FollowerHandle {
                generation,
                cancel,
                task,
                stopping: false,
                restart_after_stop: false,
            },
        );
        self.update_count();
    }

    /// Stops a follower after `grace`. Docker ends the log stream itself when
    /// a container stops, so after `die` the follower usually reads the last
    /// lines and ends on its own before the grace time is up.
    fn stop_follower(&mut self, id: &str, grace: Duration) {
        if let Some(handle) = self.followers.get_mut(id) {
            handle.stopping = true;
            handle.restart_after_stop = false;
            if grace.is_zero() {
                handle.cancel.cancel();
            } else {
                let cancel = handle.cancel.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tokio::time::sleep(grace) => cancel.cancel(),
                        _ = cancel.cancelled() => {}
                    }
                });
            }
        }
        self.update_count();
    }

    async fn on_exit(&mut self, id: String, generation: u64, exit: FollowerExit) {
        let Some(handle) = self.followers.get(&id) else {
            return;
        };
        if handle.generation != generation {
            return;
        }
        let handle = self.followers.remove(&id).expect("present");
        self.update_count();
        if handle.stopping {
            if handle.restart_after_stop {
                self.start(&id).await;
            }
            return;
        }
        let restart = match exit {
            FollowerExit::Cancelled => false,
            FollowerExit::Unsupported(error) => {
                warn!(id = %short(&id), error = %error, "container logs cannot be read through the Docker API (logging driver); skipping it");
                self.unsupported.insert(id.clone());
                false
            }
            FollowerExit::Ended { lines } => {
                if lines > 0 {
                    self.restart_backoff.remove(&id);
                }
                true
            }
            FollowerExit::Failed { error, lines } => {
                if lines > 0 {
                    self.restart_backoff.remove(&id);
                }
                debug!(id = %short(&id), error = %error, "log stream failed; restarting from the checkpoint");
                true
            }
        };
        if restart {
            // `start` inspects first, so a container that stopped is not
            // followed again.
            let delay = self
                .restart_backoff
                .get(&id)
                .copied()
                .unwrap_or(RESTART_INITIAL);
            self.restart_backoff
                .insert(id.clone(), (delay * 2).min(RESTART_MAX));
            let ctl = self.ctl_tx.clone();
            let stop = self.shared.stop.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => { let _ = ctl.send(Ctl::Restart(id)); }
                    _ = stop.cancelled() => {}
                }
            });
        }
    }

    /// Cancels every follower and waits for it to hand over its last lines.
    async fn stop_all(&mut self) {
        let handles: Vec<FollowerHandle> = self.followers.drain().map(|(_, h)| h).collect();
        for h in &handles {
            h.cancel.cancel();
        }
        let deadline = tokio::time::Instant::now() + FOLLOWER_STOP_TIMEOUT;
        for h in handles {
            let mut task = h.task;
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
        self.update_count();
    }
}

/// What the collector needs to know about one container.
struct Target {
    name: String,
    service: String,
    labels: HashMap<String, String>,
    running: bool,
    started_at: Option<DateTime<Utc>>,
}

impl Target {
    fn from_inspect(id: &str, c: &ContainerInspectResponse) -> Option<Self> {
        let labels = c
            .config
            .as_ref()
            .and_then(|cfg| cfg.labels.clone())
            .unwrap_or_default();
        let name = c
            .name
            .as_deref()
            .map(|n| n.trim_start_matches('/').to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| short(id).to_string());
        let service = service_name(&labels, &name);
        let state = c.state.as_ref();
        let running = state.and_then(|s| s.running).unwrap_or(false);
        let started_at = state
            .and_then(|s| s.started_at.as_deref())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
            .filter(|t| t.timestamp() > 0);
        Some(Self {
            name,
            service,
            labels,
            running,
            started_at,
        })
    }
}

/// `stratum.service`, else the Compose service, else the container name.
fn service_name(labels: &HashMap<String, String>, name: &str) -> String {
    [LABEL_SERVICE, LABEL_COMPOSE_SERVICE]
        .iter()
        .filter_map(|k| labels.get(*k))
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .unwrap_or(name)
        .to_string()
}

fn label_true(labels: &HashMap<String, String>, key: &str) -> bool {
    labels
        .get(key)
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

fn wanted(mode: CollectMode, labels: &HashMap<String, String>) -> bool {
    if label_true(labels, LABEL_IGNORE) {
        return false;
    }
    match mode {
        CollectMode::All => true,
        CollectMode::Labeled => label_true(labels, LABEL_COLLECT),
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(12)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn c1_service_name_label_order() {
        let both = labels(&[(LABEL_SERVICE, "custom"), (LABEL_COMPOSE_SERVICE, "web")]);
        assert_eq!(service_name(&both, "proj-web-1"), "custom");
        let compose = labels(&[(LABEL_COMPOSE_SERVICE, "web")]);
        assert_eq!(service_name(&compose, "proj-web-1"), "web");
        let blank = labels(&[(LABEL_SERVICE, " "), (LABEL_COMPOSE_SERVICE, "web")]);
        assert_eq!(service_name(&blank, "proj-web-1"), "web");
        assert_eq!(service_name(&HashMap::new(), "plain"), "plain");
    }

    #[test]
    fn c4_label_rules() {
        let ignored = labels(&[(LABEL_IGNORE, "true"), (LABEL_COLLECT, "true")]);
        assert!(!wanted(CollectMode::All, &ignored));
        assert!(!wanted(CollectMode::Labeled, &ignored));
        let opted_in = labels(&[(LABEL_COLLECT, "TRUE")]);
        assert!(wanted(CollectMode::Labeled, &opted_in));
        assert!(wanted(CollectMode::All, &HashMap::new()));
        assert!(!wanted(CollectMode::Labeled, &HashMap::new()));
        assert!(wanted(
            CollectMode::All,
            &labels(&[(LABEL_IGNORE, "false")])
        ));
    }

    #[test]
    fn docker_host_resolution() {
        let mut cfg = CollectorConfig {
            docker_host: Some("/run/docker.sock".into()),
            ..Default::default()
        };
        assert_eq!(docker_host(&cfg), "unix:///run/docker.sock");
        cfg.docker_host = Some("tcp://socket-proxy:2375".into());
        assert_eq!(docker_host(&cfg), "tcp://socket-proxy:2375");
    }
}
