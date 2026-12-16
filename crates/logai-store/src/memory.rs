//! In-memory `LogStore` + `VectorStore` for tests (feature `test-util`).
//!
//! It passes both conformance suites, so other crates can use it as a fake
//! backend for API, pipeline and runner tests. It is not built for speed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::{
    BucketQuery, BucketStats, EMBEDDING_DIM, LogEntry, LogLevel, LogQuery, LogRow, LogStats,
    LogStore, MAX_QUERY_LIMIT, MAX_SEARCH_LIMIT, Metric, Order, StoreError, StoreResult,
    VectorFilter, VectorHit, VectorPayload, VectorPoint, VectorStore, VectorTouch,
};

/// One store object that implements both traits, like `SqliteStore` does.
#[derive(Debug, Default)]
pub struct MemoryStore {
    logs: Mutex<Vec<LogRow>>,
    vectors: Mutex<BTreeMap<u64, (Vec<f32>, VectorPayload)>>,
}

impl MemoryStore {
    /// A new, empty store.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in another test thread must not hide this test's result.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn to_ms(ts: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ts.timestamp_millis()).unwrap_or(ts)
}

/// Lower-case words made of letters and digits, like an FTS tokenizer.
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Every query word must match: each of its tokens is the start of some
/// message token. A word without letters or digits matches nothing.
fn text_matches(message: &str, words: &[Vec<String>]) -> bool {
    let msg = tokens(message);
    words.iter().all(|word| {
        !word.is_empty()
            && word
                .iter()
                .all(|t| msg.iter().any(|m| m.starts_with(t.as_str())))
    })
}

fn metric_of(rows: &[&LogRow], metric: Metric) -> f64 {
    let total = rows.len() as f64;
    let errors = rows.iter().filter(|r| r.level == LogLevel::Error).count() as f64;
    match metric {
        Metric::ErrorCount => errors,
        Metric::LogVolume => total,
        Metric::ErrorRate if total == 0.0 => 0.0,
        Metric::ErrorRate => errors * 100.0 / total,
    }
}

fn check_dim(vector: &[f32]) -> StoreResult<()> {
    if vector.len() == EMBEDDING_DIM {
        Ok(())
    } else {
        Err(StoreError::InvalidInput(format!(
            "vector has {} values, expected {EMBEDDING_DIM}",
            vector.len()
        )))
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        dot += f64::from(*x) * f64::from(*y);
        na += f64::from(*x) * f64::from(*x);
        nb += f64::from(*y) * f64::from(*y);
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        (dot / (na.sqrt() * nb.sqrt())) as f32
    }
}

