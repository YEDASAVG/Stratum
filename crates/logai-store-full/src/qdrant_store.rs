//! `VectorStore` on Qdrant (gRPC), payload compatible with v0.2.0.
//!
//! Payload keys: `log_id`, `service`, `level` (`level_str`), `message`,
//! `timestamp` (RFC 3339), `timestamp_unix` (float seconds with
//! milliseconds; v0.2.0 wrote whole seconds as an integer) and
//! `occurrences` (new; read as 1 when missing). New point ids are `u64`;
//! v0.2.0 points keep their UUID ids and report `legacy_point_id(uuid)`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use logai_store::{
    EMBEDDING_DIM, LogLevel, MAX_SEARCH_LIMIT, StoreError, StoreResult, VectorFilter, VectorHit,
    VectorPayload, VectorPoint, VectorStore, VectorTouch, level_from_stored, level_str,
};
use qdrant_client::qdrant::point_id::PointIdOptions;
use qdrant_client::qdrant::points_selector::PointsSelectorOneOf;
use qdrant_client::qdrant::value::Kind;
use qdrant_client::qdrant::{
    Condition, CountPointsBuilder, CreateCollectionBuilder, CreateFieldIndexCollectionBuilder,
    DeletePointsBuilder, Distance, FieldType, Filter, GetPointsBuilder, PointId, PointStruct,
    PointsIdsList, Range, SearchPointsBuilder, SetPayloadPointsBuilder, UpsertPointsBuilder, Value,
    VectorParamsBuilder,
};
use qdrant_client::{Payload, Qdrant, QdrantError};
use uuid::Uuid;

use crate::error::{backend, from_qdrant, unavailable};
use crate::legacy_point_id;

/// Per-request limit inside the client.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Outer limit for one store call (several requests for `touch`).
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Points per upsert request, to stay under gRPC message limits.
const UPSERT_CHUNK: usize = 256;

/// Vectors in one Qdrant collection.
pub struct QdrantVectorStore {
    client: Qdrant,
    collection: String,
}

impl std::fmt::Debug for QdrantVectorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QdrantVectorStore")
            .field("collection", &self.collection)
            .finish_non_exhaustive()
    }
}

impl QdrantVectorStore {
    /// Does not connect; the first call does. `url` is the gRPC endpoint,
    /// for example `http://qdrant:6334`. Fails only on an invalid URL.
    pub fn new(url: &str, collection: &str) -> StoreResult<Self> {
        let client = Qdrant::from_url(url)
            .timeout(REQUEST_TIMEOUT)
            // The version check makes a blocking request inside `build`.
            .skip_compatibility_check()
            .build()
            .map_err(|e| {
                StoreError::InvalidInput(format!(
                    "invalid Qdrant URL: {}",
                    crate::redact_urls(&e.to_string())
                ))
            })?;
        Ok(Self {
            client,
            collection: collection.to_string(),
        })
    }

    /// The collection name.
    pub fn collection(&self) -> &str {
        &self.collection
    }
}

async fn timed<T>(fut: impl Future<Output = Result<T, QdrantError>>) -> StoreResult<T> {
    match tokio::time::timeout(CALL_TIMEOUT, fut).await {
        Ok(result) => result.map_err(from_qdrant),
        Err(_) => Err(unavailable(format!(
            "Qdrant request timed out after {} s",
            CALL_TIMEOUT.as_secs()
        ))),
    }
}

fn to_ms(ts: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ts.timestamp_millis()).unwrap_or(ts)
}

/// The number stored in and compared against `timestamp_unix`: float
/// seconds with milliseconds. Bounds and stored values use this same
/// computation, so equal milliseconds give equal floats.
pub(crate) fn unix_secs(ts: DateTime<Utc>) -> f64 {
    ts.timestamp_millis() as f64 / 1000.0
}

fn check_dim(vector: &[f32]) -> StoreResult<()> {
    if vector.len() == EMBEDDING_DIM {
        Ok(())
    } else {
        Err(StoreError::InvalidInput(format!(
            "vector has {} values, expected {EMBEDDING_DIM}",
            vector.len()
        )))
    }
}

