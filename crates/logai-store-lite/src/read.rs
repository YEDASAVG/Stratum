//! Read-only connection pool and every read query (lite.md 4.4).
//!
//! Readers are `SQLITE_OPEN_READ_ONLY` connections in WAL mode, so they never
//! wait for the writer. Each call takes one connection, runs on a blocking
//! thread, and puts the connection back.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use logai_store::{
    BucketQuery, BucketStats, LogQuery, LogRow, LogStats, MAX_QUERY_LIMIT, MAX_SEARCH_LIMIT,
    Metric, Order, StoreError, StoreResult, VectorFilter, VectorHit, VectorPayload,
    level_from_stored, level_str,
};
use rusqlite::{Connection, OptionalExtension, ToSql};
use tokio::sync::Semaphore;
use uuid::Uuid;
use zerocopy::IntoBytes;

use crate::error::{backend, map_err};
use crate::schema::open_reader;
use crate::text::{TextFilter, text_filter};
use crate::{level_code, level_from_code, ms, point_id_from_sql, point_id_to_sql};

/// Level code of `LogLevel::Error` in the `logs.level` column.
const ERROR_CODE: i64 = 4;

pub(crate) struct ReaderPool {
    path: PathBuf,
    conns: Mutex<Vec<Connection>>,
    permits: Semaphore,
}

impl ReaderPool {
    pub(crate) fn open(path: PathBuf, size: usize) -> StoreResult<Self> {
        let size = size.max(1);
        let conns = (0..size)
            .map(|_| open_reader(&path))
            .collect::<StoreResult<Vec<_>>>()?;
        Ok(Self {
            path,
            conns: Mutex::new(conns),
            permits: Semaphore::new(size),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops handing out connections and closes the idle ones.
    pub(crate) fn close(&self) {
        self.permits.close();
        self.lock().clear();
    }

    /// Runs `f` with a pooled connection on a blocking thread.
    pub(crate) async fn run<T, F>(self: &Arc<Self>, f: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
    {
        let permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| StoreError::Closed)?;
        let pool = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || {
            // A connection lost to a panic is replaced here.
            let conn = match pool.lock().pop() {
                Some(conn) => conn,
                None => open_reader(&pool.path)?,
            };
            let result = f(&conn);
            if !pool.permits.is_closed() {
                pool.lock().push(conn);
            }
            result
        })
        .await
        .map_err(|e| backend(format!("SQLite reader task failed: {e}")))?;
        drop(permit);
        result
    }
}

fn row_from_sql(
    id: Vec<u8>,
    ts: i64,
    level: i64,
    service: String,
    message: String,
) -> StoreResult<LogRow> {
    Ok(LogRow {
        id: Uuid::from_slice(&id).map_err(|e| backend(format!("bad log id in database: {e}")))?,
        timestamp: from_ms(ts)?,
        level: level_from_code(level)
            .ok_or_else(|| backend(format!("bad level code {level} in database")))?,
        service,
        message,
    })
}

pub(crate) fn from_ms(ts: i64) -> StoreResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ts)
        .ok_or_else(|| backend(format!("timestamp {ts} ms is out of range")))
}

/// `LogStore::query`.
pub(crate) fn query_logs(conn: &Connection, q: &LogQuery) -> StoreResult<Vec<LogRow>> {
    let limit = q.limit.min(MAX_QUERY_LIMIT);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT l.id, l.ts, l.level, s.name, l.message \
         FROM logs l JOIN services s ON s.id = l.service_id WHERE 1",
    );
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    match text_filter(q.text.as_deref()) {
        TextFilter::None => {}
        TextFilter::MatchNothing => return Ok(Vec::new()),
        TextFilter::Fts(expr) => {
            sql.push_str(" AND l.rowid IN (SELECT rowid FROM logs_fts WHERE logs_fts MATCH ?)");
            args.push(Box::new(expr));
        }
    }
    if let Some(service) = &q.service {
        sql.push_str(" AND l.service_id = (SELECT id FROM services WHERE name = ?)");
        args.push(Box::new(service.clone()));
    }
    if let Some(level) = q.level {
        sql.push_str(" AND l.level = ?");
        args.push(Box::new(level_code(level)));
    }
    if let Some(since) = q.since {
        sql.push_str(" AND l.ts >= ?");
        args.push(Box::new(ms(since)));
    }
    if let Some(until) = q.until {
        sql.push_str(" AND l.ts <= ?");
        args.push(Box::new(ms(until)));
    }
    sql.push_str(match q.order {
        Order::NewestFirst => " ORDER BY l.ts DESC, l.rowid DESC",
        Order::OldestFirst => " ORDER BY l.ts ASC, l.rowid ASC",
    });
    sql.push_str(" LIMIT ?");
    args.push(Box::new(i64::from(limit)));

    let mut stmt = conn.prepare_cached(&sql).map_err(map_err)?;
    let raw = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(map_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_err)?;
    raw.into_iter()
        .map(|(id, ts, level, service, message)| row_from_sql(id, ts, level, service, message))
        .collect()
}

