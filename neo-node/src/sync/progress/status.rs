//! A small replace-only file lets the local operator read progress before
//! any P2P, RPC or Agent listener exists. It never selects a sync source.
use super::*;
use anyhow::{Context, Result, ensure};
use std::io::Read;

const FILE: &str = ".neo-rs-sync.json";
const MAX_STATUS: u64 = 8192;
const STALE_AFTER: u64 = 30;

impl Monitor {
    pub(super) fn write_latest(&self) {
        let Some(dir) = self.folder.get() else { return };
        let _exclusive = self.file.lock();
        let event = {
            let live = self.live.lock();
            if !live.active {
                return;
            }
            live.sample(Instant::now())
        };
        if let Err(error) = store(dir, &event)
            && !self
                .file_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(target: "neo::sync", %error, "could not update local sync progress");
        }
    }
}

fn store(dir: &Path, event: &ProgressEvent) -> Result<()> {
    // Ephemeral observation only. Do not fsync the ledger for a progress bar.
    let mut temp = tempfile::Builder::new()
        .prefix(".neo-rs-sync-")
        .tempfile_in(dir)?;
    serde_json::to_writer(temp.as_file_mut(), event)?;
    temp.persist(dir.join(FILE))
        .context("publish sync progress")?;
    Ok(())
}

fn load(dir: &Path) -> Result<ProgressEvent> {
    let path = dir.join(FILE);
    let meta = path
        .symlink_metadata()
        .context("no local sync progress here. Use the running node's --storage directory")?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_STATUS,
        "invalid sync progress file"
    );
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_STATUS + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_STATUS,
        "oversize sync progress file"
    );
    let progress: ProgressEvent = serde_json::from_slice(&data).context("decode sync progress")?;
    ensure!(
        progress.schema == SCHEMA,
        "unsupported sync progress schema"
    );
    Ok(progress)
}

#[derive(Serialize)]
struct Report {
    #[serde(flatten)]
    event: ProgressEvent,
    stale: bool,
    sample_age_seconds: Option<u64>,
}

impl Report {
    fn new(mut event: ProgressEvent, now: u64) -> Self {
        let age = now.checked_sub(event.updated_at_unix);
        let stale = age.is_none_or(|s| s > STALE_AFTER);
        if stale {
            event.rate_per_second = None;
            event.eta_seconds = None;
        }
        Self {
            event,
            stale,
            sample_age_seconds: age,
        }
    }

    fn changed(&self, previous: &Self) -> bool {
        // A phase transition or height can arrive in the same clock second.
        // Ignore changes to age unless they change the freshness diagnosis.
        self.stale != previous.stale
            || self.sample_age_seconds.is_none() != previous.sample_age_seconds.is_none()
            || self.event != previous.event
    }

    fn line(&self, json: bool) -> Result<String> {
        if json {
            Ok(serde_json::to_string(self)?)
        } else {
            let event = &self.event;
            Ok(match (self.stale, self.sample_age_seconds) {
                (false, _) => format!("Last sample  {event}"),
                (true, None) => {
                    format!("Last sample (stale)  timestamp ahead of local clock  {event}")
                }
                (true, Some(_)) => format!("Last sample (stale)  over {STALE_AFTER}s old  {event}"),
            })
        }
    }
}

