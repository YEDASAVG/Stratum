//! `IngestWorker`: store stage plus embed stage (lite.md section 5.3).

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use logai_core::LogEntry;
use logai_embed::Embedder;
use logai_store::{LogStore, StoreError, VectorStore};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::embed::{EmbedItem, EmbedStage};
use crate::throttle::LogThrottle;

/// `Backend` errors in a row before a batch is stored row by row.
const BACKEND_FAILURES_BEFORE_SPLIT: u32 = 3;
/// Row by row: this many rows rejected before any row is stored means the
/// store may refuse every write (quota, read-only user, ...) rather than
/// the rows being bad. The batch is then held (see `StoreStage::hold`).
const ROW_REJECTS_MEANING_STORE_PROBLEM: usize = 3;
/// While held: at most this many times `batch_max` rows, each rejected on
/// its own with none stored, before the store is taken to refuse writes.
/// From then on one row per round is tried (see `StoreStage::hold`).
const HELD_ROWS_PER_BATCH_MAX: usize = 2;
/// "The store refuses writes" is reported at most this often.
const STORE_HELD_LOG_EVERY: Duration = Duration::from_secs(30);
/// Rejected rows of one batch logged one by one; the rest are only counted.
const MAX_REJECTED_ROWS_LOGGED: usize = 10;
/// "Embed queue full" is reported at most this often (with a count).
const EMBED_DROP_LOG_EVERY: Duration = Duration::from_secs(30);

/// Settings of an [`IngestWorker`]. `Default` is the Full setup
/// ([`IngestConfig::full`]); Lite uses [`IngestConfig::lite`].
#[derive(Debug, Clone)]
pub struct IngestConfig {
    /// Most entries per `insert_batch`.
    pub batch_max: usize,
    /// How long a batch waits for more entries once it has one.
    pub batch_linger: Duration,
    /// One vector per message pattern (Lite) instead of one per log (Full).
    pub dedup: bool,
    /// Entries the embed stage can hold. When full, new entries get no
    /// vector (`embed_dropped`); storage never waits for embedding.
    pub embed_queue: usize,
    /// Most entries embedded per round.
    pub embed_batch: usize,
    /// Dedup ids remembered as "already has a vector" (LRU).
    pub seen_cache: usize,
    /// A remembered vector is touched at most once per this interval.
    pub touch_interval: Duration,
    /// On shutdown: how long the store stage may keep storing what is queued.
    pub drain_timeout: Duration,
    /// On shutdown, after the store stage: how long the embed stage may
    /// finish its queue. The rest gets no vector.
    pub embed_drain_timeout: Duration,
    /// First wait before retrying a store call that failed.
    pub retry_initial: Duration,
    /// Longest wait between retries (the wait doubles up to this).
    pub retry_max: Duration,
}

impl IngestConfig {
    /// Full: one vector per log, as in v0.2.0.
    pub fn full() -> Self {
        Self {
            batch_max: 512,
            batch_linger: Duration::from_millis(200),
            dedup: false,
            embed_queue: 4096,
            embed_batch: 64,
            seen_cache: 100_000,
            touch_interval: Duration::from_secs(60),
            drain_timeout: Duration::from_secs(10),
            embed_drain_timeout: Duration::from_secs(5),
            retry_initial: Duration::from_secs(1),
            retry_max: Duration::from_secs(30),
        }
    }

    /// Lite: the same with embedding dedup on (lite.md section 4.7).
    pub fn lite() -> Self {
        Self {
            dedup: true,
            ..Self::full()
        }
    }
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self::full()
    }
}