fn string_value(v: impl Into<String>) -> Value {
    Value::from(v.into())
}

/// Payload keys a timestamp is written to.
fn timestamp_fields(ts: DateTime<Utc>, map: &mut HashMap<String, Value>) {
    map.insert("timestamp".into(), string_value(ts.to_rfc3339()));
    map.insert("timestamp_unix".into(), Value::from(unix_secs(ts)));
}

pub(crate) fn payload_map(p: &VectorPayload) -> HashMap<String, Value> {
    let ts = to_ms(p.timestamp);
    let mut map = HashMap::new();
    map.insert("log_id".into(), string_value(p.log_id.to_string()));
    map.insert("service".into(), string_value(p.service.as_str()));
    map.insert("level".into(), string_value(level_str(p.level)));
    map.insert("message".into(), string_value(p.message.as_str()));
    timestamp_fields(ts, &mut map);
    map.insert(
        "occurrences".into(),
        Value::from(i64::try_from(p.occurrences).unwrap_or(i64::MAX)),
    );
    map
}

fn as_str(map: &HashMap<String, Value>, key: &str) -> Option<String> {
    match map.get(key)?.kind.as_ref()? {
        Kind::StringValue(s) => Some(s.clone()),
        _ => None,
    }
}

fn as_f64(map: &HashMap<String, Value>, key: &str) -> Option<f64> {
    match map.get(key)?.kind.as_ref()? {
        Kind::DoubleValue(d) => Some(*d),
        Kind::IntegerValue(i) => Some(*i as f64),
        _ => None,
    }
}

fn as_u64(map: &HashMap<String, Value>, key: &str) -> Option<u64> {
    match map.get(key)?.kind.as_ref()? {
        Kind::IntegerValue(i) => u64::try_from(*i).ok(),
        Kind::DoubleValue(d) if d.is_finite() && *d >= 0.0 => Some(*d as u64),
        _ => None,
    }
}

/// The id callers see: numeric ids as stored, UUID ids (v0.2.0 points)
/// hashed with `legacy_point_id`. `None` for anything else.
pub(crate) fn hit_id(id: Option<&PointId>) -> Option<u64> {
    match id?.point_id_options.as_ref()? {
        PointIdOptions::Num(n) => Some(*n),
        PointIdOptions::Uuid(s) => Uuid::parse_str(s).ok().map(legacy_point_id),
    }
}

/// Reads a payload written by this store or by v0.2.0's worker.
pub(crate) fn read_payload(id: Option<&PointId>, map: &HashMap<String, Value>) -> VectorPayload {
    let uuid_id = match id.and_then(|i| i.point_id_options.as_ref()) {
        Some(PointIdOptions::Uuid(s)) => Uuid::parse_str(s).ok(),
        _ => None,
    };
    let log_id = as_str(map, "log_id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .or(uuid_id)
        .unwrap_or_else(Uuid::nil);
    // The RFC 3339 text has full precision for v0.2.0 points, whose
    // `timestamp_unix` is whole seconds.
    let timestamp = as_str(map, "timestamp")
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|t| t.with_timezone(&Utc))
        .or_else(|| {
            as_f64(map, "timestamp_unix")
                .and_then(|secs| DateTime::from_timestamp_millis((secs * 1000.0).round() as i64))
        })
        .map(to_ms)
        .unwrap_or(DateTime::UNIX_EPOCH);
    let level = as_str(map, "level")
        .and_then(|s| level_from_stored(&s).or_else(|| LogLevel::from_str(&s)))
        .unwrap_or(LogLevel::Info);
    VectorPayload {
        log_id,
        service: as_str(map, "service").unwrap_or_default(),
        level,
        message: as_str(map, "message").unwrap_or_default(),
        timestamp,
        occurrences: as_u64(map, "occurrences").unwrap_or(1).max(1),
    }
}

