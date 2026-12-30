//! Version 4 is an explicitly trusted, indexed operator checkpoint. It uses
//! the same detached file signature, sorted delta records and bounded Zstd
//! frames as v3. No filesystem names or database engine files are carried.

use super::*;
use crate::sync::ncsp::format::{NCSP_MAGIC, STATE_FRAME_RECORDS};
use crate::sync::ncsp::state_snapshot::record_codec::{decode_kv_records, write_kv_frames};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, Write};

pub(crate) const VERSION: u8 = 4;
const MAX_MANIFEST: usize = 16 * 1024;
const ROWS_OFFSET: u64 = 12;
pub(super) const STORE_COUNT: usize = 4;
pub(super) type Rows = Vec<(Vec<u8>, Vec<u8>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Section {
    Chain = 8,
    Logs = 9,
    Tokens = 10,
    Reads = 11,
}

impl Section {
    pub(super) const ALL: [Self; STORE_COUNT] =
        [Self::Chain, Self::Logs, Self::Tokens, Self::Reads];

    pub(super) fn index(self) -> usize {
        self as usize - Self::Chain as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub genesis: String,
    pub history: SnapshotHistory,
}

impl Manifest {
    pub(super) fn validate(&self) -> Result<()> {
        let h = &self.history;
        ensure!(
            h.version == VERSION && h.source.is_none() && (1..=h.height).contains(&h.ledger_from),
            "invalid indexed NCSP height or version"
        );
        for value in [&self.genesis, &h.block_hash, &h.state_root] {
            ensure!(
                value.parse::<UInt256>()?.to_string() == *value,
                "invalid NCSP anchor hash"
            );
        }
        if let Some(cutoff) = h.compact_through {
            ensure!(
                !h.full_state,
                "compact history cannot claim a complete archive"
            );
            ensure!(
                (h.ledger_from..=h.height).contains(&cutoff),
                "invalid compact history cutoff"
            );
        } else {
            ensure!(h.ledger_from == 1, "indexed NCSP is missing ledger history");
        }
        if let Some(logs) = &h.application_logs {
            ensure!(
                logs.retention_blocks != Some(0)
                    && logs.block_logs.is_none()
                    && logs.transaction_logs.is_none()
                    && logs.verified_from.is_none(),
                "invalid NCSP logs declaration"
            );
        }
        if let Some(tokens) = &h.tokens_tracker {
            ensure!(
                (tokens.nep17 || tokens.nep11)
                    && tokens.retention_blocks != Some(0)
                    && tokens.max_transfers_per_account != Some(0),
                "invalid NCSP token declaration"
            );
            if let Some(seed) = &tokens.seed {
                ensure!(
                    Some(seed.height) == h.compact_through,
                    "token seed does not match NCSP cutoff"
                );
            }
        }
        if let Some(reads) = &h.state_reads {
            ensure!(
                reads.coverage.is_none(),
                "indexed NCSP must derive StateReads coverage locally"
            );
            ensure!(
                reads.persistent && reads.retention_blocks != Some(0),
                "indexed NCSP requires persistent StateReads"
            );
        }
        Ok(())
    }

    pub(super) fn includes(&self, section: Section) -> bool {
        match section {
            Section::Chain => true,
            Section::Logs => self.history.application_logs.is_some(),
            Section::Tokens => self.history.tokens_tracker.is_some(),
            Section::Reads => self.history.state_reads.is_some(),
        }
    }

    pub(super) fn write_header(&self, writer: &mut impl Write) -> Result<()> {
        self.validate()?;
        let encoded = serde_json::to_vec(self)?;
        ensure!(
            encoded.len() <= MAX_MANIFEST,
            "oversized indexed NCSP manifest"
        );
        writer.write_all(&NCSP_MAGIC)?;
        writer.write_all(&[VERSION, 0, 0, 0])?;
        writer.write_all(&(encoded.len() as u32).to_le_bytes())?;
        writer.write_all(&[0; STORE_COUNT * 8])?;
        writer.write_all(&encoded)?;
        Ok(())
    }

    pub(super) fn read_header(reader: &mut impl Read) -> Result<(Self, [u64; STORE_COUNT])> {
        let mut header = [0; ROWS_OFFSET as usize];
        reader.read_exact(&mut header)?;
        ensure!(
            header[..4] == NCSP_MAGIC && header[4..8] == [VERSION, 0, 0, 0],
            "expected a signed indexed NCSP v4 package"
        );
        let size = u32::from_le_bytes(header[8..].try_into()?) as usize;
        ensure!(
            (1..=MAX_MANIFEST).contains(&size),
            "invalid indexed NCSP manifest length"
        );
        let mut rows = [0; STORE_COUNT];
        for n in &mut rows {
            let mut raw = [0; 8];
            reader.read_exact(&mut raw)?;
            *n = u64::from_le_bytes(raw);
        }
        let mut payload = vec![0; size];
        reader.read_exact(&mut payload)?;
        let manifest: Self = serde_json::from_slice(&payload)?;
        manifest.validate()?;
        for section in Section::ALL {
            ensure!(
                manifest.includes(section) == (rows[section.index()] > 0),
                "indexed NCSP {section:?} count conflicts with manifest"
            );
        }
        Ok((manifest, rows))
    }
}

/// The counts are filled only after the last successful write to the staging
/// file. They are signed with the rest of the package.
pub(super) fn write_counts(
    writer: &mut (impl Write + Seek),
    counts: [u64; STORE_COUNT],
) -> Result<()> {
    writer.seek(std::io::SeekFrom::Start(ROWS_OFFSET))?;
    for count in counts {
        writer.write_all(&count.to_le_bytes())?;
    }
    Ok(())
}

pub(super) fn write_rows(
    writer: &mut std::io::BufWriter<File>,
    section: Section,
    rows: &Rows,
    level: i32,
) -> Result<()> {
    write_kv_frames(writer, section as u8, 0, rows, level)?;
    Ok(())
}

pub(super) struct FrameState {
    section: Section,
    previous: Vec<u8>,
    remaining: [u64; STORE_COUNT],
}

impl FrameState {
    pub(super) fn new(counts: [u64; STORE_COUNT]) -> Self {
        Self {
            section: Section::Chain,
            previous: Vec::new(),
            remaining: counts,
        }
    }

    pub(super) fn decode(&mut self, tag: u8, kind: u8, raw: &[u8]) -> Result<(Section, Rows)> {
        let section = Section::ALL
            .into_iter()
            .find(|s| *s as u8 == tag)
            .context("unknown indexed NCSP section")?;
        ensure!(
            kind == 0 && !raw.is_empty() && section.index() >= self.section.index(),
            "invalid indexed NCSP frame"
        );
        if self.section != section {
            ensure!(
                self.remaining[..section.index()].iter().all(|&n| n == 0),
                "truncated indexed NCSP section"
            );
            self.previous.clear();
            self.section = section;
        }
        let remaining = &mut self.remaining[section.index()];
        let limit = (*remaining).min(STATE_FRAME_RECORDS as u64);
        let mut rows = Vec::with_capacity((raw.len() / 64).clamp(64, (limit as usize).max(64)));
        decode_kv_records(raw, &mut rows, limit)?;
        ensure!(
            rows[0].0 > self.previous,
            "out-of-order keys across indexed NCSP frames"
        );
        self.previous.clone_from(&rows[rows.len() - 1].0);
        *remaining -= rows.len() as u64;
        Ok((section, rows))
    }

    pub(super) fn finish(self) -> Result<()> {
        ensure!(
            self.remaining == [0; STORE_COUNT],
            "incomplete indexed NCSP sections"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundaries_are_strict_across_sections_and_frames() {
        // u8 lengths fit in one canonical Neo varuint. Key b"a", empty value.
        let a = [1, 0, b'a', 0];
        let b = [1, 0, b'b', 0];
        let mut ok = FrameState::new([2, 0, 1, 0]);
        ok.decode(8, 0, &a).unwrap();
        ok.decode(8, 0, &b).unwrap();
        ok.decode(10, 0, &a).unwrap();
        ok.finish().unwrap();

        for (tag, kind, data) in [
            (7, 0, &a[..]),
            (12, 0, &a),
            (8, 1, &a),
            (8, 0, &[]),
            (9, 0, &a),
            (8, 0, &[1, 1, 0]),
            (8, 0, &b),
        ] {
            let mut state = FrameState::new([2, 1, 0, 0]);
            state.decode(8, 0, &b).unwrap();
            assert!(state.decode(tag, kind, data).is_err());
        }
        let mut state = FrameState::new([1, 1, 0, 0]);
        state.decode(8, 0, &a).unwrap();
        assert!(state.decode(8, 0, &b).is_err());
        assert!(state.finish().is_err());
    }
}
