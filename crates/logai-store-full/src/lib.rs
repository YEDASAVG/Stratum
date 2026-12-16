//! Full storage backends: `ClickHouseLogStore` (logs) and `QdrantVectorStore`
//! (vectors), implementing the `logai-store` traits.
//!
//! Table DDL and the Qdrant payload stay compatible with data written by
//! v0.2.0, so an existing Full install keeps its logs and vectors.

mod clickhouse_store;
mod error;
mod qdrant_store;

pub use clickhouse_store::ClickHouseLogStore;
pub use error::{RedactedError, redact_urls};
pub use qdrant_store::QdrantVectorStore;

/// ClickHouse database Full uses.
pub const DEFAULT_DATABASE: &str = "logai";
/// Qdrant collection Full uses.
pub const DEFAULT_COLLECTION: &str = "log_embeddings";

/// The `VectorHit::id` a v0.2.0 point reports. Its Qdrant id is the log
/// UUID; this is the same hash as `logai_embed::point_id_for_log` (xxh3_64,
/// seed 0, of the 16 UUID bytes), repeated here so the ClickHouse-only
/// anomaly runner does not depend on the embedding crate.
pub fn legacy_point_id(id: uuid::Uuid) -> u64 {
    xxhash_rust::xxh3::xxh3_64(id.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_point_id_matches_logai_embed() {
        for id in [
            uuid::Uuid::nil(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
        ] {
            assert_eq!(legacy_point_id(id), logai_embed::point_id_for_log(id));
        }
    }
}
