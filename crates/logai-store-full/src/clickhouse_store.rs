//! `LogStore` on ClickHouse, table `logs` (DDL unchanged from v0.2.0).
//!
//! Every value from a caller is a bound parameter; the SQL text itself is
//! built only from fixed fragments. The builders below return the query
//! before it runs, so tests can check the exact SQL.

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use clickhouse::query::Query;
use clickhouse::{Client, Row};
use logai_store::{
    BucketQuery, BucketStats, LogEntry, LogLevel, LogQuery, LogRow, LogStats, LogStore,
    MAX_QUERY_LIMIT, Metric, Order, StoreError, StoreResult, level_from_stored, level_str,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{from_clickhouse, unavailable};

/// The `logs` table, exactly as v0.2.0's worker created it.
pub(crate) const CREATE_LOGS_TABLE: &str = r#"
        CREATE TABLE IF NOT EXISTS logs (
            id UUID,
            timestamp DateTime64(3),
            level String,
            service String,
            message String,
            raw String,
            trace_id Nullable(String),
            span_id Nullable(String),
            error_category Nullable(String),
            fields String,
            ingested_at DateTime64(3)
        ) ENGINE = MergeTree()
        ORDER BY (service, timestamp)
        PARTITION BY toYYYYMM(timestamp)
    "#;

/// Longest a query may take before it counts as `Unavailable`.
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-chunk send and end-of-insert limits for `insert_batch`.
const INSERT_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const INSERT_END_TIMEOUT: Duration = Duration::from_secs(120);

/// A millisecond bound as ClickHouse `DateTime64(3, 'UTC')`. The bound value
/// is an `Int64` of Unix milliseconds, so precision matches stored times.
const TS_PARAM: &str = "fromUnixTimestamp64Milli(toInt64(?), 'UTC')";

/// Logs in ClickHouse. Cheap to clone the inner clients; one per process is
/// enough.
pub struct ClickHouseLogStore {
    /// Not scoped to a database: creates the database in `ensure_ready`.
    server: Client,
    /// Scoped to `database`: everything else.
    client: Client,
    database: String,
}

impl std::fmt::Debug for ClickHouseLogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL can hold credentials, so it is not printed.
        f.debug_struct("ClickHouseLogStore")
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

impl ClickHouseLogStore {
    /// Does not connect; the first call does. `url` is the HTTP interface,
    /// for example `http://clickhouse:8123`.
    pub fn new(url: &str, database: &str) -> Self {
        let server = Client::default().with_url(url);
        let client = server.clone().with_database(database);
        Self {
            server,
            client,
            database: database.to_string(),
        }
    }
}

#[derive(Row, Serialize)]
struct InsertRow<'a> {
    #[serde(with = "clickhouse::serde::uuid")]
    id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    timestamp: DateTime<Utc>,
    level: &'a str,
    service: &'a str,
    message: &'a str,
    raw: &'a str,
    trace_id: Option<&'a str>,
    span_id: Option<&'a str>,
    error_category: Option<String>,
    fields: String,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    ingested_at: DateTime<Utc>,
}

impl<'a> InsertRow<'a> {
    fn from_entry(e: &'a LogEntry) -> Self {
        Self {
            id: e.id,
            timestamp: e.timestamp,
            level: level_str(e.level),
            service: &e.service,
            message: &e.message,
            raw: &e.raw,
            trace_id: e.trace_id.as_deref(),
            span_id: e.span_id.as_deref(),
            error_category: e.error_category.map(|c| format!("{c:?}")),
            fields: serde_json::to_string(&e.fields).unwrap_or_else(|_| "{}".to_string()),
            ingested_at: e.ingested_at,
        }
    }
}

#[derive(Row, Deserialize)]
struct ReadRow {
    #[serde(with = "clickhouse::serde::uuid")]
    id: Uuid,
    #[serde(with = "clickhouse::serde::chrono::datetime64::millis")]
    timestamp: DateTime<Utc>,
    level: String,
    service: String,
    message: String,
}

impl From<ReadRow> for LogRow {
    fn from(r: ReadRow) -> Self {
        LogRow {
            id: r.id,
            timestamp: r.timestamp,
            // Rows written by other tools may use another spelling.
            level: level_from_stored(&r.level)
                .or_else(|| LogLevel::from_str(&r.level))
                .unwrap_or(LogLevel::Info),
            service: r.service,
            message: r.message,
        }
    }
}

fn millis(ts: DateTime<Utc>) -> i64 {
    ts.timestamp_millis()
}