/// `LogStore::services`.
pub(crate) fn services(conn: &Connection) -> StoreResult<Vec<String>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT name FROM services s \
             WHERE EXISTS (SELECT 1 FROM logs WHERE service_id = s.id) ORDER BY name",
        )
        .map_err(map_err)?;
    stmt.query_map([], |r| r.get(0))
        .map_err(map_err)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(map_err)
}

/// `LogStore::stats` without `storage_bytes`. One read transaction, so the
/// four counts agree with each other.
pub(crate) fn stats(conn: &Connection, now: DateTime<Utc>) -> StoreResult<LogStats> {
    let day_ago = ms(now) - 24 * 60 * 60 * 1000;
    let count = |sql: &str, args: &[&dyn ToSql]| -> StoreResult<u64> {
        let n: i64 = conn
            .prepare_cached(sql)
            .map_err(map_err)?
            .query_row(args, |r| r.get(0))
            .map_err(map_err)?;
        Ok(n.max(0) as u64)
    };
    conn.execute_batch("BEGIN").map_err(map_err)?;
    let result = (|| {
        Ok(LogStats {
            total_logs: count("SELECT count(*) FROM logs", &[])?,
            logs_24h: count("SELECT count(*) FROM logs WHERE ts > ?1", &[&day_ago])?,
            error_count: count("SELECT count(*) FROM logs WHERE level = ?1", &[&ERROR_CODE])?,
            services_count: count(
                "SELECT count(*) FROM services s \
                 WHERE EXISTS (SELECT 1 FROM logs WHERE service_id = s.id)",
                &[],
            )?,
            storage_bytes: None,
        })
    })();
    // Ending a read transaction cannot lose data; ignore a failure here so
    // the real error (if any) is the one reported.
    let _ = conn.execute_batch("COMMIT");
    result
}

fn metric_of(rows: i64, errors: i64, metric: Metric) -> f64 {
    match metric {
        Metric::ErrorCount => errors as f64,
        Metric::LogVolume => rows as f64,
        Metric::ErrorRate if rows == 0 => 0.0,
        Metric::ErrorRate => errors as f64 * 100.0 / rows as f64,
    }
}

