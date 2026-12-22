//! SP1 Groth16 / Plonk / Compressed-STARK proof envelope & verifier hook for `NCSP v1`.
//!
//! Matches the exact byte layout of `zkvm/neo-zk-guest`'s `NZKJ v1` (112B) and
//! `NZKJ v2` (160B) public journals and the pinned SP1 `v6.10.0` verifying key
//! from `zkvm/README.md`, without pulling heavy BN254/arkworks/prover crates
//! into the default `neo-node` build.

use super::format::NcspManifest;
use anyhow::{Context, Result, bail};
use neo_cryptography::Hex;
use neo_primitives::UInt256;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Magic bytes identifying an `NCSP` ZK proof envelope (`NZKP`).
pub(crate) const NCSP_ZK_MAGIC: [u8; 4] = *b"NZKP";
/// Current `NZKP` envelope format version.
pub(crate) const NCSP_ZK_VERSION: u8 = 1;
/// Hard cap for a single embedded SP1 proof payload (16 MiB).
const MAX_ZK_PROOF_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap for an embedded public journal payload (4 KiB).
const MAX_ZK_JOURNAL_BYTES: usize = 4 * 1024;

/// `NZKJ` journal magic and sizes matching `zkvm/neo-zk-guest/src/lib.rs`.
const NZKJ_MAGIC: [u8; 4] = *b"NZKJ";
const NZKJ_V1_LEN: usize = 112;
const NZKJ_V2_LEN: usize = 160;

/// Environment variable pointing to the `neo-zk-sp1-host` verifier binary.
pub(crate) const SP1_HOST_BIN_ENV: &str = "NEO_NCSP_SP1_HOST";

/// Pinned SP1 `v6.10.0` verifying key hash from `zkvm/README.md`.
pub(crate) const PINNED_SP1_VKEY_HASH: [u8; 32] = [
    0x00, 0x94, 0xbf, 0x36, 0x0e, 0x0f, 0xa2, 0xd3, 0x3b, 0xf3, 0x95, 0x75, 0x09, 0xc9, 0xfa, 0x06,
    0xe4, 0x84, 0x95, 0x66, 0xf9, 0x55, 0x2d, 0x66, 0xc7, 0x71, 0x09, 0xcd, 0x9c, 0x2e, 0xad, 0x3a,
];

/// Supported SP1 proof systems embedded inside [`NcspZkProofEnvelope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ZkProofSystem {
    /// SP1 Groth16 BN254 SNARK.
    Sp1Groth16 = 1,
    /// SP1 PLONK BN254 SNARK.
    Sp1Plonk = 2,
    /// SP1 compressed recursive STARK (`--mode compressed`).
    Sp1CompressedStark = 3,
}

impl ZkProofSystem {
    fn from_byte(b: u8) -> Result<Self> {
        match b {
            1 => Ok(Self::Sp1Groth16),
            2 => Ok(Self::Sp1Plonk),
            3 => Ok(Self::Sp1CompressedStark),
            other => bail!("unsupported NCSP ZK proof system tag {other}"),
        }
    }
}

/// Strictly framed SP1 proof envelope stored in `NcspManifest::zk_empty_chain_proof`.
///
/// Layout: `magic(4)="NZKP" | version(1)=1 | proof_system(1) | reserved(2)=0 |
/// vkey_hash(32) | journal_len(4 LE) | journal | proof_len(4 LE) | proof`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NcspZkProofEnvelope {
    pub(crate) proof_system: ZkProofSystem,
    pub(crate) vkey_hash: [u8; 32],
    pub(crate) journal: Vec<u8>,
    pub(crate) proof: Vec<u8>,
}

