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

/// Read the last sample without opening a database, RPC or wallet.
pub(crate) fn read_status(dir: &Path, json: bool) -> Result<()> {
    let mut event = load(dir)?;
    let age = neo_primitives::time_provider::unix_secs().checked_sub(event.updated_at_unix);
    let stale = age.is_none_or(|s| s > STALE_AFTER);
    if stale {
        event.rate_per_second = None;
        event.eta_seconds = None;
    }
    if json {
        let mut report = serde_json::to_value(&event)?;
        report["stale"] = serde_json::json!(stale);
        report["sample_age_seconds"] = serde_json::json!(age);
        println!("{report}");
    } else {
        let last = if stale {
            "Last sample (stale)"
        } else {
            "Last sample"
        };
        println!("{last}  {event}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
