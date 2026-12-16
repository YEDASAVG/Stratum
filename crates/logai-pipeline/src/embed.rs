//! Embed stage: turns stored logs into vectors (lite.md sections 4.7, 5.3).
//!
//! Runs as its own task behind a bounded queue, so slow embedding or a
//! vector store outage never holds up storage.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use logai_core::{LogEntry, LogLevel};
use logai_embed::{Embedder, dedup_id, embedding_text, point_id_for_log};
use logai_store::{StoreError, StoreResult, VectorPayload, VectorPoint, VectorStore, VectorTouch};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::worker::{IngestConfig, IngestMetrics, add};

/// Most ids per `existing_ids` call (the timer flush can check many).
const EXISTS_CHUNK: usize = 256;

/// What the embed stage needs from a stored log.
#[derive(Debug, Clone)]
pub(crate) struct EmbedItem {
    pub log_id: Uuid,
    pub service: String,
    pub level: LogLevel,
    pub message: String,
    pub timestamp: DateTime<Utc>,
}

impl From<&LogEntry> for EmbedItem {
    fn from(e: &LogEntry) -> Self {
        Self {
            log_id: e.id,
            service: e.service.clone(),
            level: e.level,
            message: e.message.clone(),
            timestamp: e.timestamp,
        }
    }
}

/// Repeats of one pattern inside one round.
struct Group {
    id: u64,
    /// First entry of the group: its message is the one embedded.
    first: EmbedItem,
    newest_log_id: Uuid,
    newest_ts: DateTime<Utc>,
    /// Entries of this round (for the metrics).
    count: u64,
    /// `occurrences` of a new point: `count`, plus the repeats still
    /// pending in the cache when a cached point turned out to be gone.
    occurrences: u64,
}

impl Group {
    fn touch(&self) -> VectorTouch {
        VectorTouch {
            id: self.id,
            log_id: self.newest_log_id,
            timestamp: self.newest_ts,
            add_occurrences: self.count,
        }
    }
}

/// A vector known to exist, with repeats not yet sent as a touch.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pending: u64,
    log_id: Uuid,
    ts: DateTime<Utc>,
    last_touch: Instant,
    stamp: u64,
}

impl Seen {
    fn new(now: Instant) -> Self {
        Self {
            pending: 0,
            log_id: Uuid::nil(),
            ts: DateTime::<Utc>::MIN_UTC,
            last_touch: now,
            stamp: 0,
        }
    }

    fn add(&mut self, count: u64, log_id: Uuid, ts: DateTime<Utc>) {
        if self.pending == 0 || ts > self.ts {
            self.log_id = log_id;
            self.ts = ts;
        }
        self.pending += count;
    }

    /// The pending repeats as a touch (and clears them), or `None`.
    fn take_touch(&mut self, id: u64, now: Instant) -> Option<VectorTouch> {
        if self.pending == 0 {
            return None;
        }
        let touch = VectorTouch {
            id,
            log_id: self.log_id,
            timestamp: self.ts,
            add_occurrences: self.pending,
        };
        self.pending = 0;
        self.last_touch = now;
        Some(touch)
    }
}

/// Least recently used cache of point ids that have a vector.
pub(crate) struct SeenCache {
    cap: usize,
    map: HashMap<u64, Seen>,
    /// stamp -> id, oldest first.
    order: BTreeMap<u64, u64>,
    next_stamp: u64,
}

impl SeenCache {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap,
            map: HashMap::new(),
            order: BTreeMap::new(),
            next_stamp: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Forgets `id` (its vector is gone), dropping its pending repeats.
    fn remove(&mut self, id: u64) {
        if let Some(old) = self.map.remove(&id) {
            self.order.remove(&old.stamp);
        }
    }

    fn bump(&mut self, id: u64) -> Option<&mut Seen> {
        let seen = self.map.get_mut(&id)?;
        self.order.remove(&seen.stamp);
        seen.stamp = self.next_stamp;
        self.next_stamp += 1;
        self.order.insert(seen.stamp, id);
        Some(seen)
    }

