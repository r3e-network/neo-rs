//!
//! types.rs - NeoAccountState and CandidateState data structures
//!
//! Migrated from `neo-core/src/smart_contract/native/neo_token/types.rs`.
//! Imports preserved verbatim: `super::*` resolves all shared types via
//! neo_token/mod.rs.

use super::*;
use crate::native::stack_value_numeric::{stack_value_to_bool, stack_value_to_u32};

#[derive(Debug, Clone, Default)]
pub(crate) struct NeoAccountState {
    pub(crate) balance: BigInt,
    pub(crate) balance_height: u32,
    pub(crate) vote_to: Option<ECPoint>,
    pub(crate) last_gas_per_vote: BigInt,
}

impl NeoAccountState {
    fn legacy_balance(balance: BigInt) -> Self {
        Self {
            balance,
            balance_height: 0,
            vote_to: None,
            last_gas_per_vote: BigInt::zero(),
        }
    }

    pub(super) fn from_storage_item(item: &StorageItem) -> Result<Self, String> {
        let value = item.value_bytes();
        let bytes = value.as_ref();
        let stack_value = BinarySerializer::deserialize_stack_value(bytes)
            .map_err(|err| format!("failed to deserialize NeoAccountState: {err}"))?;
        Self::from_stack_value(stack_value)
    }

    /// Fast field-0 balance decoder for canonical serialized `NeoAccountState` structs
    /// (`[Struct(0x41), count>=4, Integer(0x21), len<=8, le_bytes...]`), bypassing
    /// full `BinarySerializer` allocation and secp256r1 `ECPoint` decompression.
    #[inline]
    pub(super) fn decode_balance_i64_fast(bytes: &[u8]) -> Option<i64> {
        if bytes.len() < 5
            || bytes[0] != neo_vm::StackItemType::Struct.to_byte()
            || bytes[1] < 4
            || bytes[1] >= 0xFD
            || bytes[2] != neo_vm::StackItemType::Integer.to_byte()
        {
            return None;
        }
        let int_len = bytes[3] as usize;
        if int_len > 8 || 4 + int_len >= bytes.len() {
            return None;
        }
        if int_len == 0 {
            return Some(0);
        }
        let slice = &bytes[4..4 + int_len];
        let sign_fill = if (slice[int_len - 1] & 0x80) != 0 {
            0xFF
        } else {
            0x00
        };
        let mut buf = [sign_fill; 8];
        buf[..int_len].copy_from_slice(slice);
        Some(i64::from_le_bytes(buf))
    }

    pub(super) fn from_stack_value(value: StackValue) -> Result<Self, String> {
        match value {
            StackValue::Struct(entries) => {
                if entries.len() < 4 {
                    return Err("NeoAccountState struct missing fields".to_string());
                }

                let balance = entries[0].to_bigint().ok_or("invalid balance")?;

                let balance_height =
                    stack_value_to_u32(&entries[1]).ok_or("invalid balance height")?;

                let vote_to = if matches!(entries[2], StackValue::Null) {
                    None
                } else {
                    let bytes = match &entries[2] {
                        StackValue::ByteString(data) | StackValue::Buffer(data) => data.clone(),
                        other => {
                            return Err(format!(
                                "vote target must be byte array, found {:?}",
                                other.compact_type_tag()
                            ));
                        }
                    };
                    Some(
                        ECPoint::decode_compressed_with_curve(
                            neo_cryptography::ECCurve::Secp256r1,
                            &bytes,
                        )
                        .map_err(|err| format!("invalid vote public key: {err}"))?,
                    )
                };

                let last_gas_per_vote =
                    entries[3].to_bigint().ok_or("invalid last gas per vote")?;

                Ok(Self {
                    balance,
                    balance_height,
                    vote_to,
                    last_gas_per_vote,
                })
            }
            StackValue::Integer(balance) => Ok(Self::legacy_balance(BigInt::from(balance))),
            StackValue::BigInteger(bytes) => {
                Ok(Self::legacy_balance(BigInt::from_signed_bytes_le(&bytes)))
            }
            StackValue::ByteString(bytes) => {
                Ok(Self::legacy_balance(BigInt::from_signed_bytes_le(&bytes)))
            }
            other => Err(format!(
                "expected NeoAccountState struct, found {:?}",
                other.compact_type_tag()
            )),
        }
    }

