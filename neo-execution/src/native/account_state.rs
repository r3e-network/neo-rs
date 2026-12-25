//! AccountState - matches C# Neo.SmartContract.Native.AccountState exactly
//!
//! Migrated from `neo-core/src/smart_contract/native/account_state.rs`.
//! Import adaptation: `crate::error::CoreError` becomes
//! `crate::error::CoreError`.
//!
//! This is the one balance-only account projection shared by the native token
//! contracts (`GasToken`) and `TokenManagement`, which also persists its
//! fungible account balances in the `Struct(BigInteger(balance))` encoding
//! used here.

use crate::error::CoreError;
use neo_vm::StackValue;
use num_bigint::BigInt;

/// Base account state for native tokens (matches C# AccountState)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountState {
    /// The balance of the account
    pub balance: BigInt,
}

impl AccountState {
    /// Creates a new account state
    pub fn new() -> Self {
        Self {
            balance: BigInt::from(0),
        }
    }

    /// Creates with initial balance
    pub fn with_balance(balance: BigInt) -> Self {
        Self { balance }
    }

    /// Adds to balance
    pub fn add_balance(&mut self, amount: &BigInt) -> Result<(), String> {
        if amount.sign() == num_bigint::Sign::Minus {
            return Err("Cannot add negative amount".to_string());
        }
        self.balance += amount;
        Ok(())
    }

    /// Subtracts from balance
    pub fn subtract_balance(&mut self, amount: &BigInt) -> Result<(), String> {
        if amount.sign() == num_bigint::Sign::Minus {
            return Err("Cannot subtract negative amount".to_string());
        }
        if &self.balance < amount {
            return Err("Insufficient balance".to_string());
        }
        self.balance -= amount;
        Ok(())
    }

    /// Converts to a neo-vm-rs stack value.
    pub fn to_stack_value(&self) -> StackValue {
        StackValue::Struct(vec![StackValue::BigInteger(
            self.balance.to_signed_bytes_le(),
        )])
    }

    /// Updates this account state from a neo-vm-rs stack value.
    ///
    /// Matches C# `AccountState` / `IInteroperable.FromStackItem`: the value must
    /// be a struct whose first field is an integer balance. Corrupt layouts fault
    /// instead of leaving the previous balance unchanged.
    pub fn from_stack_value(&mut self, stack_value: StackValue) -> Result<(), CoreError> {
        let StackValue::Struct(items) = stack_value else {
            return Err(CoreError::native_contract(
                "AccountState expects a struct".to_string(),
            ));
        };
        let Some(first) = items.first() else {
            return Err(CoreError::native_contract(
                "AccountState struct missing balance".to_string(),
            ));
        };
        let Some(balance) = first.to_bigint() else {
            return Err(CoreError::native_contract(
                "AccountState balance is not an integer".to_string(),
            ));
        };
        self.balance = balance;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_vm::StackValue;

    #[test]
    fn account_state_projects_to_neo_vm_rs_stack_value() {
        let state = AccountState::with_balance(BigInt::from(1_000_000_000i64));

        assert_eq!(
            state.to_stack_value(),
            StackValue::Struct(vec![StackValue::BigInteger(
                BigInt::from(1_000_000_000i64).to_signed_bytes_le()
            )])
        );
    }

    #[test]
    fn account_state_reads_from_neo_vm_rs_stack_value() {
        let mut state = AccountState::new();
        let balance = BigInt::from(987_654_321i64);

        state
            .from_stack_value(StackValue::Struct(vec![StackValue::BigInteger(
                balance.to_signed_bytes_le(),
            )]))
            .unwrap();

        assert_eq!(state.balance, balance);
    }

    #[test]
    fn account_state_rejects_non_integer_balance_field() {
        let mut state = AccountState::with_balance(BigInt::from(42));
        let err = state
            .from_stack_value(StackValue::Struct(vec![StackValue::Null]))
            .expect_err("non-integer field 0 must fault");
        assert!(
            err.to_string().contains("not an integer"),
            "unexpected error: {err}"
        );
        assert_eq!(state.balance, BigInt::from(42));
    }
}
