//! Per-container checkpoints in `collector-state.json`.
//!
//! File format (version 1):
//!
//! ```json
//! {"version":1,"containers":{"<id>":{"last_ts_ns":1765879200123456789}}}
//! ```
//!
//! `last_ts_ns` is the Docker timestamp (Unix nanoseconds) of the last line of
//! that container the sink accepted. Writes are atomic: the JSON goes to
//! `<file>.tmp`, which is fsynced, renamed over the file, and then the folder
//! is fsynced so the rename itself survives a power cut.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tracing::warn;

pub const CHECKPOINT_FORMAT_VERSION: u32 = 1;

/// How many recently destroyed container ids are remembered (to ignore late
/// acks for them). Older ones are forgotten; ids are never reused.
pub(crate) const MAX_REMEMBERED_DESTROYED: usize = 1024;

#[derive(Debug, Serialize, Deserialize)]
struct StateFile {
    version: u32,
    #[serde(default)]
    containers: BTreeMap<String, ContainerCheckpoint>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ContainerCheckpoint {
    last_ts_ns: i64,
}

/// Reads a state file into `container id -> last_ts_ns`. A missing file is an
/// empty map; bad JSON or another version is `InvalidData`.
pub fn read_checkpoints(path: &Path) -> io::Result<BTreeMap<String, i64>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    let file: StateFile = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if file.version != CHECKPOINT_FORMAT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported collector state version {}", file.version),
        ));
    }
    Ok(file
        .containers
        .into_iter()
        .map(|(id, c)| (id, c.last_ts_ns))
        .collect())
}

/// Writes a state file atomically (temp file, fsync, rename, fsync of the
/// folder). Creates the folder if needed.
pub fn write_checkpoints(path: &Path, containers: &BTreeMap<String, i64>) -> io::Result<()> {
    let file = StateFile {
        version: CHECKPOINT_FORMAT_VERSION,
        containers: containers
            .iter()
            .map(|(id, ts)| (id.clone(), ContainerCheckpoint { last_ts_ns: *ts }))
            .collect(),
    };
    let json = serde_json::to_vec(&file).map_err(io::Error::other)?;

    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&dir)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    File::open(&dir)?.sync_all()?;
    Ok(())
}