/// Filter conditions on the payload. `None` when there is no filter.
pub(crate) fn build_filter(f: &VectorFilter) -> Option<Filter> {
    let mut conditions = Vec::new();
    if let Some(service) = &f.service {
        conditions.push(Condition::matches("service", service.clone()));
    }
    if let Some(level) = f.level {
        conditions.push(Condition::matches("level", level_str(level).to_string()));
    }
    if f.since.is_some() || f.until.is_some() {
        conditions.push(Condition::range(
            "timestamp_unix",
            Range {
                gte: f.since.map(unix_secs),
                lte: f.until.map(unix_secs),
                ..Default::default()
            },
        ));
    }
    (!conditions.is_empty()).then(|| Filter::must(conditions))
}

fn older_than_filter(cutoff: DateTime<Utc>) -> Filter {
    Filter::must([Condition::range(
        "timestamp_unix",
        Range {
            lt: Some(unix_secs(cutoff)),
            ..Default::default()
        },
    )])
}

/// Several touches of one id become one: occurrences summed, the newest
/// timestamp kept with its log id.
pub(crate) fn merge_touches(touches: Vec<VectorTouch>) -> Vec<VectorTouch> {
    let mut merged: HashMap<u64, VectorTouch> = HashMap::new();
    let mut order = Vec::new();
    for mut t in touches {
        t.timestamp = to_ms(t.timestamp);
        match merged.get_mut(&t.id) {
            Some(m) => {
                m.add_occurrences = m.add_occurrences.saturating_add(t.add_occurrences);
                if t.timestamp > m.timestamp {
                    m.timestamp = t.timestamp;
                    m.log_id = t.log_id;
                }
            }
            None => {
                order.push(t.id);
                merged.insert(t.id, t);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| merged.remove(&id))
        .collect()
}

fn ids_selector(ids: Vec<PointId>) -> PointsSelectorOneOf {
    PointsSelectorOneOf::Points(PointsIdsList { ids })
}

#[async_trait]
impl VectorStore for QdrantVectorStore {
    fn backend_name(&self) -> &'static str {
        "qdrant"
    }

    async fn ensure_ready(&self) -> StoreResult<()> {
        let exists = timed(self.client.collection_exists(self.collection.as_str())).await?;
        if !exists {
            let created = timed(self.client.create_collection(
                CreateCollectionBuilder::new(self.collection.as_str()).vectors_config(
                    VectorParamsBuilder::new(EMBEDDING_DIM as u64, Distance::Cosine),
                ),
            ))
            .await;
            if let Err(e) = created {
                // Another process may have created it at the same moment.
                if !timed(self.client.collection_exists(self.collection.as_str())).await? {
                    return Err(e);
                }
            }
        }
        // Payload indexes for the filters search uses. Creating an index
        // that already exists is a no-op in Qdrant.
        for (field, kind) in [
            ("service", FieldType::Keyword),
            ("level", FieldType::Keyword),
            ("timestamp_unix", FieldType::Float),
        ] {
            timed(
                self.client.create_field_index(
                    CreateFieldIndexCollectionBuilder::new(self.collection.as_str(), field, kind)
                        .wait(true),
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn upsert(&self, points: Vec<VectorPoint>) -> StoreResult<()> {
        // Check every point first so a bad one stores nothing.
        for p in &points {
            check_dim(&p.vector)?;
        }
        let structs: Vec<PointStruct> = points
            .into_iter()
            .map(|p| PointStruct::new(p.id, p.vector, Payload::from(payload_map(&p.payload))))
            .collect();
        for chunk in structs.chunks(UPSERT_CHUNK) {
            timed(self.client.upsert_points(
                UpsertPointsBuilder::new(self.collection.as_str(), chunk.to_vec()).wait(true),
            ))
            .await?;
        }
        Ok(())
    }

    async fn existing_ids(&self, ids: &[u64]) -> StoreResult<HashSet<u64>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let point_ids: Vec<PointId> = ids.iter().copied().map(PointId::from).collect();
        let response = timed(
            self.client.get_points(
                GetPointsBuilder::new(self.collection.as_str(), point_ids)
                    .with_payload(false)
                    .with_vectors(false),
            ),
        )
        .await?;
        Ok(response
            .result
            .iter()
            .filter_map(|p| match p.id.as_ref()?.point_id_options.as_ref()? {
                PointIdOptions::Num(n) => Some(*n),
                PointIdOptions::Uuid(_) => None,
            })
            .collect())
    }

    async fn touch(&self, touches: Vec<VectorTouch>) -> StoreResult<()> {
        let touches = merge_touches(touches);
        if touches.is_empty() {
            return Ok(());
        }
        let point_ids: Vec<PointId> = touches.iter().map(|t| PointId::from(t.id)).collect();
        let call = async {
            // Read-modify-write: Qdrant has no "add to a number" update.
            let response = self
                .client
                .get_points(
                    GetPointsBuilder::new(self.collection.as_str(), point_ids)
                        .with_payload(true)
                        .with_vectors(false),
                )
                .await?;
            let stored: HashMap<u64, VectorPayload> = response
                .result
                .iter()
                .filter_map(|p| {
                    let id = match p.id.as_ref()?.point_id_options.as_ref()? {
                        PointIdOptions::Num(n) => *n,
                        PointIdOptions::Uuid(_) => return None,
                    };
                    Some((id, read_payload(p.id.as_ref(), &p.payload)))
                })
                .collect();
            for t in touches {
                // Unknown ids are ignored.
                let Some(current) = stored.get(&t.id) else {
                    continue;
                };
                let mut update = HashMap::new();
                let occurrences = current.occurrences.saturating_add(t.add_occurrences);
                update.insert(
                    "occurrences".to_string(),
                    Value::from(i64::try_from(occurrences).unwrap_or(i64::MAX)),
                );
                if t.timestamp > current.timestamp {
                    timestamp_fields(t.timestamp, &mut update);
                    update.insert("log_id".into(), string_value(t.log_id.to_string()));
                }
                self.client
                    .set_payload(
                        SetPayloadPointsBuilder::new(self.collection.as_str(), update)
                            .points_selector(ids_selector(vec![PointId::from(t.id)]))
                            .wait(true),
                    )
                    .await?;
            }
            Ok::<(), QdrantError>(())
        };
        timed(call).await
    }

    async fn search(
        &self,
        vector: &[f32],
        filter: &VectorFilter,
        limit: usize,
    ) -> StoreResult<Vec<VectorHit>> {
        check_dim(vector)?;
        let limit = limit.min(MAX_SEARCH_LIMIT);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut request =
            SearchPointsBuilder::new(self.collection.as_str(), vector.to_vec(), limit as u64)
                .with_payload(true);
        if let Some(f) = build_filter(filter) {
            request = request.filter(f);
        }
        let response = timed(self.client.search_points(request)).await?;
        let mut hits = Vec::with_capacity(response.result.len());
        for point in response.result {
            let Some(id) = hit_id(point.id.as_ref()) else {
                return Err(backend("Qdrant returned a point without a usable id"));
            };
            hits.push(VectorHit {
                id,
                score: point.score,
                payload: read_payload(point.id.as_ref(), &point.payload),
            });
        }
        Ok(hits)
    }

    async fn count(&self) -> StoreResult<u64> {
        let response = timed(
            self.client
                .count(CountPointsBuilder::new(self.collection.as_str()).exact(true)),
        )
        .await?;
        Ok(response.result.map(|r| r.count).unwrap_or(0))
    }

    async fn delete_older_than(&self, cutoff: DateTime<Utc>) -> StoreResult<u64> {
        let filter = older_than_filter(cutoff);
        let count = timed(
            self.client.count(
                CountPointsBuilder::new(self.collection.as_str())
                    .filter(filter.clone())
                    .exact(true),
            ),
        )
        .await?
        .result
        .map(|r| r.count)
        .unwrap_or(0);
        if count == 0 {
            return Ok(0);
        }
        timed(
            self.client.delete_points(
                DeletePointsBuilder::new(self.collection.as_str())
                    .points(filter)
                    .wait(true),
            ),
        )
        .await?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
    }

    fn uuid_point_id(id: Uuid) -> PointId {
        PointId::from(id.to_string())
    }

    #[test]
    fn unix_secs_keeps_milliseconds() {
        let ts = t0() + chrono::Duration::milliseconds(1500);
        assert_eq!(unix_secs(ts), 1_780_315_201.5);
        // Sub-millisecond parts are cut, like stored times.
        let ns = ts + chrono::Duration::nanoseconds(300);
        assert_eq!(unix_secs(ns), unix_secs(ts));
    }

    #[test]
    fn payload_round_trips() {
        let p = VectorPayload {
            log_id: Uuid::new_v4(),
            service: "api".into(),
            level: LogLevel::Error,
            message: "boom".into(),
            timestamp: t0() + chrono::Duration::nanoseconds(1_234_567_891),
            occurrences: 7,
        };
        let map = payload_map(&p);
        assert_eq!(as_str(&map, "level").as_deref(), Some("Error"));
        assert_eq!(as_f64(&map, "timestamp_unix"), Some(1_780_315_201.234));
        let back = read_payload(Some(&PointId::from(5u64)), &map);
        assert_eq!(back.timestamp, t0() + chrono::Duration::milliseconds(1234));
        assert_eq!(
            VectorPayload {
                timestamp: back.timestamp,
                ..p.clone()
            },
            back
        );
    }

    #[test]
    fn reads_v0_2_0_payloads() {
        // Exactly what v0.2.0's worker wrote: UUID point id, Debug level,
        // RFC 3339 timestamp with nanoseconds, integer timestamp_unix, no
        // occurrences.
        let id = Uuid::new_v4();
        let ts = t0() + chrono::Duration::nanoseconds(700_123_456);
        let payload: Payload = serde_json::json!({
            "log_id": id.to_string(),
            "service": "payment-api",
            "level": "Warn",
            "message": "slow query",
            "timestamp": ts.to_rfc3339(),
            "timestamp_unix": ts.timestamp(),
        })
        .try_into()
        .unwrap();
        let map: HashMap<String, Value> = payload.into();
        let pid = uuid_point_id(id);
        let p = read_payload(Some(&pid), &map);
        assert_eq!(p.log_id, id);
        assert_eq!(p.level, LogLevel::Warn);
        assert_eq!(p.occurrences, 1);
        assert_eq!(p.timestamp, t0() + chrono::Duration::milliseconds(700));
        assert_eq!(hit_id(Some(&pid)), Some(legacy_point_id(id)));
        assert_eq!(
            hit_id(Some(&PointId::from(u64::MAX - 6))),
            Some(u64::MAX - 6)
        );
    }

    #[test]
    fn filter_uses_millisecond_float_bounds() {
        let f = build_filter(&VectorFilter {
            service: Some("api".into()),
            level: Some(LogLevel::Error),
            since: Some(t0() + chrono::Duration::milliseconds(1200)),
            until: Some(t0() + chrono::Duration::seconds(2)),
        })
        .unwrap();
        assert_eq!(f.must.len(), 3);
        let text = format!("{f:?}");
        assert!(text.contains("1780315201.2"), "{text}");
        assert!(text.contains("1780315202.0"), "{text}");
        assert!(text.contains("\"Error\""), "{text}");
        assert!(build_filter(&VectorFilter::default()).is_none());
    }

    #[test]
    fn touches_of_one_id_are_merged() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let merged = merge_touches(vec![
            VectorTouch {
                id: 1,
                log_id: a,
                timestamp: t0() + chrono::Duration::seconds(5),
                add_occurrences: 2,
            },
            VectorTouch {
                id: 2,
                log_id: a,
                timestamp: t0(),
                add_occurrences: 1,
            },
            VectorTouch {
                id: 1,
                log_id: b,
                timestamp: t0() + chrono::Duration::seconds(9),
                add_occurrences: 3,
            },
            VectorTouch {
                id: 1,
                log_id: a,
                timestamp: t0() + chrono::Duration::seconds(1),
                add_occurrences: 1,
            },
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, 1);
        assert_eq!(merged[0].add_occurrences, 6);
        assert_eq!(merged[0].log_id, b);
        assert_eq!(merged[0].timestamp, t0() + chrono::Duration::seconds(9));
        assert_eq!(merged[1].id, 2);
    }

    #[test]
    fn invalid_url_is_invalid_input() {
        assert!(matches!(
            QdrantVectorStore::new("not a url", "c"),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(QdrantVectorStore::new("http://localhost:6334", "c").is_ok());
    }
}