/// Counters, updated as the worker runs. Read them with [`snapshot`].
///
/// [`snapshot`]: IngestMetrics::snapshot
#[derive(Debug, Default)]
pub struct IngestMetrics {
    /// Entries taken off the queue.
    pub received: AtomicU64,
    /// Entries stored in the log store.
    pub stored: AtomicU64,
    /// Failed `insert_batch` calls (each retry counts).
    pub store_errors: AtomicU64,
    /// Entries never stored: rows the store rejected on their own (while it
    /// stored other rows), and entries left when the shutdown drain ran out
    /// of time.
    pub store_dropped: AtomicU64,
    /// Vectors created (Full: one per log; Lite: one per new pattern).
    pub embedded: AtomicU64,
    /// Entries that needed no new vector because their pattern has one.
    pub embed_skipped_duplicate: AtomicU64,
    /// Stored entries that got no vector (embed queue full, embedding or
    /// vector store failed).
    pub embed_dropped: AtomicU64,
    /// `VectorTouch` updates sent.
    pub touches: AtomicU64,
    /// Dedup: cached patterns whose vector the store no longer had (deleted
    /// by retention or the Lite vector cap). They are embedded again.
    pub stale_vectors: AtomicU64,
    /// Gauge, not a counter: entries held right now because the log store
    /// rejects rows tried alone and stores none (it seems to refuse writes).
    /// 0 while ingest flows. Above 0 the queue fills and pushes back on the
    /// senders until the store accepts a row.
    pub store_held: AtomicU64,
}

/// Plain copy of [`IngestMetrics`] at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub received: u64,
    pub stored: u64,
    pub store_errors: u64,
    pub store_dropped: u64,
    pub embedded: u64,
    pub embed_skipped_duplicate: u64,
    pub embed_dropped: u64,
    pub touches: u64,
    pub stale_vectors: u64,
    pub store_held: u64,
}

impl IngestMetrics {
    pub fn snapshot(&self) -> MetricsSnapshot {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        MetricsSnapshot {
            received: get(&self.received),
            stored: get(&self.stored),
            store_errors: get(&self.store_errors),
            store_dropped: get(&self.store_dropped),
            embedded: get(&self.embedded),
            embed_skipped_duplicate: get(&self.embed_skipped_duplicate),
            embed_dropped: get(&self.embed_dropped),
            touches: get(&self.touches),
            stale_vectors: get(&self.stale_vectors),
            store_held: get(&self.store_held),
        }
    }
}

pub(crate) fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// Why [`IngestWorker::run`] ended without storing everything.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// The log store answered `Closed`; nothing more can be stored.
    #[error("the log store was closed; {0} received entries were not stored")]
    StoreClosed(u64),
    /// Shutdown: the store could not take the queued entries in time.
    #[error("shutdown drain timed out; {0} queued entries were not stored")]
    DrainTimedOut(u64),
}

/// Takes entries off the ingest queue, stores them and embeds them.
pub struct IngestWorker {
    logs: Arc<dyn LogStore>,
    vectors: Arc<dyn VectorStore>,
    embedder: Arc<Embedder>,
    cfg: IngestConfig,
    metrics: Arc<IngestMetrics>,
}

impl IngestWorker {
    pub fn new(
        logs: Arc<dyn LogStore>,
        vectors: Arc<dyn VectorStore>,
        embedder: Arc<Embedder>,
        cfg: IngestConfig,
    ) -> Self {
        Self {
            logs,
            vectors,
            embedder,
            cfg,
            metrics: Arc::new(IngestMetrics::default()),
        }
    }