/// The collector's live view of the checkpoints.
#[derive(Debug)]
pub(crate) struct Checkpoints {
    path: PathBuf,
    inner: Mutex<Inner>,
    save_lock: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct Inner {
    /// Last timestamp the sink accepted, per container. This is what is saved.
    accepted: BTreeMap<String, i64>,
    /// Last timestamp handed to the batcher (accepted or not yet), so a
    /// follower restarted inside this process does not read lines twice.
    emitted: HashMap<String, i64>,
    /// Recently destroyed containers: late acks for them must not bring them
    /// back. Bounded: oldest first out (`destroyed_order`), pruned by `retain`.
    destroyed: HashSet<String>,
    destroyed_order: VecDeque<String>,
    dirty: bool,
}

impl Checkpoints {
    /// Loads the file; an unreadable file is logged and treated as empty
    /// (containers then start from their backfill window).
    pub fn load(path: PathBuf) -> Self {
        let accepted = match read_checkpoints(&path) {
            Ok(map) => map,
            Err(e) => {
                warn!(path = %path.display(), error = %e, "collector state file unreadable, starting without checkpoints");
                BTreeMap::new()
            }
        };
        Self {
            path,
            inner: Mutex::new(Inner {
                accepted,
                ..Inner::default()
            }),
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Where a follower resumes: the newest of accepted and handed-off.
    pub fn resume_point(&self, id: &str) -> Option<i64> {
        let inner = self.lock();
        match (inner.accepted.get(id), inner.emitted.get(id)) {
            (Some(a), Some(e)) => Some(*a.max(e)),
            (a, e) => a.or(e).copied(),
        }
    }

    pub fn note_emitted(&self, id: &str, ts_ns: i64) {
        let mut inner = self.lock();
        if inner.destroyed.contains(id) {
            return;
        }
        let slot = inner.emitted.entry(id.to_string()).or_insert(ts_ns);
        *slot = (*slot).max(ts_ns);
    }

    /// The sink accepted lines of `id` up to `ts_ns`.
    pub fn advance(&self, id: &str, ts_ns: i64) {
        let mut inner = self.lock();
        if inner.destroyed.contains(id) {
            return;
        }
        let current = inner.accepted.get(id).copied();
        if current.is_none_or(|c| ts_ns > c) {
            inner.accepted.insert(id.to_string(), ts_ns);
            inner.dirty = true;
        }
    }

    /// The container was destroyed: drop its checkpoint for good.
    pub fn forget(&self, id: &str) {
        let mut inner = self.lock();
        inner.emitted.remove(id);
        if inner.destroyed.insert(id.to_string()) {
            inner.destroyed_order.push_back(id.to_string());
            while inner.destroyed_order.len() > MAX_REMEMBERED_DESTROYED {
                if let Some(old) = inner.destroyed_order.pop_front() {
                    inner.destroyed.remove(&old);
                }
            }
        }
        if inner.accepted.remove(id).is_some() {
            inner.dirty = true;
        }
    }

    /// Drops checkpoints of containers that no longer exist.
    pub fn retain(&self, existing: &HashSet<String>) {
        let mut inner = self.lock();
        let before = inner.accepted.len();
        inner.accepted.retain(|id, _| existing.contains(id));
        inner.emitted.retain(|id, _| existing.contains(id));
        // Destroyed ids are not in a fresh list. If a very late ack still
        // brings one back, the next `retain` (next connect or start) drops it.
        inner.destroyed.clear();
        inner.destroyed_order.clear();
        if inner.accepted.len() != before {
            inner.dirty = true;
        }
    }

    /// Writes the file if anything changed since the last write.
    pub async fn save_if_dirty(&self) -> io::Result<bool> {
        let _guard = self.save_lock.lock().await;
        let snapshot = {
            let mut inner = self.lock();
            if !inner.dirty {
                return Ok(false);
            }
            inner.dirty = false;
            inner.accepted.clone()
        };
        let path = self.path.clone();
        let result = tokio::task::spawn_blocking(move || write_checkpoints(&path, &snapshot))
            .await
            .unwrap_or_else(|e| Err(io::Error::other(e)));
        if result.is_err() {
            self.lock().dirty = true;
        }
        result.map(|()| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_format_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/collector-state.json");
        let mut map = BTreeMap::new();
        map.insert("abc".to_string(), 1_765_879_200_123_456_789_i64);
        write_checkpoints(&path, &map).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            r#"{"version":1,"containers":{"abc":{"last_ts_ns":1765879200123456789}}}"#
        );
        assert_eq!(read_checkpoints(&path).unwrap(), map);
        // The temp file is gone after the rename.
        assert!(!dir.path().join("sub/collector-state.json.tmp").exists());
    }

    #[test]
    fn missing_file_is_empty_and_bad_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        assert!(read_checkpoints(&path).unwrap().is_empty());
        fs::write(&path, "{not json").unwrap();
        assert_eq!(
            read_checkpoints(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(&path, r#"{"version":2,"containers":{}}"#).unwrap();
        assert_eq!(
            read_checkpoints(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // An unreadable file loads as empty instead of failing startup.
        let cps = Checkpoints::load(path);
        assert_eq!(cps.resume_point("x"), None);
    }

    #[tokio::test]
    async fn advance_forget_retain_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let cps = Checkpoints::load(path.clone());
        assert!(!cps.save_if_dirty().await.unwrap());

        cps.note_emitted("a", 50);
        assert_eq!(cps.resume_point("a"), Some(50));
        cps.advance("a", 10);
        cps.advance("a", 5); // never goes back
        cps.advance("b", 7);
        assert_eq!(cps.resume_point("a"), Some(50));
        assert!(cps.save_if_dirty().await.unwrap());
        assert_eq!(
            read_checkpoints(&path).unwrap(),
            BTreeMap::from([("a".to_string(), 10), ("b".to_string(), 7)])
        );

        cps.forget("b");
        cps.advance("b", 99); // late ack after destroy is ignored
        cps.retain(&HashSet::from(["b".to_string()]));
        assert!(cps.save_if_dirty().await.unwrap());
        assert!(read_checkpoints(&path).unwrap().is_empty());
        assert_eq!(cps.resume_point("a"), None);
    }

    #[test]
    fn destroyed_ids_are_bounded_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let cps = Checkpoints::load(dir.path().join("state.json"));
        for i in 0..(MAX_REMEMBERED_DESTROYED + 500) {
            cps.forget(&format!("gone-{i}"));
        }
        {
            let inner = cps.lock();
            assert_eq!(inner.destroyed.len(), MAX_REMEMBERED_DESTROYED);
            assert_eq!(inner.destroyed_order.len(), MAX_REMEMBERED_DESTROYED);
            // The newest ids are the ones kept.
            assert!(
                inner
                    .destroyed
                    .contains(&format!("gone-{}", MAX_REMEMBERED_DESTROYED + 499))
            );
            assert!(!inner.destroyed.contains("gone-0"));
        }
        // A late ack for a recently destroyed container is still ignored.
        cps.advance(&format!("gone-{}", MAX_REMEMBERED_DESTROYED + 499), 5);
        assert_eq!(
            cps.resume_point(&format!("gone-{}", MAX_REMEMBERED_DESTROYED + 499)),
            None
        );
        cps.retain(&HashSet::new());
        let inner = cps.lock();
        assert!(inner.destroyed.is_empty());
        assert!(inner.destroyed_order.is_empty());
    }
}
