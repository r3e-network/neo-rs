//! Ledger contract state types and serialization helpers.
//!
//! Migrated from `neo-core/src/smart_contract/native/ledger_contract/state.rs`.
//!
//! Import adaptation:
//! - `crate::UInt256` → `neo_primitives::UInt256`
//! - `crate::error::{CoreError, CoreResult}` → `crate::error::{CoreError, CoreResult}`
//! - `crate::neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable}` → `neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable}`
//! - `crate::network::p2p::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction}` → `neo_protocol::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction}`
//! - `crate::smart_contract::application_engine::execution_state::*` → `crate::application_engine::execution_state::*`
//! - `crate::smart_contract::native::{hash_index_state::HashIndexState, trimmed_block::TrimmedBlock}` → `crate::native::{hash_index_state::HashIndexState, trimmed_block::TrimmedBlock}`

pub use crate::application_engine::execution_state::{
    LedgerTransactionStates, PersistedTransactionState,
};
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::native::{hash_index_state::HashIndexState, trimmed_block::TrimmedBlock};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use neo_protocol::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction};
use neo_vm::VmState as VMState;

const RECORD_KIND_TRANSACTION: u8 = 0x01;
const RECORD_KIND_CONFLICT_STUB: u8 = 0x02;
/// Hash-only presence record for transactions below the compact ledger's traceable window.
pub(crate) const RECORD_KIND_HASH_ONLY: u8 = 0x03;
const STACK_ITEM_INTEGER: u8 = 0x21;
const STACK_ITEM_BYTE_STRING: u8 = 0x28;
const STACK_ITEM_STRUCT: u8 = 0x41;

fn write_serialized_u32_bigint(out: &mut Vec<u8>, value: u32) {
    out.push(STACK_ITEM_INTEGER);
    if value == 0 {
        out.push(0);
        return;
    }
    let raw = value.to_le_bytes();
    let sig_len = 4 - (value.leading_zeros() as usize / 8);
    let need_sign_pad = (raw[sig_len - 1] & 0x80) != 0;
    let total_len = sig_len + usize::from(need_sign_pad);
    out.push(total_len as u8);
    out.extend_from_slice(&raw[..sig_len]);
    if need_sign_pad {
        out.push(0);
    }
}

fn read_var_int_slice(bytes: &[u8], pos: &mut usize) -> Option<usize> {
    let tag = *bytes.get(*pos)?;
    *pos += 1;
    match tag {
        0xFD => {
            let slice = bytes.get(*pos..*pos + 2)?;
            *pos += 2;
            Some(u16::from_le_bytes([slice[0], slice[1]]) as usize)
        }
        0xFE => {
            let slice = bytes.get(*pos..*pos + 4)?;
            *pos += 4;
            Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize)
        }
        0xFF => {
            let slice = bytes.get(*pos..*pos + 8)?;
            *pos += 8;
            usize::try_from(u64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]))
            .ok()
        }
        n => Some(n as usize),
    }
}

fn read_serialized_u32_bigint(bytes: &[u8], pos: &mut usize) -> Result<u32> {
    if bytes.get(*pos).copied() != Some(STACK_ITEM_INTEGER) {
        return Err(Error::invalid_data(
            "expected StackItem::Integer tag in LedgerContract record",
        ));
    }
    *pos += 1;
    let len = read_var_int_slice(bytes, pos)
        .ok_or_else(|| Error::invalid_data("truncated StackItem::Integer length"))?;
    if len > 32 {
        return Err(Error::invalid_data("StackItem::Integer exceeds 32 bytes"));
    }
    let end = pos
        .checked_add(len)
        .ok_or_else(|| Error::invalid_data("integer slice overflow"))?;
    let int_bytes = bytes
        .get(*pos..end)
        .ok_or_else(|| Error::invalid_data("truncated StackItem::Integer payload"))?;
    *pos = end;

    if int_bytes.is_empty() {
        return Ok(0);
    }
    if (int_bytes[len - 1] & 0x80) != 0 {
        return Err(Error::invalid_data(
            "negative integer not valid for u32 ledger field",
        ));
    }
    let mut significant_len = len;
    while significant_len > 0 && int_bytes[significant_len - 1] == 0 {
        significant_len -= 1;
    }
    if significant_len > 4 {
        return Err(Error::invalid_data("u32 ledger field exceeds u32::MAX"));
    }
    let mut buf = [0u8; 4];
    buf[..significant_len].copy_from_slice(&int_bytes[..significant_len]);
    Ok(u32::from_le_bytes(buf))
}

