//! Distributed ECDSA P-256 (`secp256r1`) threshold signing (MPC-TSS) over
//! pure-Rust `DKLs23` (`dkls23-secp256r1`).
//!
//! Enables `t-of-n` (e.g. `2-of-3` or `3-of-5`) distributed key generation and
//! signing where the full Neo N3 private key is never reconstructed in memory
//! on any single machine. The resulting 64-byte `(r, s)` signature verifies
//! directly under Neo N3's `System.Crypto.CheckSig` / `Secp256r1Crypto::verify`.
//!
//! Re-exports [`DkgSession`], [`SignSession`], [`Party`], [`PublicKeyPackage`],
//! [`Parameters`], [`PartyIndex`], [`SignData`], and [`EcdsaSignature`] so
//! multi-node networked ceremonies can drive each phase over mTLS/gRPC using
//! the same state machines.
//!
//! # Security note
//!
//! This module is opt-in behind feature `tss`. Operators requiring third-party
//! cryptographic audit sign-off for institutional MainNet custody should audit
//! and pin `dkls23-secp256r1` / `dkls23-core` before production deployment.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use dkls23_secp256r1::protocols::dkg::{
    BroadcastDerivationPhase2to4, BroadcastDerivationPhase3to4, ProofCommitment,
    TransmitInitMulPhase3to4, TransmitInitZeroSharePhase2to4, TransmitInitZeroSharePhase3to4,
};
use dkls23_secp256r1::protocols::signing::{Broadcast3to4, TransmitPhase1to2, TransmitPhase2to3};
use p256::NistP256;
use p256::elliptic_curve::sec1::ToSec1Point;
use thiserror::Error;

pub use dkls23_secp256r1::protocols::signing::SignData;
pub use dkls23_secp256r1::protocols::{Abort, Parameters, PartyIndex};
pub use dkls23_secp256r1::{
    DkgSession, EcdsaSignature, Party, PublicKeyPackage, SignSession, compute_neo3_address,
};

/// Errors produced by local or coordinated DKLs23 P-256 threshold operations.
#[derive(Debug, Error)]
pub enum TssError {
    /// Threshold `t` or share count `n` failed validation (`1 <= t <= n`).
    #[error("invalid threshold parameters (threshold={threshold}, share_count={share_count})")]
    InvalidParameters {
        /// Minimum required signers (`t`).
        threshold: u8,
        /// Total key-share holders (`n`).
        share_count: u8,
    },
    /// Insufficient or duplicate signing parties supplied for a threshold sign.
    #[error("invalid signing quorum: {0}")]
    InvalidQuorum(String),
    /// The underlying DKLs23 protocol aborted.
    #[error("DKLs23 protocol aborted by party {}: {:?}", abort.index.as_u8(), abort.reason)]
    ProtocolAbort {
        /// Abort payload from `dkls23-core`.
        abort: Abort,
    },
    /// Public key could not be serialized to compressed SEC-1 (33 bytes).
    #[error("failed to encode compressed secp256r1 public key")]
    InvalidPublicKey,
}

impl From<Abort> for TssError {
    fn from(abort: Abort) -> Self {
        Self::ProtocolAbort { abort }
    }
}

/// Output of a completed `t-of-n` distributed key generation ceremony.
pub struct TssKeygenOutput {
    /// Individual secret key shares (one per participant, `1..=n`).
    pub parties: Vec<Party>,
    /// Shared public verification metadata (no secret material).
    pub public_key: PublicKeyPackage,
    /// Compressed SEC-1 NIST P-256 public key (33 bytes).
    pub compressed_pubkey: [u8; 33],
    /// Neo N3 MainNet (`0x35`) Base58Check single-sig address for the group key.
    pub neo3_address: String,
}

impl std::fmt::Debug for TssKeygenOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TssKeygenOutput")
            .field("party_count", &self.parties.len())
            .field("compressed_pubkey", &self.compressed_pubkey)
            .field("neo3_address", &self.neo3_address)
            .finish_non_exhaustive()
    }
}

