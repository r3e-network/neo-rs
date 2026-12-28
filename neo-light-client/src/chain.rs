//! Header chain verification without chain state.
//!
//! The chain starts at a trusted [`Anchor`] and accepts a header only when it
//! extends the tip under the rules `neo_execution::ledger::validation::header` applies:
//! consecutive index, previous hash, strictly increasing timestamp, primary
//! index below the validator count, and a validator witness for the previous
//! header's `next_consensus` account.
//!
//! State roots are signed by other accounts, the validators designated for
//! `Role::StateValidator`, which the headers do not reveal; see
//! [`HeaderChain::set_state_validators`].

use neo_cryptography::ECPoint;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::consensus::required_signatures;
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::contract_scripts::{
    Contract, create_genesis_block, parse_multi_sig_contract_full, parse_multi_sig_invocation,
    verify_multi_sig_signatures, verify_witness_signature,
};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::{Header, Witness};
use neo_protocol::protocol_settings::ProtocolSettings;

use crate::error::ChainError;
use crate::state::StateRoot;

/// A trusted point of the chain: a block whose hash and `next_consensus` are
/// taken as given.
///
/// The light client verifies every header after the anchor, but nothing before
/// it, so an anchor must come from the node software itself (the genesis block)
/// or from a source the user trusts (a checkpoint).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    /// Height of the anchor block.
    pub index: u32,
    /// Hash of the anchor block.
    pub hash: UInt256,
    /// Validator account that signs the block after the anchor.
    pub next_consensus: UInt160,
}

impl Anchor {
    /// The anchor formed by a trusted header.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::Io`] when the header cannot be serialized for
    /// hashing.
    pub fn from_header(header: &Header) -> Result<Self, ChainError> {
        Ok(Self {
            index: header.index(),
            hash: Verifiable::hash(header)?,
            next_consensus: *header.next_consensus(),
        })
    }
}

/// Default maximum number of verified headers retained in memory.
pub const DEFAULT_MAX_HEADERS: usize = 65_536;

/// A chain of verified headers above an [`Anchor`].
#[derive(Debug, Clone)]
pub struct HeaderChain {
    settings: ProtocolSettings,
    anchor: Anchor,
    tip: Anchor,
    tip_timestamp: u64,
    /// Header version of the current tip (`0` or `1`; transitions `0 -> 1` are one-way).
    tip_version: u32,
    /// `next_consensus` of the header immediately preceding `tip` (`prev_prev`), when known.
    prev_next_consensus: Option<UInt160>,
    /// Most recently verified version-1 committee verification script, keyed by its script hash.
    cached_v1_verification_script: Option<(UInt160, Vec<u8>)>,
    /// Verified headers above the anchor, ordered by index.
    headers: Vec<Header>,
    /// Maximum headers retained in memory before advancing `anchor`.
    max_headers: usize,
    /// The multisig account of the designated state validators; `None` until
    /// [`Self::set_state_validators`].
    state_validator_account: Option<UInt160>,
}

impl HeaderChain {
    /// Starts the chain at the genesis block of `settings`.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::Io`] when the genesis header cannot be hashed.
    pub fn genesis(settings: &ProtocolSettings) -> Result<Self, ChainError> {
        Self::new(create_genesis_block(settings).header, settings.clone())
    }