fn skip_serialized_integer(bytes: &[u8], pos: &mut usize) -> Option<()> {
    if bytes.get(*pos).copied() != Some(STACK_ITEM_INTEGER) {
        return None;
    }
    *pos += 1;
    let len = read_var_int_slice(bytes, pos)?;
    if len > 32 {
        return None;
    }
    let end = pos.checked_add(len)?;
    if end > bytes.len() {
        return None;
    }
    *pos = end;
    Some(())
}

fn canonical_tx_record_vm_state_offset(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 4 || bytes[0] != STACK_ITEM_STRUCT || bytes[1] != 0x03 {
        return None;
    }
    let mut pos = 2usize;
    skip_serialized_integer(bytes, &mut pos)?;
    if bytes.get(pos).copied() != Some(STACK_ITEM_BYTE_STRING) {
        return None;
    }
    pos += 1;
    let tx_len = read_var_int_slice(bytes, &mut pos)?;
    if tx_len > MAX_TRANSACTION_SIZE {
        return None;
    }
    pos = pos.checked_add(tx_len)?;
    let vm_state_offset = pos;
    skip_serialized_integer(bytes, &mut pos)?;
    if pos != bytes.len() {
        return None;
    }
    Some(vm_state_offset)
}

fn encode_u8_bigint_stack(value: u8, buf: &mut [u8; 3]) -> usize {
    buf[0] = STACK_ITEM_INTEGER;
    if value == 0 {
        buf[1] = 0;
        return 2;
    }
    // Every VMState byte (1, 2, 4) has high bit clear, and we handle >= 0x80 safely too.
    if value < 0x80 {
        buf[1] = 1;
        buf[2] = value;
        3
    } else {
        unreachable!("VMState raw values fit in 7-bit signed positive byte");
    }
}

#[derive(Clone)]
pub(super) enum TransactionStateRecord<T = PersistedTransactionState> {
    Full(T),
    ConflictStub { block_index: u32 },
    HashOnly { block_index: u32 },
}

pub(super) fn serialize_trimmed_block(trimmed: &TrimmedBlock) -> Result<Vec<u8>> {
    let mut writer = BinaryWriter::with_capacity(144 + trimmed.hashes.len().saturating_mul(32));
    <TrimmedBlock as Serializable>::serialize(trimmed, &mut writer)
        .map_err(|e| Error::serialization(e.to_string()))?;
    Ok(writer.into_bytes())
}

pub(super) fn serialize_payload_trimmed_block(
    header: &neo_protocol::payloads::Header,
    tx_hashes: &[UInt256],
) -> Result<Vec<u8>> {
    if tx_hashes.len() > u16::MAX as usize {
        return Err(Error::serialization(
            "trimmed block exceeds max transaction count".to_string(),
        ));
    }
    let mut writer =
        BinaryWriter::with_capacity(header.size() + 3 + tx_hashes.len().saturating_mul(32));
    <neo_protocol::payloads::Header as Serializable>::serialize(header, &mut writer)
        .map_err(|e| Error::serialization(e.to_string()))?;
    writer
        .write_var_uint(tx_hashes.len() as u64)
        .map_err(|e| Error::serialization(e.to_string()))?;
    for hash in tx_hashes {
        writer
            .write_bytes(hash.as_ref())
            .map_err(|e| Error::serialization(e.to_string()))?;
    }
    Ok(writer.into_bytes())
}

pub(super) fn deserialize_trimmed_block(bytes: &[u8]) -> Result<TrimmedBlock> {
    let mut reader = MemoryReader::new(bytes);
    <TrimmedBlock as Serializable>::deserialize(&mut reader)
        .map_err(|e| Error::serialization(e.to_string()))
}