    /// Remembers `id`. Returns the touches of entries pushed out to make room.
    fn insert(&mut self, id: u64, mut seen: Seen, now: Instant) -> Vec<VectorTouch> {
        let mut evicted = Vec::new();
        if self.cap == 0 {
            evicted.extend(seen.take_touch(id, now));
            return evicted;
        }
        if let Some(old) = self.map.remove(&id) {
            self.order.remove(&old.stamp);
        }
        while self.map.len() >= self.cap {
            let Some((_, old_id)) = self.order.pop_first() else {
                break;
            };
            if let Some(mut old) = self.map.remove(&old_id) {
                evicted.extend(old.take_touch(old_id, now));
            }
        }
        seen.stamp = self.next_stamp;
        self.next_stamp += 1;
        self.order.insert(seen.stamp, id);
        self.map.insert(id, seen);
        evicted
    }

    /// Touches for pending repeats: all of them, or only those whose last
    /// touch is at least `interval` old.
    fn due_touches(&mut self, now: Instant, interval: Option<Duration>) -> Vec<VectorTouch> {
        self.map
            .iter_mut()
            .filter(|(_, s)| s.pending > 0)
            .filter(|(_, s)| interval.is_none_or(|i| now.duration_since(s.last_touch) >= i))
            .filter_map(|(id, s)| s.take_touch(*id, now))
            .collect()
    }
}

pub(crate) struct EmbedStage {
    vectors: Arc<dyn VectorStore>,
    embedder: Arc<Embedder>,
    cfg: IngestConfig,
    metrics: Arc<IngestMetrics>,
    seen: SeenCache,
}

impl EmbedStage {
    pub(crate) fn new(
        vectors: Arc<dyn VectorStore>,
        embedder: Arc<Embedder>,
        cfg: IngestConfig,
        metrics: Arc<IngestMetrics>,
    ) -> Self {
        let seen = SeenCache::new(cfg.seen_cache);
        Self {
            vectors,
            embedder,
            cfg,
            metrics,
            seen,
        }
    }

