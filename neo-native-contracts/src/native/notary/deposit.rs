//! Notary deposit state and its storage codec.
//!
//! Migrated from `neo-core/src/smart_contract/native/notary/deposit.rs`.
//! Only the import roots change: `crate::error::*` becomes
//! `neo_smart_contract::error::*`, and the shared numeric stack-value helpers
//! live at `crate::native::stack_value_numeric`.

use crate::native::stack_value_numeric::stack_value_to_u32;
use neo_smart_contract::error::{CoreError, CoreError as Error, CoreResult as Result};
use neo_vm::StackValue;
use neo_vm::{BinarySerializer, ExecutionEngineLimits};
use num_bigint::BigInt;

/// Notary deposit state (matches C# Deposit in Notary).
#[derive(Debug, Clone, Default)]
pub struct Deposit {
    /// The amount of GAS deposited.
    pub amount: BigInt,
    /// The block height until which the deposit is valid.
    pub till: u32,
}

impl Deposit {
    /// Creates a new deposit state.
    pub fn new(amount: BigInt, till: u32) -> Self {
        Self { amount, till }
    }

    /// Converts to a neo-vm-rs stack value.
    pub fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![
            StackValue::BigInteger(self.amount.to_signed_bytes_le()),
            StackValue::Integer(i64::from(self.till)),
        ])
    }

    /// Updates this deposit from a neo-vm-rs stack value.
    pub fn from_stack_value(
        &mut self,
        stack_value: StackValue,
    ) -> std::result::Result<(), CoreError> {
        let StackValue::Struct(items) = stack_value else {
            return Err(CoreError::serialization(
                "Invalid Notary deposit stack item: expected Struct",
            ));
        };
        if items.len() != 2 {
            return Err(CoreError::serialization(format!(
                "Invalid Notary deposit field count: expected 2, got {}",
                items.len()
            )));
        }

        let amount = items[0]
            .to_bigint()
            .ok_or_else(|| CoreError::serialization("Invalid Notary deposit amount field"))?;
        let till = stack_value_to_u32(&items[1])
            .ok_or_else(|| CoreError::serialization("Invalid Notary deposit till field"))?;

        self.amount = amount;
        self.till = till;
        Ok(())
    }
}

/// Serializes a Deposit to bytes using C# `IInteroperable` `BinarySerializer` format (`Struct[amount, till]`).
pub(super) fn serialize_deposit(deposit: &Deposit) -> Vec<u8> {
    BinarySerializer::serialize_stack_value(
        &deposit.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .expect("Notary Deposit StackValue serialization within default limits")
}

/// Deserializes a Deposit from C# `IInteroperable` `BinarySerializer` bytes.
pub(super) fn deserialize_deposit(data: &[u8]) -> Result<Deposit> {
    if data.is_empty() {
        return Err(Error::native_contract("Empty deposit data"));
    }
    let stack_value = BinarySerializer::deserialize_stack_value(data)
        .map_err(|e| Error::serialization(format!("Invalid deposit data: {e}")))?;
    let mut deposit = Deposit::default();
    deposit.from_stack_value(stack_value)?;
    Ok(deposit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deposit_serialization_roundtrips() {
        let deposit = Deposit::new(BigInt::from(1_000_000_000i64), 12345);
        let data = serialize_deposit(&deposit);
        let deserialized = deserialize_deposit(&data).unwrap();
        assert_eq!(deserialized.amount, deposit.amount);
        assert_eq!(deserialized.till, deposit.till);

        // Matches C# BinarySerializer encoding of StackItem.Struct([BigInt, Integer]).
        assert_eq!(data[0], 0x41); // StackItemType::Struct
        assert_eq!(data[1], 0x02); // 2 fields
        assert!(deserialize_deposit(&[]).is_err());
        assert!(deserialize_deposit(&[0x41, 0x01, 0x21, 0x01, 0x01]).is_err());
    }

    #[test]
    fn deposit_projects_to_neo_vm_rs_stack_value() {
        let deposit = Deposit::new(BigInt::from(500), 100);

        assert_eq!(
            deposit.to_stack_value(),
            StackValue::Struct(vec![
                StackValue::BigInteger(BigInt::from(500).to_signed_bytes_le()),
                StackValue::Integer(100),
            ])
        );
    }

    #[test]
    fn deposit_reads_from_neo_vm_rs_stack_value() {
        let mut deposit = Deposit::default();
        let amount = BigInt::from(987_654_321i64);

        deposit
            .from_stack_value(StackValue::Struct(vec![
                StackValue::BigInteger(amount.to_signed_bytes_le()),
                StackValue::Integer(222),
            ]))
            .unwrap();

        assert_eq!(deposit.amount, amount);
        assert_eq!(deposit.till, 222);
    }
}