    pub fn metrics(&self) -> Arc<IngestMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Runs until the queue is closed and empty, or until `shutdown` is
    /// cancelled and the queue is drained.
    ///
    /// On shutdown the queue is closed (senders get `SinkError::Closed`) and
    /// everything already in it is stored, for up to `drain_timeout`. Then
    /// the embed stage gets `embed_drain_timeout` to finish; vectors left
    /// after that are dropped (they are best effort).
    pub async fn run(
        self,
        rx: mpsc::Receiver<LogEntry>,
        shutdown: CancellationToken,
    ) -> Result<(), PipelineError> {
        let (embed_tx, embed_rx) = mpsc::channel(self.cfg.embed_queue.max(1));
        let embed_stop = CancellationToken::new();
        let embed = EmbedStage::new(
            Arc::clone(&self.vectors),
            Arc::clone(&self.embedder),
            self.cfg.clone(),
            Arc::clone(&self.metrics),
        );
        let mut embed_task = tokio::spawn(embed.run(embed_rx, embed_stop.clone()));

        let store = StoreStage {
            logs: self.logs,
            cfg: self.cfg.clone(),
            metrics: Arc::clone(&self.metrics),
            rx,
            shutdown,
            deadline: None,
            embed_drop_log: LogThrottle::new(EMBED_DROP_LOG_EVERY),
            embed_stopped_reported: false,
        };
        let result = store.run(embed_tx).await;

        // The store stage dropped its sender, so the embed stage finishes
        // its queue and returns. Give it a bounded time.
        match tokio::time::timeout(self.cfg.embed_drain_timeout, &mut embed_task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!(error = %e, "Embed stage stopped unexpectedly"),
            Err(_) => {
                embed_stop.cancel();
                if tokio::time::timeout(Duration::from_secs(1), &mut embed_task)
                    .await
                    .is_err()
                {
                    embed_task.abort();
                }
                warn!(
                    "Embedding did not finish before shutdown; the remaining logs are stored but have no vector"
                );
            }
        }
        let m = self.metrics.snapshot();
        info!(
            received = m.received,
            stored = m.stored,
            store_dropped = m.store_dropped,
            embedded = m.embedded,
            embed_skipped_duplicate = m.embed_skipped_duplicate,
            embed_dropped = m.embed_dropped,
            "Ingest worker stopped"
        );
        result
    }
}

/// Why storing stopped early.
enum Stop {
    /// The shutdown drain ran out of time.
    Deadline,
    /// The store is closed.
    Closed,
}

struct StoreStage {
    logs: Arc<dyn LogStore>,
    cfg: IngestConfig,
    metrics: Arc<IngestMetrics>,
    rx: mpsc::Receiver<LogEntry>,
    shutdown: CancellationToken,
    /// Set once shutdown starts: the end of the drain.
    deadline: Option<Instant>,
    /// Rate limit of the "embed queue full" warning.
    embed_drop_log: LogThrottle,
    /// The "embed stage stopped" error was logged (it is logged once).
    embed_stopped_reported: bool,
}

/// How a row-by-row pass ended.
enum RowPass {
    /// Every row was stored or dropped as a bad row.
    Done,
    /// Rows were rejected and none was stored: bad rows or a store that
    /// refuses writes, not known yet. Nothing is dropped; `buf` is empty
    /// and the rows not stored are here.
    StoreProblem {
        /// Rows not tried alone yet.
        untried: Vec<LogEntry>,
        /// Rows rejected alone, with the error.
        suspects: Vec<(LogEntry, StoreError)>,
    },
}

/// One row tried on its own.
enum Probe {
    Stored,
    Rejected(StoreError),
    Unavailable(StoreError),
    Stop(Stop),
}

/// Retry waits: `initial`, doubling, at most `max`.
struct Backoff {
    next: Duration,
    max: Duration,
}

impl Backoff {
    fn new(cfg: &IngestConfig) -> Self {
        Self {
            next: cfg.retry_initial,
            max: cfg.retry_max.max(cfg.retry_initial),
        }
    }

    fn next(&mut self) -> Duration {
        let d = self.next;
        self.next = (self.next * 2).min(self.max);
        d
    }
}

impl StoreStage {
    fn begin_drain(&mut self) {
        if self.deadline.is_none() {
            self.deadline = Some(Instant::now() + self.cfg.drain_timeout);
            self.rx.close();
            info!(
                queued = self.rx.len(),
                "Shutting down ingest: storing the queued logs"
            );
        }
    }

    /// Runs `fut` to completion, but once shutdown has started only until
    /// the drain deadline (`None` then).
    async fn until_deadline<F: Future>(&mut self, fut: F) -> Option<F::Output> {
        tokio::pin!(fut);
        loop {
            if let Some(deadline) = self.deadline {
                return tokio::time::timeout_at(deadline, &mut fut).await.ok();
            }
            let shutdown = self.shutdown.clone();
            tokio::select! {
                out = &mut fut => return Some(out),
                _ = shutdown.cancelled() => self.begin_drain(),
            }
        }
    }

