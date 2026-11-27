//! Header chain verification without chain state.
//!
//! The chain starts at a trusted [`Anchor`] and accepts a header only when it
//! extends the tip under the rules `neo_ledger::validation::header` applies:
//! consecutive index, previous hash, strictly increasing timestamp, primary
//! index below the validator count, and a validator witness for the previous
//! header's `next_consensus` account.
//!
//! State roots are signed by other accounts, the validators designated for
//! `Role::StateValidator`, which the headers do not reveal; see
//! [`HeaderChain::set_state_validators`].

use neo_crypto::ECPoint;
use neo_io::{MemoryReader, Serializable};
use neo_native_contracts::create_genesis_block;
use neo_primitives::{UInt160, UInt256, Verifiable};
use neo_protocol::get_sign_data_vec;
use neo_protocol::payloads::{Header, Witness};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_smart_contract::contract::Contract;
use neo_smart_contract::helper::Helper;
use neo_smart_contract::witness_verification::{WitnessExt, verify_witness_multi_signature};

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

/// A chain of verified headers above an [`Anchor`].
#[derive(Debug, Clone)]
pub struct HeaderChain {
    settings: ProtocolSettings,
    anchor: Anchor,
    tip: Anchor,
    tip_timestamp: u64,
    /// Verified headers above the anchor, ordered by index.
    headers: Vec<Header>,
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
        let tip = Anchor::from_header(&anchor)?;
        let tip_timestamp = anchor.timestamp();
        Ok(Self {
            settings,
            anchor: tip.clone(),
            tip,
            tip_timestamp,
            headers: Vec::new(),
            state_validator_account: None,
        })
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
        let tip = Anchor::from_header(&header)?;
        self.tip_timestamp = header.timestamp();
        self.tip = tip;
        self.headers.push(header);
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
            Contract::try_create_multi_sig_redeem_script(state_validator_quorum(n), public_keys)?;
        self.state_validator_account = Some(UInt160::from_script(&script));
        Ok(())
    }

    /// Verifies the validator signature of a state root against this chain.
    ///
    /// A state root is signed by the designated state validators
    /// ([`Self::set_state_validators`]), by a BFT quorum of them (see
    /// [`state_validator_quorum`]), over the network id and the hash of the
    /// root. The root is accepted only when it lies within the chain and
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
        verify_witness(&header.witness, &tip.next_consensus, &sign_data)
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

/// The signatures `n` state validators need to sign a state root: the BFT
/// quorum `n - (n - 1) / 3`, the threshold the state service verifies.
fn state_validator_quorum(n: usize) -> usize {
    n - (n - 1) / 3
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
        Helper::parse_multi_sig_contract_full(witness.verification_script())
    {
        let required = parameters.m as usize;
        let Some(signatures) =
            Helper::parse_multi_sig_invocation(witness.invocation_script(), required)
        else {
            return Err(ChainError::InvalidSignature);
        };
        return if verify_witness_multi_signature(
            sign_data,
            account,
            required,
            &public_keys,
            &signatures,
        )? {
            Ok(())
        } else {
            Err(ChainError::InvalidSignature)
        };
    }
    match witness.verify_signature(sign_data, account) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ChainError::InvalidSignature),
        Err(_) => Err(ChainError::UnsupportedWitness),
    }
}