/// Runs a complete in-process `t-of-n` DKLs23 P-256 distributed key generation
/// ceremony across `total` parties (`1..=total`).
///
/// Intended for tests, local provisioning drills, and verifying protocol
/// wiring. Production custody should drive [`DkgSession`] phase by phase across
/// isolated machines over authenticated mTLS channels so shares never co-reside.
pub fn run_local_dkg(
    threshold: u8,
    total: u8,
    session_id: &[u8],
) -> Result<TssKeygenOutput, TssError> {
    let params = Parameters::new(threshold, total).map_err(|_| TssError::InvalidParameters {
        threshold,
        share_count: total,
    })?;
    let n = usize::from(total);
    let indices: Vec<PartyIndex> = (1..=total)
        .map(|i| {
            PartyIndex::new(i).map_err(|_| TssError::InvalidParameters {
                threshold,
                share_count: total,
            })
        })
        .collect::<Result<_, _>>()?;

    let mut sessions: Vec<DkgSession<NistP256>> = indices
        .iter()
        .map(|&idx| DkgSession::new(params.clone(), idx, session_id.to_vec()))
        .collect();

    // Phase 1: polynomial fragment generation and pairwise routing.
    let mut poly_frags_in: Vec<Vec<_>> = (0..n).map(|_| Vec::with_capacity(n)).collect();
    for s in &sessions {
        let frags = s.phase1();
        for (dst, frag) in frags.into_iter().enumerate() {
            poly_frags_in[dst].push(frag);
        }
    }

    // Phase 2: proof commitments, zero-share init commitments, BIP-32 init.
    let mut proof_commitments: Vec<ProofCommitment<NistP256>> = Vec::with_capacity(n);
    let mut zero_p2_in: Vec<Vec<TransmitInitZeroSharePhase2to4>> =
        (0..n).map(|_| Vec::new()).collect();
    let mut bip_p2: BTreeMap<PartyIndex, BroadcastDerivationPhase2to4> = BTreeMap::new();
    for (i, s) in sessions.iter_mut().enumerate() {
        let (pc, zero_tx, bip_bc) = s.phase2(&poly_frags_in[i])?;
        proof_commitments.push(pc);
        for msg in zero_tx {
            zero_p2_in[usize::from(msg.parties.receiver.as_u8() - 1)].push(msg);
        }
        bip_p2.insert(indices[i], bip_bc);
    }

    // Phase 3: zero-share reveal, multiplication init, BIP-32 reveal.
    let mut zero_p3_in: Vec<Vec<TransmitInitZeroSharePhase3to4>> =
        (0..n).map(|_| Vec::new()).collect();
    let mut mul_p3_in: Vec<Vec<TransmitInitMulPhase3to4<NistP256>>> =
        (0..n).map(|_| Vec::new()).collect();
    let mut bip_p3: BTreeMap<PartyIndex, BroadcastDerivationPhase3to4> = BTreeMap::new();
    for (i, s) in sessions.iter_mut().enumerate() {
        let (zero_tx, mul_tx, bip_bc) = s.phase3()?;
        for msg in zero_tx {
            zero_p3_in[usize::from(msg.parties.receiver.as_u8() - 1)].push(msg);
        }
        for msg in mul_tx {
            mul_p3_in[usize::from(msg.parties.receiver.as_u8() - 1)].push(msg);
        }
        bip_p3.insert(indices[i], bip_bc);
    }

    // Phase 4: verify commitments and finalize each party's secret share.
    let mut parties = Vec::with_capacity(n);
    let mut pub_pkg = None;
    for (i, s) in sessions.into_iter().enumerate() {
        let (party, pkg) = s.phase4(
            &proof_commitments,
            &zero_p2_in[i],
            &zero_p3_in[i],
            &mul_p3_in[i],
            &bip_p2,
            &bip_p3,
            compute_neo3_address,
        )?;
        parties.push(party);
        pub_pkg = Some(pkg);
    }
    let public_key = pub_pkg.ok_or(TssError::InvalidParameters {
        threshold,
        share_count: total,
    })?;
    let sec1 = public_key.verifying_key().to_sec1_point(true);
    let compressed_pubkey: [u8; 33] = sec1
        .as_bytes()
        .try_into()
        .map_err(|_| TssError::InvalidPublicKey)?;
    let neo3_address = compute_neo3_address(public_key.verifying_key());

    Ok(TssKeygenOutput {
        parties,
        public_key,
        compressed_pubkey,
        neo3_address,
    })
}