    /// Starts the chain at the trusted header `anchor`.
    ///
    /// The anchor header itself is not verified; see [`Anchor`].
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::Io`] when the anchor header cannot be hashed.
    pub fn new(anchor: Header, settings: ProtocolSettings) -> Result<Self, ChainError> {
        if anchor.version() > 1 {
            return Err(ChainError::UnsupportedVersion {
                actual: anchor.version(),
            });
        }
        let tip = Anchor::from_header(&anchor)?;
        let tip_timestamp = anchor.timestamp();
        let tip_version = anchor.version();
        let cached_v1_verification_script =
            if tip_version == 1 && !anchor.witness.verification_script().is_empty() {
                let script = anchor.witness.verification_script();
                (anchor.witness.script_hash() == tip.next_consensus)
                    .then(|| (tip.next_consensus, script.to_vec()))
            } else {
                None
            };
        Ok(Self {
            settings,
            anchor: tip.clone(),
            tip,
            tip_timestamp,
            tip_version,
            prev_next_consensus: None,
            cached_v1_verification_script,
            headers: Vec::new(),
            max_headers: DEFAULT_MAX_HEADERS,
            state_validator_account: None,
        })
    }

    /// Starts the chain at a trusted version-1 checkpoint `anchor` together with
    /// the committee's multi-signature `verification_script` matching
    /// `anchor.next_consensus`.
    ///
    /// Required for post-Iara v1 checkpoints whose own witness omits
    /// `verification_script` (Neo v3.11.6 PR #4874), so subsequent headers with
    /// omitted verification scripts can be verified cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::UnsupportedWitness`] when `verification_script` is
    /// empty or its script hash does not equal `anchor.next_consensus`.
    pub fn with_committee_script(
        anchor: Header,
        settings: ProtocolSettings,
        verification_script: Vec<u8>,
    ) -> Result<Self, ChainError> {
        let mut chain = Self::new(anchor, settings)?;
        if verification_script.is_empty()
            || UInt160::from_script(&verification_script) != chain.tip.next_consensus
        {
            return Err(ChainError::UnsupportedWitness);
        }
        chain.cached_v1_verification_script = Some((chain.tip.next_consensus, verification_script));
        Ok(chain)
    }

    /// Sets the maximum number of verified headers retained in memory.
    #[must_use]
    pub fn with_max_headers(mut self, max_headers: usize) -> Self {
        self.max_headers = max_headers.max(1);
        let _ = self.prune_excess();
        self
    }

    /// Prunes verified headers strictly below `height` by advancing `anchor`.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::Io`] if hashing the new anchor fails.
    pub fn prune_below(&mut self, height: u32) -> Result<(), ChainError> {
        let drop_count = height
            .saturating_sub(self.anchor.index.saturating_add(1))
            .min(self.headers.len() as u32) as usize;
        if drop_count > 0 {
            let new_anchor = Anchor::from_header(&self.headers[drop_count - 1])?;
            self.anchor = new_anchor;
            self.headers.drain(..drop_count);
        }
        Ok(())
    }

    fn prune_excess(&mut self) -> Result<(), ChainError> {
        if self.headers.len() > self.max_headers {
            let drop_count = self.headers.len() - self.max_headers;
            let new_anchor = Anchor::from_header(&self.headers[drop_count - 1])?;
            self.anchor = new_anchor;
            self.headers.drain(..drop_count);
        }
        Ok(())
    }

    /// The settings the chain verifies under.
    #[must_use]
    pub const fn settings(&self) -> &ProtocolSettings {
        &self.settings
    }

    /// The trusted point the chain started from.
    #[must_use]
    pub const fn anchor(&self) -> &Anchor {
        &self.anchor
    }

    /// The last verified header, or the anchor when none was added yet.
    #[must_use]
    pub const fn tip(&self) -> &Anchor {
        &self.tip
    }

    /// A verified header by index; the anchor header is not kept.
    #[must_use]
    pub fn header(&self, index: u32) -> Option<&Header> {
        let offset = index.checked_sub(self.anchor.index)?;
        let offset = offset.checked_sub(1)?;
        self.headers.get(offset as usize)
    }

    /// Verifies `header` as the successor of the tip and makes it the new tip.
    ///
    /// # Errors
    ///
    /// Returns the first [`ChainError`] rule the header violates. The chain is
    /// left unchanged.
    pub fn add_header(&mut self, header: Header) -> Result<(), ChainError> {
        self.verify_after_tip(&header)?;
        let old_tip_next_consensus = self.tip.next_consensus;
        let tip = Anchor::from_header(&header)?;
        if header.version() == 1 && !header.witness.verification_script().is_empty() {
            self.cached_v1_verification_script = Some((
                old_tip_next_consensus,
                header.witness.verification_script().to_vec(),
            ));
        }
        self.prev_next_consensus = Some(old_tip_next_consensus);
        self.tip_version = header.version();
        self.tip_timestamp = header.timestamp();
        self.tip = tip;
        self.headers.push(header);
        self.prune_excess()?;
        Ok(())
    }

    /// Names the validators that sign state roots: the public keys designated
    /// for `Role::StateValidator` at the anchor height
    /// (`RoleManagement.getDesignatedByRole`).
    ///
    /// They are governance state, which the headers do not reveal, so they
    /// come from the same source as the anchor and are trusted like it. A
    /// chain without them verifies headers only.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::MissingStateValidators`] for an empty list.
    pub fn set_state_validators(&mut self, public_keys: &[ECPoint]) -> Result<(), ChainError> {
        let n = public_keys.len();
        if n == 0 {
            return Err(ChainError::MissingStateValidators);
        }
        let script =
            Contract::try_create_multi_sig_redeem_script(required_signatures(n), public_keys)
                .map_err(ChainError::Crypto)?;
        self.state_validator_account = Some(UInt160::from_script(&script));
        Ok(())
    }

    /// Verifies the validator signature of a state root against this chain.
    ///
    /// A state root is signed by the designated state validators
    /// ([`Self::set_state_validators`]), by the dBFT quorum of them (see
    /// [`neo_primitives::consensus::required_signatures`]), over the network id
    /// and the hash of the root. The root is accepted only when it lies within the chain and
    /// carries that signature, so a peer cannot pass off a root of its own
    /// making as the state of a block.
    ///
    /// # Errors
    ///
    /// Returns [`ChainError::StateRootOutsideChain`] for a root below the anchor
    /// or above the tip, [`ChainError::MissingStateRootWitness`] for a root the
    /// validators have not signed yet, [`ChainError::MissingStateValidators`]
    /// while the state validators are not named, and the witness errors of
    /// [`Self::add_header`] for a signature that does not verify.
    pub fn verify_state_root(&self, root: &StateRoot) -> Result<(), ChainError> {
        if root.version != 0 {
            return Err(ChainError::UnsupportedVersion {
                actual: u32::from(root.version),
            });
        }
        let lowest = self.anchor.index;
        let highest = self.tip.index;
        if root.index < lowest || root.index > highest {
            return Err(ChainError::StateRootOutsideChain {
                lowest,
                highest,
                actual: root.index,
            });
        }
        let Some(witness) = root.witness.as_ref() else {
            return Err(ChainError::MissingStateRootWitness);
        };
        let Some(account) = self.state_validator_account.as_ref() else {
            return Err(ChainError::MissingStateValidators);
        };
        let mut sign_data = self.settings.network.to_le_bytes().to_vec();
        sign_data.extend(root.hash().as_bytes());
        verify_witness(witness, account, &sign_data)
    }

    fn verify_after_tip(&self, header: &Header) -> Result<(), ChainError> {
        if header.version() > 1 {
            return Err(ChainError::UnsupportedVersion {
                actual: header.version(),
            });
        }
        if header.version() < self.tip_version {
            return Err(ChainError::VersionDowngrade {
                tip: self.tip_version,
                actual: header.version(),
            });
        }
        let tip = &self.tip;
        if header.primary_index() as i32 >= self.settings.validators_count {
            return Err(ChainError::InvalidPrimaryIndex {
                actual: header.primary_index(),
                validators: self.settings.validators_count,
            });
        }
        if tip.index.checked_add(1) != Some(header.index()) {
            return Err(ChainError::NonConsecutiveIndex {
                tip: tip.index,
                actual: header.index(),
            });
        }
        if *header.prev_hash() != tip.hash {
            return Err(ChainError::PreviousHashMismatch);
        }
        if header.timestamp() <= self.tip_timestamp {
            return Err(ChainError::NonIncreasingTimestamp {
                tip: self.tip_timestamp,
                actual: header.timestamp(),
            });
        }
        let sign_data = get_sign_data_vec(header, self.settings.network)?;
        if header.version() == 0 {
            return verify_witness(&header.witness, &tip.next_consensus, &sign_data);
        }

        // Neo v3.11.6 (`Header.VerifyWitness`, PR #4874): version-1 headers carry the
        // verification script on the 0 -> 1 transition and whenever `next_consensus` changed
        // at the predecessor, and must omit it otherwise.
        let carries_the_script = if self.tip_version == 0 {
            Some(true)
        } else {
            self.prev_next_consensus
                .map(|prev_prev| prev_prev != tip.next_consensus)
        };
        let is_empty_script = header.witness.verification_script().is_empty();
        match (carries_the_script, is_empty_script) {
            (Some(true), true) | (Some(false), false) => Err(ChainError::UnsupportedWitness),
            (Some(true) | None, false) => {
                verify_witness(&header.witness, &tip.next_consensus, &sign_data)
            }
            (Some(false) | None, true) => {
                let Some((cached_hash, script)) = self.cached_v1_verification_script.as_ref()
                else {
                    return Err(ChainError::UnsupportedWitness);
                };
                if *cached_hash != tip.next_consensus {
                    return Err(ChainError::UnsupportedWitness);
                }
                let synthetic = Witness::new_with_scripts(
                    header.witness.invocation_script().to_vec(),
                    script.clone(),
                );
                verify_witness(&synthetic, &tip.next_consensus, &sign_data)
            }
        }
    }
}

