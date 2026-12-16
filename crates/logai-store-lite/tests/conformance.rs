//! Both conformance suites against a fresh `SqliteStore` per case, each in
//! its own temporary directory (plain `cargo test`, no services needed).

use std::sync::Arc;

use logai_store::{LogStore, VectorStore};
use logai_store_lite::{SqliteConfig, SqliteStore};

/// Opens a store in a new directory under cargo's per-target temp dir
/// (`target/tmp`). The directory is kept because it must outlive the store,
/// which the macros hand over as a trait object; `cargo clean` removes it.
async fn fresh() -> Arc<SqliteStore> {
    let dir = tempfile::Builder::new()
        .prefix("conformance-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("temp dir")
        .keep();
    SqliteStore::open(SqliteConfig::new(dir.join("stratum.db")))
        .await
        .expect("open SqliteStore")
}

logai_store::log_store_conformance!(|| async { fresh().await as Arc<dyn LogStore> });
logai_store::vector_store_conformance!(|| async { fresh().await as Arc<dyn VectorStore> });
