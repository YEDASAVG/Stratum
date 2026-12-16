//! Guessing a log level from one line of container output.

use logai_core::LogLevel;
use serde_json::{Map, Value};

/// Level of a container log line, or `None` when the line does not say
/// (the caller stores those as Info). Checked in this order:
///
/// 1. A JSON object with a `level`, `severity`, `lvl` or `log.level` field
///    (also nested as `{"log":{"level":..}}`). Strings go through
///    `LogLevel::from_str`; pino/bunyan numbers (10 trace .. 60 fatal) work
///    too. A JSON object without a usable field gives `None`.
/// 2. logfmt: a `level=...` token (quotes allowed).
/// 3. The first token, a level word that `LogLevel::from_str` accepts,
///    optionally in `[...]` and optionally followed by `:`.
///
/// Writing to stderr alone does not make a line an error.
pub fn detect_level(line: &str) -> Option<LogLevel> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
    {
        return json_level(&map);
    }
    logfmt_level(trimmed).or_else(|| first_token_level(trimmed))
}

fn json_level(map: &Map<String, Value>) -> Option<LogLevel> {
    for key in ["level", "severity", "lvl", "log.level"] {
        if let Some(level) = map.get(key).and_then(value_level) {
            return Some(level);
        }
    }
    // Elastic Common Schema nests it: {"log": {"level": "error"}}.
    match map.get("log") {
        Some(Value::Object(log)) => log.get("level").and_then(value_level),
        _ => None,
    }
}

fn value_level(value: &Value) -> Option<LogLevel> {
    match value {
        Value::String(s) => LogLevel::from_str(s.trim()),
        Value::Number(n) => n.as_u64().and_then(numeric_level),
        _ => None,
    }
}

/// pino and bunyan write levels as numbers.
fn numeric_level(n: u64) -> Option<LogLevel> {
    match n {
        10 => Some(LogLevel::Trace),
        20 => Some(LogLevel::Debug),
        30 => Some(LogLevel::Info),
        40 => Some(LogLevel::Warn),
        50 => Some(LogLevel::Error),
        60 => Some(LogLevel::Fatal),
        _ => None,
    }
}

fn logfmt_level(line: &str) -> Option<LogLevel> {
    line.split_whitespace()
        .filter_map(|token| token.strip_prefix("level="))
        .find_map(|value| LogLevel::from_str(value.trim_matches(|c| c == '"' || c == '\'')))
}

fn first_token_level(line: &str) -> Option<LogLevel> {
    let token = line.split_whitespace().next()?;
    let token = token.trim_end_matches(':');
    let token = token
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(token);
    LogLevel::from_str(token.trim_end_matches(':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use LogLevel::*;

    #[test]
    fn c12_detect_level_table() {
        let cases: &[(&str, Option<LogLevel>)] = &[
            // JSON
            (r#"{"level":"error","msg":"db down"}"#, Some(Error)),
            (r#"{"severity":"WARNING","message":"slow"}"#, Some(Warn)),
            (r#"{"lvl":"debug","msg":"x"}"#, Some(Debug)),
            (r#"{"log.level":"critical","msg":"x"}"#, Some(Fatal)),
            (r#"{"log":{"level":"info"},"msg":"x"}"#, Some(Info)),
            (r#"{"level":50,"msg":"pino error"}"#, Some(Error)),
            (r#"{"level":30,"msg":"pino info"}"#, Some(Info)),
            (r#"  {"level":"notice"}  "#, Some(Info)),
            // A JSON object without a level does not fall through to the
            // other rules, even when its text contains level words.
            (r#"{"msg":"ERROR level=error"}"#, None),
            (r#"{"level":"loud"}"#, None),
            // Not JSON after all: falls through.
            (r#"{broken ERROR"#, None),
            // logfmt
            (
                "time=2026-12-16T10:00:00Z level=warn msg=\"disk 91%\"",
                Some(Warn),
            ),
            ("ts=1 level=\"error\" msg=boom", Some(Error)),
            ("level=fatal", Some(Fatal)),
            ("msg=hi level=nonsense", None),
            ("loglevel=error msg=x", None),
            // bracketed and bare first tokens
            ("[ERROR] connection refused", Some(Error)),
            ("[warn] cache miss", Some(Warn)),
            ("ERROR: out of memory", Some(Error)),
            ("[INFO]: started", Some(Info)),
            ("WARN slow query 2.1s", Some(Warn)),
            ("error connecting to db", Some(Error)),
            ("Fatal crash", Some(Fatal)),
            ("crit disk failure", Some(Fatal)),
            ("TRACE enter fn", Some(Trace)),
            // default None
            ("GET /health 200 1ms", None),
            ("Information about the request", None),
            ("the request failed with error", None),
            ("", None),
            ("   ", None),
            ("[] empty brackets", None),
        ];
        for (line, want) in cases {
            assert_eq!(detect_level(line), *want, "line: {line:?}");
        }
    }

    #[test]
    fn c12_stderr_word_alone_is_not_a_level() {
        // stderr output without a level word stays None (stored as Info).
        assert_eq!(detect_level("Traceback (most recent call last):"), None);
    }
}
