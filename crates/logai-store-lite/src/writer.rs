//! The single writer thread (lite.md 4.5).
//!
//! One OS thread owns the only read-write connection. Async callers send a
//! `Command` over a bounded channel and wait for the reply. Every command is
//! one transaction, so a batch is stored completely or not at all, and large
//! deletes are cut into chunks (one command per chunk) so ingest is never
//! blocked for long.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use logai_store::StoreResult;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::{mpsc, oneshot};
use zerocopy::IntoBytes;

use crate::error::{backend, map_err};

/// Commands waiting for the writer (lite.md 4.5).
pub(crate) const CHANNEL_CAPACITY: usize = 64;

/// Rows per vec0 chunk (sqlite-vec default for `vec0` tables).
pub(crate) const VEC_CHUNK_SIZE: i64 = 1024;

/// A chunk (other than the newest) holding fewer live vectors than this is
/// emptied by `CompactVectors`, so sqlite-vec can free it.
const SPARSE_CHUNK_LIVE: i64 = VEC_CHUNK_SIZE / 4;

/// More cached service ids than this and the cache starts over.
const SERVICE_CACHE_MAX: usize = 10_000;

/// One log row ready for SQLite.
#[derive(Debug)]
pub(crate) struct NewLog {
    pub id: [u8; 16],
    pub ts: i64,
    pub level: i64,
    pub service: String,
    pub message: String,
    pub raw: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub error_category: Option<String>,
    pub fields: Option<String>,
    pub ingested_at: i64,
}

/// One vector row ready for SQLite. `id` holds the u64 point id's bits.
#[derive(Debug)]
pub(crate) struct NewPoint {
    pub id: i64,
    pub embedding: Vec<f32>,
    pub service: String,
    pub level: &'static str,
    pub ts: i64,
    pub log_id: [u8; 16],
    pub message: String,
    pub occurrences: i64,
}

/// All touches of one id in one call, already merged.
#[derive(Debug)]
pub(crate) struct MergedTouch {
    pub id: i64,
    pub log_id: [u8; 16],
    pub ts: i64,
    pub add_occurrences: u64,
}

/// Result of one `PRAGMA incremental_vacuum(n)` step.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VacuumStep {
    pub freed: u64,
    pub remaining: u64,
}

type Reply<T> = oneshot::Sender<StoreResult<T>>;

pub(crate) enum Command {
    InsertLogs(Vec<NewLog>, Reply<()>),
    /// Deletes up to `limit` logs with `ts < cutoff`; replies the count.
    DeleteLogs {
        cutoff: i64,
        limit: usize,
        reply: Reply<u64>,
    },
    UpsertVectors(Vec<NewPoint>, Reply<()>),
    TouchVectors(Vec<MergedTouch>, Reply<()>),
    /// Deletes up to `limit` vectors with `ts < cutoff`; replies the count.
    DeleteVectors {
        cutoff: i64,
        limit: usize,
        reply: Reply<u64>,
    },
    /// Deletes up to `limit` of the oldest vectors above `cap`.
    EnforceVectorCap {
        cap: u64,
        limit: usize,
        reply: Reply<u64>,
    },
    /// Moves up to `limit` vectors out of sparse vec0 chunks.
    CompactVectors {
        limit: usize,
        reply: Reply<u64>,
    },
    IncrementalVacuum {
        pages: u32,
        reply: Reply<VacuumStep>,
    },
    /// `wal_checkpoint(PASSIVE)`: copies what it can without waiting for
    /// readers, so it never blocks the writer.
    Checkpoint(Reply<()>),
    /// Checkpoint, optimize, then stop the thread.
    Close(Reply<()>),
}

pub(crate) struct Writer {
    conn: Connection,
    services: HashMap<String, i64>,
}

impl Writer {
    pub(crate) fn new(conn: Connection) -> Self {
        Self {
            conn,
            services: HashMap::new(),
        }
    }