/// `LogStore::metric_value`: rows of `service` with `ts > since`.
pub(crate) fn metric_value(
    conn: &Connection,
    service: &str,
    metric: Metric,
    since: DateTime<Utc>,
) -> StoreResult<f64> {
    let (rows, errors): (i64, i64) = conn
        .prepare_cached(
            "SELECT count(*), coalesce(sum(level = ?3), 0) FROM logs \
             WHERE service_id = (SELECT id FROM services WHERE name = ?1) AND ts > ?2",
        )
        .map_err(map_err)?
        .query_row(rusqlite::params![service, ms(since), ERROR_CODE], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(map_err)?;
    Ok(metric_of(rows, errors, metric))
}

/// `LogStore::bucket_stats`. SQL groups rows into epoch-aligned buckets
/// (floor division, also right for times before 1970); mean and population
/// standard deviation are computed in Rust in two passes, because bundled
/// SQLite has no `sqrt` and the one-pass `avg(x*x) - avg(x)^2` loses
/// precision when the spread is tiny.
pub(crate) fn bucket_stats(conn: &Connection, q: &BucketQuery) -> StoreResult<BucketStats> {
    if q.bucket_secs == 0 {
        return Err(StoreError::InvalidInput("bucket_secs must be > 0".into()));
    }
    let width = i64::from(q.bucket_secs) * 1000;
    let mut stmt = conn
        .prepare_cached(
            "SELECT count(*), coalesce(sum(level = ?4), 0) FROM logs \
             WHERE service_id = (SELECT id FROM services WHERE name = ?1) AND ts > ?2 \
             GROUP BY CASE WHEN ts >= 0 THEN ts / ?3 ELSE (ts + 1) / ?3 - 1 END",
        )
        .map_err(map_err)?;
    let values: Vec<f64> = stmt
        .query_map(
            rusqlite::params![q.service, ms(q.since), width, ERROR_CODE],
            |r| Ok(metric_of(r.get(0)?, r.get(1)?, q.metric)),
        )
        .map_err(map_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_err)?
        .into_iter()
        .filter(|v| !q.skip_zero_buckets || *v != 0.0)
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

/// `VectorStore::search`. `vector` has already been checked for length.
pub(crate) fn search(
    conn: &Connection,
    vector: &[f32],
    filter: &VectorFilter,
    limit: usize,
) -> StoreResult<Vec<VectorHit>> {
    let k = limit.min(MAX_SEARCH_LIMIT);
    if k == 0 {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT id, distance, service, level, ts, log_id, message, occurrences \
         FROM vec_logs WHERE embedding MATCH ? AND k = ?",
    );
    let mut args: Vec<Box<dyn ToSql>> =
        vec![Box::new(vector.as_bytes().to_vec()), Box::new(k as i64)];
    if let Some(service) = &filter.service {
        sql.push_str(" AND service = ?");
        args.push(Box::new(service.clone()));
    }
    if let Some(level) = filter.level {
        sql.push_str(" AND level = ?");
        args.push(Box::new(level_str(level)));
    }
    if let Some(since) = filter.since {
        sql.push_str(" AND ts >= ?");
        args.push(Box::new(ms(since)));
    }
    if let Some(until) = filter.until {
        sql.push_str(" AND ts <= ?");
        args.push(Box::new(ms(until)));
    }
    sql.push_str(" ORDER BY distance");

    type Raw = (i64, f64, String, String, i64, Vec<u8>, String, i64);
    let mut stmt = conn.prepare_cached(&sql).map_err(map_err)?;
    let raw: Vec<Raw> = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .map_err(map_err)?
        .collect::<Result<_, _>>()
        .map_err(map_err)?;
    raw.into_iter()
        .map(
            |(id, distance, service, level, ts, log_id, message, occurrences)| {
                Ok(VectorHit {
                    id: point_id_from_sql(id),
                    // vec0 returns cosine distance; similarity is 1 - distance.
                    score: (1.0 - distance) as f32,
                    payload: VectorPayload {
                        log_id: Uuid::from_slice(&log_id)
                            .map_err(|e| backend(format!("bad vector log_id: {e}")))?,
                        service,
                        level: level_from_stored(&level)
                            .ok_or_else(|| backend(format!("bad vector level {level:?}")))?,
                        message,
                        timestamp: from_ms(ts)?,
                        occurrences: occurrences.max(1) as u64,
                    },
                })
            },
        )
        .collect()
}

/// `VectorStore::existing_ids`.
pub(crate) fn existing_ids(conn: &Connection, ids: &[u64]) -> StoreResult<HashSet<u64>> {
    let mut stmt = conn
        .prepare_cached("SELECT 1 FROM vec_logs WHERE id = ?1")
        .map_err(map_err)?;
    let mut found = HashSet::new();
    for id in ids {
        if stmt
            .query_row([point_id_to_sql(*id)], |_| Ok(()))
            .optional()
            .map_err(map_err)?
            .is_some()
        {
            found.insert(*id);
        }
    }
    Ok(found)
}

/// `VectorStore::count`. Counts the `vec_logs_rowids` shadow table (one row
/// per live vector in the pinned sqlite-vec 0.1.9), which is a plain b-tree
/// count instead of a full `vec0` scan (about 1 ms instead of 70 ms at 200k).
pub(crate) fn vector_count(conn: &Connection) -> StoreResult<u64> {
    let n: i64 = conn
        .prepare_cached("SELECT count(*) FROM vec_logs_rowids")
        .map_err(map_err)?
        .query_row([], |r| r.get(0))
        .map_err(map_err)?;
    Ok(n.max(0) as u64)
}

/// Used by tests and the bench: vec0 chunk count and live rows per chunk.
pub(crate) fn vector_chunks(conn: &Connection) -> StoreResult<HashMap<i64, i64>> {
    let mut stmt = conn
        .prepare_cached("SELECT chunk_id, count(*) FROM vec_logs_rowids GROUP BY chunk_id")
        .map_err(map_err)?;
    let mut chunks: HashMap<i64, i64> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(map_err)?
        .collect::<Result<_, _>>()
        .map_err(map_err)?;
    let all: Vec<i64> = conn
        .prepare_cached("SELECT rowid FROM vec_logs_chunks")
        .map_err(map_err)?
        .query_map([], |r| r.get(0))
        .map_err(map_err)?
        .collect::<Result<_, _>>()
        .map_err(map_err)?;
    for chunk in all {
        chunks.entry(chunk).or_insert(0);
    }
    Ok(chunks)
}
