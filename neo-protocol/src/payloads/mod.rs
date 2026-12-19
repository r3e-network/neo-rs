//! Normative Neo payload data and codecs, without VM or snapshot validation.

/// Block payload serialization and verification helpers.
pub mod block;
/// `Conflicts` transaction attribute payload.
pub mod conflicts;
pub mod extensible;
/// Block header payload type.
pub mod header;
/// `NotValidBefore` transaction attribute payload.
pub mod not_valid_before;
/// `NotaryAssisted` transaction attribute payload.
pub mod notary_assisted;
/// `OracleResponse` transaction attribute payload.
pub mod oracle_response;
/// Transaction signer declaration payload.
pub mod signer;
/// Transaction payload type and size constants.
pub mod transaction;
/// Tagged transaction attribute union.
pub mod transaction_attribute;

use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, IoResult};
use neo_primitives::error::{PrimitiveError, PrimitiveResult};

/// The hash preimage a payload writes with `serialize_unsigned`, or the
/// historical empty fallback (logged as a failure of `what`) when it cannot be
/// encoded.
pub(crate) fn encode_hash_data(
    what: &str,
    serialize_unsigned: impl FnOnce(&mut BinaryWriter) -> IoResult<()>,
) -> Vec<u8> {
    let mut writer = BinaryWriter::new();
    match serialize_unsigned(&mut writer) {
        Ok(()) => writer.into_bytes(),
        Err(err) => {
            tracing::error!("Failed to serialize {what} unsigned data: {err}");
            Vec::new()
        }
    }
}

/// The hash of a payload as a primitive-level result; an encoding failure is
/// reported as invalid data.
pub(crate) fn codec_hash(hash: IoResult<UInt256>) -> PrimitiveResult<UInt256> {
    hash.map_err(|err| PrimitiveError::invalid_data(format!("Codec error: {err}")))
}

/// The bytes a `serialize` closure writes to a fresh writer; wire errors are
/// preserved.
pub(crate) fn encode_bytes(
    serialize: impl FnOnce(&mut BinaryWriter) -> IoResult<()>,
) -> IoResult<Vec<u8>> {
    let mut writer = BinaryWriter::new();
    serialize(&mut writer)?;
    Ok(writer.into_bytes())
}

/// The single-SHA256 hash of the unsigned preimage returned by `compute`,
/// unless `cache` already holds it. The caller owns the cache write-back, so
/// mutex-guarded caches and fail-soft accessors stay in control of it.
pub(crate) fn cached_sha256(
    cache: Option<UInt256>,
    compute: impl FnOnce() -> IoResult<Vec<u8>>,
) -> IoResult<UInt256> {
    match cache {
        Some(hash) => Ok(hash),
        None => Ok(UInt256::from(Crypto::sha256(&compute()?))),
    }
}

/// The `script` of the single `witness` of a payload; any index but `0` selects
/// none.
pub(crate) fn single_witness_script(
    witness: &Witness,
    index: usize,
    script: fn(&Witness) -> &[u8],
) -> &[u8] {
    if index == 0 { script(witness) } else { &[] }
}

/// The canonical protocol witness type.
pub mod witness {
    pub use crate::witness::{Witness, WitnessData};
}
/// The primitive oracle response code authority.
pub mod oracle_response_code {
    pub use neo_primitives::OracleResponseCode;
}

pub use crate::witness::Witness;
pub use block::Block;
pub use conflicts::Conflicts;
pub use extensible::Extensible;
pub use header::Header;
pub use neo_primitives::{
    Inventory, InventoryType, OracleResponseCode, TransactionAttributeType, WitnessCondition,
    WitnessRule, WitnessRuleAction, WitnessScope,
};
pub use not_valid_before::NotValidBefore;
pub use notary_assisted::NotaryAssisted;
pub use oracle_response::{OracleResponse, get_fixed_script};
pub use signer::{MAX_SIGNER_SUBITEMS, Signer};
pub use transaction::Transaction;
pub use transaction_attribute::TransactionAttribute;
