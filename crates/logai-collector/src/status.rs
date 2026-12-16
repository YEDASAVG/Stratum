//! Collector status for `/api/status`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectorState {
    /// `run` has not connected to Docker yet.
    Starting,
    /// Connected, following containers.
    Running,
    /// Docker cannot be reached; retrying with backoff (up to 60 s).
    Unavailable,
    /// `run` has returned.
    Stopped,
}

impl CollectorState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CollectorState::Starting => "starting",
            CollectorState::Running => "running",
            CollectorState::Unavailable => "unavailable",
            CollectorState::Stopped => "stopped",
        }
    }
}

/// A point-in-time copy of the collector's counters.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CollectorStatus {
    pub state: CollectorState,
    /// Containers being followed right now.
    pub containers: usize,
    /// Entries the sink accepted (including "dropped lines" notices).
    pub lines_sent: u64,
    /// Lines thrown away by the per-container rate limit.
    pub lines_dropped_rate_limit: u64,
    /// The most recent problem, cleared when Docker is reachable again.
    pub last_error: Option<String>,
}

/// Cheap to clone; every clone sees the same live counters.
#[derive(Debug, Clone)]
pub struct StatusHandle {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<(CollectorState, Option<String>)>,
    containers: AtomicUsize,
    lines_sent: AtomicU64,
    lines_dropped: AtomicU64,
}

impl StatusHandle {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new((CollectorState::Starting, None)),
                containers: AtomicUsize::new(0),
                lines_sent: AtomicU64::new(0),
                lines_dropped: AtomicU64::new(0),
            }),
        }
    }

    pub fn snapshot(&self) -> CollectorStatus {
        let (state, last_error) = self.lock().clone();
        CollectorStatus {
            state,
            containers: self.inner.containers.load(Ordering::Relaxed),
            lines_sent: self.inner.lines_sent.load(Ordering::Relaxed),
            lines_dropped_rate_limit: self.inner.lines_dropped.load(Ordering::Relaxed),
            last_error,
        }
    }

    pub fn state(&self) -> CollectorState {
        self.lock().0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (CollectorState, Option<String>)> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn set_running(&self) {
        *self.lock() = (CollectorState::Running, None);
    }

    pub(crate) fn set_unavailable(&self, error: String) {
        *self.lock() = (CollectorState::Unavailable, Some(error));
    }

    pub(crate) fn set_stopped(&self) {
        self.lock().0 = CollectorState::Stopped;
    }

    pub(crate) fn set_error(&self, error: String) {
        self.lock().1 = Some(error);
    }

    /// Clears `last_error` if it starts with `prefix`.
    pub(crate) fn clear_error_starting_with(&self, prefix: &str) {
        let mut guard = self.lock();
        if guard.1.as_deref().is_some_and(|e| e.starts_with(prefix)) {
            guard.1 = None;
        }
    }

    pub(crate) fn set_containers(&self, n: usize) {
        self.inner.containers.store(n, Ordering::Relaxed);
    }

    pub(crate) fn add_sent(&self, n: u64) {
        self.inner.lines_sent.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn add_dropped(&self, n: u64) {
        self.inner.lines_dropped.fetch_add(n, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_serializes_like_api_status() {
        let s = StatusHandle::new();
        s.set_running();
        s.set_containers(7);
        s.add_sent(1180);
        let json = serde_json::to_value(s.snapshot()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state":"running","containers":7,"lines_sent":1180,
                               "lines_dropped_rate_limit":0,"last_error":null})
        );
    }
}
