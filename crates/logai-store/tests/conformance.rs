//! Runs both conformance suites against the in-memory store, the same way a
//! backend crate does. This proves the macros work from outside the crate.

use std::sync::Arc;

use logai_store::memory::MemoryStore;
use logai_store::{LogStore, VectorStore};

logai_store::log_store_conformance!(|| async { MemoryStore::new() as Arc<dyn LogStore> });
logai_store::vector_store_conformance!(|| async { MemoryStore::new() as Arc<dyn VectorStore> });

/// The `Option` form, as the Full backends use it: `None` skips a case and
/// the test passes.
mod skipped {
    use super::*;

    logai_store::log_store_conformance!(|| async { None::<Arc<dyn LogStore>> });
    logai_store::vector_store_conformance!(|| async {
        // Never set, so every case prints "skipped".
        let _url = std::env::var("STRATUM_TEST_NEVER_SET_URL").ok()?;
        Some(MemoryStore::new() as Arc<dyn VectorStore>)
    });
}
