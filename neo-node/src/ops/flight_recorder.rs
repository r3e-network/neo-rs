//! Black-box flight recorder ring buffer for slow-block and consensus anomaly capture.
//!
//! Keeps a bounded in-memory ring of recent microsecond-resolution events
//! (block persistence duration, conflict counts, dBFT view changes, peer drops)
//! and atomically dumps the frozen window to a JSONL snapshot on disk when a
//! slow block or consensus anomaly crosses threshold.
// Keep default-feature builds quiet when consensus actor is compiled out.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use neo_primitives::durable_fs::write_file_durable;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Default maximum events retained in the rolling ring buffer.
pub(crate) const DEFAULT_FLIGHT_RECORDER_CAPACITY: usize = 4_096;

/// Default slow-block trigger threshold in milliseconds.
pub(crate) const DEFAULT_SLOW_BLOCK_THRESHOLD_MS: u64 = 300;

/// Minimum interval between automatic snapshot dumps (prevents view-change disk storms).
pub(crate) const DEFAULT_DUMP_COOLDOWN_MS: u64 = 5_000;

/// Maximum `flight-snapshot-*.jsonl` files retained in `output_dir`.
pub(crate) const DEFAULT_MAX_RETAINED_SNAPSHOTS: usize = 32;

/// One structured microsecond event stored in the black-box ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum FlightEvent {
    /// Completed block execution and commit.
    BlockPersist {
        timestamp_ms: u64,
        height: u32,
        tx_count: usize,
        duration_us: u64,
        conflicts: u64,
    },
    /// dBFT view change event.
    ConsensusViewChange {
        timestamp_ms: u64,
        height: u32,
        new_view: u8,
        reason: String,
    },
    /// Unexpected peer disconnection.
    PeerDrop {
        timestamp_ms: u64,
        peer: String,
        reason: String,
    },
    /// Supervised background task panic or unexpected exit.
    TaskCrash {
        timestamp_ms: u64,
        task: String,
        reason: String,
        restart_count: u32,
    },
    /// Pre-consensus anomaly firewall rule installed / eviction event.
    AnomalyFirewall {
        timestamp_ms: u64,
        target: String,
        reason: String,
        evicted: usize,
    },
}

impl FlightEvent {
    #[inline]
    fn timestamp_ms(&self) -> u64 {
        match self {
            Self::BlockPersist { timestamp_ms, .. }
            | Self::ConsensusViewChange { timestamp_ms, .. }
            | Self::PeerDrop { timestamp_ms, .. }
            | Self::TaskCrash { timestamp_ms, .. }
            | Self::AnomalyFirewall { timestamp_ms, .. } => *timestamp_ms,
        }
    }
}

/// Bounded in-memory ring buffer that freezes recent telemetry to disk on trigger.
#[derive(Debug)]
pub(crate) struct FlightRecorder {
    capacity: usize,
    window_ms: u64,
    slow_block_threshold_us: u64,
    cooldown_ms: u64,
    max_retained_files: usize,
    output_dir: PathBuf,
    state: Mutex<FlightRecorderState>,
}

#[derive(Debug)]
struct FlightRecorderState {
    events: VecDeque<FlightEvent>,
    last_dump_ms: Option<u64>,
    dump_seq: u64,
}

impl FlightRecorder {
    /// Creates a flight recorder retaining up to `capacity` events and dumping
    /// snapshots spanning the last `window_ms` milliseconds to `output_dir`.
    #[must_use]
    pub(crate) fn new(
        capacity: usize,
        window_ms: u64,
        slow_block_threshold_ms: u64,
        output_dir: PathBuf,
    ) -> Self {
        Self::with_limits(
            capacity,
            window_ms,
            slow_block_threshold_ms,
            output_dir,
            DEFAULT_DUMP_COOLDOWN_MS,
            DEFAULT_MAX_RETAINED_SNAPSHOTS,
        )
    }

    /// Creates a flight recorder with explicit dump cooldown and retention caps.
    #[must_use]
    pub(crate) fn with_limits(
        capacity: usize,
        window_ms: u64,
        slow_block_threshold_ms: u64,
        output_dir: PathBuf,
        cooldown_ms: u64,
        max_retained_files: usize,
    ) -> Self {
        Self {
            capacity: capacity.max(1),
            window_ms,
            slow_block_threshold_us: slow_block_threshold_ms.saturating_mul(1_000),
            cooldown_ms,
            max_retained_files: max_retained_files.max(1),
            output_dir,
            state: Mutex::new(FlightRecorderState {
                events: VecDeque::with_capacity(capacity.min(256)),
                last_dump_ms: None,
                dump_seq: 0,
            }),
        }
    }