#[async_trait]
impl LogStore for MemoryStore {
    fn backend_name(&self) -> &'static str {
        "memory"
    }

    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }

    async fn insert_batch(&self, entries: &[LogEntry]) -> StoreResult<()> {
        let mut logs = lock(&self.logs);
        logs.extend(entries.iter().map(|e| LogRow {
            id: e.id,
            timestamp: to_ms(e.timestamp),
            level: e.level,
            service: e.service.clone(),
            message: e.message.clone(),
        }));
        Ok(())
    }

    async fn query(&self, query: &LogQuery) -> StoreResult<Vec<LogRow>> {
        let limit = query.limit.min(MAX_QUERY_LIMIT) as usize;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let words: Vec<Vec<String>> = query
            .text
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .map(tokens)
            .collect();
        let logs = lock(&self.logs);
        let mut rows: Vec<LogRow> = logs
            .iter()
            .filter(|r| query.service.as_ref().is_none_or(|s| &r.service == s))
            .filter(|r| query.level.is_none_or(|l| r.level == l))
            .filter(|r| query.since.is_none_or(|t| r.timestamp >= to_ms(t)))
            .filter(|r| query.until.is_none_or(|t| r.timestamp <= to_ms(t)))
            .filter(|r| words.is_empty() || text_matches(&r.message, &words))
            .cloned()
            .collect();
        match query.order {
            Order::NewestFirst => rows.sort_by_key(|r| std::cmp::Reverse(r.timestamp)),
            Order::OldestFirst => rows.sort_by_key(|r| r.timestamp),
        }
        rows.truncate(limit);
        Ok(rows)
    }

    async fn services(&self) -> StoreResult<Vec<String>> {
        let logs = lock(&self.logs);
        let set: BTreeSet<&str> = logs.iter().map(|r| r.service.as_str()).collect();
        Ok(set.into_iter().map(str::to_string).collect())
    }

    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        let logs = lock(&self.logs);
        let day_ago = to_ms(now) - chrono::Duration::hours(24);
        let services: HashSet<&str> = logs.iter().map(|r| r.service.as_str()).collect();
        Ok(LogStats {
            total_logs: logs.len() as u64,
            logs_24h: logs.iter().filter(|r| r.timestamp > day_ago).count() as u64,
            error_count: logs.iter().filter(|r| r.level == LogLevel::Error).count() as u64,
            services_count: services.len() as u64,
            storage_bytes: None,
        })
    }

    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64> {
        let logs = lock(&self.logs);
        let rows: Vec<&LogRow> = logs
            .iter()
            .filter(|r| r.service == service && r.timestamp > to_ms(since))
            .collect();
        Ok(metric_of(&rows, metric))
    }

    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats> {
        if query.bucket_secs == 0 {
            return Err(StoreError::InvalidInput("bucket_secs must be > 0".into()));
        }
        let width = i64::from(query.bucket_secs) * 1000;
        let logs = lock(&self.logs);
        let mut buckets: HashMap<i64, Vec<&LogRow>> = HashMap::new();
        for r in logs
            .iter()
            .filter(|r| r.service == query.service && r.timestamp > to_ms(query.since))
        {
            let key = r.timestamp.timestamp_millis().div_euclid(width);
            buckets.entry(key).or_default().push(r);
        }
        let values: Vec<f64> = buckets
            .values()
            .map(|rows| metric_of(rows, query.metric))
            .filter(|v| !query.skip_zero_buckets || *v != 0.0)
            .collect();
        if values.is_empty() {
            return Ok(BucketStats::default());
        }
        let n = values.len() as f64;
        let avg = values.iter().sum::<f64>() / n;
        let var = values.iter().map(|v| (v - avg) * (v - avg)).sum::<f64>() / n;
        Ok(BucketStats {
            avg,
            stddev_pop: var.max(0.0).sqrt(),
            buckets: values.len() as u64,
        })
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        let mut logs = lock(&self.logs);
        let before = logs.len();
        logs.retain(|r| r.timestamp >= to_ms(cutoff));
        Ok((before - logs.len()) as u64)
    }
}

#[async_trait]
impl VectorStore for MemoryStore {
    fn backend_name(&self) -> &'static str {
        "memory"
    }

    async fn ensure_ready(&self) -> StoreResult<()> {
        Ok(())
    }

    async fn upsert(&self, points: Vec<VectorPoint>) -> StoreResult<()> {
        // Check everything first so a bad point stores nothing.
        for p in &points {
            check_dim(&p.vector)?;
        }
        let mut vectors = lock(&self.vectors);
        for mut p in points {
            p.payload.timestamp = to_ms(p.payload.timestamp);
            vectors.insert(p.id, (p.vector, p.payload));
        }
        Ok(())
    }

    async fn existing_ids(&self, ids: &[u64]) -> StoreResult<HashSet<u64>> {
        let vectors = lock(&self.vectors);
        Ok(ids
            .iter()
            .copied()
            .filter(|id| vectors.contains_key(id))
            .collect())
    }

    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()> {
        let mut vectors = lock(&self.vectors);
        for t in touches {
            if let Some((_, payload)) = vectors.get_mut(&t.id) {
                let ts = to_ms(t.timestamp);
                if ts > payload.timestamp {
                    payload.timestamp = ts;
                    payload.log_id = t.log_id;
                }
                payload.occurrences += t.add_occurrences;
            }
        }
        Ok(())
    }

    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>> {
        check_dim(vector)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let vectors = lock(&self.vectors);
        let mut hits: Vec<VectorHit> = vectors
            .iter()
            .filter(|(_, (_, p))| filter.service.as_ref().is_none_or(|s| &p.service == s))
            .filter(|(_, (_, p))| filter.level.is_none_or(|l| p.level == l))
            .filter(|(_, (_, p))| filter.since.is_none_or(|t| p.timestamp >= to_ms(t)))
            .filter(|(_, (_, p))| filter.until.is_none_or(|t| p.timestamp <= to_ms(t)))
            .map(|(id, (v, p))| VectorHit {
                id: *id,
                score: cosine(vector, v),
                payload: p.clone(),
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(limit.min(MAX_SEARCH_LIMIT));
        Ok(hits)
    }

    async fn count(&self) -> StoreResult<u64> {
        Ok(lock(&self.vectors).len() as u64)
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        let mut vectors = lock(&self.vectors);
        let before = vectors.len();
        vectors.retain(|_, (_, p)| p.timestamp >= to_ms(cutoff));
        Ok((before - vectors.len()) as u64)
    }
}