/// Runs a 4-phase DKLs23 threshold ECDSA P-256 signature across `signers`
/// over a pre-hashed 32-byte digest (e.g. SHA-256 of a Neo N3 sign payload).
///
/// Production deployments should drive [`SignSession`] across separate hosts
/// rather than gathering shares into a single process.
pub fn sign_digest_with_quorum(
    signers: &[&Party],
    sign_id: &[u8],
    message_hash: [u8; 32],
    normalize_low_s: bool,
) -> Result<EcdsaSignature, TssError> {
    if signers.is_empty() {
        return Err(TssError::InvalidQuorum("no signers supplied".to_string()));
    }
    let expected_t = usize::from(signers[0].parameters.threshold);
    if signers.len() < expected_t {
        return Err(TssError::InvalidQuorum(format!(
            "got {} signers, need at least threshold {}",
            signers.len(),
            expected_t
        )));
    }

    let mut pos_by_party: BTreeMap<PartyIndex, usize> = BTreeMap::new();
    for (pos, p) in signers.iter().enumerate() {
        if pos_by_party.insert(p.party_index, pos).is_some() {
            return Err(TssError::InvalidQuorum(format!(
                "duplicate signer party index {}",
                p.party_index.as_u8()
            )));
        }
        if p.parameters.threshold != signers[0].parameters.threshold
            || p.parameters.share_count != signers[0].parameters.share_count
        {
            return Err(TssError::InvalidQuorum(
                "signers disagree on threshold parameters".to_string(),
            ));
        }
    }

    let k = signers.len();
    // Phase 1
    let mut sessions: Vec<SignSession<'_, NistP256>> = Vec::with_capacity(k);
    let mut p1_in: Vec<Vec<TransmitPhase1to2>> = (0..k).map(|_| Vec::new()).collect();
    for &signer in signers {
        let counterparties: Vec<PartyIndex> = signers
            .iter()
            .filter(|other| other.party_index != signer.party_index)
            .map(|other| other.party_index)
            .collect();
        let data = SignData {
            sign_id: sign_id.to_vec(),
            counterparties,
            message_hash,
        };
        let (session, tx) = SignSession::new(signer, data)?;
        sessions.push(session);
        for msg in tx {
            if let Some(&dst) = pos_by_party.get(&msg.parties.receiver) {
                p1_in[dst].push(msg);
            }
        }
    }

    // Phase 2
    let mut p2_in: Vec<Vec<TransmitPhase2to3<NistP256>>> = (0..k).map(|_| Vec::new()).collect();
    for (i, s) in sessions.iter_mut().enumerate() {
        let tx = s.phase2(&p1_in[i])?;
        for msg in tx {
            if let Some(&dst) = pos_by_party.get(&msg.parties.receiver) {
                p2_in[dst].push(msg);
            }
        }
    }

    // Phase 3
    let mut broadcasts: Vec<Broadcast3to4<NistP256>> = Vec::with_capacity(k);
    for (i, s) in sessions.iter_mut().enumerate() {
        broadcasts.push(s.phase3(&p2_in[i])?);
    }

    // Phase 4: pass all `t` broadcasts (including self) and verify identical outputs.
    let mut first_sig: Option<EcdsaSignature> = None;
    for s in sessions {
        let sig = s.phase4(&broadcasts, normalize_low_s)?;
        if let Some(ref prev) = first_sig {
            if prev != &sig {
                return Err(TssError::InvalidQuorum(
                    "participants diverged on final threshold signature".to_string(),
                ));
            }
        } else {
            first_sig = Some(sig);
        }
    }

    first_sig.ok_or_else(|| TssError::InvalidQuorum("no signature produced".to_string()))
}

/// Serializes a party's secret key share to JSON for encrypted/mTLS storage.
pub fn export_party_json(party: &Party) -> Result<String, TssError> {
    serde_json::to_string(party)
        .map_err(|e| TssError::InvalidQuorum(format!("serialize party: {e}")))
}

/// Deserializes a party's secret key share from JSON.
pub fn import_party_json(json: &str) -> Result<Party, TssError> {
    serde_json::from_str(json)
        .map_err(|e| TssError::InvalidQuorum(format!("deserialize party: {e}")))
}

/// Serializes a [`PublicKeyPackage`] (no secret material) to JSON.
pub fn export_public_key_json(pkg: &PublicKeyPackage) -> Result<String, TssError> {
    serde_json::to_string(pkg)
        .map_err(|e| TssError::InvalidQuorum(format!("serialize public key package: {e}")))
}

