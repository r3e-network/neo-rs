//! `NCSP v3` Section 1 manifest codec (verifiable stateful fast sync).

use super::codec::read_uint256;
use super::header::EpochRootAnchor;
use super::manifest_v2::NcspV2Manifest;
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::Header;
use neo_protocol::witness::Witness;

/// `NCSP v3` Section 1 manifest.
///
/// Combines a cryptographically verified `NCSP v2` cutoff state snapshot at
/// `cutoff_height` with:
/// - Section 6: untrusted non-native NEP-17/NEP-11 holder hints at `cutoff_height`
///   (zero trusted amounts; re-verified locally in NeoVM against the verified
///   cutoff state root), and
/// - Section 7: full replayable blocks `cutoff_height + 1 ..= tip_height`
///   authenticated end-to-end by hash chain, Merkle roots, and local execution
///   terminating at the committee-signed `tip_state_root` and BFT-signed `tip_header`.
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
    /// Projects the cutoff portion of this v3 manifest into an equivalent
    /// [`NcspV2Manifest`] so Phase 1 can reuse v2's preflight validation,
    /// window assembly, and MPT state bootstrap without duplication.
    pub(crate) fn as_cutoff_v2_manifest(&self) -> NcspV2Manifest {
        NcspV2Manifest {
            network_magic: self.network_magic,
            genesis_hash: self.genesis_hash,
            tip_height: self.cutoff_height,
            tip_header: self.cutoff_header.clone(),
            state_root: self.cutoff_state_root.clone(),
            anchor_window_start: self.anchor_window_start,
            window_prev_hash: self.window_prev_hash,
            total_state_entries: self.total_cutoff_state_entries,
            total_ledger_records: self.total_cutoff_ledger_records,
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

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = MemoryReader::new(bytes);
        let network_magic = r.read_u32()?;
        let genesis_hash = read_uint256(&mut r)?;
        let cutoff_height = r.read_u32()?;
        let cutoff_header = <Header as Serializable>::deserialize(&mut r)
            .map_err(|e| anyhow::anyhow!("deserialize cutoff_header: {e}"))?;
        let cutoff_state_root = Self::read_anchor(&mut r, "cutoff state-root")?;
        let tip_height = r.read_u32()?;
        let tip_header = <Header as Serializable>::deserialize(&mut r)
            .map_err(|e| anyhow::anyhow!("deserialize tip_header: {e}"))?;
        let tip_state_root = Self::read_anchor(&mut r, "tip state-root")?;
        let anchor_window_start = r.read_u32()?;
        let window_prev_hash = read_uint256(&mut r)?;
        let total_cutoff_state_entries = r.read_u64()?;
        let total_cutoff_ledger_records = r.read_u64()?;
        let total_token_holder_hints = r.read_u64()?;
        let tail_block_count = r.read_u64()?;
        if r.position() != bytes.len() {
            bail!("trailing bytes in NCSP v3 manifest");
        }
        if cutoff_height == 0 {
            bail!("NCSP v3 cutoff_height must be > 0");
        }
        if cutoff_height >= tip_height {
            bail!(
                "NCSP v3 cutoff_height {cutoff_height} must be strictly less than tip_height {tip_height}"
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
