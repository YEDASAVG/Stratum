//! One follower per container: reads its log stream and hands entries to the
//! batcher.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bollard::Docker;
use bollard::container::LogOutput;
use bollard::query_parameters::LogsOptions;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use logai_core::{LogEntry, LogLevel};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::batcher::BatchMsg;
use crate::checkpoint::Checkpoints;
use crate::detect_level;
use crate::lines::{LineAssembler, RawLine};
use crate::rate::TokenBucket;
use crate::status::StatusHandle;

/// At most one "dropped N lines" notice per container per interval.
pub(crate) const DROP_REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Docker's timestamp prefix (`2026-12-16T10:00:00.123456789Z `) is not
/// counted against `max_line_bytes`.
const TIMESTAMP_ALLOWANCE: usize = 64;

pub(crate) struct FollowerCtx {
    pub docker: Docker,
    pub id: Arc<str>,
    pub name: String,
    pub service: String,
    /// Whole seconds passed as `since`.
    pub since_secs: i64,
    /// Lines with a timestamp at or before this are skipped (already sent),
    /// until the first line after it arrives.
    ///
    /// Known edge: two lines with the very same nanosecond timestamp, where
    /// only the first was handed over before a stop, are both skipped on
    /// resume, so the second is lost. Docker timestamps have nanosecond
    /// resolution, so this needs two lines written in the same nanosecond.
    pub skip_through_ns: Option<i64>,
    pub tx: mpsc::Sender<BatchMsg>,
    pub cancel: CancellationToken,
    pub max_line_bytes: usize,
    pub rate_per_sec: u32,
    pub burst: u32,
    pub status: StatusHandle,
    pub checkpoints: Arc<Checkpoints>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FollowerExit {
    /// Stopped on request.
    Cancelled,
    /// The log stream ended (normally: the container stopped).
    Ended { lines: u64 },
    /// The stream failed; the follower may be restarted from its checkpoint.
    Failed { error: String, lines: u64 },
    /// The container's logging driver cannot be read through the API.
    Unsupported(String),
}

#[derive(Clone, Copy)]
enum StreamKind {
    Stdout,
    Stderr,
    Tty,
}

impl StreamKind {
    fn as_str(self) -> &'static str {
        match self {
            StreamKind::Stdout => "stdout",
            StreamKind::Stderr => "stderr",
            StreamKind::Tty => "tty",
        }
    }
}

struct Follower {
    ctx: FollowerCtx,
    stdout: LineAssembler,
    stderr: LineAssembler,
    tty: LineAssembler,
    bucket: TokenBucket,
    /// Lines dropped by the rate limit and not reported yet.
    dropped: u64,
    dropped_last_ts: Option<i64>,
    /// When the next "dropped" notice may go out.
    report_at: Option<tokio::time::Instant>,
    lines: u64,
    /// The batcher is gone; stop.
    closed: bool,
}

pub(crate) async fn follow(ctx: FollowerCtx) -> FollowerExit {
    let raw_max = ctx.max_line_bytes.saturating_add(TIMESTAMP_ALLOWANCE);
    let mut f = Follower {
        stdout: LineAssembler::new(raw_max),
        stderr: LineAssembler::new(raw_max),
        tty: LineAssembler::new(raw_max),
        bucket: TokenBucket::new(ctx.rate_per_sec, ctx.burst, std::time::Instant::now()),
        dropped: 0,
        dropped_last_ts: None,
        report_at: None,
        lines: 0,
        closed: false,
        ctx,
    };
    let exit = f.read().await;
    // Hand over what is left: unfinished lines and the drop notice.
    for kind in [StreamKind::Stdout, StreamKind::Stderr, StreamKind::Tty] {
        if let Some(line) = f.assembler(kind).flush() {
            f.handle_line(kind, line).await;
        }
    }
    f.report_dropped().await;
    if !f.closed {
        let _ = f.ctx.tx.send(BatchMsg::Flush).await;
    }
    exit
}

