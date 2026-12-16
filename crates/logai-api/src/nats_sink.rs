//! `LogSink` for Full: publishes each entry as JSON on the NATS subject the
//! worker subscribes to (`logs.ingest`), one message per entry, the same
//! wire format as v0.2.0.

use std::time::Duration;

use async_nats::client::PublishErrorKind;
use async_trait::async_trait;
use logai_core::{LogEntry, LogSink, SinkError};
use tracing::debug;

/// Subject the worker reads.
pub const INGEST_SUBJECT: &str = "logs.ingest";

/// How long a batch may wait for room in the client's send buffer (it fills
/// while NATS is down) before the API answers 503. The buffer holds about
/// 2,048 messages (async-nats default), so with NATS down roughly two full
/// 1,000-entry batches are still accepted and held in memory before 503s
/// start; v0.2.0 behaved the same.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(2);

pub struct NatsSink {
    client: async_nats::Client,
    wait: Duration,
}

impl NatsSink {
    pub fn new(client: async_nats::Client) -> Self {
        Self {
            client,
            wait: DEFAULT_WAIT,
        }
    }

    pub async fn connect(url: &str) -> Result<Self, async_nats::ConnectError> {
        Ok(Self::new(async_nats::connect(url).await?))
    }

    /// Changes how long `send` waits for room in the send buffer.
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }
}

#[async_trait]
impl LogSink for NatsSink {
    /// All entries are checked (serialized, size limit) before the first is
    /// published, so a rejected batch publishes nothing. A batch that times
    /// out waiting for buffer room may be partly published; callers retry,
    /// which is the at-least-once delivery the storage contract allows.
    async fn send(&self, entries: Vec<LogEntry>) -> Result<(), SinkError> {
        if entries.is_empty() {
            return Ok(());
        }
        let max_payload = self.client.server_info().max_payload;
        let mut payloads = Vec::with_capacity(entries.len());
        for entry in &entries {
            let payload = serde_json::to_vec(entry)
                .map_err(|e| SinkError::Rejected(format!("cannot encode log entry: {e}")))?;
            if max_payload > 0 && payload.len() > max_payload {
                return Err(SinkError::Rejected(format!(
                    "log entry {} is {} bytes, NATS accepts at most {max_payload}",
                    entry.id,
                    payload.len()
                )));
            }
            payloads.push(payload);
        }

        let publish_all = async {
            for (entry, payload) in entries.iter().zip(payloads) {
                self.client
                    .publish(INGEST_SUBJECT, payload.into())
                    .await
                    .map_err(|e| match e.kind() {
                        PublishErrorKind::MaxPayloadExceeded | PublishErrorKind::BadSubject => {
                            SinkError::Rejected(e.to_string())
                        }
                        PublishErrorKind::Send => SinkError::Unavailable(e.to_string()),
                    })?;
                debug!(id = %entry.id, level = ?entry.level, service = %entry.service, "Log published to NATS");
            }
            Ok(())
        };
        match tokio::time::timeout(self.wait, publish_all).await {
            Ok(result) => result,
            Err(_) => Err(SinkError::Full),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    /// Live NATS only (`STRATUM_TEST_NATS_URL`, for example
    /// `nats://127.0.0.1:4222`); skipped when unset.
    #[tokio::test]
    async fn publishes_one_message_per_entry_on_logs_ingest() {
        let Some(url) = std::env::var("STRATUM_TEST_NATS_URL")
            .ok()
            .filter(|u| !u.is_empty())
        else {
            eprintln!("skipped (STRATUM_TEST_NATS_URL not set)");
            return;
        };
        let client = async_nats::connect(&url).await.unwrap();
        let mut sub = client.subscribe(INGEST_SUBJECT).await.unwrap();
        client.flush().await.unwrap();
        let sink = NatsSink::new(client.clone());

        let entries: Vec<LogEntry> = (0..3)
            .map(|i| {
                LogEntry::from_raw(logai_core::RawLogEntry {
                    message: format!("m{i}"),
                    timestamp: None,
                    service: Some("svc".into()),
                    level: None,
                    trace_id: None,
                    fields: Default::default(),
                })
            })
            .collect();
        sink.send(entries.clone()).await.unwrap();
        for expected in &entries {
            let msg = tokio::time::timeout(Duration::from_secs(5), sub.next())
                .await
                .unwrap()
                .unwrap();
            let got: LogEntry = serde_json::from_slice(&msg.payload).unwrap();
            assert_eq!(got.id, expected.id);
        }

        // Larger than the server's max payload: rejected before publishing.
        let huge = LogEntry::from_raw(logai_core::RawLogEntry {
            message: "x".repeat(client.server_info().max_payload + 1),
            timestamp: None,
            service: None,
            level: None,
            trace_id: None,
            fields: Default::default(),
        });
        assert!(matches!(
            sink.send(vec![huge]).await,
            Err(SinkError::Rejected(_))
        ));
    }
}