    /// Records `event` and automatically writes a frozen black-box dump if it
    /// crosses the configured slow-block threshold or is a view change (subject
    /// to dump cooldown).
    pub(crate) fn record(&self, event: FlightEvent) -> Option<PathBuf> {
        let is_trigger = match &event {
            FlightEvent::BlockPersist { duration_us, .. } => {
                *duration_us >= self.slow_block_threshold_us
            }
            FlightEvent::ConsensusViewChange { .. } | FlightEvent::TaskCrash { .. } => true,
            FlightEvent::PeerDrop { .. } | FlightEvent::AnomalyFirewall { .. } => false,
        };
        let now_ms = event.timestamp_ms();
        let (dump_seq, snapshot): (Option<u64>, Vec<FlightEvent>) = {
            let mut state = self.state.lock();
            if state.events.len() >= self.capacity {
                let _ = state.events.pop_front();
            }
            state.events.push_back(event);
            let cooldown_elapsed = state
                .last_dump_ms
                .is_none_or(|prev| now_ms.saturating_sub(prev) >= self.cooldown_ms);
            if is_trigger && cooldown_elapsed {
                state.last_dump_ms = Some(now_ms);
                let seq = state.dump_seq;
                state.dump_seq = state.dump_seq.wrapping_add(1);
                let cutoff = now_ms.saturating_sub(self.window_ms);
                let snap = state
                    .events
                    .iter()
                    .filter(|e| e.timestamp_ms() >= cutoff)
                    .cloned()
                    .collect();
                (Some(seq), snap)
            } else {
                (None, Vec::new())
            }
        };
        let seq = dump_seq?;
        // Offload durable black-box snapshot writes off Tokio async worker threads
        // when running inside an async runtime so consensus/P2P actors never stall
        // on synchronous disk fsync.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let output_dir = self.output_dir.clone();
            let max_retained_files = self.max_retained_files;
            let path = output_dir.join(format!("flight-snapshot-{now_ms:013}-{seq:06}.jsonl"));
            let path_ret = path.clone();
            handle.spawn_blocking(move || {
                let _ =
                    write_snapshot_to_dir(&output_dir, max_retained_files, now_ms, seq, &snapshot);
            });
            return Some(path_ret);
        }
        self.write_snapshot(now_ms, seq, &snapshot).ok()
    }

    /// Immediately writes a durable black-box snapshot bypassing dump cooldown
    /// (used by the crash panic hook and fatal supervisor events).
    pub(crate) fn force_dump(&self, trigger_reason: &str) -> Option<PathBuf> {
        let now_ms = neo_primitives::time_provider::unix_millis();
        let (seq, snapshot) = {
            let mut state = self.state.lock();
            state.last_dump_ms = Some(now_ms);
            let seq = state.dump_seq;
            state.dump_seq = state.dump_seq.wrapping_add(1);
            let snap: Vec<FlightEvent> = state.events.iter().cloned().collect();
            (seq, snap)
        };
        let mut buf = Vec::with_capacity(snapshot.len().saturating_mul(128) + 64);
        let header = serde_json::json!({
            "kind": "crash_trigger",
            "timestamp_ms": now_ms,
            "reason": trigger_reason,
        });
        if let Ok(line) = serde_json::to_vec(&header) {
            buf.extend_from_slice(&line);
            buf.push(b'\n');
        }
        for ev in &snapshot {
            if let Ok(line) = serde_json::to_vec(ev) {
                buf.extend_from_slice(&line);
                buf.push(b'\n');
            }
        }
        let path = self
            .output_dir
            .join(format!("flight-crash-{now_ms:013}-{seq:06}.jsonl"));
        write_file_durable(&path, &buf).ok()?;
        self.prune_old_snapshots();
        Some(path)
    }

    /// Returns the number of events currently held in memory.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.state.lock().events.len()
    }

    fn write_snapshot(
        &self,
        trigger_ms: u64,
        seq: u64,
        events: &[FlightEvent],
    ) -> std::io::Result<PathBuf> {
        write_snapshot_to_dir(
            &self.output_dir,
            self.max_retained_files,
            trigger_ms,
            seq,
            events,
        )
    }

    fn prune_old_snapshots(&self) {
        prune_old_snapshots_in_dir(&self.output_dir, self.max_retained_files);
    }

    /// Reads back a previously dumped snapshot file (for diagnostics and tests).
    pub(crate) fn read_snapshot(path: &Path) -> std::io::Result<Vec<FlightEvent>> {
        let raw = std::fs::read_to_string(path)?;
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })
            .collect()
    }
}

