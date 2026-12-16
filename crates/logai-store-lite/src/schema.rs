//! Connections, pragmas and schema migrations (lite.md 4.3, 4.4).

use std::path::Path;
use std::sync::Once;
use std::time::Duration;

use logai_store::{BoxError, StoreError, StoreResult};
use rusqlite::{Connection, MAIN_DB, OpenFlags};

use crate::error::{backend, map_err};

/// Schema version this build writes, stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = 1;

/// Wait this long for a lock before SQLite gives up with `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// After a checkpoint resets the WAL, SQLite truncates the file to this
/// size, so a burst of writes does not leave a huge WAL behind.
const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// Migration `n` (1-based) is `MIGRATIONS[n - 1]`. Each runs in one
/// transaction together with the `user_version` bump. Never edit a shipped
/// migration: add a new one.
const MIGRATIONS: &[&str] = &[MIGRATION_1];

const MIGRATION_1: &str = r#"
CREATE TABLE services (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
);

CREATE TABLE logs (
  rowid          INTEGER PRIMARY KEY,
  id             BLOB    NOT NULL,
  ts             INTEGER NOT NULL,
  level          INTEGER NOT NULL,
  service_id     INTEGER NOT NULL REFERENCES services(id),
  message        TEXT    NOT NULL,
  raw            TEXT,
  trace_id       TEXT,
  span_id        TEXT,
  error_category TEXT,
  fields         TEXT,
  ingested_at    INTEGER NOT NULL
);
CREATE INDEX logs_ts         ON logs(ts);
CREATE INDEX logs_service_ts ON logs(service_id, ts);
CREATE INDEX logs_level_ts   ON logs(level, ts);

CREATE VIRTUAL TABLE logs_fts USING fts5(
  message, content='', contentless_delete=1, tokenize='unicode61'
);

CREATE VIRTUAL TABLE vec_logs USING vec0(
  id          INTEGER PRIMARY KEY,
  embedding   float[384] distance_metric=cosine,
  service     TEXT,
  level       TEXT,
  ts          INTEGER,
  +log_id     BLOB,
  +message    TEXT,
  +occurrences INTEGER
);
"#;

/// Registers sqlite-vec for every connection this process opens.
pub(crate) fn register_vec_extension() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: `sqlite3_vec_init` is the extension entry point compiled
        // into this binary by the sqlite-vec crate. Its real signature is the
        // one `sqlite3_auto_extension` expects; the crate only declares it
        // without arguments. This is the registration sqlite-vec documents.
        unsafe {
            type EntryPoint = unsafe extern "C" fn(
                *mut rusqlite::ffi::sqlite3,
                *mut *mut std::ffi::c_char,
                *const rusqlite::ffi::sqlite3_api_routines,
            ) -> std::ffi::c_int;
            let entry: EntryPoint = std::mem::transmute(sqlite_vec::sqlite3_vec_init as *const ());
            rusqlite::ffi::sqlite3_auto_extension(Some(entry));
        }
    });
}

/// Opens (or creates) the database for the writer thread and applies the
/// writer pragmas. Migrations run separately in `migrate`.
pub(crate) fn open_writer(path: &Path, cache_mb: u32) -> StoreResult<Connection> {
    register_vec_extension();
    create_private(path)?;
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_err)?;
    // SQLite quietly falls back to read-only when it cannot write the file
    // (mode 0444, a different uid after an image update). Every write would
    // then fail, so refuse to start instead. Not the caller's fault, and it
    // may be fixed by the operator: Unavailable.
    if conn.is_readonly(MAIN_DB).map_err(map_err)? {
        return Err(StoreError::Unavailable(BoxError::from(format!(
            "{} is not writable by this process (check its owner and mode)",
            path.display()
        ))));
    }
    conn.busy_timeout(BUSY_TIMEOUT).map_err(map_err)?;

    retry_busy(|| {
        // auto_vacuum only takes effect before the first table exists, so
        // set it while the file is still empty. On an existing file this is
        // a no-op.
        if user_version(&conn)? == 0 && table_count(&conn)? == 0 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .map_err(map_err)?;
        }
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .map_err(map_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(backend(format!(
                "could not switch {} to WAL (journal_mode is {mode})",
                path.display()
            )));
        }
        Ok(())
    })?;
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;",
    )
    .map_err(map_err)?;
    conn.pragma_update(None, "cache_size", -(i64::from(cache_mb) * 1000))
        .map_err(map_err)?;
    conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)
        .map_err(map_err)?;
    Ok(conn)
}

