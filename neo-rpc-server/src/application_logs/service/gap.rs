//! A receipt lost on a committed block stays missing across later successes.
//! Skipped heights alone are not evidence of a failed callback. NCSP, retained
//! windows and newly installed plugins can all begin at an arbitrary height.

use super::*;

impl ApplicationLogsService {
    pub(super) fn gap_height_in(snapshot: &dyn StoreSnapshot) -> Option<u32> {
        let raw = snapshot.try_get_bytes(&[Self::PREFIX_COMMITTED_GAP])?;
        // Treat an unreadable marker as unknown coverage from the beginning.
        Some(raw.as_slice().try_into().map_or(0, u32::from_be_bytes))
    }

    pub(super) fn gap_height(&self) -> Option<u32> {
        self.committed_gap
            .load(Ordering::Acquire)
            .checked_sub(1)
            .and_then(|height| u32::try_from(height).ok())
    }

    pub(super) fn note_gap(&self, height: u32) {
        let _ = self.committed_gap.compare_exchange(
            0,
            u64::from(height) + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(super) fn write_gap(snapshot: &mut dyn StoreSnapshot, height: u32) -> Result<(), String> {
        snapshot
            .put(
                vec![Self::PREFIX_COMMITTED_GAP],
                height.to_be_bytes().to_vec(),
            )
            .map_err(|err| format!("cannot record application logs gap at {height}: {err}"))
    }

    /// Shutdown can precede the next successful block commit. Record the same
    /// marker here before the caller forces the store to durable storage.
    pub(super) fn persist_gap(&self, height: u32) -> Result<(), String> {
        let mut snapshot = self.store.try_snapshot().map_err(|err| err.to_string())?;
        if Self::gap_height_in(snapshot.as_ref()).is_some() {
            return Ok(());
        }
        with_exclusive_snapshot(&mut snapshot, "application logs gap", |snapshot| {
            Self::write_gap(snapshot, height)?;
            snapshot.try_commit().map_err(|err| err.to_string())
        })
    }
}