async fn timed<T>(fut: impl Future<Output = clickhouse::error::Result<T>>) -> StoreResult<T> {
    match tokio::time::timeout(QUERY_TIMEOUT, fut).await {
        Ok(result) => result.map_err(from_clickhouse),
        Err(_) => Err(unavailable(format!(
            "ClickHouse query timed out after {} s",
            QUERY_TIMEOUT.as_secs()
        ))),
    }
}

/// Backticked identifier, for the database name in `CREATE DATABASE`.
fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

// ---------------------------------------------------------------------------
// SQL builders
// ---------------------------------------------------------------------------

/// The query for `LogStore::query`, or `None` when the answer is empty
/// without asking (limit 0, or a search word without letters or digits).
pub(crate) fn build_log_query(client: &Client, q: &LogQuery) -> Option<Query> {
    let limit = q.limit.min(MAX_QUERY_LIMIT);
    if limit == 0 {
        return None;
    }
    let words: Vec<&str> = q.text.as_deref().unwrap_or("").split_whitespace().collect();
    if words.iter().any(|w| !w.chars().any(char::is_alphanumeric)) {
        return None;
    }

    let mut sql = String::from("SELECT id, timestamp, level, service, message FROM logs WHERE 1=1");
    if q.service.is_some() {
        sql.push_str(" AND service = ?");
    }
    if q.level.is_some() {
        sql.push_str(" AND level = ?");
    }
    if q.since.is_some() {
        sql.push_str(&format!(" AND timestamp >= {TS_PARAM}"));
    }
    if q.until.is_some() {
        sql.push_str(&format!(" AND timestamp <= {TS_PARAM}"));
    }
    for _ in &words {
        sql.push_str(" AND positionCaseInsensitiveUTF8(message, ?) > 0");
    }
    sql.push_str(match q.order {
        Order::NewestFirst => " ORDER BY timestamp DESC",
        Order::OldestFirst => " ORDER BY timestamp ASC",
    });
    sql.push_str(" LIMIT ?");

    let mut query = client.query(&sql);
    if let Some(service) = &q.service {
        query = query.bind(service.as_str());
    }
    if let Some(level) = q.level {
        query = query.bind(level_str(level));
    }
    if let Some(since) = q.since {
        query = query.bind(millis(since));
    }
    if let Some(until) = q.until {
        query = query.bind(millis(until));
    }
    for word in words {
        query = query.bind(word);
    }
    Some(query.bind(limit))
}

pub(crate) fn build_services_query(client: &Client) -> Query {
    client.query("SELECT DISTINCT service FROM logs ORDER BY service")
}

pub(crate) fn build_stats_query(client: &Client, now: DateTime<Utc>) -> Query {
    let day_ago = millis(now) - 24 * 60 * 60 * 1000;
    client
        .query(&format!(
            "SELECT count(), countIf(timestamp > {TS_PARAM}), countIf(level = 'Error'), \
             uniqExact(service) FROM logs"
        ))
        .bind(day_ago)
}

/// SQL expression for a metric over the rows of one group.
fn metric_expr(metric: Metric) -> &'static str {
    match metric {
        Metric::ErrorCount => "toFloat64(countIf(level = 'Error'))",
        Metric::ErrorRate => {
            "toFloat64(if(count() = 0, 0.0, countIf(level = 'Error') * 100.0 / count()))"
        }
        Metric::LogVolume => "toFloat64(count())",
    }
}

pub(crate) fn build_metric_query(
    client: &Client,
    service: &str,
    metric: Metric,
    since: DateTime<Utc>,
) -> Query {
    client
        .query(&format!(
            "SELECT {} FROM logs WHERE service = ? AND timestamp > {TS_PARAM}",
            metric_expr(metric)
        ))
        .bind(service)
        .bind(millis(since))
}

/// Buckets of `bucket_secs` aligned to the Unix epoch (300 gives the same
/// buckets as `toStartOfFiveMinutes`), then the mean and population
/// standard deviation of the per-bucket values.
pub(crate) fn build_bucket_query(client: &Client, q: &BucketQuery) -> Query {
    let having = if q.skip_zero_buckets {
        " HAVING val > 0"
    } else {
        ""
    };
    client
        .query(&format!(
            "SELECT toFloat64(avg(val)), toFloat64(stddevPop(val)), count() FROM ( \
             SELECT toStartOfInterval(timestamp, toIntervalSecond(?)) AS bucket, {} AS val \
             FROM logs WHERE service = ? AND timestamp > {TS_PARAM} \
             GROUP BY bucket{having} )",
            metric_expr(q.metric)
        ))
        .bind(q.bucket_secs)
        .bind(q.service.as_str())
        .bind(millis(q.since))
}