/// Retries `f` while SQLite answers `SQLITE_BUSY`, for up to the busy
/// timeout. Needed while a new file is still in rollback-journal mode: there
/// SQLite returns `BUSY` at once (without calling the busy handler) to the
/// second of two connections that both want to write, for example when two
/// processes open a new file at the same time.
pub(crate) fn retry_busy<T>(mut f: impl FnMut() -> StoreResult<T>) -> StoreResult<T> {
    let deadline = std::time::Instant::now() + BUSY_TIMEOUT;
    loop {
        match f() {
            Err(StoreError::Unavailable(e))
                if is_busy(e.as_ref()) && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn is_busy(e: &(dyn std::error::Error + 'static)) -> bool {
    e.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        == Some(rusqlite::ErrorCode::DatabaseBusy)
}

/// Creates the database file with mode 0600 if it does not exist yet.
/// SQLite gives `-wal` and `-shm` the mode of the main file, so all three
/// stay private to the owner. An existing file keeps its mode.
fn create_private(path: &Path) -> StoreResult<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        // Missing directory, no permission, full disk: not the caller's fault.
        Err(e) => Err(StoreError::Unavailable(Box::new(e))),
    }
}

/// Opens one read-only connection for the reader pool.
pub(crate) fn open_reader(path: &Path) -> StoreResult<Connection> {
    register_vec_extension();
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(map_err)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(map_err)?;
    conn.execute_batch("PRAGMA temp_store = MEMORY;")
        .map_err(map_err)?;
    Ok(conn)
}

pub(crate) fn user_version(conn: &Connection) -> StoreResult<i64> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(map_err)
}

fn table_count(conn: &Connection) -> StoreResult<i64> {
    conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
        .map_err(map_err)
}

/// Brings the schema up to `SCHEMA_VERSION`. Returns how many migrations ran
/// (0 when the file is already current). A file written by a newer Stratum
/// is refused rather than guessed at.
///
/// Each migration runs in a `BEGIN IMMEDIATE` transaction that re-reads
/// `user_version` after taking the write lock, so two processes opening a
/// new file at the same time cannot both run the same migration.
pub(crate) fn migrate(conn: &mut Connection) -> StoreResult<usize> {
    let mut applied = 0;
    loop {
        retry_busy(|| conn.execute_batch("BEGIN IMMEDIATE").map_err(map_err))?;
        match migrate_step(conn) {
            Ok(Some(())) => {
                conn.execute_batch("COMMIT").map_err(map_err)?;
                applied += 1;
            }
            Ok(None) => {
                conn.execute_batch("COMMIT").map_err(map_err)?;
                return Ok(applied);
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    }
}

/// Inside the write lock: reads `user_version` and runs the next migration,
/// if any (`Some`), or reports that the file is current (`None`).
fn migrate_step(conn: &Connection) -> StoreResult<Option<()>> {
    let current = user_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(backend(format!(
            "database schema version {current} is newer than this Stratum supports \
             ({SCHEMA_VERSION}); upgrade Stratum or use a backup"
        )));
    }
    if current < 0 {
        return Err(backend(format!(
            "database has an invalid schema version {current}"
        )));
    }
    if current == SCHEMA_VERSION {
        return Ok(None);
    }
    let version = current + 1;
    conn.execute_batch(MIGRATIONS[current as usize])
        .map_err(|e| {
            let msg = format!("migration {version} failed: {e}");
            match map_err(e) {
                StoreError::Unavailable(src) => StoreError::Unavailable(src),
                _ => backend(msg),
            }
        })?;
    conn.pragma_update(None, "user_version", version)
        .map_err(map_err)?;
    Ok(Some(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_file_gets_wal_incremental_vacuum_and_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut conn = open_writer(&path, 8).unwrap();
        assert_eq!(migrate(&mut conn).unwrap(), 1);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let auto: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
            .unwrap();
        assert_eq!(auto, 2, "auto_vacuum = INCREMENTAL");
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let vec: String = conn
            .query_row("SELECT vec_version()", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vec, "v0.1.9");
        // Second run is a no-op.
        assert_eq!(migrate(&mut conn).unwrap(), 0);
    }

    /// Two processes (here: two connections on two threads) open the same
    /// new file at once: the migration runs exactly once.
    #[test]
    fn concurrent_first_open_migrates_once() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let path = path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let mut conn = open_writer(&path, 8).unwrap();
                        migrate(&mut conn).unwrap()
                    })
                })
                .collect();
            let applied: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
            assert_eq!(applied, 1, "exactly one connection migrated");
            let conn = open_writer(&path, 8).unwrap();
            assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        }
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let mut conn = open_writer(&path, 8).unwrap();
        migrate(&mut conn).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let err = migrate(&mut conn).unwrap_err();
        assert!(matches!(err, StoreError::Backend(_)), "{err:?}");
        assert!(err.to_string().contains("newer"), "{err}");
    }
}
