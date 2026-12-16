//! A backend that is not running must give `Unavailable` (wait and retry),
//! never `Backend` (which makes the pipeline isolate and drop rows).
//! Port 1 on localhost has nothing listening, so no services are needed.

use logai_store::{LogStore, VectorStore};
use logai_store_full::{ClickHouseLogStore, QdrantVectorStore};

#[tokio::test]
async fn qdrant_connection_refused_is_unavailable() {
    let store = QdrantVectorStore::new("http://127.0.0.1:1", "c").unwrap();
    let err = store.count().await.unwrap_err();
    assert!(err.is_retryable(), "{err}");
    let err = store.ensure_ready().await.unwrap_err();
    assert!(err.is_retryable(), "{err}");
}

#[tokio::test]
async fn clickhouse_connection_refused_is_unavailable() {
    let store = ClickHouseLogStore::new("http://127.0.0.1:1", "logai");
    let err = store.services().await.unwrap_err();
    assert!(err.is_retryable(), "{err}");
    let err = store.ensure_ready().await.unwrap_err();
    assert!(err.is_retryable(), "{err}");
}