pub(crate) fn build_count_older_query(client: &Client, cutoff: DateTime<Utc>) -> Query {
    client
        .query(&format!(
            "SELECT count() FROM logs WHERE timestamp < {TS_PARAM}"
        ))
        .bind(millis(cutoff))
}

pub(crate) fn build_delete_older_query(client: &Client, cutoff: DateTime<Utc>) -> Query {
    client
        .query(&format!("DELETE FROM logs WHERE timestamp < {TS_PARAM}"))
        .bind(millis(cutoff))
}

// ---------------------------------------------------------------------------
// LogStore
// ---------------------------------------------------------------------------

#[async_trait]
impl LogStore for ClickHouseLogStore {
    fn backend_name(&self) -> &'static str {
        "clickhouse"
    }

    async fn ensure_ready(&self) -> StoreResult<()> {
        // A client scoped to the database cannot run anything until the
        // database exists, so create it with the unscoped one first.
        let create_db = format!(
            "CREATE DATABASE IF NOT EXISTS {}",
            quote_ident(&self.database)
        );
        timed(self.server.query(&create_db).execute()).await?;
        timed(self.client.query(CREATE_LOGS_TABLE).execute()).await
    }

    async fn insert_batch(&self, entries: &[LogEntry]) -> StoreResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        // One INSERT per batch, awaited to the end (no async inserts), so
        // the rows are readable once this returns.
        let mut insert = timed(self.client.insert::<InsertRow<'static>>("logs"))
            .await?
            .with_timeouts(Some(INSERT_SEND_TIMEOUT), Some(INSERT_END_TIMEOUT));
        for entry in entries {
            insert
                .write(&InsertRow::from_entry(entry))
                .await
                .map_err(from_clickhouse)?;
        }
        insert.end().await.map_err(from_clickhouse)
    }

    async fn query(&self, query: &LogQuery) -> StoreResult<Vec<LogRow>> {
        let Some(q) = build_log_query(&self.client, query) else {
            return Ok(Vec::new());
        };
        let rows = timed(q.fetch_all::<ReadRow>()).await?;
        Ok(rows.into_iter().map(LogRow::from).collect())
    }

    async fn services(&self) -> StoreResult<Vec<String>> {
        timed(build_services_query(&self.client).fetch_all::<String>()).await
    }

    async fn stats(&self, now: DateTime<Utc>) -> StoreResult<LogStats> {
        let (total_logs, logs_24h, error_count, services_count) =
            timed(build_stats_query(&self.client, now).fetch_one::<(u64, u64, u64, u64)>()).await?;
        Ok(LogStats {
            total_logs,
            logs_24h,
            error_count,
            services_count,
            storage_bytes: None,
        })
    }

    async fn metric_value(
        &self,
        service: &str,
        metric: Metric,
        since: DateTime<Utc>,
    ) -> StoreResult<f64> {
        let value =
            timed(build_metric_query(&self.client, service, metric, since).fetch_one::<f64>())
                .await?;
        Ok(if value.is_finite() { value } else { 0.0 })
    }

    async fn bucket_stats(&self, query: &BucketQuery) -> StoreResult<BucketStats> {
        if query.bucket_secs == 0 {
            return Err(StoreError::InvalidInput("bucket_secs must be > 0".into()));
        }
        let (avg, stddev_pop, buckets) =
            timed(build_bucket_query(&self.client, query).fetch_one::<(f64, f64, u64)>()).await?;
        if buckets == 0 {
            return Ok(BucketStats::default());
        }
        Ok(BucketStats {
            avg: if avg.is_finite() { avg } else { 0.0 },
            stddev_pop: if stddev_pop.is_finite() {
                stddev_pop
            } else {
                0.0
            },
            buckets,
        })
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        let count = timed(build_count_older_query(&self.client, cutoff).fetch_one::<u64>()).await?;
        if count == 0 {
            return Ok(0);
        }
        // Lightweight delete (ClickHouse 23.3+): rows are hidden from every
        // later read as soon as this returns.
        timed(build_delete_older_query(&self.client, cutoff).execute()).await?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // The SQL-injection tests below moved here from logai-api
    // (handlers/stats.rs, handlers/alerts.rs) and logai-anomaly
    // (detection.rs) together with the SQL they check.

    /// Counts ClickHouse single-quoted string literals while respecting backslash escapes.
    /// Returns `None` if a string literal is left unclosed.
    fn count_single_quoted_literals(sql: &str) -> Option<usize> {
        let mut chars = sql.chars();
        let mut in_string = false;
        let mut count = 0;

        while let Some(c) = chars.next() {
            if in_string {
                if c == '\\' {
                    chars.next()?;
                } else if c == '\'' {
                    in_string = false;
                }
            } else if c == '\'' {
                in_string = true;
                count += 1;
            }
        }

        if in_string { None } else { Some(count) }
    }

    fn sql(query: &Query) -> String {
        query.sql_display().to_string()
    }

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
    }

    const INJECTIONS: [&str; 5] = [
        "x' OR 1=1 --",
        r"x\' OR 1=1 --",
        r"x\\' OR 1=1 --",
        "svc?foo'bar",
        "'); DROP TABLE logs; --",
    ];

    #[test]
    fn log_query_defaults_and_clamps_limit() {
        let client = Client::default();
        let q = build_log_query(
            &client,
            &LogQuery {
                limit: 9999,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            sql(&q),
            "SELECT id, timestamp, level, service, message FROM logs WHERE 1=1 ORDER BY timestamp DESC LIMIT 1000"
        );
        assert!(
            build_log_query(&client, &LogQuery::default()).is_none(),
            "limit 0"
        );
    }

    #[test]
    fn log_query_blocks_quote_and_backslash_sql_injection() {
        let client = Client::default();
        let q = build_log_query(
            &client,
            &LogQuery {
                service: Some("x' OR 1=1 --".into()),
                level: Some(LogLevel::Error),
                limit: 50,
                ..Default::default()
            },
        )
        .unwrap();
        let text = sql(&q);
        assert_eq!(
            text,
            r"SELECT id, timestamp, level, service, message FROM logs WHERE 1=1 AND service = 'x\' OR 1=1 --' AND level = 'Error' ORDER BY timestamp DESC LIMIT 50"
        );
        assert_eq!(count_single_quoted_literals(&text), Some(2));

        let q = build_log_query(
            &client,
            &LogQuery {
                service: Some(r"x\' OR 1=1 --".into()),
                limit: 50,
                ..Default::default()
            },
        )
        .unwrap();
        let text = sql(&q);
        assert_eq!(
            text,
            r"SELECT id, timestamp, level, service, message FROM logs WHERE 1=1 AND service = 'x\\\' OR 1=1 --' ORDER BY timestamp DESC LIMIT 50"
        );
        assert_eq!(count_single_quoted_literals(&text), Some(1));
    }

    #[test]
    fn log_query_handles_question_marks_in_bound_values() {
        let client = Client::default();
        let q = build_log_query(
            &client,
            &LogQuery {
                service: Some("svc?injected".into()),
                level: Some(LogLevel::Error),
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let text = sql(&q);
        assert_eq!(
            text,
            "SELECT id, timestamp, level, service, message FROM logs WHERE 1=1 AND service = 'svc?injected' AND level = 'Error' ORDER BY timestamp DESC LIMIT 10"
        );
        assert_eq!(count_single_quoted_literals(&text), Some(2));
    }

    #[test]
    fn log_query_binds_text_words_and_time_bounds() {
        let client = Client::default();
        let q = build_log_query(
            &client,
            &LogQuery {
                since: Some(t0()),
                until: Some(t0() + chrono::Duration::milliseconds(1500)),
                text: Some("  refused  x'?) OR 1=1 ".into()),
                limit: 5,
                order: Order::OldestFirst,
                ..Default::default()
            },
        )
        .unwrap();
        let text = sql(&q);
        assert_eq!(
            text,
            "SELECT id, timestamp, level, service, message FROM logs WHERE 1=1 \
             AND timestamp >= fromUnixTimestamp64Milli(toInt64(1780315200000), 'UTC') \
             AND timestamp <= fromUnixTimestamp64Milli(toInt64(1780315201500), 'UTC') \
             AND positionCaseInsensitiveUTF8(message, 'refused') > 0 \
             AND positionCaseInsensitiveUTF8(message, 'x\\'?)') > 0 \
             AND positionCaseInsensitiveUTF8(message, 'OR') > 0 \
             AND positionCaseInsensitiveUTF8(message, '1=1') > 0 \
             ORDER BY timestamp ASC LIMIT 5"
        );
        // 2 fixed 'UTC' literals plus one per word.
        assert_eq!(count_single_quoted_literals(&text), Some(6));
    }

    #[test]
    fn log_query_word_without_letters_or_digits_matches_nothing() {
        let client = Client::default();
        for text in ["\"", "*", "connection \"", "' OR 1=1 --", "%", "_"] {
            let q = LogQuery {
                text: Some(text.into()),
                limit: 10,
                ..Default::default()
            };
            assert!(build_log_query(&client, &q).is_none(), "{text:?}");
        }
        let q = LogQuery {
            text: Some("   ".into()),
            limit: 10,
            ..Default::default()
        };
        assert!(
            !sql(&build_log_query(&client, &q).unwrap()).contains("position"),
            "whitespace only means no text filter"
        );
    }

    #[test]
    fn services_and_stats_queries_are_static() {
        let client = Client::default();
        assert_eq!(
            sql(&build_services_query(&client)),
            "SELECT DISTINCT service FROM logs ORDER BY service"
        );
        assert_eq!(
            sql(&build_stats_query(&client, t0())),
            "SELECT count(), countIf(timestamp > fromUnixTimestamp64Milli(toInt64(1780228800000), 'UTC')), \
             countIf(level = 'Error'), uniqExact(service) FROM logs"
        );
    }

    #[test]
    fn per_service_queries_escape_second_order_injection_payloads() {
        let client = Client::default();
        for payload in INJECTIONS {
            for metric in [Metric::ErrorCount, Metric::ErrorRate, Metric::LogVolume] {
                let fixed = if metric == Metric::LogVolume { 0 } else { 1 };

                let text = sql(&build_metric_query(&client, payload, metric, t0()));
                // bound service + 'UTC' + the static 'Error' literal.
                assert_eq!(
                    count_single_quoted_literals(&text),
                    Some(2 + fixed),
                    "{metric:?} {payload:?}: {text}"
                );
                assert!(
                    text.ends_with(
                        " AND timestamp > fromUnixTimestamp64Milli(toInt64(1780315200000), 'UTC')"
                    ),
                    "{text}"
                );

                let text = sql(&build_bucket_query(
                    &client,
                    &BucketQuery {
                        service: payload.to_string(),
                        metric,
                        since: t0(),
                        bucket_secs: 300,
                        skip_zero_buckets: true,
                    },
                ));
                assert_eq!(
                    count_single_quoted_literals(&text),
                    Some(2 + fixed),
                    "{metric:?} {payload:?}: {text}"
                );
                assert!(text.contains(" HAVING val > 0 )"), "{text}");
            }
        }
    }

    #[test]
    fn bucket_query_uses_epoch_aligned_buckets() {
        // 300-second buckets from toStartOfInterval are the 5-minute buckets
        // the anomaly detector used before (toStartOfFiveMinutes).
        let client = Client::default();
        for metric in [Metric::ErrorCount, Metric::ErrorRate, Metric::LogVolume] {
            let text = sql(&build_bucket_query(
                &client,
                &BucketQuery {
                    service: "api".into(),
                    metric,
                    since: t0(),
                    bucket_secs: 300,
                    skip_zero_buckets: false,
                },
            ));
            assert!(
                text.contains("toStartOfInterval(timestamp, toIntervalSecond(300)) AS bucket"),
                "expected 5-minute buckets for {metric:?}, got: {text}"
            );
            assert!(text.contains("GROUP BY bucket )"), "{text}");
            assert!(!text.contains("HAVING"), "{text}");
            assert!(!text.contains("toStartOfMinute("), "{text}");
        }
    }

    #[test]
    fn delete_queries_bind_the_cutoff() {
        let client = Client::default();
        assert_eq!(
            sql(&build_count_older_query(&client, t0())),
            "SELECT count() FROM logs WHERE timestamp < fromUnixTimestamp64Milli(toInt64(1780315200000), 'UTC')"
        );
        assert_eq!(
            sql(&build_delete_older_query(&client, t0())),
            "DELETE FROM logs WHERE timestamp < fromUnixTimestamp64Milli(toInt64(1780315200000), 'UTC')"
        );
    }

    #[test]
    fn database_name_is_quoted() {
        assert_eq!(quote_ident("logai"), "`logai`");
        assert_eq!(quote_ident("a`b"), "`a\\`b`");
        assert_eq!(quote_ident("a\\`; DROP"), "`a\\\\\\`; DROP`");
    }

    #[test]
    fn ddl_is_unchanged_from_v0_2_0() {
        for line in [
            "id UUID,",
            "timestamp DateTime64(3),",
            "level String,",
            "fields String,",
            "ingested_at DateTime64(3)",
            "ORDER BY (service, timestamp)",
            "PARTITION BY toYYYYMM(timestamp)",
        ] {
            assert!(CREATE_LOGS_TABLE.contains(line), "{line}");
        }
    }

    #[test]
    fn debug_does_not_print_the_url() {
        let store = ClickHouseLogStore::new("http://admin:secret@ch:8123", "logai");
        let text = format!("{store:?}");
        assert!(!text.contains("secret"), "{text}");
    }
}
