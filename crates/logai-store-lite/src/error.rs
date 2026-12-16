//! Maps SQLite errors onto `StoreError`.
//!
//! The split matters to the ingest pipeline: `Unavailable` means "wait and
//! retry the same call", `Backend` means "this request is bad". A busy, locked,
//! full or failing disk must never be reported as `Backend`.

use logai_store::{BoxError, StoreError};
use rusqlite::ErrorCode;

/// Classifies a rusqlite error by its primary SQLite result code.
pub(crate) fn map_err(e: rusqlite::Error) -> StoreError {
    if let rusqlite::Error::SqliteFailure(failure, _) = &e
        && is_transient(failure.code)
    {
        return StoreError::Unavailable(Box::new(e));
    }
    StoreError::Backend(Box::new(e))
}

/// Result codes caused by the environment rather than by the request:
/// `SQLITE_BUSY`, `SQLITE_LOCKED`, `SQLITE_FULL`, `SQLITE_IOERR` (the
/// `StoreError` contract) plus out-of-memory, cannot-open, read-only (file
/// mode, owner, deleted or moved file), not-a-database, corrupt, lock
/// protocol and interrupt. None of these is caused by the rows being
/// written, so the pipeline must wait and retry rather than drop rows.
fn is_transient(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure
            | ErrorCode::OutOfMemory
            | ErrorCode::CannotOpen
            | ErrorCode::ReadOnly
            | ErrorCode::NotADatabase
            | ErrorCode::DatabaseCorrupt
            | ErrorCode::FileLockingProtocolFailed
            | ErrorCode::OperationInterrupted
    )
}

/// A `Backend` error with a plain message (stored data the store cannot read).
pub(crate) fn backend(msg: impl Into<String>) -> StoreError {
    StoreError::Backend(BoxError::from(msg.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ffi;

    fn failure(code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)
    }

    #[test]
    fn overload_and_disk_problems_are_unavailable() {
        for code in [
            ffi::SQLITE_BUSY,
            ffi::SQLITE_LOCKED,
            ffi::SQLITE_FULL,
            ffi::SQLITE_IOERR,
            // Extended codes keep their primary code.
            ffi::SQLITE_IOERR_WRITE,
            ffi::SQLITE_IOERR_FSYNC,
            ffi::SQLITE_BUSY_SNAPSHOT,
            ffi::SQLITE_LOCKED_SHAREDCACHE,
            ffi::SQLITE_NOMEM,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_CANTOPEN_ISDIR,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_READONLY_DBMOVED,
            ffi::SQLITE_READONLY_RECOVERY,
            ffi::SQLITE_READONLY_CANTLOCK,
            ffi::SQLITE_READONLY_ROLLBACK,
            ffi::SQLITE_READONLY_CANTINIT,
            ffi::SQLITE_READONLY_DIRECTORY,
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_CORRUPT_VTAB,
        ] {
            let err = map_err(failure(code));
            assert!(
                matches!(err, StoreError::Unavailable(_)),
                "code {code}: got {err:?}"
            );
            assert!(err.is_retryable());
        }
    }

    #[test]
    fn request_problems_are_backend() {
        for code in [
            ffi::SQLITE_CONSTRAINT,
            ffi::SQLITE_MISMATCH,
            ffi::SQLITE_TOOBIG,
            ffi::SQLITE_ERROR,
        ] {
            let err = map_err(failure(code));
            assert!(
                matches!(err, StoreError::Backend(_)),
                "code {code}: got {err:?}"
            );
        }
        let err = map_err(rusqlite::Error::QueryReturnedNoRows);
        assert!(matches!(err, StoreError::Backend(_)));
    }
}