    /// Runs until the queue is closed and empty (then flushes every pending
    /// touch), or until `stop` is cancelled (then returns at once).
    pub(crate) async fn run(mut self, mut rx: mpsc::Receiver<EmbedItem>, stop: CancellationToken) {
        let batch = self.cfg.embed_batch.max(1);
        let interval = self.cfg.touch_interval.max(Duration::from_millis(1));
        let mut tick = tokio::time::interval_at(Instant::now() + interval, interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut buf = Vec::with_capacity(batch);
        loop {
            tokio::select! {
                _ = stop.cancelled() => return,
                n = rx.recv_many(&mut buf, batch) => {
                    if n == 0 {
                        break;
                    }
                    let items = std::mem::take(&mut buf);
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = self.process(items) => {}
                    }
                }
                _ = tick.tick(), if self.cfg.dedup => {
                    let touches = self.seen.due_touches(Instant::now(), Some(self.cfg.touch_interval));
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = self.flush_touches(touches) => {}
                    }
                }
            }
        }
        let touches = self.seen.due_touches(Instant::now(), None);
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = self.flush_touches(touches) => {}
        }
    }

    async fn process(&mut self, items: Vec<EmbedItem>) {
        if self.cfg.dedup {
            self.process_dedup(items).await;
        } else {
            self.process_per_log(items).await;
        }
    }

    /// Full default: one point per log, id `point_id_for_log`. A redelivered
    /// log replaces its own point with the same data.
    async fn process_per_log(&mut self, items: Vec<EmbedItem>) {
        let n = items.len() as u64;
        let texts = items
            .iter()
            .map(|i| embedding_text(&i.service, i.level, &i.message))
            .collect();
        let vectors = match self.embedder.embed_batch(texts).await {
            Ok(v) => v,
            Err(e) => {
                add(&self.metrics.embed_dropped, n);
                warn!(error = %e, logs = n, "Embedding failed; these logs are stored but have no vector");
                return;
            }
        };
        let points = items
            .into_iter()
            .zip(vectors)
            .map(|(i, vector)| VectorPoint {
                id: point_id_for_log(i.log_id),
                vector,
                payload: VectorPayload {
                    log_id: i.log_id,
                    service: i.service,
                    level: i.level,
                    message: i.message,
                    timestamp: i.timestamp,
                    occurrences: 1,
                },
            })
            .collect::<Vec<_>>();
        let vectors = Arc::clone(&self.vectors);
        match self
            .retry_unavailable(|| vectors.upsert(points.clone()))
            .await
        {
            Ok(()) => add(&self.metrics.embedded, n),
            Err(e) => {
                add(&self.metrics.embed_dropped, n);
                warn!(error = %e, logs = n, "Vector store rejected the points; these logs have no vector");
            }
        }
    }

    /// Lite default: one point per pattern (`dedup_id`), repeats counted.
    async fn process_dedup(&mut self, items: Vec<EmbedItem>) {
        let mut groups: Vec<Group> = Vec::new();
        let mut index: HashMap<u64, usize> = HashMap::new();
        for item in items {
            let id = dedup_id(&item.service, item.level, &item.message);
            match index.get(&id) {
                Some(&i) => {
                    let g = &mut groups[i];
                    g.count += 1;
                    g.occurrences += 1;
                    if item.timestamp > g.newest_ts {
                        g.newest_ts = item.timestamp;
                        g.newest_log_id = item.log_id;
                    }
                }
                None => {
                    index.insert(id, groups.len());
                    groups.push(Group {
                        id,
                        newest_log_id: item.log_id,
                        newest_ts: item.timestamp,
                        count: 1,
                        occurrences: 1,
                        first: item,
                    });
                }
            }
        }

        let now = Instant::now();
        let mut touches = Vec::new();
        // Cached ids whose touch is due: checked before the touch is sent,
        // because the vector may have been deleted since it was cached.
        let mut due: Vec<(Group, VectorTouch)> = Vec::new();
        let mut unknown = Vec::new();
        for g in groups {
            match self.seen.bump(g.id) {
                Some(seen) => {
                    seen.add(g.count, g.newest_log_id, g.newest_ts);
                    let touch = if now.duration_since(seen.last_touch) >= self.cfg.touch_interval {
                        seen.take_touch(g.id, now)
                    } else {
                        None
                    };
                    match touch {
                        Some(t) => due.push((g, t)),
                        None => add(&self.metrics.embed_skipped_duplicate, g.count),
                    }
                }
                None => unknown.push(g),
            }
        }

        if !due.is_empty() || !unknown.is_empty() {
            touches.extend(self.create_or_touch(due, unknown, now).await);
        }
        self.send_touches(touches).await;
    }

    /// One `existing_ids` lookup for the due cached ids and the ids not in
    /// the cache. Existing points are touched; new ones, and cached ones
    /// whose point is gone (deleted by retention or the Lite vector cap),
    /// are embedded. Returns the touches to send.
    async fn create_or_touch(
        &mut self,
        due: Vec<(Group, VectorTouch)>,
        unknown: Vec<Group>,
        now: Instant,
    ) -> Vec<VectorTouch> {
        let mut touches = Vec::new();
        let ids: Vec<u64> = due
            .iter()
            .map(|(g, _)| g.id)
            .chain(unknown.iter().map(|g| g.id))
            .collect();
        let Some(existing) = self.lookup_existing(&ids).await else {
            // Lookup failed: touch the cached ones anyway (the store skips
            // an unknown id); the others get no vector this time.
            for (g, t) in due {
                add(&self.metrics.embed_skipped_duplicate, g.count);
                touches.push(t);
            }
            let n: u64 = unknown.iter().map(|g| g.count).sum();
            if n > 0 {
                add(&self.metrics.embed_dropped, n);
                warn!(
                    logs = n,
                    "Vector store lookup failed; these logs have no vector update"
                );
            }
            return touches;
        };

        let mut new = Vec::new();
        for (mut g, t) in due {
            if existing.contains(&g.id) {
                add(&self.metrics.embed_skipped_duplicate, g.count);
                touches.push(t);
            } else {
                self.seen.remove(g.id);
                add(&self.metrics.stale_vectors, 1);
                g.occurrences = t.add_occurrences;
                g.newest_log_id = t.log_id;
                g.newest_ts = t.timestamp;
                new.push(g);
            }
        }
        for g in unknown {
            if existing.contains(&g.id) {
                add(&self.metrics.embed_skipped_duplicate, g.count);
                touches.push(g.touch());
                touches.extend(self.seen.insert(g.id, Seen::new(now), now));
            } else {
                new.push(g);
            }
        }
        if new.is_empty() {
            return touches;
        }

        let n_logs: u64 = new.iter().map(|g| g.count).sum();
        let texts = new
            .iter()
            .map(|g| embedding_text(&g.first.service, g.first.level, &g.first.message))
            .collect();
        let embedded = match self.embedder.embed_batch(texts).await {
            Ok(v) => v,
            Err(e) => {
                add(&self.metrics.embed_dropped, n_logs);
                warn!(error = %e, logs = n_logs, "Embedding failed; these logs are stored but have no vector");
                return touches;
            }
        };
        let points: Vec<VectorPoint> = new
            .iter()
            .zip(embedded)
            .map(|(g, vector)| VectorPoint {
                id: g.id,
                vector,
                payload: VectorPayload {
                    log_id: g.newest_log_id,
                    service: g.first.service.clone(),
                    level: g.first.level,
                    message: g.first.message.clone(),
                    timestamp: g.newest_ts,
                    occurrences: g.occurrences,
                },
            })
            .collect();
        let vectors = Arc::clone(&self.vectors);
        match self
            .retry_unavailable(|| vectors.upsert(points.clone()))
            .await
        {
            Ok(()) => {
                add(&self.metrics.embedded, new.len() as u64);
                add(
                    &self.metrics.embed_skipped_duplicate,
                    n_logs - new.len() as u64,
                );
                for g in &new {
                    touches.extend(self.seen.insert(g.id, Seen::new(now), now));
                }
                debug!(points = new.len(), logs = n_logs, "Stored new vectors");
            }
            Err(e) => {
                add(&self.metrics.embed_dropped, n_logs);
                warn!(error = %e, logs = n_logs, "Vector store rejected the points; these logs have no vector");
            }
        }
        touches
    }

    /// Which of `ids` the vector store has; `None` if the lookup failed.
    async fn lookup_existing(&self, ids: &[u64]) -> Option<HashSet<u64>> {
        let mut found = HashSet::new();
        for chunk in ids.chunks(EXISTS_CHUNK) {
            let vectors = Arc::clone(&self.vectors);
            match self.retry_unavailable(|| vectors.existing_ids(chunk)).await {
                Ok(set) => found.extend(set),
                Err(e) => {
                    warn!(error = %e, ids = ids.len(), "Vector store lookup failed");
                    return None;
                }
            }
        }
        Some(found)
    }

    /// Timer and final flush of cached repeats. Ids whose point is gone
    /// (deleted by retention or the Lite vector cap) leave the cache, so
    /// their next repeat is embedded again instead of touching nothing.
    async fn flush_touches(&mut self, touches: Vec<VectorTouch>) {
        if touches.is_empty() {
            return;
        }
        let ids: Vec<u64> = touches.iter().map(|t| t.id).collect();
        let touches = match self.lookup_existing(&ids).await {
            Some(existing) => {
                let (keep, gone): (Vec<_>, Vec<_>) =
                    touches.into_iter().partition(|t| existing.contains(&t.id));
                for t in &gone {
                    self.seen.remove(t.id);
                }
                if !gone.is_empty() {
                    add(&self.metrics.stale_vectors, gone.len() as u64);
                    debug!(
                        patterns = gone.len(),
                        "Cached patterns lost their vector; their next repeat is embedded again"
                    );
                }
                keep
            }
            None => touches,
        };
        self.send_touches(touches).await;
    }

    async fn send_touches(&self, touches: Vec<VectorTouch>) {
        if touches.is_empty() {
            return;
        }
        let n = touches.len() as u64;
        let vectors = Arc::clone(&self.vectors);
        match self
            .retry_unavailable(|| vectors.touch(touches.clone()))
            .await
        {
            Ok(()) => add(&self.metrics.touches, n),
            Err(e) => {
                warn!(error = %e, touches = n, "Vector store touch failed; some repeat counts are lost")
            }
        }
    }

    /// Calls `f` until it returns anything but `Unavailable`, waiting with
    /// backoff in between. The run loop's stop token bounds it on shutdown.
    async fn retry_unavailable<T, F, Fut>(&self, mut f: F) -> StoreResult<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = StoreResult<T>>,
    {
        let mut wait = self.cfg.retry_initial;
        let max = self.cfg.retry_max.max(self.cfg.retry_initial);
        loop {
            match f().await {
                Err(e @ StoreError::Unavailable(_)) => {
                    warn!(error = %e, retry_in_secs = wait.as_secs_f64(), "Vector store unavailable; retrying");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(max);
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch_ids(mut t: Vec<VectorTouch>) -> Vec<(u64, u64)> {
        t.sort_by_key(|t| t.id);
        t.into_iter().map(|t| (t.id, t.add_occurrences)).collect()
    }

    #[test]
    fn seen_cache_evicts_least_recently_used_and_returns_its_pending_touch() {
        let now = Instant::now();
        let mut cache = SeenCache::new(2);
        assert!(cache.insert(1, Seen::new(now), now).is_empty());
        assert!(cache.insert(2, Seen::new(now), now).is_empty());
        // Use 1 so 2 is the least recently used.
        cache.bump(1).unwrap().add(1, Uuid::new_v4(), Utc::now());
        cache.bump(2).unwrap().add(5, Uuid::new_v4(), Utc::now());
        cache.bump(1).unwrap();
        let evicted = cache.insert(3, Seen::new(now), now);
        assert_eq!(touch_ids(evicted), vec![(2, 5)]);
        assert_eq!(cache.len(), 2);
        assert!(cache.bump(2).is_none());
        assert!(cache.bump(1).is_some());
        assert!(cache.bump(3).is_some());
    }

    #[test]
    fn seen_keeps_the_newest_log_and_sums_repeats() {
        let now = Instant::now();
        let mut seen = Seen::new(now);
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let t0 = Utc::now();
        seen.add(2, a, t0);
        seen.add(3, b, t0 - chrono::Duration::seconds(5));
        let touch = seen.take_touch(7, now).unwrap();
        assert_eq!(touch.add_occurrences, 5);
        assert_eq!(touch.log_id, a);
        assert_eq!(touch.timestamp, t0);
        assert!(seen.take_touch(7, now).is_none());
    }

    #[test]
    fn due_touches_respects_the_interval() {
        let start = Instant::now();
        let mut cache = SeenCache::new(10);
        cache.insert(1, Seen::new(start), start);
        cache.bump(1).unwrap().add(4, Uuid::new_v4(), Utc::now());
        let interval = Duration::from_secs(60);
        assert!(cache.due_touches(start, Some(interval)).is_empty());
        let later = start + interval;
        assert_eq!(
            touch_ids(cache.due_touches(later, Some(interval))),
            vec![(1, 4)]
        );
        assert!(cache.due_touches(later, None).is_empty());
    }

    #[test]
    fn zero_capacity_cache_remembers_nothing() {
        let now = Instant::now();
        let mut cache = SeenCache::new(0);
        assert!(cache.insert(1, Seen::new(now), now).is_empty());
        assert_eq!(cache.len(), 0);
    }
}