    pub(super) fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![
            StackValue::BigInteger(self.balance.to_signed_bytes_le()),
            StackValue::Integer(i64::from(self.balance_height)),
            match &self.vote_to {
                Some(pk) => StackValue::ByteString(pk.as_bytes().to_vec()),
                None => StackValue::Null,
            },
            StackValue::BigInteger(self.last_gas_per_vote.to_signed_bytes_le()),
        ])
    }

    pub(super) fn balance(&self) -> &BigInt {
        &self.balance
    }

    pub(super) fn balance_height(&self) -> u32 {
        self.balance_height
    }

    pub(super) fn vote_to(&self) -> Option<&ECPoint> {
        self.vote_to.as_ref()
    }

    pub(super) fn last_gas_per_vote(&self) -> &BigInt {
        &self.last_gas_per_vote
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CandidateState {
    pub(crate) registered: bool,
    pub(crate) votes: BigInt,
}

impl CandidateState {
    pub(super) fn from_storage_item(item: &StorageItem) -> Result<Self, String> {
        let value = item.value_bytes();
        let bytes = value.as_ref();
        if bytes.is_empty() {
            return Ok(Self::default());
        }

        let stack_value = BinarySerializer::deserialize_stack_value(bytes)
            .map_err(|err| format!("failed to deserialize CandidateState: {err}"))?;
        Self::from_stack_value(stack_value)
    }

    pub(super) fn from_stack_value(value: StackValue) -> Result<Self, String> {
        let entries = match value {
            StackValue::Struct(entries) | StackValue::Array(entries) => entries,
            StackValue::Integer(votes) => {
                return Ok(Self {
                    registered: votes >= 0,
                    votes: BigInt::from(votes).max(BigInt::zero()),
                });
            }
            StackValue::BigInteger(bytes) => {
                let votes = BigInt::from_signed_bytes_le(&bytes);
                let sign = votes.sign();
                return Ok(Self {
                    registered: sign != num_bigint::Sign::Minus,
                    votes: votes.max(BigInt::zero()),
                });
            }
            other => {
                return Err(format!(
                    "expected CandidateState struct, found {:?}",
                    other.compact_type_tag()
                ));
            }
        };

        if entries.len() < 2 {
            return Err("CandidateState struct missing fields".to_string());
        }

        let registered = stack_value_to_bool(&entries[0])
            .map_err(|e| format!("invalid registered field: {e}"))?;
        let votes = entries[1].to_bigint().ok_or("invalid votes field")?;

        Ok(Self { registered, votes })
    }

    pub(super) fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![
            StackValue::Boolean(self.registered),
            StackValue::BigInteger(self.votes.to_signed_bytes_le()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Hex;
    use neo_vm::StackValue;

    fn sample_vote_target() -> ECPoint {
        let encoded =
            Hex::try_decode("03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c")
                .expect("hex");
        ECPoint::from_bytes(&encoded).expect("valid ECPoint")
    }

    #[test]
    fn neo_account_state_projects_to_neo_vm_rs_stack_value() {
        let vote_to = sample_vote_target();
        let state = NeoAccountState {
            balance: BigInt::from(100),
            balance_height: 42,
            vote_to: Some(vote_to.clone()),
            last_gas_per_vote: BigInt::from(7),
        };

        assert_eq!(
            state.to_stack_value(),
            StackValue::Struct(vec![
                StackValue::BigInteger(BigInt::from(100).to_signed_bytes_le()),
                StackValue::Integer(42),
                StackValue::ByteString(vote_to.as_bytes().to_vec()),
                StackValue::BigInteger(BigInt::from(7).to_signed_bytes_le()),
            ])
        );
    }

    #[test]
    fn neo_account_state_reads_from_neo_vm_rs_stack_value() {
        let vote_to = sample_vote_target();

        let state = NeoAccountState::from_stack_value(StackValue::Struct(vec![
            StackValue::BigInteger(BigInt::from(555).to_signed_bytes_le()),
            StackValue::Integer(88),
            StackValue::ByteString(vote_to.as_bytes().to_vec()),
            StackValue::BigInteger(BigInt::from(123).to_signed_bytes_le()),
        ]))
        .unwrap();

        assert_eq!(state.balance, BigInt::from(555));
        assert_eq!(state.balance_height, 88);
        assert_eq!(state.vote_to, Some(vote_to));
        assert_eq!(state.last_gas_per_vote, BigInt::from(123));
    }

    #[test]
    fn neo_account_state_reads_legacy_integer_stack_value() {
        let state = NeoAccountState::from_stack_value(StackValue::Integer(12)).unwrap();

        assert_eq!(state.balance, BigInt::from(12));
        assert_eq!(state.balance_height, 0);
        assert_eq!(state.vote_to, None);
        assert_eq!(state.last_gas_per_vote, BigInt::zero());
    }

    #[test]
    fn candidate_state_projects_to_neo_vm_rs_stack_value() {
        let state = CandidateState {
            registered: true,
            votes: BigInt::from(321),
        };

        assert_eq!(
            state.to_stack_value(),
            StackValue::Struct(vec![
                StackValue::Boolean(true),
                StackValue::BigInteger(BigInt::from(321).to_signed_bytes_le()),
            ])
        );
    }

    #[test]
    fn candidate_state_reads_from_neo_vm_rs_stack_value() {
        let state = CandidateState::from_stack_value(StackValue::Struct(vec![
            StackValue::Boolean(true),
            StackValue::BigInteger(BigInt::from(456).to_signed_bytes_le()),
        ]))
        .unwrap();

        assert!(state.registered);
        assert_eq!(state.votes, BigInt::from(456));
    }

    #[test]
    fn candidate_state_reads_legacy_integer_stack_value() {
        let state = CandidateState::from_stack_value(StackValue::Integer(-10)).unwrap();

        assert!(!state.registered);
        assert_eq!(state.votes, BigInt::zero());
    }
}