impl Follower {
    async fn read(&mut self) -> FollowerExit {
        let opts = LogsOptions {
            follow: true,
            stdout: true,
            stderr: true,
            since: i32::try_from(self.ctx.since_secs.max(0)).unwrap_or(i32::MAX),
            until: 0,
            timestamps: true,
            tail: "all".to_string(),
        };
        let docker = self.ctx.docker.clone();
        let mut stream = docker.logs(&self.ctx.id, Some(opts));
        let cancel = self.ctx.cancel.clone();
        loop {
            let report_at = self.report_at;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return FollowerExit::Cancelled,
                _ = sleep_until_opt(report_at) => self.report_dropped().await,
                item = stream.next() => match item {
                    None => return FollowerExit::Ended { lines: self.lines },
                    Some(Err(e)) => {
                        let error = e.to_string();
                        if error.contains("does not support reading") {
                            return FollowerExit::Unsupported(error);
                        }
                        return FollowerExit::Failed { error, lines: self.lines };
                    }
                    Some(Ok(output)) => {
                        let (kind, bytes) = match output {
                            LogOutput::StdOut { message } => (StreamKind::Stdout, message),
                            LogOutput::StdErr { message } => (StreamKind::Stderr, message),
                            LogOutput::Console { message } => (StreamKind::Tty, message),
                            LogOutput::StdIn { .. } => continue,
                        };
                        let mut lines = Vec::new();
                        self.assembler(kind).push(&bytes, &mut lines);
                        for line in lines {
                            self.handle_line(kind, line).await;
                        }
                        if self.closed {
                            return FollowerExit::Cancelled;
                        }
                    }
                },
            }
        }
    }

    fn assembler(&mut self, kind: StreamKind) -> &mut LineAssembler {
        match kind {
            StreamKind::Stdout => &mut self.stdout,
            StreamKind::Stderr => &mut self.stderr,
            StreamKind::Tty => &mut self.tty,
        }
    }

    async fn handle_line(&mut self, kind: StreamKind, line: RawLine) {
        if self.closed {
            return;
        }
        let mut text = String::from_utf8_lossy(&line.bytes).into_owned();
        let mut truncated = line.truncated;
        if truncated {
            // A cut inside a multi-byte character leaves a replacement char.
            while text.ends_with('\u{FFFD}') {
                text.pop();
            }
        }
        let text = text.trim_end_matches(['\r', '\n']);
        let (timestamp, ts_ns, message) = match split_docker_timestamp(text) {
            Some((ts, ns, rest)) => (ts, Some(ns), rest),
            None => (Utc::now(), None, text),
        };
        if let (Some(ns), Some(skip)) = (ts_ns, self.ctx.skip_through_ns) {
            if ns <= skip {
                return;
            }
            // The first line past the checkpoint ends skipping: if Docker's
            // clock later jumps back, those lines are new and must be kept.
            self.ctx.skip_through_ns = None;
        }
        if message.trim().is_empty() {
            return;
        }
        if !self.bucket.try_take(std::time::Instant::now()) {
            self.dropped += 1;
            self.ctx.status.add_dropped(1);
            if let Some(ns) = ts_ns {
                self.dropped_last_ts = Some(ns);
                self.ctx.checkpoints.note_emitted(&self.ctx.id, ns);
            }
            if self.report_at.is_none() {
                self.report_at = Some(tokio::time::Instant::now() + DROP_REPORT_INTERVAL);
            }
            return;
        }
        let mut message = message.to_string();
        if message.len() > self.ctx.max_line_bytes {
            let mut cut = self.ctx.max_line_bytes;
            while !message.is_char_boundary(cut) {
                cut -= 1;
            }
            message.truncate(cut);
            truncated = true;
        }
        let level = detect_level(&message).unwrap_or(LogLevel::Info);
        let mut fields = HashMap::new();
        fields.insert(
            "container".to_string(),
            Value::String(self.ctx.name.clone()),
        );
        fields.insert(
            "stream".to_string(),
            Value::String(kind.as_str().to_string()),
        );
        if truncated {
            fields.insert("truncated".to_string(), Value::Bool(true));
        }
        let entry = self.entry(timestamp, level, message, fields);
        self.lines += 1;
        self.send(entry, ts_ns).await;
    }

    /// Emits the "dropped N lines" notice if there is anything to report.
    async fn report_dropped(&mut self) {
        if self.dropped == 0 {
            self.report_at = None;
            return;
        }
        let n = std::mem::take(&mut self.dropped);
        let message = format!(
            "stratum: dropped {n} lines from {} (rate limit)",
            self.ctx.service
        );
        let mut fields = HashMap::new();
        fields.insert(
            "container".to_string(),
            Value::String(self.ctx.name.clone()),
        );
        fields.insert("stream".to_string(), Value::String("stratum".to_string()));
        fields.insert("dropped_lines".to_string(), Value::from(n));
        let entry = self.entry(Utc::now(), LogLevel::Warn, message, fields);
        let ts = self.dropped_last_ts.take();
        // The next notice may go out one interval after this one.
        self.report_at = Some(tokio::time::Instant::now() + DROP_REPORT_INTERVAL);
        self.send(entry, ts).await;
    }

    fn entry(
        &self,
        timestamp: DateTime<Utc>,
        level: LogLevel,
        message: String,
        fields: HashMap<String, Value>,
    ) -> LogEntry {
        LogEntry {
            id: Uuid::new_v4(),
            timestamp,
            level,
            service: self.ctx.service.clone(),
            raw: message.clone(),
            message,
            trace_id: None,
            span_id: None,
            error_category: None,
            fields,
            ingested_at: Utc::now(),
        }
    }

    async fn send(&mut self, entry: LogEntry, ts_ns: Option<i64>) {
        if let Some(ns) = ts_ns {
            self.ctx.checkpoints.note_emitted(&self.ctx.id, ns);
        }
        let checkpoint = ts_ns.map(|ns| (self.ctx.id.clone(), ns));
        if self
            .ctx
            .tx
            .send(BatchMsg::Line { entry, checkpoint })
            .await
            .is_err()
        {
            self.closed = true;
        }
    }
}

async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Splits Docker's RFC 3339 nanosecond timestamp off the front of a line.
pub(crate) fn split_docker_timestamp(line: &str) -> Option<(DateTime<Utc>, i64, &str)> {
    let (token, rest) = line.split_once(' ').unwrap_or((line, ""));
    if token.len() < 20 || !token.as_bytes()[0].is_ascii_digit() {
        return None;
    }
    let ts = DateTime::parse_from_rfc3339(token)
        .ok()?
        .with_timezone(&Utc);
    let ns = ts.timestamp_nanos_opt()?;
    Some((ts, ns, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_timestamp_is_split_with_nanoseconds() {
        let (ts, ns, rest) =
            split_docker_timestamp("2026-12-16T10:00:00.123456789Z hello world").unwrap();
        assert_eq!(rest, "hello world");
        assert_eq!(ns, ts.timestamp_nanos_opt().unwrap());
        assert_eq!(ns % 1_000_000_000, 123_456_789);
        let (_, _, rest) = split_docker_timestamp("2026-12-16T10:00:00Z").unwrap();
        assert_eq!(rest, "");
        assert!(split_docker_timestamp("hello 2026-12-16T10:00:00Z").is_none());
        assert!(split_docker_timestamp("2026-12-16 10:00:00 local time").is_none());
    }
}
