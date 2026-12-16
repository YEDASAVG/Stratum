//! Error classification and redaction for the Full backends.
//!
//! Every backend error is turned into a `StoreError` here, so the split
//! between `Unavailable` (wait and retry) and `Backend` (the request itself
//! was rejected) lives in one place. Messages are copied into a plain
//! string error with any `user:password@` part of a URL removed, because
//! connection URLs can carry credentials.

use std::fmt;

use logai_store::StoreError;

/// A backend error reduced to its (redacted) message.
#[derive(Debug)]
pub struct RedactedError(String);

impl RedactedError {
    pub fn new(message: impl fmt::Display) -> Self {
        Self(redact_urls(&message.to_string()))
    }
}

impl fmt::Display for RedactedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RedactedError {}

/// The full error chain on one line, so a wrapped cause (for example
/// "connection refused") is not lost when the error is flattened.
fn chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(s) = source {
        let text = s.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = s.source();
    }
    out
}

pub(crate) fn unavailable(message: impl fmt::Display) -> StoreError {
    StoreError::Unavailable(Box::new(RedactedError::new(message)))
}

pub(crate) fn backend(message: impl fmt::Display) -> StoreError {
    StoreError::Backend(Box::new(RedactedError::new(message)))
}

/// Removes the `user:password@` part of every `scheme://...` URL in `text`.
pub fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find("://") {
        let (before, after) = rest.split_at(idx + 3);
        out.push_str(before);
        let end = after
            .find(|c: char| {
                matches!(c, '/' | '?' | '#') || c.is_whitespace() || "\"'<>()[]{},;".contains(c)
            })
            .unwrap_or(after.len());
        let authority = &after[..end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// ClickHouse
// ---------------------------------------------------------------------------

/// ClickHouse error codes that mean "busy or temporarily broken, try again".
/// The first four are the ones `StoreError` names; the others are network,
/// cancellation and keeper conditions of the same kind.
const CLICKHOUSE_RETRYABLE_CODES: &[u32] = &[
    159, // TIMEOUT_EXCEEDED
    202, // TOO_MANY_SIMULTANEOUS_QUERIES
    241, // MEMORY_LIMIT_EXCEEDED
    252, // TOO_MANY_PARTS
    160, // TOO_SLOW
    203, // NO_FREE_CONNECTION
    209, // SOCKET_TIMEOUT
    210, // NETWORK_ERROR
    236, // ABORTED
    242, // TABLE_IS_READ_ONLY
    319, // UNKNOWN_STATUS_OF_INSERT
    394, // QUERY_WAS_CANCELLED
    425, // SYSTEM_ERROR
    439, // CANNOT_SCHEDULE_TASK
    999, // KEEPER_EXCEPTION
    // Setup and environment problems: not caused by the rows sent, and the
    // same call works once an operator fixes them, so the pipeline must
    // wait instead of dropping rows.
    243, // NOT_ENOUGH_SPACE (disk full)
    516, // AUTHENTICATION_FAILED
    192, // UNKNOWN_USER
    194, // REQUIRED_PASSWORD
    497, // ACCESS_DENIED
    81,  // UNKNOWN_DATABASE
    60,  // UNKNOWN_TABLE
    164, // READONLY (the user may only read)
    201, // QUOTA_EXCEEDED (resets when the quota interval ends)
];

/// The numeric code of a ClickHouse exception message, if it has one.
/// Bodies look like `Code: 252. DB::Exception: ...`; when the body could not
/// be read the client reports only the code header, for example `252`.
pub(crate) fn clickhouse_code(message: &str) -> Option<u32> {
    let trimmed = message.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed.parse().ok();
    }
    let idx = trimmed.find("Code: ")?;
    let digits: String = trimmed[idx + 6..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

pub(crate) fn from_clickhouse(err: clickhouse::error::Error) -> StoreError {
    use clickhouse::error::Error as E;
    let message = chain(&err);
    match &err {
        // SchemaMismatch: the table does not match the row type (for
        // example it was changed by hand). Not caused by the request.
        E::Network(_) | E::TimedOut | E::Other(_) | E::SchemaMismatch(_) => unavailable(message),
        E::BadResponse(reason) => match clickhouse_code(reason) {
            Some(code) if CLICKHOUSE_RETRYABLE_CODES.contains(&code) => unavailable(message),
            Some(_) => backend(message),
            // No exception code: an HTTP status from the server or a proxy.
            // Only a plain 400 is clearly about the request.
            None if reason.trim_start().starts_with("400") => backend(message),
            None => unavailable(message),
        },
        _ => backend(message),
    }
}

// ---------------------------------------------------------------------------
// Qdrant
// ---------------------------------------------------------------------------

fn tonic_code_is_retryable(code: tonic::Code) -> bool {
    use tonic::Code;
    matches!(
        code,
        Code::Unavailable
            | Code::ResourceExhausted
            | Code::DeadlineExceeded
            | Code::Aborted
            | Code::Cancelled
            | Code::Unknown
            // qdrant-client reports a failed connection ("Failed to connect
            // to ...") as Internal, and a server-side internal error is not
            // caused by the request either.
            | Code::Internal
    )
}

pub(crate) fn from_qdrant(err: qdrant_client::QdrantError) -> StoreError {
    use qdrant_client::QdrantError as E;
    let message = chain(&err);
    match &err {
        E::ResponseError { status } if tonic_code_is_retryable(status.code()) => {
            unavailable(message)
        }
        E::ResponseError { .. } => backend(message),
        E::ResourceExhaustedError { .. } | E::Io(_) => unavailable(message),
        E::Reqwest(e) => {
            // HTTP 429/502/503/504 and transport failures are temporary.
            match e.status().map(|s| s.as_u16()) {
                Some(429 | 502 | 503 | 504) | None => unavailable(message),
                Some(_) => backend(message),
            }
        }
        _ => backend(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_in_urls() {
        assert_eq!(
            redact_urls("error sending to http://admin:secret@clickhouse:8123/?query=1"),
            "error sending to http://clickhouse:8123/?query=1"
        );
        assert_eq!(
            redact_urls("a https://u:p@q@host:1 b http://plain:2 c"),
            "a https://host:1 b http://plain:2 c"
        );
        assert_eq!(redact_urls("no url here"), "no url here");
        assert_eq!(redact_urls("(http://k@h)"), "(http://h)");
    }

    #[test]
    fn parses_clickhouse_codes() {
        assert_eq!(
            clickhouse_code("Code: 252. DB::Exception: Too many parts (300)."),
            Some(252)
        );
        assert_eq!(clickhouse_code("252"), Some(252));
        assert_eq!(clickhouse_code("503 Service Unavailable"), None);
        assert_eq!(clickhouse_code("Code: x"), None);
    }

    #[test]
    fn classifies_clickhouse_errors() {
        use clickhouse::error::Error as E;
        let bad = |s: &str| from_clickhouse(E::BadResponse(s.to_string()));
        for retryable in [
            "Code: 159. DB::Exception: Timeout exceeded",
            "Code: 202. DB::Exception: Too many simultaneous queries",
            "Code: 241. DB::Exception: Memory limit (total) exceeded",
            "Code: 252. DB::Exception: Too many parts (3001)",
            "252",
            "503 Service Unavailable",
            "502 Bad Gateway",
            "Code: 243. DB::Exception: Cannot reserve 1.00 MiB, not enough space",
            "Code: 516. DB::Exception: default: Authentication failed",
            "Code: 81. DB::Exception: Database logai does not exist",
            "Code: 60. DB::Exception: Table logai.logs does not exist",
            "Code: 164. DB::Exception: default: Cannot execute query in readonly mode",
            "Code: 201. DB::Exception: Quota for user `default` for 3600s has been exceeded",
        ] {
            assert!(bad(retryable).is_retryable(), "{retryable}");
        }
        for rejected in [
            "Code: 62. DB::Exception: Syntax error",
            "Code: 27. DB::Exception: Cannot parse input",
            "400 Bad Request",
        ] {
            assert!(
                matches!(bad(rejected), StoreError::Backend(_)),
                "{rejected}"
            );
        }
        assert!(from_clickhouse(E::TimedOut).is_retryable());
        assert!(
            from_clickhouse(E::Network(Box::new(std::io::Error::other("refused")))).is_retryable()
        );
        assert!(from_clickhouse(E::SchemaMismatch("column level".into())).is_retryable());
        assert!(matches!(
            from_clickhouse(E::NotEnoughData),
            StoreError::Backend(_)
        ));
    }

    #[test]
    fn clickhouse_errors_do_not_leak_credentials() {
        let err = from_clickhouse(clickhouse::error::Error::Network(Box::new(
            std::io::Error::other("connect to http://user:hunter2@db:8123 failed"),
        )));
        let text = err.to_string();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("db:8123"), "{text}");
    }

    #[test]
    fn classifies_qdrant_errors() {
        use qdrant_client::QdrantError as E;
        use tonic::{Code, Status};
        let status = |code| {
            from_qdrant(E::ResponseError {
                status: Status::new(code, "x"),
            })
        };
        for code in [
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::DeadlineExceeded,
            Code::Internal,
        ] {
            assert!(status(code).is_retryable(), "{code:?}");
        }
        // What qdrant-client returns when nothing listens on the port.
        let refused = from_qdrant(E::ResponseError {
            status: Status::internal("Failed to connect to http://127.0.0.1:1/: transport error"),
        });
        assert!(refused.is_retryable(), "{refused}");
        for code in [
            Code::InvalidArgument,
            Code::NotFound,
            Code::FailedPrecondition,
        ] {
            assert!(matches!(status(code), StoreError::Backend(_)), "{code:?}");
        }
        assert!(from_qdrant(E::Io(std::io::Error::other("reset"))).is_retryable());
        assert!(matches!(
            from_qdrant(E::ConversionError("bad".into())),
            StoreError::Backend(_)
        ));
    }
}