/// Read only the local sample. A watcher never opens a database, RPC or wallet
/// and does not stop on task completion because P2P can follow an import.
pub(crate) fn read_status(dir: &Path, json: bool, follow: bool) -> Result<()> {
    use std::io::{ErrorKind, Write};
    let mut previous: Option<Report> = None;
    let mut waiting = false;
    let mut out = std::io::stdout().lock();
    loop {
        let event = match load(dir) {
            Ok(event) => event,
            Err(error)
                if follow
                    && previous.is_none()
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
                    && dir.is_dir() =>
            {
                if !waiting {
                    eprintln!("Waiting for the first sync sample in {}", dir.display());
                    waiting = true;
                }
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(error) => return Err(error),
        };
        let report = Report::new(event, neo_primitives::time_provider::unix_secs());
        if previous.as_ref().is_none_or(|last| report.changed(last)) {
            let line = report.line(json)?;
            if let Err(error) = writeln!(out, "{line}").and_then(|_| out.flush()) {
                if error.kind() == ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(error.into());
            }
            previous = Some(report);
        }
        if !follow {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_reports_new_samples_in_the_same_second_and_staleness_once() {
        let mut live = Live::new(123, Instant::now());
        live.set(
            Instant::now(),
            Phase::Downloading,
            Some(Unit::Bytes),
            50,
            Some(100),
        );
        let mut sample = live.sample(Instant::now());
        sample.updated_at_unix = 100;
        sample.rate_per_second = Some(2.0);
        sample.eta_seconds = Some(25);
        let first = Report::new(sample.clone(), 100);
        let limit = Report::new(sample.clone(), 130);
        assert!(!limit.changed(&first));
        assert!(!limit.stale);
        let value: serde_json::Value = serde_json::from_str(&limit.line(true).unwrap()).unwrap();
        assert_eq!(value["schema"], SCHEMA);
        assert_eq!(value["sample_age_seconds"], 30);
        assert_eq!(value["eta_seconds"], 25);
        let stale = Report::new(sample.clone(), 131);
        assert!(stale.changed(&limit));
        assert!(!Report::new(sample.clone(), 150).changed(&stale));
        assert!(
            stale
                .line(false)
                .unwrap()
                .starts_with("Last sample (stale)")
        );
        assert!(!stale.line(false).unwrap().contains("ETA"));
        let future = Report::new(sample.clone(), 99);
        assert!(future.stale && future.sample_age_seconds.is_none());
        assert_eq!(future.event.rate_per_second, None);
        assert!(future.line(false).unwrap().contains("ahead of local clock"));
        assert!(!Report::new(sample.clone(), 98).changed(&future));
        // A large forward step can jump straight from a future time to an
        // old sample. The viewer must report the new reason even if both are stale.
        assert!(stale.changed(&future));
        assert!(stale.line(false).unwrap().contains("over 30s old"));
        assert_eq!(future.event.eta_seconds, None);
        sample.phase = Phase::VerifyingDownload;
        assert!(Report::new(sample, 100).changed(&first));
    }

    #[test]
    fn peer_session_reports_final_height_and_ignores_late_samples() {
        let dir = tempfile::tempdir().unwrap();
        for (clean, phase, state, height) in [
            (false, Phase::CatchingUp, State::Failed, 42),
            (true, Phase::Stopped, State::Stopped, 45),
        ] {
            // Reusing a directory on restart replaces the old terminal sample.
            let progress = SyncProgress::node(123);
            progress.attach_directory(Some(dir.path()));
            progress.peers(42, 51, 55, Some(1));
            let session = progress.attempt();
            assert_eq!(load(dir.path()).unwrap().state, State::Running);
            if clean {
                session.stopped(45);
            } else {
                drop(session);
            }
            let last = load(dir.path()).unwrap();
            assert_eq!((last.phase, last.state, last.done), (phase, state, height));
            assert!(last.rate_per_second.is_none() && last.eta_seconds.is_none());
            if clean {
                assert_eq!(last.to_string(), "[P2P] Node stopped at #45");
                assert_eq!(last.target_height, None);
                assert_eq!(last.total, None);
                assert_eq!(last.percent, None);
            }
            // A metrics task already scheduled during shutdown cannot undo it.
            progress.peers(44, 44, 44, Some(1));
            assert_eq!(load(dir.path()).unwrap(), last);
            assert_eq!(progress.snapshot().unwrap().state, state);
        }
    }

    #[test]
    fn status_reads_the_last_phase_without_writing_or_opening_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        assert!(load(path).is_err());
        assert_eq!(path.read_dir().unwrap().count(), 0);
        let progress = SyncProgress::node(123);
        let failure = progress.attempt();
        progress.attach_directory(Some(path));
        progress.begin(SyncKind::NcspV4, Phase::VerifyingSignature);
        let first = load(path).unwrap();
        assert_eq!(first.phase, Phase::VerifyingSignature);
        assert_eq!(first.network, 123);
        progress.update(Phase::RestoringLedger, Unit::Rows, 6, Some(10));
        drop(failure);
        let last = load(path).unwrap();
        assert_eq!(last.phase, Phase::RestoringLedger);
        assert_eq!(last.state, State::Failed);
        assert_eq!(last.done, 6);
        assert_eq!(last.percent, Some(60.0));
        assert_eq!(path.read_dir().unwrap().count(), 1);
        std::fs::write(path.join(FILE), vec![0; MAX_STATUS as usize + 1]).unwrap();
        assert!(load(path).is_err());
    }
}
