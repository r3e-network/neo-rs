//! `NCSP v3` Section 1 manifest codec (verifiable stateful fast sync).

use super::ImportLayout;
use super::codec::read_uint256;
use super::header::EpochRootAnchor;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::Header;
use neo_protocol::witness::Witness;

/// Cutoff state snapshot view projected from [`NcspV3Manifest`] for Phase 1
/// preflight validation, anchor window assembly, and MPT state bootstrap.
#[derive(Debug, Clone)]
pub(crate) struct CutoffManifest {
    pub(crate) genesis_hash: UInt256,
    pub(crate) cutoff_height: u32,
    pub(crate) cutoff_header: Header,
    pub(crate) state_root: EpochRootAnchor,
    pub(crate) anchor_window_start: u32,
    pub(crate) window_prev_hash: UInt256,
}

/// `NCSP v3` Section 1 manifest.
///
/// Combines a cryptographically verified cutoff state snapshot at
/// `cutoff_height` with:
/// - Section 6: optional untrusted non-native NEP-17/NEP-11 holder hints at
///   `cutoff_height` (zero trusted amounts; re-verified locally in NeoVM
///   against the verified cutoff state root), and
/// - Section 7: optional full replayable blocks `cutoff_height + 1 ..= tip_height`
///   authenticated end-to-end by hash chain, Merkle roots, and local execution
///   terminating at the state-validator-signed `tip_state_root` and BFT-signed `tip_header`.
///   When `cutoff_height == tip_height` (`tail_block_count == 0`), the package
///   represents a pure state-first `NCSP v3` snapshot.
#[derive(Debug, Clone)]
pub(crate) struct NcspV3Manifest {
    pub(crate) network_magic: u32,
    pub(crate) genesis_hash: UInt256,
    pub(crate) cutoff_height: u32,
    pub(crate) cutoff_header: Header,
    pub(crate) cutoff_state_root: EpochRootAnchor,
    pub(crate) tip_height: u32,
    pub(crate) tip_header: Header,
    pub(crate) tip_state_root: EpochRootAnchor,
    pub(crate) anchor_window_start: u32,
    pub(crate) window_prev_hash: UInt256,
    pub(crate) total_cutoff_state_entries: u64,
    pub(crate) total_cutoff_ledger_records: u64,
    pub(crate) total_token_holder_hints: u64,
    pub(crate) tail_block_count: u64,
}

impl NcspV3Manifest {
    /// Projects the cutoff portion of this v3 manifest into a [`CutoffManifest`]
    /// for Phase 1 preflight validation, window assembly, and MPT state bootstrap.
    pub(crate) fn as_cutoff_manifest(&self) -> CutoffManifest {
        CutoffManifest {
            genesis_hash: self.genesis_hash,
            cutoff_height: self.cutoff_height,
            cutoff_header: self.cutoff_header.clone(),
            state_root: self.cutoff_state_root.clone(),
            anchor_window_start: self.anchor_window_start,
            window_prev_hash: self.window_prev_hash,
        }
    }

    fn write_anchor(bw: &mut BinaryWriter, anchor: &EpochRootAnchor) -> Result<()> {
        bw.write_u32(anchor.height)?;
        bw.write_bytes(anchor.root_hash.as_ref())?;
        match &anchor.witness {
            Some(w) => {
                bw.write_byte(1)?;
                w.serialize(bw)
                    .map_err(|e| anyhow::anyhow!("serialize state-root witness: {e}"))?;
            }
            None => bw.write_byte(0)?,
        }
        Ok(())
    }

    fn read_anchor(r: &mut MemoryReader, label: &str) -> Result<EpochRootAnchor> {
        let height = r.read_u32()?;
        let root_hash = read_uint256(r)?;
        let witness = match r.read_u8()? {
            0 => None,
            1 => Some(
                <Witness as Serializable>::deserialize(r)
                    .map_err(|e| anyhow::anyhow!("deserialize {label} witness: {e}"))?,
            ),
            other => bail!("invalid NCSP v3 {label} witness tag {other}"),
        };
        Ok(EpochRootAnchor {
            height,
            root_hash,
            witness,
        })
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut bw = BinaryWriter::with_capacity(2048);
        bw.write_u32(self.network_magic)?;
        bw.write_bytes(self.genesis_hash.as_ref())?;
        bw.write_u32(self.cutoff_height)?;
        self.cutoff_header
            .serialize(&mut bw)
            .map_err(|e| anyhow::anyhow!("serialize cutoff_header: {e}"))?;
        Self::write_anchor(&mut bw, &self.cutoff_state_root)?;
        bw.write_u32(self.tip_height)?;
        self.tip_header
            .serialize(&mut bw)
            .map_err(|e| anyhow::anyhow!("serialize tip_header: {e}"))?;
        Self::write_anchor(&mut bw, &self.tip_state_root)?;
        bw.write_u32(self.anchor_window_start)?;
        bw.write_bytes(self.window_prev_hash.as_ref())?;
        bw.write_u64(self.total_cutoff_state_entries)?;
        bw.write_u64(self.total_cutoff_ledger_records)?;
        bw.write_u64(self.total_token_holder_hints)?;
        bw.write_u64(self.tail_block_count)?;
        Ok(bw.into_bytes())
    }