pub(super) fn serialize_transaction_state_direct(
    tx: &Transaction,
    block_index: u32,
    vm_state_raw: u8,
) -> Result<Vec<u8>> {
    // C# parity: TransactionState.ToStackItem() -> BinarySerializer(Struct[BlockIndex, txBytes, vmState]).
    // Serialize the canonical wire transaction directly into the final buffer after reserving the
    // predicted VarInt width; only if a deserialized non-canonical tx crossed a VarInt boundary do
    // we shift the payload bytes in-place.
    let est_tx_len = tx.size();
    let est_var_len = if est_tx_len < 0xFD {
        1
    } else if est_tx_len <= 0xFFFF {
        3
    } else {
        5
    };
    let mut out = Vec::with_capacity(2 + 7 + 1 + est_var_len + est_tx_len + 3);
    out.push(STACK_ITEM_STRUCT);
    out.push(0x03);
    write_serialized_u32_bigint(&mut out, block_index);
    out.push(STACK_ITEM_BYTE_STRING);
    let var_pos = out.len();
    out.resize(var_pos + est_var_len, 0);
    let tx_start = out.len();
    tx.serialize_wire_into(&mut out)
        .map_err(|e| Error::serialization(e.to_string()))?;
    let actual_len = out.len() - tx_start;
    let actual_var_len = if actual_len < 0xFD {
        1
    } else if actual_len <= 0xFFFF {
        3
    } else {
        5
    };
    if actual_var_len != est_var_len {
        let old_len = out.len();
        if actual_var_len > est_var_len {
            let grow = actual_var_len - est_var_len;
            out.resize(old_len + grow, 0);
            out.copy_within(tx_start..old_len, tx_start + grow);
        } else {
            let shrink = est_var_len - actual_var_len;
            out.copy_within(tx_start..old_len, tx_start - shrink);
            out.truncate(old_len - shrink);
        }
    }
    match actual_var_len {
        1 => out[var_pos] = actual_len as u8,
        3 => {
            out[var_pos] = 0xFD;
            out[var_pos + 1..var_pos + 3].copy_from_slice(&(actual_len as u16).to_le_bytes());
        }
        _ => {
            out[var_pos] = 0xFE;
            out[var_pos + 1..var_pos + 5].copy_from_slice(&(actual_len as u32).to_le_bytes());
        }
    }
    write_serialized_u32_bigint(&mut out, u32::from(vm_state_raw));
    Ok(out)
}

/// The fixed-width compact record fits directly in an inline storage item.
pub(super) const fn hash_only_record_bytes(block_index: u32) -> [u8; 5] {
    let [b0, b1, b2, b3] = block_index.to_le_bytes();
    [RECORD_KIND_HASH_ONLY, b0, b1, b2, b3]
}

pub(super) fn serialize_transaction_record(record: &TransactionStateRecord) -> Result<Vec<u8>> {
    match record {
        TransactionStateRecord::Full(state) => serialize_transaction_state_direct(
            state.transaction(),
            state.block_index(),
            state.vm_state_raw(),
        ),
        TransactionStateRecord::ConflictStub { block_index } => {
            // C# parity: TransactionState conflict stub -> BinarySerializer(Struct[BlockIndex]).
            let mut out = Vec::with_capacity(9);
            out.push(STACK_ITEM_STRUCT);
            out.push(0x01);
            write_serialized_u32_bigint(&mut out, *block_index);
            Ok(out)
        }
        TransactionStateRecord::HashOnly { block_index } => {
            Ok(hash_only_record_bytes(*block_index).to_vec())
        }
    }
}

/// Outcome of an in-place VM-state patch on a stored transaction record.
pub(super) enum TransactionVmStatePatch {
    /// The VM-state byte was modified in place.
    Patched,
    /// The VM-state byte already matched the requested state.
    Unchanged,
    /// The payload cannot be modified in place; caller must fall back.
    Fallback,
}

