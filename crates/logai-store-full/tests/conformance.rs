//! The shared conformance suites against live ClickHouse and Qdrant.
//!
//! Set `STRATUM_TEST_CLICKHOUSE_URL` (HTTP, for example
//! `http://localhost:8123`) and `STRATUM_TEST_QDRANT_URL` (gRPC, for example
//! `http://localhost:6334`). When unset, every case prints "skipped" and
//! passes, so `cargo test --workspace` needs no services. CI runs them in
//! the `store-conformance` job.
//!
//! Each case gets a fresh database `logai_test_<uuid>` or collection
//! `test_<uuid>`.

use std::sync::Arc;

use logai_store::{LogStore, VectorStore};
use logai_store_full::{ClickHouseLogStore, QdrantVectorStore};

fn env_url(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

mod clickhouse {
    use super::*;

    logai_store::log_store_conformance!(|| async {
        let url = env_url("STRATUM_TEST_CLICKHOUSE_URL")?;
        let db = format!("logai_test_{}", uuid::Uuid::new_v4().simple());
        Some(Arc::new(ClickHouseLogStore::new(&url, &db)) as Arc<dyn LogStore>)
    });
}

mod qdrant {
    use super::*;

    logai_store::vector_store_conformance!(|| async {
        let url = env_url("STRATUM_TEST_QDRANT_URL")?;
        let collection = format!("test_{}", uuid::Uuid::new_v4().simple());
        let store = QdrantVectorStore::new(&url, &collection).expect("valid Qdrant URL");
        Some(Arc::new(store) as Arc<dyn VectorStore>)
    });
}