fn write_snapshot_to_dir(
    output_dir: &Path,
    max_retained_files: usize,
    trigger_ms: u64,
    seq: u64,
    events: &[FlightEvent],
) -> std::io::Result<PathBuf> {
    let mut buf = Vec::with_capacity(events.len().saturating_mul(128));
    for ev in events {
        let line = serde_json::to_vec(ev)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        buf.extend_from_slice(&line);
        buf.push(b'\n');
    }
    let path: PathBuf = output_dir.join(format!("flight-snapshot-{trigger_ms:013}-{seq:06}.jsonl"));
    write_file_durable(&path, &buf)?;
    prune_old_snapshots_in_dir(output_dir, max_retained_files);
    Ok(path)
}

fn prune_old_snapshots_in_dir(output_dir: &Path, max_retained_files: usize) {
    let Ok(entries) = std::fs::read_dir(output_dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let sort_key = name
                .strip_prefix("flight-snapshot-")
                .or_else(|| name.strip_prefix("flight-crash-"))?;
            if name.ends_with(".jsonl") {
                Some((sort_key.to_owned(), entry.path()))
            } else {
                None
            }
        })
        .collect();
    if files.len() <= max_retained_files {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = files.len() - max_retained_files;
    for (_, path) in files.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_recorder_freezes_recent_window_on_slow_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rec = FlightRecorder::new(16, 30_000, 300, dir.path().to_path_buf());
        // Old event outside 30s window.
        assert!(
            rec.record(FlightEvent::BlockPersist {
                timestamp_ms: 1_000,
                height: 1,
                tx_count: 1,
                duration_us: 100,
                conflicts: 0,
            })
            .is_none()
        );
        // Fast event inside 30s window.
        assert!(
            rec.record(FlightEvent::BlockPersist {
                timestamp_ms: 50_000,
                height: 2,
                tx_count: 4,
                duration_us: 500,
                conflicts: 1,
            })
            .is_none()
        );
        // Slow event triggers black-box freeze (>= 300 ms).
        let dump_path = rec
            .record(FlightEvent::BlockPersist {
                timestamp_ms: 55_000,
                height: 3,
                tx_count: 50,
                duration_us: 350_000,
                conflicts: 2,
            })
            .expect("slow block must dump snapshot");
        let loaded = FlightRecorder::read_snapshot(&dump_path).expect("read snapshot");
        assert_eq!(
            loaded.len(),
            2,
            "old event outside 30s window must be excluded"
        );
        assert_eq!(rec.len(), 3);
    }

    #[test]
    fn flight_recorder_enforces_cooldown_unique_names_and_retention() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rec = FlightRecorder::with_limits(16, 30_000, 300, dir.path().to_path_buf(), 1_000, 2);

        let p1 = rec
            .record(FlightEvent::ConsensusViewChange {
                timestamp_ms: 10_000,
                height: 1,
                new_view: 1,
                reason: "first".to_string(),
            })
            .expect("first dump");
        // Suppressed within 1s cooldown while still retained in memory ring.
        assert!(
            rec.record(FlightEvent::ConsensusViewChange {
                timestamp_ms: 10_500,
                height: 1,
                new_view: 2,
                reason: "storm".to_string(),
            })
            .is_none()
        );
        let p2 = rec
            .record(FlightEvent::ConsensusViewChange {
                timestamp_ms: 11_000,
                height: 1,
                new_view: 3,
                reason: "after-cooldown".to_string(),
            })
            .expect("second dump");
        let p3 = rec
            .record(FlightEvent::ConsensusViewChange {
                timestamp_ms: 12_000,
                height: 1,
                new_view: 4,
                reason: "triggers-prune".to_string(),
            })
            .expect("third dump");

        assert_ne!(p1, p2);
        assert_ne!(p2, p3);
        assert!(!p1.exists(), "oldest snapshot must be pruned to retain 2");
        assert!(p2.exists());
        assert!(p3.exists());
        assert_eq!(rec.len(), 4);
    }

    #[test]
    fn test_prune_keeps_newer_crash_dump() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old_snap = dir
            .path()
            .join("flight-snapshot-0000000001000-000001.jsonl");
        let mid_snap = dir
            .path()
            .join("flight-snapshot-0000000002000-000001.jsonl");
        let new_crash = dir.path().join("flight-crash-0000000003000-000001.jsonl");
        for path in [&old_snap, &mid_snap, &new_crash] {
            std::fs::write(path, b"{}\n").expect("write");
        }
        prune_old_snapshots_in_dir(dir.path(), 2);
        assert!(!old_snap.exists());
        assert!(mid_snap.exists());
        assert!(new_crash.exists());
    }
}