/// Parses a header from its wire form (`getblockheader` with `verbose = false`).
///
/// # Errors
///
/// Returns [`ChainError::Io`] for malformed input and [`ChainError::TrailingBytes`]
/// when bytes follow the header.
pub fn decode_header(bytes: &[u8]) -> Result<Header, ChainError> {
    let mut reader = MemoryReader::new(bytes);
    let header = Header::deserialize(&mut reader)?;
    if reader.position() != bytes.len() {
        return Err(ChainError::TrailingBytes);
    }
    Ok(header)
}

/// Checks that `witness` is a valid signature or multisig witness of `account`
/// over `sign_data`, using the same quick paths as `neo-ledger`.
fn verify_witness(
    witness: &Witness,
    account: &UInt160,
    sign_data: &[u8],
) -> Result<(), ChainError> {
    if witness.script_hash() != *account {
        return Err(ChainError::UnexpectedWitnessAccount);
    }
    if let Some((parameters, public_keys)) =
        parse_multi_sig_contract_full(witness.verification_script())
    {
        let required = parameters.m as usize;
        let Some(signatures) = parse_multi_sig_invocation(witness.invocation_script(), required)
        else {
            return Err(ChainError::InvalidSignature);
        };
        return if verify_multi_sig_signatures(
            sign_data,
            account,
            required,
            &public_keys,
            &signatures,
        )
        .map_err(ChainError::Crypto)?
        {
            Ok(())
        } else {
            Err(ChainError::InvalidSignature)
        };
    }
    match verify_witness_signature(witness, sign_data, account) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ChainError::InvalidSignature),
        Err(_) => Err(ChainError::UnsupportedWitness),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Secp256r1Crypto;
    use neo_vm::{OpCode, ScriptBuilder};

    #[test]
    fn test_noncanon_multisig_witness() {
        let sk1 = [0x11u8; 32];
        let sk2 = [0x22u8; 32];
        let pk1 = Secp256r1Crypto::derive_public_key(&sk1).unwrap();
        let pk2 = Secp256r1Crypto::derive_public_key(&sk2).unwrap();
        let (low_pk, low_sk, high_pk, high_sk) = if pk1 < pk2 {
            (pk1, sk1, pk2, sk2)
        } else {
            (pk2, sk2, pk1, sk1)
        };
        // Non-minimal PUSHINT8 for m=2 and n=2, plus unsorted key order [high, low].
        let mut script = vec![OpCode::PUSHINT8.byte(), 2];
        script.push(OpCode::PUSHDATA1.byte());
        script.push(33);
        script.extend_from_slice(&high_pk);
        script.push(OpCode::PUSHDATA1.byte());
        script.push(33);
        script.extend_from_slice(&low_pk);
        script.push(OpCode::PUSHINT8.byte());
        script.push(2);
        script.push(OpCode::SYSCALL.byte());
        script.extend_from_slice(&neo_protocol::contract_scripts::check_multisig_hash());

        let account = UInt160::from_script(&script);
        let msg = b"light-witness";
        let sig_high = Secp256r1Crypto::sign(msg, &high_sk).unwrap();
        let sig_low = Secp256r1Crypto::sign(msg, &low_sk).unwrap();
        let mut inv = ScriptBuilder::new();
        inv.emit_push(&sig_high);
        inv.emit_push(&sig_low);
        let witness = Witness::new_with_scripts(inv.to_array(), script);
        assert!(verify_witness(&witness, &account, msg).is_ok());
    }

    #[test]
    fn test_state_root_nonzero_version_rejected() {
        let settings = ProtocolSettings::default_settings();
        let chain = HeaderChain::genesis(&settings).unwrap();
        let root = StateRoot::new(1, 0, UInt256::zero(), None);
        assert!(matches!(
            chain.verify_state_root(&root),
            Err(ChainError::UnsupportedVersion { actual: 1 })
        ));
    }
}