/// Attempts to patch the VM-state item of a stored transaction record in place,
/// avoiding a full record decode/re-encode copy even when the `HF_Huyao` BigInt
/// tail grows from 2 bytes (`VMState::NONE`) to 3 bytes (`VMState::HALT`/`FAULT`).
#[inline]
pub(super) fn patch_transaction_record_vm_state_in_place(
    bytes: &mut Vec<u8>,
    vm_state: VMState,
) -> TransactionVmStatePatch {
    if bytes.first().copied() == Some(STACK_ITEM_STRUCT) {
        let Some(offset) = canonical_tx_record_vm_state_offset(bytes) else {
            return TransactionVmStatePatch::Fallback;
        };
        let mut encoded = [0u8; 3];
        let encoded_len = encode_u8_bigint_stack(vm_state.to_byte(), &mut encoded);
        let tail = &bytes[offset..];
        if tail == &encoded[..encoded_len] {
            return TransactionVmStatePatch::Unchanged;
        }
        if tail.len() == encoded_len {
            bytes[offset..].copy_from_slice(&encoded[..encoded_len]);
            return TransactionVmStatePatch::Patched;
        }
        // `serialize_transaction_state_direct` reserves +3 bytes for the VM-state tail,
        // so growing from 2 bytes (`NONE`) to 3 bytes (`HALT`/`FAULT`) happens in-place
        // with zero reallocation and a single DataCache write lock.
        bytes.truncate(offset);
        bytes.extend_from_slice(&encoded[..encoded_len]);
        return TransactionVmStatePatch::Patched;
    }

    if bytes.len() < 6 || bytes[0] != RECORD_KIND_TRANSACTION {
        return TransactionVmStatePatch::Fallback;
    }
    let next_byte = vm_state.to_byte();
    if bytes[5] == next_byte {
        return TransactionVmStatePatch::Unchanged;
    }
    bytes[5] = next_byte;
    TransactionVmStatePatch::Patched
}

/// Fast VM-state patch for a canonical `TransactionState` or legacy transaction record.
///
/// Returns `Some(None)` when the stored VM state already equals `vm_state`, `Some(Some(patched))`
/// when only the VM-state tail changed, or `None` when the record is a conflict stub or
/// unrecognized payload.
#[inline]
pub(super) fn patch_transaction_record_vm_state(
    bytes: &[u8],
    vm_state: VMState,
) -> Option<Option<Vec<u8>>> {
    if bytes.first().copied() == Some(STACK_ITEM_STRUCT) {
        let offset = canonical_tx_record_vm_state_offset(bytes)?;
        let mut encoded = [0u8; 3];
        let encoded_len = encode_u8_bigint_stack(vm_state.to_byte(), &mut encoded);
        if bytes[offset..] == encoded[..encoded_len] {
            return Some(None);
        }
        let mut patched = Vec::with_capacity(offset + encoded_len);
        patched.extend_from_slice(&bytes[..offset]);
        patched.extend_from_slice(&encoded[..encoded_len]);
        return Some(Some(patched));
    }

    if bytes.len() < 6 || bytes[0] != RECORD_KIND_TRANSACTION {
        return None;
    }
    let next_byte = vm_state.to_byte();
    if bytes[5] == next_byte {
        return Some(None);
    }
    let mut patched = bytes.to_vec();
    patched[5] = next_byte;
    Some(Some(patched))
}

pub(super) fn deserialize_transaction_record(bytes: &[u8]) -> Result<TransactionStateRecord> {
    read_transaction_record(bytes, |block_index, vm_state, tx_bytes| {
        let mut tx_reader = MemoryReader::new(tx_bytes);
        let tx = <Transaction as Serializable>::deserialize(&mut tx_reader)
            .map_err(|e| Error::serialization(e.to_string()))?;
        Ok(PersistedTransactionState::from_owned(
            tx,
            block_index,
            VMState::from_byte(vm_state),
        ))
    })
}