impl NcspZkProofEnvelope {
    #[cfg(test)]
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        if self.journal.len() > MAX_ZK_JOURNAL_BYTES {
            bail!("NCSP ZK journal exceeds {MAX_ZK_JOURNAL_BYTES} bytes");
        }
        if self.proof.is_empty() || self.proof.len() > MAX_ZK_PROOF_BYTES {
            bail!("NCSP ZK proof payload must be 1..={MAX_ZK_PROOF_BYTES} bytes");
        }
        let mut out = Vec::with_capacity(48 + self.journal.len() + self.proof.len());
        out.extend_from_slice(&NCSP_ZK_MAGIC);
        out.push(NCSP_ZK_VERSION);
        out.push(self.proof_system as u8);
        out.extend_from_slice(&[0u8, 0u8]);
        out.extend_from_slice(&self.vkey_hash);
        out.extend_from_slice(&(self.journal.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.journal);
        out.extend_from_slice(&(self.proof.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.proof);
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 48 {
            bail!("truncated NCSP ZK proof envelope");
        }
        if bytes[0..4] != NCSP_ZK_MAGIC {
            bail!("invalid NCSP ZK proof envelope magic (expected 'NZKP')");
        }
        if bytes[4] != NCSP_ZK_VERSION {
            bail!("unsupported NCSP ZK proof envelope version {}", bytes[4]);
        }
        let proof_system = ZkProofSystem::from_byte(bytes[5])?;
        if bytes[6..8] != [0, 0] {
            bail!("non-zero reserved bytes in NCSP ZK proof envelope");
        }
        let mut vkey_hash = [0u8; 32];
        vkey_hash.copy_from_slice(&bytes[8..40]);
        let journal_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
        if journal_len > MAX_ZK_JOURNAL_BYTES {
            bail!("NCSP ZK journal length {journal_len} exceeds {MAX_ZK_JOURNAL_BYTES}");
        }
        let j_end = 44usize
            .checked_add(journal_len)
            .context("NCSP ZK journal offset overflow")?;
        if j_end + 4 > bytes.len() {
            bail!("truncated NCSP ZK proof envelope journal");
        }
        let journal = bytes[44..j_end].to_vec();
        let proof_len = u32::from_le_bytes([
            bytes[j_end],
            bytes[j_end + 1],
            bytes[j_end + 2],
            bytes[j_end + 3],
        ]) as usize;
        if proof_len == 0 || proof_len > MAX_ZK_PROOF_BYTES {
            bail!("NCSP ZK proof length {proof_len} out of bounds (1..={MAX_ZK_PROOF_BYTES})");
        }
        let p_start = j_end + 4;
        let p_end = p_start
            .checked_add(proof_len)
            .context("NCSP ZK proof offset overflow")?;
        if p_end != bytes.len() {
            bail!("NCSP ZK proof envelope has truncated or trailing bytes");
        }
        let proof = bytes[p_start..p_end].to_vec();
        Ok(Self {
            proof_system,
            vkey_hash,
            journal,
            proof,
        })
    }
}

/// Decoded state-root header common to `NZKJ v1` (112B) and `NZKJ v2` (160B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedNzkjHeader {
    pub(crate) version: u8,
    pub(crate) pre_state_root: UInt256,
    pub(crate) post_state_root: UInt256,
    pub(crate) last_block_hash: UInt256,
}

/// Decodes the canonical `NZKJ v1` or `NZKJ v2` public journal header.
pub(crate) fn decode_nzkj_journal(bytes: &[u8]) -> Result<DecodedNzkjHeader> {
    let version = match bytes.len() {
        NZKJ_V1_LEN => 1u8,
        NZKJ_V2_LEN => 2u8,
        other => bail!("unrecognized NZKJ journal length {other} (expected 112 or 160)"),
    };
    if bytes[0..4] != NZKJ_MAGIC || bytes[4] != version {
        bail!("invalid NZKJ journal magic or version");
    }
    if (version == 1 && bytes[5..8] != [0, 0, 0]) || (version == 2 && bytes[6..8] != [0, 0]) {
        bail!("non-zero reserved bytes in NZKJ journal");
    }
    let read_h = |off: usize| -> Result<UInt256> {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes[off..off + 32]);
        UInt256::from_bytes(&arr).map_err(|e| anyhow::anyhow!("decode NZKJ hash: {e}"))
    };
    Ok(DecodedNzkjHeader {
        version,
        pre_state_root: read_h(8)?,
        post_state_root: read_h(40)?,
        last_block_hash: read_h(72)?,
    })
}