/// Deserializes a [`PublicKeyPackage`] from JSON.
pub fn import_public_key_json(json: &str) -> Result<PublicKeyPackage, TssError> {
    serde_json::from_str(json)
        .map_err(|e| TssError::InvalidQuorum(format!("deserialize public key package: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::{Crypto, Secp256r1Crypto};

    #[test]
    fn dkls23_2_of_3_keygen_and_sign_verifies_with_neo_secp256r1() {
        let dkg = run_local_dkg(2, 3, b"neo-rs-tss-2of3-test").expect("2-of-3 DKG");
        assert_eq!(dkg.parties.len(), 3);
        assert!(dkg.neo3_address.starts_with('N'));
        assert_eq!(dkg.neo3_address.len(), 34);

        // Verify DKLs23 Neo3Address matches neo-wallets canonical Helper derivation.
        let verify_script =
            neo_wallets::helper::Helper::signature_redeem_script(&dkg.compressed_pubkey);
        let script_hash = neo_primitives::UInt160::from(Crypto::hash160(&verify_script));
        let expected_addr = neo_wallets::helper::Helper::to_address(&script_hash, 0x35);
        assert_eq!(dkg.neo3_address, expected_addr);

        let message = b"neo-n3-threshold-consensus-payload";
        let digest = Crypto::sha256(message);

        // Every 2-of-3 subset must produce a valid Neo N3 P-256 signature.
        for (label, subset) in [
            ("1+2", [0usize, 1]),
            ("1+3", [0usize, 2]),
            ("2+3", [1usize, 2]),
        ] {
            let signers = [&dkg.parties[subset[0]], &dkg.parties[subset[1]]];
            let sig = sign_digest_with_quorum(&signers, label.as_bytes(), digest, true)
                .expect("threshold sign");
            let sig_bytes = sig.to_bytes();
            assert!(
                Secp256r1Crypto::verify(message, &sig_bytes, &dkg.compressed_pubkey)
                    .expect("verify ok"),
                "Neo Secp256r1Crypto::verify rejected subset {label}"
            );
        }
    }

    #[test]
    fn dkls23_3_of_5_and_rejects_invalid_quorum() {
        assert!(matches!(
            run_local_dkg(0, 3, b"bad"),
            Err(TssError::InvalidParameters { .. })
        ));
        assert!(matches!(
            run_local_dkg(4, 3, b"bad"),
            Err(TssError::InvalidParameters { .. })
        ));

        let dkg = run_local_dkg(3, 5, b"neo-rs-tss-3of5-test").expect("3-of-5 DKG");
        let message = b"neo-n3-3of5-governance-tx";
        let digest = Crypto::sha256(message);

        // Fewer than threshold must fail closed.
        let too_few = [&dkg.parties[0], &dkg.parties[2]];
        assert!(matches!(
            sign_digest_with_quorum(&too_few, b"short", digest, true),
            Err(TssError::InvalidQuorum(_))
        ));

        // Duplicate party must fail closed.
        let dup = [&dkg.parties[0], &dkg.parties[0], &dkg.parties[1]];
        assert!(matches!(
            sign_digest_with_quorum(&dup, b"dup", digest, true),
            Err(TssError::InvalidQuorum(_))
        ));

        // Valid 3-of-5 subset `{1, 3, 5}` signs and verifies cleanly after JSON roundtrip.
        let p0 = import_party_json(&export_party_json(&dkg.parties[0]).expect("export p0"))
            .expect("import p0");
        let p2 = import_party_json(&export_party_json(&dkg.parties[2]).expect("export p2"))
            .expect("import p2");
        let p4 = import_party_json(&export_party_json(&dkg.parties[4]).expect("export p4"))
            .expect("import p4");
        let pkg_rt = import_public_key_json(&export_public_key_json(&dkg.public_key).expect("pkg"))
            .expect("import pkg");
        assert_eq!(pkg_rt.verifying_key(), dkg.public_key.verifying_key());

        let quorum = [&p0, &p2, &p4];
        let sig =
            sign_digest_with_quorum(&quorum, b"valid-3of5", digest, true).expect("3-of-5 sign");
        assert!(
            Secp256r1Crypto::verify(message, &sig.to_bytes(), &dkg.compressed_pubkey)
                .expect("verify ok")
        );
    }
}