    async fn sleep(&mut self, d: Duration) -> Result<(), Stop> {
        self.until_deadline(tokio::time::sleep(d))
            .await
            .ok_or(Stop::Deadline)
    }

    async fn run(mut self, embed_tx: mpsc::Sender<EmbedItem>) -> Result<(), PipelineError> {
        let batch_max = self.cfg.batch_max.max(1);
        let mut buf: Vec<LogEntry> = Vec::with_capacity(batch_max);
        loop {
            if self.shutdown.is_cancelled() {
                self.begin_drain();
            }
            // Wait for at least one entry. 0 means closed and empty.
            let got = if let Some(deadline) = self.deadline {
                // The queue is closed: this returns as soon as it is empty.
                match tokio::time::timeout_at(deadline, self.rx.recv_many(&mut buf, batch_max))
                    .await
                {
                    Ok(n) => n,
                    Err(_) => return Err(self.give_up(buf.len() as u64)),
                }
            } else {
                let shutdown = self.shutdown.clone();
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => continue,
                    n = self.rx.recv_many(&mut buf, batch_max) => n,
                }
            };
            if got == 0 && buf.is_empty() {
                break;
            }
            // Linger for a fuller batch (not while draining).
            if self.deadline.is_none() && buf.len() < batch_max {
                let until = Instant::now() + self.cfg.batch_linger;
                while buf.len() < batch_max {
                    let room = batch_max - buf.len();
                    match tokio::time::timeout_at(until, self.rx.recv_many(&mut buf, room)).await {
                        Ok(n) if n > 0 => {}
                        _ => break,
                    }
                }
            }
            add(&self.metrics.received, buf.len() as u64);

            let stored = match self.store_batch(&mut buf).await {
                Ok(stored) => stored,
                Err(Stop::Deadline) => return Err(self.give_up(buf.len() as u64)),
                Err(Stop::Closed) => {
                    let lost = buf.len() as u64;
                    add(&self.metrics.store_dropped, lost);
                    error!(
                        lost,
                        "The log store is closed; stopping ingest without storing these logs"
                    );
                    return Err(PipelineError::StoreClosed(lost));
                }
            };
            self.hand_to_embed(&embed_tx, &stored);
            buf.clear();
        }
        Ok(())
    }

    /// Ends the drain: counts what was not stored and logs it.
    fn give_up(&mut self, in_hand: u64) -> PipelineError {
        let mut left = in_hand;
        while self.rx.try_recv().is_ok() {
            left += 1;
        }
        add(&self.metrics.store_dropped, left);
        error!(
            lost = left,
            timeout_secs = self.cfg.drain_timeout.as_secs_f64(),
            "Shutdown drain timed out: the log store did not take these logs in time"
        );
        PipelineError::DrainTimedOut(left)
    }

    /// Stores `buf` and returns the entries that were stored; `buf` is
    /// left empty. On `Err`, `buf` holds the entries not stored.
    ///
    /// `Unavailable`: wait and retry the whole batch, forever (until the
    /// shutdown drain ends). `Backend`/`InvalidInput` three times in a row:
    /// store row by row and drop only the rows the store rejects while it
    /// accepts others. If it rejects the first rows and stores none, the
    /// batch is held ([`hold`](Self::hold)) until a row is stored; then the
    /// rows it still rejects are bad rows and are dropped.
    async fn store_batch(&mut self, buf: &mut Vec<LogEntry>) -> Result<Vec<LogEntry>, Stop> {
        let mut backoff = Backoff::new(&self.cfg);
        let mut backend_failures = 0u32;
        // Set right after `hold` saw the store take a row: rows it rejects
        // now are bad rows, even if it stores none of the rest.
        let mut proven = false;
        // Rows stored one by one while the rest is held.
        let mut stored = Vec::new();
        loop {
            if buf.is_empty() {
                return Ok(stored);
            }
            let logs = Arc::clone(&self.logs);
            let Some(result) = self.until_deadline(logs.insert_batch(buf)).await else {
                return Err(Stop::Deadline);
            };
            let err = match result {
                Ok(()) => {
                    add(&self.metrics.stored, buf.len() as u64);
                    debug!(rows = buf.len(), "Stored a batch of logs");
                    stored.append(buf);
                    return Ok(stored);
                }
                Err(e) => e,
            };
            add(&self.metrics.store_errors, 1);
            match err {
                StoreError::Closed => return Err(Stop::Closed),
                StoreError::Unavailable(_) => {
                    backend_failures = 0;
                    proven = false;
                    let wait = backoff.next();
                    warn!(
                        error = %err,
                        rows = buf.len(),
                        retry_in_secs = wait.as_secs_f64(),
                        "Log store unavailable; holding the batch and retrying"
                    );
                    self.sleep(wait).await?;
                }
                StoreError::Backend(_) | StoreError::InvalidInput(_) => {
                    backend_failures += 1;
                    if !proven && backend_failures < BACKEND_FAILURES_BEFORE_SPLIT {
                        let wait = backoff.next();
                        warn!(
                            error = %err,
                            rows = buf.len(),
                            retry_in_secs = wait.as_secs_f64(),
                            "Log store rejected the batch; retrying"
                        );
                        self.sleep(wait).await?;
                        continue;
                    }
                    if proven {
                        warn!(
                            error = %err,
                            rows = buf.len(),
                            "Log store takes writes again but rejected the held batch; storing it row by row and dropping the rows it rejects"
                        );
                    } else {
                        warn!(
                            error = %err,
                            rows = buf.len(),
                            "Log store rejected the batch {BACKEND_FAILURES_BEFORE_SPLIT} times; storing it row by row"
                        );
                    }
                    match self.store_rows(buf, &mut stored, proven).await? {
                        RowPass::Done => return Ok(stored),
                        RowPass::StoreProblem { untried, suspects } => {
                            self.hold(buf, untried, suspects, &mut stored).await?;
                            // A row was stored: try the rest at once.
                            proven = true;
                            backend_failures = 0;
                            backoff = Backoff::new(&self.cfg);
                        }
                    }
                }
            }
        }
    }

    /// Tries one row on its own. Counts it in the metrics.
    async fn try_alone(&mut self, row: &LogEntry) -> Probe {
        let logs = Arc::clone(&self.logs);
        let Some(result) = self
            .until_deadline(logs.insert_batch(std::slice::from_ref(row)))
            .await
        else {
            return Probe::Stop(Stop::Deadline);
        };
        match result {
            Ok(()) => {
                add(&self.metrics.stored, 1);
                Probe::Stored
            }
            Err(e) => {
                add(&self.metrics.store_errors, 1);
                match e {
                    StoreError::Closed => Probe::Stop(Stop::Closed),
                    StoreError::Unavailable(_) => Probe::Unavailable(e),
                    e => Probe::Rejected(e),
                }
            }
        }
    }

    /// The store rejected rows tried alone and stored none. That is either
    /// bad rows or a store that refuses every write (quota, read-only user,
    /// full disk reported as `Backend`); nothing is dropped until a stored
    /// row tells them apart.
    ///
    /// Each round waits with backoff (as for `Unavailable`), then tries
    /// rows alone that were not tried alone yet: the rest of the batch
    /// first, then entries taken off the queue (so a batch made only of bad
    /// rows cannot block the good logs behind it). Rows tried per round
    /// start at 3 and double up to `batch_max`. Rejected rows are kept.
    /// Once `HELD_ROWS_PER_BATCH_MAX * batch_max` rows are held, every one
    /// rejected alone (most likely a store that refuses writes), only one
    /// row is tried per round: a fresh queue row if there is one (rejected,
    /// it joins the held rows, so they grow by at most one per round), else
    /// the oldest held row. So a run of bad rows longer than the cap still
    /// reaches the good logs behind it and ingest recovers on its own,
    /// while a store that refuses writes slows ingest to one row per round
    /// and the queue pushes back on the senders, with `store_held` set and
    /// an `error` every 30 s.
    ///
    /// Returns `Ok` as soon as a row is stored (it goes to `stored`); the
    /// rows still held are back in `buf`, the untried ones first. On `Err`
    /// they are in `buf` too.
    async fn hold(
        &mut self,
        buf: &mut Vec<LogEntry>,
        untried: Vec<LogEntry>,
        suspects: Vec<(LogEntry, StoreError)>,
        stored: &mut Vec<LogEntry>,
    ) -> Result<(), Stop> {
        let batch_max = self.cfg.batch_max.max(1);
        let cap = (batch_max * HELD_ROWS_PER_BATCH_MAX).max(ROW_REJECTS_MEANING_STORE_PROBLEM);
        let mut untried: VecDeque<LogEntry> = untried.into();
        let mut suspects: VecDeque<(LogEntry, StoreError)> = suspects.into();
        let mut backoff = Backoff::new(&self.cfg);
        let mut budget = ROW_REJECTS_MEANING_STORE_PROBLEM;
        let mut report = LogThrottle::new(STORE_HELD_LOG_EVERY);
        let set_held = |metrics: &IngestMetrics, n: usize| {
            metrics.store_held.store(n as u64, Ordering::Relaxed);
        };
        set_held(&self.metrics, untried.len() + suspects.len());
        let result = 'rounds: loop {
            let held = untried.len() + suspects.len();
            if let Some(rounds) = report.add(1, Instant::now()) {
                let last_error = suspects.back().map(|(_, e)| e.to_string());
                if untried.is_empty() && held >= cap {
                    error!(
                        held,
                        rounds,
                        last_error,
                        "Log store refuses every write: {held} logs were each rejected on their own and none was stored. Ingest is slowed to one log per retry and the queue pushes back on senders until the store accepts writes again (check its quota, disk, permissions and schema)"
                    );
                } else {
                    warn!(
                        held,
                        rounds,
                        last_error,
                        "Log store rejects single rows and stores none: holding these logs and trying rows one at a time to tell bad rows from a store that refuses writes"
                    );
                }
            }
            let wait = backoff.next();
            if let Err(stop) = self.sleep(wait).await {
                break Err(stop);
            }
            // Rows never tried alone: the most can be learned from them.
            let mut rejected_now = 0;
            while rejected_now < budget {
                let row = if let Some(row) = untried.pop_front() {
                    row
                } else if untried.len() + suspects.len() < cap {
                    match self.rx.try_recv() {
                        Ok(row) => {
                            add(&self.metrics.received, 1);
                            row
                        }
                        Err(_) => break,
                    }
                } else {
                    break;
                };
                match self.try_alone(&row).await {
                    Probe::Stored => {
                        stored.push(row);
                        break 'rounds Ok(());
                    }
                    Probe::Rejected(e) => {
                        suspects.push_back((row, e));
                        rejected_now += 1;
                    }
                    Probe::Unavailable(e) => {
                        debug!(error = %e, "Log store unavailable while holding logs; waiting");
                        untried.push_front(row);
                        set_held(&self.metrics, untried.len() + suspects.len());
                        continue 'rounds;
                    }
                    Probe::Stop(stop) => {
                        untried.push_front(row);
                        break 'rounds Err(stop);
                    }
                }
            }
            budget = (budget * 2).min(batch_max.max(ROW_REJECTS_MEANING_STORE_PROBLEM));
            set_held(&self.metrics, untried.len() + suspects.len());
            if rejected_now > 0 {
                continue;
            }
            // Nothing new was tried this round (the queue is empty, or the
            // cap is reached). One row per round still checks whether the
            // store takes writes: a fresh queue row if there is one, so a
            // run of bad rows longer than the cap cannot hide the good logs
            // behind it (the held set then grows by one row per round),
            // else the oldest held row.
            if let Ok(row) = self.rx.try_recv() {
                add(&self.metrics.received, 1);
                match self.try_alone(&row).await {
                    Probe::Stored => {
                        stored.push(row);
                        break 'rounds Ok(());
                    }
                    Probe::Rejected(e) => suspects.push_back((row, e)),
                    Probe::Unavailable(_) => untried.push_front(row),
                    Probe::Stop(stop) => {
                        untried.push_front(row);
                        break 'rounds Err(stop);
                    }
                }
                set_held(&self.metrics, untried.len() + suspects.len());
            } else if let Some((row, old)) = suspects.pop_front() {
                match self.try_alone(&row).await {
                    Probe::Stored => {
                        stored.push(row);
                        break 'rounds Ok(());
                    }
                    Probe::Rejected(e) => suspects.push_back((row, e)),
                    Probe::Unavailable(_) => suspects.push_front((row, old)),
                    Probe::Stop(stop) => {
                        suspects.push_front((row, old));
                        break 'rounds Err(stop);
                    }
                }
            }
        };
        set_held(&self.metrics, 0);
        if result.is_ok() {
            info!(
                held = untried.len() + suspects.len(),
                "Log store stored a row again; storing the held logs and dropping only rows it still rejects"
            );
        }
        buf.extend(untried);
        buf.extend(suspects.into_iter().map(|(e, _)| e));
        result
    }

    /// Row by row: `Unavailable` waits and retries the row. A rejected row
    /// is dropped (logged with its id) only if the store stores other rows
    /// of the batch, or `proven` (it just stored a row); otherwise the pass
    /// ends with [`RowPass::StoreProblem`]. Stored rows go to `stored`; on
    /// `Err` the rows not stored are put back in `buf`, the untried ones
    /// first.
    async fn store_rows(
        &mut self,
        buf: &mut Vec<LogEntry>,
        stored: &mut Vec<LogEntry>,
        proven: bool,
    ) -> Result<RowPass, Stop> {
        let mut rows = std::mem::take(buf).into_iter();
        let mut rejected: Vec<(LogEntry, StoreError)> = Vec::new();
        let mut stored_now = 0usize;
        // What is not stored goes back into `buf`: `current`, the untried
        // rows, then the rejected ones.
        let put_back = |buf: &mut Vec<LogEntry>,
                        current: Option<LogEntry>,
                        rows: std::vec::IntoIter<LogEntry>,
                        rejected: Vec<(LogEntry, StoreError)>| {
            buf.extend(current);
            buf.extend(rows);
            buf.extend(rejected.into_iter().map(|(e, _)| e));
        };
        while let Some(entry) = rows.next() {
            let mut backoff = Backoff::new(&self.cfg);
            loop {
                match self.try_alone(&entry).await {
                    Probe::Stored => {
                        stored.push(entry);
                        stored_now += 1;
                        break;
                    }
                    Probe::Rejected(e) => {
                        rejected.push((entry, e));
                        break;
                    }
                    Probe::Unavailable(e) => {
                        let wait = backoff.next();
                        warn!(error = %e, id = %entry.id, retry_in_secs = wait.as_secs_f64(), "Log store unavailable; retrying the row");
                        if let Err(stop) = self.sleep(wait).await {
                            put_back(buf, Some(entry), rows, rejected);
                            return Err(stop);
                        }
                    }
                    Probe::Stop(stop) => {
                        put_back(buf, Some(entry), rows, rejected);
                        return Err(stop);
                    }
                }
            }
            if !proven && stored_now == 0 && rejected.len() >= ROW_REJECTS_MEANING_STORE_PROBLEM {
                return Ok(RowPass::StoreProblem {
                    untried: rows.collect(),
                    suspects: rejected,
                });
            }
        }
        if rejected.is_empty() {
            return Ok(RowPass::Done);
        }
        if !proven && stored_now == 0 {
            // A small batch with every row rejected: bad rows cannot be
            // told apart from a store problem yet.
            return Ok(RowPass::StoreProblem {
                untried: Vec::new(),
                suspects: rejected,
            });
        }
        // The store takes other rows, so these rows are bad.
        let n = rejected.len();
        add(&self.metrics.store_dropped, n as u64);
        for (entry, e) in rejected.iter().take(MAX_REJECTED_ROWS_LOGGED) {
            error!(
                error = %e,
                id = %entry.id,
                service = %entry.service,
                "Log store rejected this log row; dropping it"
            );
        }
        if n > MAX_REJECTED_ROWS_LOGGED {
            error!(
                dropped = n,
                logged = MAX_REJECTED_ROWS_LOGGED,
                "Log store rejected more rows of this batch; dropping them"
            );
        }
        Ok(RowPass::Done)
    }

    /// Passes stored entries to the embed stage without ever waiting.
    fn hand_to_embed(&mut self, embed_tx: &mpsc::Sender<EmbedItem>, stored: &[LogEntry]) {
        let mut dropped = 0u64;
        let mut stage_gone = 0u64;
        for entry in stored {
            match embed_tx.try_send(EmbedItem::from(entry)) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => dropped += 1,
                Err(TrySendError::Closed(_)) => stage_gone += 1,
            }
        }
        if stage_gone > 0 {
            add(&self.metrics.embed_dropped, stage_gone);
            if self.embed_stopped_reported {
                debug!(
                    dropped = stage_gone,
                    "Embed stage stopped; these stored logs get no vector"
                );
            } else {
                self.embed_stopped_reported = true;
                error!(
                    dropped = stage_gone,
                    "Embed stage stopped: logs are still stored, but new logs get no vector from now on (semantic search misses them). Restart Stratum to start embedding again"
                );
            }
        }
        if dropped > 0 {
            add(&self.metrics.embed_dropped, dropped);
            debug!(dropped, "Embed queue full; these stored logs get no vector");
            if let Some(n) = self.embed_drop_log.add(dropped, Instant::now()) {
                warn!(
                    dropped = n,
                    "Embed queue full: stored logs are getting no vector (embedding is behind, or the model is not ready yet)"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use logai_core::{LogLevel, RawLogEntry};
    use logai_store::memory::MemoryStore;

    use super::*;

    fn stage() -> StoreStage {
        let (_tx, rx) = mpsc::channel(1);
        StoreStage {
            logs: MemoryStore::new(),
            cfg: IngestConfig::full(),
            metrics: Arc::new(IngestMetrics::default()),
            rx,
            shutdown: CancellationToken::new(),
            deadline: None,
            embed_drop_log: LogThrottle::new(EMBED_DROP_LOG_EVERY),
            embed_stopped_reported: false,
        }
    }

    fn rows(n: usize) -> Vec<LogEntry> {
        (0..n)
            .map(|i| {
                LogEntry::from_raw(RawLogEntry {
                    message: format!("row {i}"),
                    timestamp: None,
                    service: Some("api".into()),
                    level: Some(LogLevel::Info),
                    trace_id: None,
                    fields: Default::default(),
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn stopped_embed_stage_is_reported_once_and_not_as_a_full_queue() {
        let mut stage = stage();
        let (embed_tx, embed_rx) = mpsc::channel(4);
        drop(embed_rx); // the embed stage is gone
        stage.hand_to_embed(&embed_tx, &rows(3));
        assert!(stage.embed_stopped_reported, "reported as a stopped stage");
        assert_eq!(
            stage.embed_drop_log.take(),
            0,
            "not counted as 'embed queue full'"
        );
        stage.hand_to_embed(&embed_tx, &rows(2));
        assert_eq!(stage.metrics.snapshot().embed_dropped, 5);
        assert_eq!(stage.embed_drop_log.take(), 0);
    }

    #[tokio::test]
    async fn full_embed_queue_is_reported_as_full() {
        let mut stage = stage();
        let (embed_tx, _embed_rx) = mpsc::channel(1);
        stage.hand_to_embed(&embed_tx, &rows(3));
        assert!(!stage.embed_stopped_reported);
        assert_eq!(stage.metrics.snapshot().embed_dropped, 2);
        // The first report went out at once; the next batch is counted.
        stage.hand_to_embed(&embed_tx, &rows(1));
        assert_eq!(stage.embed_drop_log.take(), 1);
    }
}