/// Cryptographic verifier backend for SP1 proofs embedded in NCSP packages.
pub(crate) trait NcspZkProofVerifier: Send + Sync {
    fn verify(
        &self,
        proof_system: ZkProofSystem,
        vkey_hash: &[u8; 32],
        journal: &[u8],
        proof: &[u8],
    ) -> Result<()>;
}

/// Out-of-process verifier delegating to `neo-zk-sp1-host --verify-proof`.
///
/// Keeps heavy `sp1-sdk` / `sp1-verifier` BN254 dependencies out of default
/// `neo-node` builds while allowing real cryptographic verification when the
/// `zkvm/sp1` host binary is installed (`NEO_NCSP_SP1_HOST`).
pub(crate) struct ExternalSp1HostVerifier {
    host_bin: PathBuf,
}

impl ExternalSp1HostVerifier {
    pub(crate) fn new(host_bin: impl Into<PathBuf>) -> Self {
        Self {
            host_bin: host_bin.into(),
        }
    }

    pub(crate) fn from_env() -> Option<Self> {
        let val = std::env::var_os(SP1_HOST_BIN_ENV)?;
        (!val.is_empty()).then(|| Self::new(PathBuf::from(val)))
    }

    fn verify_file(
        &self,
        proof_path: &Path,
        journal_path: &Path,
        expected_vkey: &[u8; 32],
    ) -> Result<()> {
        let vkey_hex = format!("0x{}", Hex::encode(expected_vkey));
        let output = Command::new(&self.host_bin)
            .arg("--verify-proof")
            .arg(proof_path)
            .arg("--expected-vkey")
            .arg(&vkey_hex)
            .arg("--expected-journal")
            .arg(journal_path)
            .output()
            .with_context(|| {
                format!(
                    "failed to execute SP1 verifier '{}'",
                    self.host_bin.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "SP1 verifier exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }
        Ok(())
    }
}

impl NcspZkProofVerifier for ExternalSp1HostVerifier {
    fn verify(
        &self,
        _proof_system: ZkProofSystem,
        vkey_hash: &[u8; 32],
        journal: &[u8],
        proof: &[u8],
    ) -> Result<()> {
        struct TempFileGuard(PathBuf);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let nonce = neo_primitives::random::random_array::<8>();
        let stem = format!(
            "neo-sp1-verify-{}-{}",
            std::process::id(),
            Hex::encode(nonce)
        );
        let proof_path = std::env::temp_dir().join(format!("{stem}.proof.bin"));
        let journal_path = std::env::temp_dir().join(format!("{stem}.journal.bin"));
        let _proof_guard = TempFileGuard(proof_path.clone());
        let _journal_guard = TempFileGuard(journal_path.clone());
        std::fs::write(&proof_path, proof).context("write temp SP1 proof bytes")?;
        std::fs::write(&journal_path, journal).context("write temp SP1 journal bytes")?;
        self.verify_file(&proof_path, &journal_path, vkey_hash)
    }
}

/// Validates and cryptographically verifies an embedded NCSP SP1 proof envelope.
///
/// Fails closed if:
/// - no verifier backend is provided,
/// - envelope framing or trailing bytes are invalid,
/// - `vkey_hash` does not match `expected_vkey`,
/// - `NZKJ` journal is malformed or its `post_state_root` disagrees with the
///   manifest's final `EpochRootAnchor`,
/// - the verifier backend rejects the proof.
pub(crate) fn verify_ncsp_zk_proof(
    manifest: &NcspManifest,
    raw_proof: &[u8],
    verifier: Option<&dyn NcspZkProofVerifier>,
    expected_vkey: &[u8; 32],
) -> Result<DecodedNzkjHeader> {
    let Some(verifier) = verifier else {
        bail!(
            "NCSP package sets FLAG_HAS_ZK_PROOF, but no SP1 verifier is configured (set {SP1_HOST_BIN_ENV} to neo-zk-sp1-host)"
        );
    };
    let envelope = NcspZkProofEnvelope::decode(raw_proof)?;
    if envelope.vkey_hash != *expected_vkey {
        bail!(
            "NCSP ZK verifying key mismatch: expected 0x{}, got 0x{}",
            Hex::encode(expected_vkey),
            Hex::encode(envelope.vkey_hash)
        );
    }
    let header = decode_nzkj_journal(&envelope.journal)?;
    let Some(last_anchor) = manifest.epoch_roots.iter().max_by_key(|a| a.height) else {
        bail!(
            "NCSP package sets FLAG_HAS_ZK_PROOF, but manifest.epoch_roots is empty; cannot bind proof journal"
        );
    };
    if header.post_state_root != last_anchor.root_hash {
        bail!(
            "NCSP ZK journal post_state_root {} disagrees with manifest anchor {} at height {}",
            header.post_state_root,
            last_anchor.root_hash,
            last_anchor.height
        );
    }
    if last_anchor.height == manifest.tip_height
        && header.last_block_hash != manifest.tip_header.hash()
    {
        bail!(
            "NCSP ZK journal last_block_hash {} disagrees with manifest tip_header hash {}",
            header.last_block_hash,
            manifest.tip_header.hash()
        );
    }
    verifier.verify(
        envelope.proof_system,
        &envelope.vkey_hash,
        &envelope.journal,
        &envelope.proof,
    )?;
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::payloads::Header;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StubVerifier {
        accept: bool,
        called: AtomicBool,
    }

    impl NcspZkProofVerifier for StubVerifier {
        fn verify(
            &self,
            _proof_system: ZkProofSystem,
            _vkey_hash: &[u8; 32],
            _journal: &[u8],
            _proof: &[u8],
        ) -> Result<()> {
            self.called.store(true, Ordering::SeqCst);
            if self.accept {
                Ok(())
            } else {
                bail!("invalid SNARK proof")
            }
        }
    }

    fn make_nzkj_v2(pre: [u8; 32], post: [u8; 32], block_hash: [u8; 32]) -> Vec<u8> {
        let mut buf = vec![0u8; NZKJ_V2_LEN];
        buf[0..4].copy_from_slice(&NZKJ_MAGIC);
        buf[4] = 2;
        buf[5] = 3; // batch mode
        buf[8..40].copy_from_slice(&pre);
        buf[40..72].copy_from_slice(&post);
        buf[72..104].copy_from_slice(&block_hash);
        buf
    }

    fn test_manifest(anchor_root: UInt256) -> NcspManifest {
        NcspManifest {
            network_magic: 0,
            genesis_hash: UInt256::zero(),
            start_height: 0,
            start_prev_hash: UInt256::zero(),
            tip_height: 100,
            traceable_window_start: 100,
            window_prev_hash: UInt256::zero(),
            tip_header: Header::new(),
            epoch_roots: vec![super::super::format::EpochRootAnchor {
                height: 100,
                root_hash: anchor_root,
                witness: None,
            }],
            referenced_empty_headers: Vec::new(),
            zk_empty_chain_proof: None,
        }
    }

    #[test]
    fn nzkp_envelope_round_trip_and_malformed_rejection() {
        let journal = make_nzkj_v2([1u8; 32], [2u8; 32], [3u8; 32]);
        let env = NcspZkProofEnvelope {
            proof_system: ZkProofSystem::Sp1Groth16,
            vkey_hash: PINNED_SP1_VKEY_HASH,
            journal,
            proof: vec![0xAB, 0xCD, 0xEF],
        };
        let encoded = env.encode().expect("encode");
        assert_eq!(NcspZkProofEnvelope::decode(&encoded).expect("decode"), env);

        let mut trailing = encoded.clone();
        trailing.push(0x00);
        assert!(NcspZkProofEnvelope::decode(&trailing).is_err());

        let mut bad_sys = encoded;
        bad_sys[5] = 99;
        assert!(NcspZkProofEnvelope::decode(&bad_sys).is_err());
    }

    #[test]
    fn verify_ncsp_zk_proof_enforces_verifier_vkey_and_anchor_binding() {
        let post = [0x55u8; 32];
        let post_hash = UInt256::from_bytes(&post).unwrap();
        let mut manifest = test_manifest(post_hash);
        let tip_hash = manifest.tip_header.hash();
        let raw_journal = make_nzkj_v2([0x11u8; 32], post, tip_hash.to_array());
        let env = NcspZkProofEnvelope {
            proof_system: ZkProofSystem::Sp1Plonk,
            vkey_hash: PINNED_SP1_VKEY_HASH,
            journal: raw_journal.clone(),
            proof: vec![1, 2, 3, 4],
        };
        let wire = env.encode().unwrap();

        // Missing verifier fails closed.
        assert!(verify_ncsp_zk_proof(&manifest, &wire, None, &PINNED_SP1_VKEY_HASH).is_err());

        // Wrong vkey fails closed before invoking backend verifier.
        let stub = StubVerifier {
            accept: true,
            called: AtomicBool::new(false),
        };
        assert!(verify_ncsp_zk_proof(&manifest, &wire, Some(&stub), &[0xFFu8; 32]).is_err());
        assert!(!stub.called.load(Ordering::SeqCst));

        // Empty epoch_roots fails closed before invoking backend verifier.
        let empty_roots_manifest = NcspManifest {
            epoch_roots: Vec::new(),
            ..manifest.clone()
        };
        assert!(
            verify_ncsp_zk_proof(
                &empty_roots_manifest,
                &wire,
                Some(&stub),
                &PINNED_SP1_VKEY_HASH
            )
            .is_err()
        );
        assert!(!stub.called.load(Ordering::SeqCst));

        // Mismatched manifest anchor root fails closed.
        let bad_manifest = test_manifest(UInt256::from_bytes(&[0x77u8; 32]).unwrap());
        assert!(
            verify_ncsp_zk_proof(&bad_manifest, &wire, Some(&stub), &PINNED_SP1_VKEY_HASH).is_err()
        );
        assert!(!stub.called.load(Ordering::SeqCst));

        // Mismatched last_block_hash at tip_height fails closed.
        let wrong_block_env = NcspZkProofEnvelope {
            journal: make_nzkj_v2([0x11u8; 32], post, [0x22u8; 32]),
            ..env.clone()
        };
        assert!(
            verify_ncsp_zk_proof(
                &manifest,
                &wrong_block_env.encode().unwrap(),
                Some(&stub),
                &PINNED_SP1_VKEY_HASH
            )
            .is_err()
        );
        assert!(!stub.called.load(Ordering::SeqCst));

        // Valid envelope + accepting verifier succeeds.
        manifest.epoch_roots[0].root_hash = post_hash;
        let hdr =
            verify_ncsp_zk_proof(&manifest, &wire, Some(&stub), &PINNED_SP1_VKEY_HASH).expect("ok");
        assert!(stub.called.load(Ordering::SeqCst));
        assert_eq!(hdr.version, 2);
        assert_eq!(hdr.post_state_root, post_hash);
        assert_eq!(hdr.last_block_hash, tip_hash);

        // Rejecting verifier fails closed.
        let rejector = StubVerifier {
            accept: false,
            called: AtomicBool::new(false),
        };
        assert!(
            verify_ncsp_zk_proof(&manifest, &wire, Some(&rejector), &PINNED_SP1_VKEY_HASH).is_err()
        );
    }
}
