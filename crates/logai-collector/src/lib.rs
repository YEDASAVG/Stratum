//! Docker log collector for Stratum (design doc section 8).
//!
//! The collector talks to the Docker Engine API with GET requests only
//! (`/version`, `/containers/json`, `/containers/{id}/json`,
//! `/containers/{id}/logs`, `/events`), follows the logs of every running
//! container, turns each line into a [`LogEntry`] and hands batches to a
//! [`LogSink`]: a `ChannelSink` inside `stratum serve`, or [`HttpSink`] for
//! `stratum collect`.
//!
//! Mounting the Docker socket read-only does not make the API read-only. The
//! collector never sends anything but GET, and a test enforces that, but real
//! enforcement needs a socket proxy (design doc section 10.3).

mod batcher;
mod checkpoint;
mod collector;
mod follower;
mod http_sink;
mod level;
mod lines;
mod mountinfo;
mod rate;
mod status;

use std::path::PathBuf;
use std::time::Duration;

pub use checkpoint::{CHECKPOINT_FORMAT_VERSION, read_checkpoints, write_checkpoints};
pub use collector::Collector;
pub use http_sink::{HttpSink, MAX_BATCH_BODY_BYTES, MAX_BATCH_ENTRIES};
pub use level::detect_level;
pub use logai_core::{LogEntry, LogLevel, LogSink, SinkError};
pub use mountinfo::{container_id_from_mountinfo, detect_self_container_id};
pub use status::{CollectorState, CollectorStatus, StatusHandle};

/// Docker endpoint used when neither the config nor `DOCKER_HOST` names one.
pub const DEFAULT_DOCKER_HOST: &str = "unix:///var/run/docker.sock";

/// Label that skips a container when set to `true`.
pub const LABEL_IGNORE: &str = "stratum.ignore";
/// Label that opts a container in when the mode is [`CollectMode::Labeled`].
pub const LABEL_COLLECT: &str = "stratum.collect";
/// Label that overrides the service name.
pub const LABEL_SERVICE: &str = "stratum.service";
/// Compose service label, the second choice for the service name.
pub const LABEL_COMPOSE_SERVICE: &str = "com.docker.compose.service";

/// Which containers are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CollectMode {
    /// Every container except those labeled `stratum.ignore=true`.
    #[default]
    All,
    /// Only containers labeled `stratum.collect=true` (and not ignored).
    Labeled,
}

/// Collector settings. `Default` gives the documented defaults with
/// `collector-state.json` in the current directory as the state file.
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    /// None: `DOCKER_HOST`, else `unix:///var/run/docker.sock`. A bare path
    /// is taken as a unix socket. `tcp://` and `http://` also work.
    pub docker_host: Option<String>,
    pub mode: CollectMode,
    /// `<data_dir>/collector-state.json`.
    pub state_file: PathBuf,
    /// A container id (or id prefix) never to read. The collector also
    /// excludes the id it detects for itself (see [`detect_self_container_id`]).
    pub self_container_id: Option<String>,
    /// How far back to read a container seen for the first time.
    pub backfill: Duration,
    /// Lines per second per container. 0 turns the rate limit off.
    pub rate_per_sec: u32,
    /// Token bucket size per container (lines allowed in one burst).
    pub burst: u32,
    /// Longer lines are cut to this many bytes and get `truncated: true`.
    pub max_line_bytes: usize,
    /// Most entries per `LogSink::send`.
    pub batch_max: usize,
    /// How long a partly filled batch waits for more lines.
    pub batch_linger: Duration,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            docker_host: None,
            mode: CollectMode::All,
            state_file: PathBuf::from("collector-state.json"),
            self_container_id: None,
            backfill: Duration::from_secs(3600),
            rate_per_sec: 200,
            burst: 2000,
            max_line_bytes: 16_384,
            batch_max: 500,
            batch_linger: Duration::from_millis(250),
        }
    }
}

/// Why [`Collector::run`] stopped other than a requested shutdown.
#[derive(Debug, thiserror::Error)]
pub enum CollectorError {
    /// The configuration can never work (for example an unsupported
    /// `DOCKER_HOST` scheme). Retrying does not help.
    #[error("invalid collector configuration: {0}")]
    Config(String),
    /// The sink answered `SinkError::Closed`: ingest is shutting down.
    #[error("the log sink is closed")]
    SinkClosed,
}