    /// The thread body: serve commands until `Close` or until every sender
    /// is gone (store dropped without `close`; the connection then closes
    /// normally and SQLite checkpoints on its own).
    pub(crate) fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                Command::InsertLogs(rows, reply) => respond(reply, || self.insert_logs(rows)),
                Command::DeleteLogs {
                    cutoff,
                    limit,
                    reply,
                } => respond(reply, || self.delete_logs(cutoff, limit)),
                Command::UpsertVectors(points, reply) => {
                    respond(reply, || self.upsert_vectors(points))
                }
                Command::TouchVectors(touches, reply) => {
                    respond(reply, || self.touch_vectors(touches))
                }
                Command::DeleteVectors {
                    cutoff,
                    limit,
                    reply,
                } => respond(reply, || self.delete_vectors(cutoff, limit)),
                Command::EnforceVectorCap { cap, limit, reply } => {
                    respond(reply, || self.enforce_vector_cap(cap, limit))
                }
                Command::CompactVectors { limit, reply } => {
                    respond(reply, || self.compact_vectors(limit))
                }
                Command::IncrementalVacuum { pages, reply } => {
                    respond(reply, || self.incremental_vacuum(pages))
                }
                Command::Checkpoint(reply) => respond(reply, || self.checkpoint("PASSIVE")),
                Command::Close(reply) => {
                    respond(reply, || {
                        self.checkpoint("TRUNCATE")?;
                        self.conn.execute_batch("PRAGMA optimize;").map_err(map_err)
                    });
                    // Commands queued behind Close are dropped with the
                    // receiver; their callers see `Closed`.
                    return;
                }
            }
        }
    }

    fn insert_logs(&mut self, rows: Vec<NewLog>) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(map_err)?;
        let mut added: HashMap<String, i64> = HashMap::new();
        {
            let mut find_service = tx
                .prepare_cached("SELECT id FROM services WHERE name = ?1")
                .map_err(map_err)?;
            let mut add_service = tx
                .prepare_cached("INSERT INTO services(name) VALUES (?1)")
                .map_err(map_err)?;
            let mut add_log = tx
                .prepare_cached(
                    "INSERT INTO logs(id, ts, level, service_id, message, raw, trace_id, \
                     span_id, error_category, fields, ingested_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )
                .map_err(map_err)?;
            let mut add_fts = tx
                .prepare_cached("INSERT INTO logs_fts(rowid, message) VALUES (?1, ?2)")
                .map_err(map_err)?;

            for row in &rows {
                let service_id = match self
                    .services
                    .get(&row.service)
                    .or_else(|| added.get(&row.service))
                {
                    Some(id) => *id,
                    None => {
                        let found: Option<i64> = find_service
                            .query_row([&row.service], |r| r.get(0))
                            .optional()
                            .map_err(map_err)?;
                        let id = match found {
                            Some(id) => id,
                            None => {
                                add_service.execute([&row.service]).map_err(map_err)?;
                                tx.last_insert_rowid()
                            }
                        };
                        added.insert(row.service.clone(), id);
                        id
                    }
                };
                add_log
                    .execute(params![
                        &row.id[..],
                        row.ts,
                        row.level,
                        service_id,
                        row.message,
                        row.raw,
                        row.trace_id,
                        row.span_id,
                        row.error_category,
                        row.fields,
                        row.ingested_at,
                    ])
                    .map_err(map_err)?;
                let rowid = tx.last_insert_rowid();
                add_fts
                    .execute(params![rowid, row.message])
                    .map_err(map_err)?;
            }
        }
        tx.commit().map_err(map_err)?;
        // Only ids that are committed may enter the cache.
        if self.services.len() + added.len() > SERVICE_CACHE_MAX {
            self.services.clear();
        }
        self.services.extend(added);
        Ok(())
    }

    fn delete_logs(&mut self, cutoff: i64, limit: usize) -> StoreResult<u64> {
        let tx = self.conn.transaction().map_err(map_err)?;
        let deleted = {
            let rowids: Vec<i64> = tx
                .prepare_cached("SELECT rowid FROM logs WHERE ts < ?1 ORDER BY ts LIMIT ?2")
                .map_err(map_err)?
                .query_map(params![cutoff, limit as i64], |r| r.get(0))
                .map_err(map_err)?
                .collect::<Result<_, _>>()
                .map_err(map_err)?;
            let mut del_fts = tx
                .prepare_cached("DELETE FROM logs_fts WHERE rowid = ?1")
                .map_err(map_err)?;
            let mut del_log = tx
                .prepare_cached("DELETE FROM logs WHERE rowid = ?1")
                .map_err(map_err)?;
            for rowid in &rowids {
                del_fts.execute([rowid]).map_err(map_err)?;
                del_log.execute([rowid]).map_err(map_err)?;
            }
            rowids.len() as u64
        };
        tx.commit().map_err(map_err)?;
        Ok(deleted)
    }

    fn upsert_vectors(&mut self, points: Vec<NewPoint>) -> StoreResult<()> {
        if points.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(map_err)?;
        {
            // vec0 has no INSERT OR REPLACE: delete, then insert.
            let mut del = tx
                .prepare_cached("DELETE FROM vec_logs WHERE id = ?1")
                .map_err(map_err)?;
            let mut ins = tx
                .prepare_cached(
                    "INSERT INTO vec_logs(id, embedding, service, level, ts, log_id, message, \
                     occurrences) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(map_err)?;
            for p in &points {
                del.execute([p.id]).map_err(map_err)?;
                ins.execute(params![
                    p.id,
                    p.embedding.as_slice().as_bytes(),
                    p.service,
                    p.level,
                    p.ts,
                    &p.log_id[..],
                    p.message,
                    p.occurrences,
                ])
                .map_err(map_err)?;
            }
        }
        tx.commit().map_err(map_err)
    }

    fn touch_vectors(&mut self, touches: Vec<MergedTouch>) -> StoreResult<()> {
        if touches.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(map_err)?;
        {
            let mut get = tx
                .prepare_cached("SELECT ts, occurrences FROM vec_logs WHERE id = ?1")
                .map_err(map_err)?;
            let mut move_forward = tx
                .prepare_cached(
                    "UPDATE vec_logs SET ts = ?2, log_id = ?3, occurrences = ?4 WHERE id = ?1",
                )
                .map_err(map_err)?;
            let mut count_only = tx
                .prepare_cached("UPDATE vec_logs SET occurrences = ?2 WHERE id = ?1")
                .map_err(map_err)?;
            for t in &touches {
                let current: Option<(i64, i64)> = get
                    .query_row([t.id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(map_err)?;
                // Unknown ids are ignored (contract).
                let Some((ts, occurrences)) = current else {
                    continue;
                };
                let add = i64::try_from(t.add_occurrences).unwrap_or(i64::MAX);
                let total = occurrences.saturating_add(add);
                if t.ts > ts {
                    move_forward
                        .execute(params![t.id, t.ts, &t.log_id[..], total])
                        .map_err(map_err)?;
                } else {
                    count_only.execute(params![t.id, total]).map_err(map_err)?;
                }
            }
        }
        tx.commit().map_err(map_err)
    }

    fn delete_vectors(&mut self, cutoff: i64, limit: usize) -> StoreResult<u64> {
        let tx = self.conn.transaction().map_err(map_err)?;
        let deleted = {
            let ids: Vec<i64> = tx
                .prepare_cached("SELECT id FROM vec_logs WHERE ts < ?1 LIMIT ?2")
                .map_err(map_err)?
                .query_map(params![cutoff, limit as i64], |r| r.get(0))
                .map_err(map_err)?
                .collect::<Result<_, _>>()
                .map_err(map_err)?;
            delete_vector_ids(&tx, &ids)?
        };
        tx.commit().map_err(map_err)?;
        Ok(deleted)
    }

    fn enforce_vector_cap(&mut self, cap: u64, limit: usize) -> StoreResult<u64> {
        let tx = self.conn.transaction().map_err(map_err)?;
        let deleted = {
            let count: i64 = tx
                .query_row("SELECT count(*) FROM vec_logs_rowids", [], |r| r.get(0))
                .map_err(map_err)?;
            let excess = (count.max(0) as u64).saturating_sub(cap);
            if excess == 0 {
                0
            } else {
                let n = excess.min(limit as u64) as i64;
                let ids: Vec<i64> = tx
                    .prepare_cached("SELECT id FROM vec_logs ORDER BY ts, id LIMIT ?1")
                    .map_err(map_err)?
                    .query_map([n], |r| r.get(0))
                    .map_err(map_err)?
                    .collect::<Result<_, _>>()
                    .map_err(map_err)?;
                delete_vector_ids(&tx, &ids)?
            }
        };
        tx.commit().map_err(map_err)?;
        Ok(deleted)
    }

    /// sqlite-vec 0.1.9 appends new vectors to the newest chunk and frees a
    /// chunk only once it is completely empty. Vectors that keep being
    /// touched outlive their neighbours and can pin a mostly empty 1.5 MB
    /// chunk each. This re-inserts the vectors of sparse chunks (fewer than a
    /// quarter full, not the newest) so those chunks empty out and are freed.
    /// Uses the `vec_logs_rowids` and `vec_logs_chunks` shadow tables of the
    /// pinned sqlite-vec version.
    fn compact_vectors(&mut self, limit: usize) -> StoreResult<u64> {
        let tx = self.conn.transaction().map_err(map_err)?;
        let moved = {
            let newest: Option<i64> = tx
                .query_row("SELECT max(rowid) FROM vec_logs_chunks", [], |r| r.get(0))
                .map_err(map_err)?;
            let Some(newest) = newest else {
                return Ok(0);
            };
            let ids: Vec<i64> = tx
                .prepare_cached(
                    // For integer primary keys the shadow table's rowid is the
                    // point id (its `id` column is only used for text keys).
                    "SELECT rowid FROM vec_logs_rowids WHERE chunk_id IN ( \
                       SELECT chunk_id FROM vec_logs_rowids \
                       WHERE chunk_id IS NOT NULL AND chunk_id <> ?1 \
                       GROUP BY chunk_id HAVING count(*) < ?2) \
                     ORDER BY chunk_id LIMIT ?3",
                )
                .map_err(map_err)?
                .query_map(params![newest, SPARSE_CHUNK_LIVE, limit as i64], |r| {
                    r.get(0)
                })
                .map_err(map_err)?
                .collect::<Result<_, _>>()
                .map_err(map_err)?;
            let mut read = tx
                .prepare_cached(
                    "SELECT embedding, service, level, ts, log_id, message, occurrences \
                     FROM vec_logs WHERE id = ?1",
                )
                .map_err(map_err)?;
            let mut del = tx
                .prepare_cached("DELETE FROM vec_logs WHERE id = ?1")
                .map_err(map_err)?;
            let mut ins = tx
                .prepare_cached(
                    "INSERT INTO vec_logs(id, embedding, service, level, ts, log_id, message, \
                     occurrences) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(map_err)?;
            let mut moved = 0u64;
            for id in &ids {
                type Row = (
                    Vec<u8>,
                    Option<String>,
                    Option<String>,
                    Option<i64>,
                    Option<Vec<u8>>,
                    Option<String>,
                    Option<i64>,
                );
                let row: Option<Row> = read
                    .query_row([id], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    })
                    .optional()
                    .map_err(map_err)?;
                let Some((embedding, service, level, ts, log_id, message, occurrences)) = row
                else {
                    continue;
                };
                del.execute([id]).map_err(map_err)?;
                ins.execute(params![
                    id,
                    embedding,
                    service,
                    level,
                    ts,
                    log_id,
                    message,
                    occurrences
                ])
                .map_err(map_err)?;
                moved += 1;
            }
            moved
        };
        tx.commit().map_err(map_err)?;
        Ok(moved)
    }

    fn incremental_vacuum(&mut self, pages: u32) -> StoreResult<VacuumStep> {
        let before = freelist_count(&self.conn)?;
        {
            // The pragma frees pages one row at a time: it must be stepped to
            // the end (lite.md 4.6, Appendix A.3).
            let mut stmt = self
                .conn
                .prepare(&format!("PRAGMA incremental_vacuum({pages})"))
                .map_err(map_err)?;
            let mut rows = stmt.query([]).map_err(map_err)?;
            while rows.next().map_err(map_err)?.is_some() {}
        }
        let after = freelist_count(&self.conn)?;
        Ok(VacuumStep {
            freed: before.saturating_sub(after),
            remaining: after,
        })
    }

    /// `mode` is `PASSIVE` (hourly maintenance: never waits for readers, so
    /// ingest is not held up) or `TRUNCATE` (close: waits up to the busy
    /// timeout, then empties the WAL file).
    fn checkpoint(&mut self, mode: &'static str) -> StoreResult<()> {
        // A busy result (readers still on old snapshots) is not an error:
        // the next checkpoint finishes the job.
        let _: (i64, i64, i64) = self
            .conn
            .query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(map_err)?;
        Ok(())
    }
}

fn delete_vector_ids(conn: &Connection, ids: &[i64]) -> StoreResult<u64> {
    let mut del = conn
        .prepare_cached("DELETE FROM vec_logs WHERE id = ?1")
        .map_err(map_err)?;
    let mut deleted = 0u64;
    for id in ids {
        deleted += del.execute([id]).map_err(map_err)? as u64;
    }
    Ok(deleted)
}

fn freelist_count(conn: &Connection) -> StoreResult<u64> {
    let n: i64 = conn
        .pragma_query_value(None, "freelist_count", |r| r.get(0))
        .map_err(map_err)?;
    Ok(n.max(0) as u64)
}

/// Runs one command body and sends its result. A panic becomes a `Backend`
/// error for this caller instead of killing the writer thread; the open
/// transaction is rolled back while unwinding.
fn respond<T>(reply: Reply<T>, body: impl FnOnce() -> StoreResult<T>) {
    let result = catch_unwind(AssertUnwindSafe(body))
        .unwrap_or_else(|_| Err(backend("the SQLite writer panicked on this command")));
    // The caller may have given up waiting; the work is done either way.
    let _ = reply.send(result);
}
