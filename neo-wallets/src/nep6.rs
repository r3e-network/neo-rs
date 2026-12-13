//! NEP-6 wallet implementation.
//!
//! File-backed wallet matching the C# `Neo.Wallets.NEP6.NEP6Wallet` JSON layout.
//! Ported from `neo-core`'s `wallets::nep6`, re-based onto the standalone
//! dependency set with the following scope reductions (task 89 alignment items):
//!
//! * Ledger-backed operations (balances, unclaimed GAS, transfer/transaction
//!   building and signing) are not ported — they require forbidden crates.
//! * Account handles returned from the [`crate::Wallet`] trait are shared handles: they
//!   share key material and the wallet-wide unlock flag with the wallet, so
//!   locking the wallet revokes secret access through handles obtained earlier.
//! * Key-backed accounts created from raw key material or a WIF are NEP-2
//!   encrypted with the wallet password when the wallet is saved or exported.
//!   Without a password the write is refused instead of silently dropping keys.
//! * The JSON document itself is typed by this module ([`Nep6WalletFile`] and
//!   the types below it): [`Nep6Wallet::from_json`] and [`Nep6Wallet::to_json`]
//!   convert between a document and a live wallet, so no client needs its own
//!   copy of the NEP-6 schema.

mod account;
mod factory;
mod file_format;
#[cfg(test)]
mod tests;
mod wallet;
mod wallet_trait;

pub use account::Nep6Account;
pub use factory::Nep6WalletFactory;
pub use file_format::{
    Nep6AccountFile, Nep6ContractFile, Nep6ContractParameterFile, Nep6WalletFile,
};
pub use wallet::Nep6Wallet;