    pub(super) fn decode(bytes: &[u8], layout: ImportLayout) -> Result<Self> {
        let mut r = MemoryReader::new(bytes);
        let network_magic = r.read_u32()?;
        let genesis_hash = read_uint256(&mut r)?;
        let cutoff_height = r.read_u32()?;
        let cutoff_header = <Header as Serializable>::deserialize(&mut r)
            .map_err(|e| anyhow::anyhow!("deserialize cutoff_header: {e}"))?;
        let cutoff_state_root = Self::read_anchor(&mut r, "cutoff state-root")?;
        let (tip_height, tip_header, tip_state_root) = match layout {
            ImportLayout::V3 => (
                r.read_u32()?,
                <Header as Serializable>::deserialize(&mut r)
                    .map_err(|e| anyhow::anyhow!("deserialize tip_header: {e}"))?,
                Self::read_anchor(&mut r, "tip state-root")?,
            ),
            // The pinned checkpoint has exactly one height, header and root.
            // Project them into both roles without changing any signed bytes.
            ImportLayout::Mainnet15929943 => {
                if network_magic != neo_primitives::constants::MAINNET_MAGIC
                    || cutoff_height != ImportLayout::CUTOFF_HEIGHT
                {
                    bail!("published NCSP cutoff network or height mismatch");
                }
                (
                    cutoff_height,
                    cutoff_header.clone(),
                    cutoff_state_root.clone(),
                )
            }
        };
        let anchor_window_start = r.read_u32()?;
        let window_prev_hash = read_uint256(&mut r)?;
        let total_cutoff_state_entries = r.read_u64()?;
        let total_cutoff_ledger_records = r.read_u64()?;
        let (total_token_holder_hints, tail_block_count) = match layout {
            ImportLayout::V3 => (r.read_u64()?, r.read_u64()?),
            ImportLayout::Mainnet15929943 => (0, 0),
        };
        if r.position() != bytes.len() {
            bail!("trailing bytes in NCSP v3 manifest");
        }
        if cutoff_height == 0 {
            bail!("NCSP v3 cutoff_height must be > 0");
        }
        if cutoff_height > tip_height {
            bail!("NCSP v3 cutoff_height {cutoff_height} must not exceed tip_height {tip_height}");
        }
        if cutoff_height == tip_height
            && (cutoff_header != tip_header || cutoff_state_root != tip_state_root)
        {
            bail!(
                "NCSP v3 single-height package (cutoff_height == tip_height == {tip_height}) must carry matching cutoff and tip headers and state roots"
            );
        }
        if cutoff_header.index() != cutoff_height {
            bail!(
                "NCSP v3 cutoff_header index {} does not match cutoff_height {cutoff_height}",
                cutoff_header.index()
            );
        }
        if cutoff_state_root.height != cutoff_height {
            bail!(
                "NCSP v3 cutoff state-root height {} does not match cutoff_height {cutoff_height}",
                cutoff_state_root.height
            );
        }
        if tip_header.index() != tip_height {
            bail!(
                "NCSP v3 tip_header index {} does not match tip_height {tip_height}",
                tip_header.index()
            );
        }
        if tip_state_root.height != tip_height {
            bail!(
                "NCSP v3 tip state-root height {} does not match tip_height {tip_height}",
                tip_state_root.height
            );
        }
        let expected_tail = u64::from(tip_height - cutoff_height);
        if tail_block_count != expected_tail {
            bail!(
                "NCSP v3 tail_block_count {tail_block_count} does not match tip_height - cutoff_height ({expected_tail})"
            );
        }
        if anchor_window_start == 0 || anchor_window_start > cutoff_height {
            bail!(
                "NCSP v3 anchor_window_start {anchor_window_start} is outside 1..={cutoff_height}"
            );
        }
        const MAX_V3_CUTOFF_STATE_ENTRIES: u64 = 100_000_000;
        const MAX_V3_CUTOFF_LEDGER_RECORDS: u64 = 200_000_000;
        const MAX_V3_TOKEN_HOLDER_HINTS: u64 = 50_000_000;
        const MAX_V3_TAIL_BLOCKS: u64 = 5_000_000;
        if total_cutoff_state_entries > MAX_V3_CUTOFF_STATE_ENTRIES {
            bail!(
                "NCSP v3 total_cutoff_state_entries {total_cutoff_state_entries} exceeds sanity cap {MAX_V3_CUTOFF_STATE_ENTRIES}"
            );
        }
        if total_cutoff_ledger_records > MAX_V3_CUTOFF_LEDGER_RECORDS {
            bail!(
                "NCSP v3 total_cutoff_ledger_records {total_cutoff_ledger_records} exceeds sanity cap {MAX_V3_CUTOFF_LEDGER_RECORDS}"
            );
        }
        if total_token_holder_hints > MAX_V3_TOKEN_HOLDER_HINTS {
            bail!(
                "NCSP v3 total_token_holder_hints {total_token_holder_hints} exceeds sanity cap {MAX_V3_TOKEN_HOLDER_HINTS}"
            );
        }
        if tail_block_count > MAX_V3_TAIL_BLOCKS {
            bail!(
                "NCSP v3 tail_block_count {tail_block_count} exceeds sanity cap {MAX_V3_TAIL_BLOCKS}"
            );
        }
        Ok(Self {
            network_magic,
            genesis_hash,
            cutoff_height,
            cutoff_header,
            cutoff_state_root,
            tip_height,
            tip_header,
            tip_state_root,
            anchor_window_start,
            window_prev_hash,
            total_cutoff_state_entries,
            total_cutoff_ledger_records,
            total_token_holder_hints,
            tail_block_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};

    fn single_anchor(network: u32, height: u32, root_height: u32, count: u64) -> Vec<u8> {
        let mut header = neo_protocol::payloads::Block::new().header;
        header.set_index(height);
        let mut w = BinaryWriter::new();
        w.write_u32(network).unwrap();
        w.write_bytes(&[5; 32]).unwrap();
        w.write_u32(height).unwrap();
        header.serialize(&mut w).unwrap();
        let anchor = EpochRootAnchor {
            height: root_height,
            root_hash: UInt256::from([7; 32]),
            witness: Some(Witness::new_with_scripts(vec![3], vec![4])),
        };
        NcspV3Manifest::write_anchor(&mut w, &anchor).unwrap();
        w.write_u32(1).unwrap();
        w.write_bytes(&[0; 32]).unwrap();
        w.write_u64(count).unwrap();
        w.write_u64(4).unwrap();
        w.into_bytes()
    }

    #[test]
    fn pinned_manifest_preserves_witness_and_reuses_v3_bounds() {
        let h = ImportLayout::CUTOFF_HEIGHT;
        let layout = ImportLayout::Mainnet15929943;
        let mut raw = single_anchor(MAINNET_MAGIC, h, h, 3);
        assert!(NcspV3Manifest::decode(&raw, ImportLayout::V3).is_err());
        let m = NcspV3Manifest::decode(&raw, layout).unwrap();
        assert_eq!(m.cutoff_height, h);
        assert_eq!(m.tip_height, h);
        assert_eq!(m.tip_header, m.cutoff_header);
        assert_eq!(m.tip_state_root, m.cutoff_state_root);
        assert!(m.tip_state_root.witness.is_some());
        assert_eq!(
            (m.total_cutoff_state_entries, m.total_cutoff_ledger_records),
            (3, 4)
        );
        assert_eq!((m.total_token_holder_hints, m.tail_block_count), (0, 0));

        raw.push(0);
        for bad in [
            raw,
            single_anchor(TESTNET_MAGIC, h, h, 3),
            single_anchor(MAINNET_MAGIC, h + 1, h + 1, 3),
            single_anchor(MAINNET_MAGIC, h, h - 1, 3),
            single_anchor(MAINNET_MAGIC, h, h, u64::MAX),
        ] {
            assert!(NcspV3Manifest::decode(&bad, layout).is_err());
        }
    }
}