// Parse the canonical and legacy record envelopes in one place. Metadata-only
// readers borrow the transaction bytes without materializing a Transaction.
fn read_transaction_record<T>(
    bytes: &[u8],
    full: impl FnOnce(u32, u8, &[u8]) -> Result<T>,
) -> Result<TransactionStateRecord<T>> {
    if bytes.is_empty() {
        return Err(Error::invalid_data(
            "transaction state record payload is empty",
        ));
    }

    if bytes[0] == STACK_ITEM_STRUCT {
        let field_count = *bytes
            .get(1)
            .ok_or_else(|| Error::invalid_data("truncated TransactionState struct header"))?;
        let mut pos = 2usize;
        let block_index = read_serialized_u32_bigint(bytes, &mut pos)?;
        return match field_count {
            1 => {
                if pos != bytes.len() {
                    return Err(Error::invalid_data(
                        "trailing bytes in TransactionState conflict record",
                    ));
                }
                Ok(TransactionStateRecord::ConflictStub { block_index })
            }
            3 => {
                if bytes.get(pos).copied() != Some(STACK_ITEM_BYTE_STRING) {
                    return Err(Error::invalid_data(
                        "expected ByteString transaction field in TransactionState",
                    ));
                }
                pos += 1;
                let tx_len = read_var_int_slice(bytes, &mut pos).ok_or_else(|| {
                    Error::invalid_data("truncated TransactionState transaction length")
                })?;
                if tx_len > MAX_TRANSACTION_SIZE {
                    return Err(Error::invalid_data(
                        "TransactionState payload exceeds MAX_TRANSACTION_SIZE",
                    ));
                }
                let tx_end = pos.checked_add(tx_len).ok_or_else(|| {
                    Error::invalid_data("TransactionState transaction slice overflow")
                })?;
                let tx_bytes = bytes.get(pos..tx_end).ok_or_else(|| {
                    Error::invalid_data("truncated TransactionState transaction bytes")
                })?;
                pos = tx_end;
                let vm_state_u32 = read_serialized_u32_bigint(bytes, &mut pos)?;
                let vm_state = u8::try_from(vm_state_u32)
                    .map_err(|_| Error::invalid_data("TransactionState vm_state out of range"))?;
                if pos != bytes.len() {
                    return Err(Error::invalid_data(
                        "trailing bytes in TransactionState full record",
                    ));
                }
                Ok(TransactionStateRecord::Full(full(
                    block_index,
                    vm_state,
                    tx_bytes,
                )?))
            }
            _ => Err(Error::invalid_data(
                "unexpected TransactionState struct field count",
            )),
        };
    }

    let mut reader = MemoryReader::new(bytes);
    let kind = reader
        .read_u8()
        .map_err(|e| Error::invalid_data(format!("invalid record kind: {e}")))?;

    match kind {
        RECORD_KIND_TRANSACTION => {
            let block_index = reader
                .read_u32()
                .map_err(|e| Error::invalid_data(format!("invalid block index: {e}")))?;
            let vm_state = reader
                .read_u8()
                .map_err(|e| Error::invalid_data(format!("invalid vm state: {e}")))?;
            let tx_bytes = reader
                .read_var_memory(MAX_TRANSACTION_SIZE)
                .map_err(|e| Error::invalid_data(format!("invalid transaction bytes: {e}")))?;
            Ok(TransactionStateRecord::Full(full(
                block_index,
                vm_state,
                tx_bytes,
            )?))
        }
        RECORD_KIND_CONFLICT_STUB => {
            let block_index = reader
                .read_u32()
                .map_err(|e| Error::invalid_data(format!("invalid conflict block index: {e}")))?;
            Ok(TransactionStateRecord::ConflictStub { block_index })
        }
        RECORD_KIND_HASH_ONLY => {
            let block_index = reader
                .read_u32()
                .map_err(|e| Error::invalid_data(format!("invalid hash-only block index: {e}")))?;
            if reader.remaining() != 0 {
                return Err(Error::invalid_data(
                    "trailing bytes in hash-only transaction record",
                ));
            }
            Ok(TransactionStateRecord::HashOnly { block_index })
        }
        _ => Err(Error::invalid_data("unknown transaction state record kind")),
    }
}

/// Check the record referenced by a trimmed block, without decoding the transaction body.
pub(super) fn confirmed_vm_state(bytes: &[u8], height: u32) -> Result<Option<VMState>> {
    let record = read_transaction_record(bytes, |index, raw, tx| {
        let state = VMState::from_byte(raw);
        if tx.is_empty() || state.to_byte() != raw {
            return Err(Error::invalid_data("invalid transaction execution record"));
        }
        Ok((index, state))
    })?;
    match record {
        TransactionStateRecord::Full((index, state)) if index == height => Ok(Some(state)),
        TransactionStateRecord::HashOnly { block_index } if block_index == height => Ok(None),
        TransactionStateRecord::ConflictStub { .. } => Err(Error::invalid_data(
            "conflict stub cannot confirm a transaction in a block",
        )),
        _ => Err(Error::invalid_data(
            "transaction inclusion height disagrees with block",
        )),
    }
}

