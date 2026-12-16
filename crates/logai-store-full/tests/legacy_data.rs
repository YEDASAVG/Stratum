//! Data written by v0.2.0 stays readable (live services, same environment
//! variables as `conformance.rs`; skipped when unset).
//!
//! The rows and points here are written the way v0.2.0's worker wrote them
//! (`crates/logai-worker/src/main.rs` at v0.2.0), not through the stores.

use chrono::{DateTime, Duration, TimeZone, Utc};
use logai_store::{LogLevel, LogQuery, LogStore, VectorFilter, VectorStore};
use logai_store_full::{ClickHouseLogStore, QdrantVectorStore, legacy_point_id};
use qdrant_client::Qdrant;
use qdrant_client::qdrant::{PointStruct, UpsertPointsBuilder};
use uuid::Uuid;

fn env_url(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
}

fn unit(seed: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; 384];
    v[seed] = 1.0;
    v
}

#[tokio::test]
async fn v0_2_0_qdrant_point_is_found_by_search() {
    let Some(url) = env_url("STRATUM_TEST_QDRANT_URL") else {
        eprintln!("skipped (STRATUM_TEST_QDRANT_URL not set)");
        return;
    };
    let collection = format!("test_legacy_{}", Uuid::new_v4().simple());
    let store = QdrantVectorStore::new(&url, &collection).unwrap();
    store.ensure_ready().await.unwrap();

    // v0.2.0: UUID point id, integer timestamp_unix, no occurrences.
    let log_id = Uuid::new_v4();
    let ts = t0() + Duration::milliseconds(700);
    let raw = Qdrant::from_url(&url)
        .skip_compatibility_check()
        .build()
        .unwrap();
    let payload: qdrant_client::Payload = serde_json::json!({
        "log_id": log_id.to_string(),
        "service": "payment-api",
        "level": "Error",
        "message": "connection refused by upstream",
        "timestamp": ts.to_rfc3339(),
        "timestamp_unix": ts.timestamp(),
    })
    .try_into()
    .unwrap();
    raw.upsert_points(
        UpsertPointsBuilder::new(
            collection.as_str(),
            vec![PointStruct::new(log_id.to_string(), unit(3), payload)],
        )
        .wait(true),
    )
    .await
    .unwrap();

    // A new-format point next to it.
    let new_id = 42u64;
    store
        .upsert(vec![logai_store::VectorPoint {
            id: new_id,
            vector: unit(4),
            payload: logai_store::VectorPayload {
                log_id: Uuid::new_v4(),
                service: "payment-api".into(),
                level: LogLevel::Error,
                message: "new".into(),
                timestamp: ts,
                occurrences: 1,
            },
        }])
        .await
        .unwrap();

    let filters = [
        VectorFilter::default(),
        VectorFilter {
            service: Some("payment-api".into()),
            level: Some(LogLevel::Error),
            since: Some(t0() - Duration::minutes(5)),
            until: Some(t0() + Duration::minutes(5)),
        },
        // Whole-second precision for old points: the stored value is 12:00:00.
        VectorFilter {
            since: Some(t0()),
            until: Some(t0()),
            ..Default::default()
        },
    ];
    for filter in filters {
        let hits = store.search(&unit(3), &filter, 10).await.unwrap();
        let hit = hits
            .iter()
            .find(|h| h.id == legacy_point_id(log_id))
            .unwrap_or_else(|| panic!("legacy point not found with {filter:?}: {hits:?}"));
        assert_eq!(hit.payload.log_id, log_id);
        assert_eq!(hit.payload.level, LogLevel::Error);
        assert_eq!(hit.payload.occurrences, 1);
        assert_eq!(hit.payload.timestamp, ts);
        assert!(hit.score > 0.999);
    }
    assert_eq!(store.count().await.unwrap(), 2);

    // Retention reaches old points too.
    assert_eq!(
        store
            .delete_older_than(t0() + Duration::seconds(1))
            .await
            .unwrap(),
        2
    );
    assert_eq!(store.count().await.unwrap(), 0);
    let _ = raw.delete_collection(collection.as_str()).await;
}

#[tokio::test]
async fn v0_2_0_clickhouse_row_is_read() {
    let Some(url) = env_url("STRATUM_TEST_CLICKHOUSE_URL") else {
        eprintln!("skipped (STRATUM_TEST_CLICKHOUSE_URL not set)");
        return;
    };
    let db = format!("logai_test_legacy_{}", Uuid::new_v4().simple());
    let store = ClickHouseLogStore::new(&url, &db);
    store.ensure_ready().await.unwrap();

    // v0.2.0's single-row INSERT.
    let raw = clickhouse::Client::default()
        .with_url(&url)
        .with_database(&db);
    let id = Uuid::new_v4();
    let ts = t0() + Duration::milliseconds(250);
    raw.query(
        "INSERT INTO logs (id, timestamp, level, service, message, raw, trace_id, span_id, error_category, fields, ingested_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(ts.timestamp_millis())
    .bind("Error")
    .bind("billing")
    .bind("card declined")
    .bind("{}")
    .bind(None::<String>)
    .bind(None::<String>)
    .bind(Some("Timeout"))
    .bind("{}")
    .bind(ts.timestamp_millis())
    .execute()
    .await
    .unwrap();

    let rows = store
        .query(&LogQuery {
            text: Some("declined".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].timestamp, ts);
    assert_eq!(rows[0].level, LogLevel::Error);
    let _ = clickhouse::Client::default()
        .with_url(&url)
        .query(&format!("DROP DATABASE IF EXISTS `{db}`"))
        .execute()
        .await;
}
