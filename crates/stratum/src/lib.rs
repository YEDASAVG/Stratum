//! Stratum Lite: one binary (lite.md section 6).
//!
//! - `stratum serve`: API, static dashboard, ingest worker, anomaly runner,
//!   Docker collector and maintenance in one process on SQLite ([`serve`]).
//! - `stratum collect`: the Docker collector alone, posting to any Stratum
//!   API ([`collect`]).
//! - `stratum healthcheck` and `stratum version`.
//!
//! The library form exists so the tests in `tests/` can run `serve`
//! in-process with a temporary data directory and fake parts.

pub mod auth;
pub mod collect;
pub mod config;
pub mod health;
pub mod serve;
pub mod status;
pub mod web;

pub use config::{CollectConfig, ServeConfig};
pub use serve::{Overrides, serve};

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Version and git revision, as `stratum version` prints them.
pub fn version_string() -> String {
    format!(
        "stratum {} (rev {})",
        env!("CARGO_PKG_VERSION"),
        env!("STRATUM_GIT_REV")
    )
}