pub(super) fn serialize_hash_index_state(hash: &UInt256, index: u32) -> Result<Vec<u8>> {
    // C# parity: HashIndexState.ToStackItem() -> BinarySerializer(Struct[ByteString(hash), Integer(index)]).
    let mut out = Vec::with_capacity(43);
    out.push(STACK_ITEM_STRUCT);
    out.push(0x02);
    out.push(STACK_ITEM_BYTE_STRING);
    out.push(neo_primitives::UINT256_SIZE as u8);
    out.extend_from_slice(&hash.as_bytes());
    write_serialized_u32_bigint(&mut out, index);
    Ok(out)
}

pub(super) fn deserialize_hash_index_state(bytes: &[u8]) -> Result<HashIndexState> {
    if bytes.len() >= 38
        && bytes[0] == STACK_ITEM_STRUCT
        && bytes[1] == 0x02
        && bytes[2] == STACK_ITEM_BYTE_STRING
        && bytes[3] == 0x20
    {
        let hash = UInt256::from_bytes(&bytes[4..36])
            .map_err(|e| Error::invalid_data(format!("Invalid hash in HashIndexState: {e}")))?;
        let mut pos = 36usize;
        let index = read_serialized_u32_bigint(bytes, &mut pos)?;
        if pos != bytes.len() {
            return Err(Error::invalid_data(
                "trailing bytes in HashIndexState payload",
            ));
        }
        return Ok(HashIndexState::new(hash, index));
    }

    if bytes.len() == 36 {
        let hash = UInt256::from_bytes(&bytes[..32])
            .map_err(|e| Error::invalid_data(format!("Invalid hash in HashIndexState: {e}")))?;
        let mut index_bytes = [0u8; 4];
        index_bytes.copy_from_slice(&bytes[32..36]);
        let index = u32::from_le_bytes(index_bytes);
        return Ok(HashIndexState::new(hash, index));
    }

    Err(Error::invalid_data(
        "HashIndexState payload does not match canonical or legacy encoding",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::payloads::{Signer, Witness};
    use neo_protocol::witness::WitnessData;
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, StackItem};

    #[test]
    fn execution_metadata_matches_full_records_and_retains_compact_boundaries() {
        let mut tx = Transaction::new();
        tx.set_valid_until_block(100);
        tx.set_script(vec![0x61; 300]); // Multi-byte payload length.
        tx.set_signers(vec![Signer::new(
            UInt160::from([7; 20]),
            WitnessScope::GLOBAL,
        )]);
        tx.set_witnesses(vec![Witness::empty()]);
        let raw = tx.to_bytes();
        for height in [0, 127, 128, 15990000, u32::MAX] {
            for state in [VMState::NONE, VMState::HALT, VMState::FAULT, VMState::BREAK] {
                let canonical =
                    serialize_transaction_state_direct(&tx, height, state.to_byte()).unwrap();
                let mut legacy = vec![RECORD_KIND_TRANSACTION];
                legacy.extend_from_slice(&height.to_le_bytes());
                legacy.push(state.to_byte());
                legacy.push(0xfd);
                legacy.extend_from_slice(&(raw.len() as u16).to_le_bytes());
                legacy.extend_from_slice(&raw);
                for record in [canonical, legacy] {
                    let TransactionStateRecord::Full(decoded) =
                        deserialize_transaction_record(&record).unwrap()
                    else {
                        panic!("expected full transaction")
                    };
                    assert_eq!(decoded.block_index(), height);
                    assert_eq!(decoded.transaction_hash(), tx.hash());
                    assert_eq!(
                        confirmed_vm_state(&record, height).unwrap(),
                        Some(decoded.vm_state())
                    );
                    assert_eq!(decoded.vm_state(), state);
                    assert!(confirmed_vm_state(&record, height ^ 1).is_err());
                    assert!(confirmed_vm_state(&record[..record.len() - 1], height).is_err());
                }
            }
            let compact = serialize_transaction_record(&TransactionStateRecord::HashOnly {
                block_index: height,
            })
            .unwrap();
            assert_eq!(confirmed_vm_state(&compact, height).unwrap(), None);
            assert!(confirmed_vm_state(&compact, height ^ 1).is_err());
            let stub = serialize_transaction_record(&TransactionStateRecord::ConflictStub {
                block_index: height,
            })
            .unwrap();
            assert!(confirmed_vm_state(&stub, height).is_err());
        }
        let mut invalid =
            serialize_transaction_state_direct(&tx, 100, VMState::HALT.to_byte()).unwrap();
        *invalid.last_mut().unwrap() = 3; // Invalid state must not turn into NONE.
        assert!(confirmed_vm_state(&invalid, 100).is_err());
        invalid.push(0);
        assert!(confirmed_vm_state(&invalid, 100).is_err());
    }

    #[test]
    fn serialize_transaction_state_direct_roundtrips_after_witness_mutation() {
        let mut tx = Transaction::new();
        tx.set_valid_until_block(100);
        tx.set_script(vec![0x40]);
        tx.set_signers(vec![Signer::new(
            UInt160::from([0x11; 20]),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        tx.set_witnesses(vec![Witness::new_with_scripts(vec![0x01], vec![0x41])]);

        // Warm both `_size` and `_wire_size` caches before mutating witnesses in-place.
        let initial_size = tx.size();
        tx.witnesses_mut()[0].set_invocation_script(vec![0xAA; 64]);
        assert_ne!(tx.size(), initial_size);

        let encoded = serialize_transaction_state_direct(&tx, 42, VMState::HALT.to_byte())
            .expect("serialize tx state");
        let TransactionStateRecord::Full(decoded) =
            deserialize_transaction_record(&encoded).expect("deserialize tx state")
        else {
            panic!("expected full transaction state record");
        };
        assert_eq!(decoded.block_index(), 42);
        assert_eq!(decoded.vm_state(), VMState::HALT);
        assert_eq!(decoded.transaction().hash(), tx.hash());
        assert_eq!(
            decoded.transaction().witnesses()[0].invocation_script(),
            &[0xAA; 64]
        );

        // Also test > 0xFD VarInt length and exact match against BinarySerializer.
        tx.set_script(vec![0x61; 300]);
        let direct_large =
            serialize_transaction_state_direct(&tx, 42, VMState::HALT.to_byte()).expect("large");
        let mut raw_tx = Vec::new();
        tx.serialize_wire_into(&mut raw_tx).expect("wire");
        let canonical = BinarySerializer::serialize(
            &StackItem::from_struct(vec![
                StackItem::from_int(42),
                StackItem::from_byte_string(raw_tx),
                StackItem::from_int(u32::from(VMState::HALT.to_byte())),
            ]),
            &ExecutionEngineLimits::default(),
        )
        .expect("canonical");
        assert_eq!(direct_large, canonical);
    }

    #[test]
    fn serialize_hash_index_state_matches_binary_serializer_across_boundaries() {
        let hash = UInt256::from([0x5Au8; 32]);
        let limits = ExecutionEngineLimits::default();
        for index in [
            0u32,
            1,
            127,
            128,
            255,
            256,
            32_767,
            32_768,
            65_535,
            65_536,
            0x7FFF_FFFF,
            0x8000_0000,
            u32::MAX,
        ] {
            let direct = serialize_hash_index_state(&hash, index).expect("direct hash index");
            let stack = StackItem::from_struct(vec![
                StackItem::from_byte_string(hash.as_bytes().to_vec()),
                StackItem::from_int(index),
            ]);
            let canonical = BinarySerializer::serialize(&stack, &limits).expect("canonical");
            assert_eq!(direct, canonical, "index={index}");
            let decoded = deserialize_hash_index_state(&direct).expect("decode canonical");
            assert_eq!(decoded.hash, hash);
            assert_eq!(decoded.index, index);
        }

        // Legacy 36-byte fixture fallback remains supported.
        let mut legacy = hash.as_bytes().to_vec();
        legacy.extend_from_slice(&42u32.to_le_bytes());
        let decoded_legacy = deserialize_hash_index_state(&legacy).expect("decode legacy");
        assert_eq!(decoded_legacy.hash, hash);
        assert_eq!(decoded_legacy.index, 42);
    }

    #[test]
    fn serialize_transaction_state_matches_binary_serializer_for_full_and_stub() {
        let mut tx = Transaction::new();
        tx.set_valid_until_block(200);
        tx.set_script(vec![0x40]);
        tx.set_signers(vec![Signer::new(
            UInt160::from([0x22; 20]),
            WitnessScope::CALLED_BY_ENTRY,
        )]);
        tx.set_witnesses(vec![Witness::new_with_scripts(vec![0x01], vec![0x41])]);
        let mut raw_tx = Vec::new();
        tx.serialize_wire_into(&mut raw_tx).expect("wire tx");
        let limits = ExecutionEngineLimits::default();

        for (index, vm_state) in [
            (0u32, VMState::NONE),
            (127, VMState::HALT),
            (128, VMState::FAULT),
            (u32::MAX, VMState::BREAK),
        ] {
            let direct = serialize_transaction_state_direct(&tx, index, vm_state.to_byte())
                .expect("direct full");
            let stack = StackItem::from_struct(vec![
                StackItem::from_int(index),
                StackItem::from_byte_string(raw_tx.clone()),
                StackItem::from_int(vm_state.to_byte()),
            ]);
            let canonical = BinarySerializer::serialize(&stack, &limits).expect("canonical full");
            assert_eq!(direct, canonical, "full index={index}");
            let TransactionStateRecord::Full(decoded) =
                deserialize_transaction_record(&direct).expect("decode full")
            else {
                panic!("expected full record");
            };
            assert_eq!(decoded.block_index(), index);
            assert_eq!(decoded.vm_state(), vm_state);
            assert_eq!(decoded.transaction().hash(), tx.hash());
        }

        for index in [0u32, 127, 128, u32::MAX] {
            let direct_stub = serialize_transaction_record(&TransactionStateRecord::ConflictStub {
                block_index: index,
            })
            .expect("direct stub");
            let stack = StackItem::from_struct(vec![StackItem::from_int(index)]);
            let canonical = BinarySerializer::serialize(&stack, &limits).expect("canonical stub");
            assert_eq!(direct_stub, canonical, "stub index={index}");
            let TransactionStateRecord::ConflictStub { block_index } =
                deserialize_transaction_record(&direct_stub).expect("decode stub")
            else {
                panic!("expected conflict stub");
            };
            assert_eq!(block_index, index);
        }

        let hash_only =
            serialize_transaction_record(&TransactionStateRecord::HashOnly { block_index: 42 })
                .expect("hash-only");
        let TransactionStateRecord::HashOnly { block_index } =
            deserialize_transaction_record(&hash_only).expect("decode hash-only")
        else {
            panic!("expected hash-only record");
        };
        assert_eq!(block_index, 42);

        // Verify in-place VM-state patch handles 2-byte `NONE` -> 3-byte `HALT`/`FAULT`
        // growth without falling back to a full copy.
        let mut record_bytes = serialize_transaction_state_direct(&tx, 42, VMState::NONE.to_byte())
            .expect("direct NONE record");
        let initial_cap = record_bytes.capacity();
        assert!(matches!(
            patch_transaction_record_vm_state_in_place(&mut record_bytes, VMState::HALT),
            TransactionVmStatePatch::Patched
        ));
        assert_eq!(
            record_bytes.capacity(),
            initial_cap,
            "in-place patch should reuse reserved capacity without reallocating"
        );
        let expected_halt = serialize_transaction_state_direct(&tx, 42, VMState::HALT.to_byte())
            .expect("direct HALT record");
        assert_eq!(record_bytes, expected_halt);
        assert!(matches!(
            patch_transaction_record_vm_state_in_place(&mut record_bytes, VMState::HALT),
            TransactionVmStatePatch::Unchanged
        ));
    }
}
