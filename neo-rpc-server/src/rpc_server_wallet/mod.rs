//! RPC wallet endpoints mirroring RpcServer.Wallet.cs.

use neo_execution::application_engine::ApplicationEngine;
use neo_execution::helper::Helper as ContractHelper;
use neo_execution::native::{GasToken, LedgerContract, NativeContract, NeoToken, PolicyContract};
use neo_primitives::BigDecimal;
use neo_primitives::CallFlags;
use neo_primitives::TriggerType;
use neo_primitives::codec::Serializable;
use neo_primitives::{UInt160, WitnessScope};
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::conflicts::Conflicts;
use neo_protocol::payloads::transaction::{MAX_TRANSACTION_ATTRIBUTES, Transaction};
use neo_protocol::payloads::transaction_attribute::TransactionAttribute;
use neo_protocol::witness::Witness;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::VmState as VMState;
pub mod tx_builder;
use neo_keystore::signing::{
    AccountSignature, AuthorizationLimits, FrozenSignIntent, ProtocolContext,
    SIGNING_SCHEMA_VERSION, SignPayload, SignPurpose, SignResponse, SignResult,
    TransactionAuthorizationError, TransactionAuthorizer, TransactionChainQuery,
};
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::{
    ContractSignatureContext, KeyPair, Nep6Wallet, TransferOutput, Wallet as CoreWallet,
    WalletAccount, WalletError, WalletResult,
};
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use zeroize::Zeroizing;

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    block_on_rpc, expect_string_param, internal_error, invalid_params, parse_uint160,
    parse_uint256, redacted_internal,
};
use crate::rpc_relay;
use crate::rpc_server::{RpcHandler, RpcServer, RpcSignerRuntime};

mod context_signing;
mod management;
mod policy_vault;
mod prepared;
mod query;
mod signing;
mod transfer;

/// RPC handler provider for protected wallet management and transaction signing methods.
#[derive(Debug)]
pub struct RpcServerWallet;

const SIGNATURE_INVOCATION_SCRIPT_LENGTH: usize = 66;

impl RpcServerWallet {
    /// Registers all wallet RPC handlers.
    ///
    /// # Security
    /// Wallet management and signing methods are protected: the dispatcher
    /// invokes them only for a request that authenticated against configured
    /// `RpcUser`/`RpcPass` credentials, and refuses them when none are
    /// configured. This is stricter than C#, which leaves them open on a
    /// server without credentials. `calculatenetworkfee` is public (stateless
    /// fee estimation matching C# `RpcServer.Wallet.cs`).
    pub fn register_handlers() -> Vec<RpcHandler> {
        let mut handlers = super::rpc_handlers![
            // Wallet methods are protected; see `routes::handlers::process_request`.
            protected;
            "closewallet" => Self::close_wallet,
            "dumpprivkey" => Self::dump_priv_key,
            "getnewaddress" => Self::get_new_address,
            "getwalletbalance" => Self::get_wallet_balance,
            "getwalletunclaimedgas" => Self::get_wallet_unclaimed_gas,
            "importprivkey" => Self::import_priv_key,
            "listaddress" => Self::list_address,
            "openwallet" => Self::open_wallet,
        ];
        handlers.extend(super::rpc_handlers![
            "calculatenetworkfee" => Self::calculate_network_fee,
        ]);
        handlers.extend(super::rpc_handlers![
            protected;
            "sendfrom" => Self::send_from,
            "sendtoaddress" => Self::send_to_address,
            "sendmany" => Self::send_many,
            "canceltransaction" => Self::cancel_transaction,
            "sign" => Self::sign,
            "signmsg" => Self::sign_msg,
            "experimental_agentpolicyregister" => Self::agent_policy_register,
            "experimental_agentpolicyrevoke" => Self::agent_policy_revoke,
            "experimental_agentpolicyevaluate" => Self::agent_policy_evaluate,
            "experimental_agentpolicyaudit" => Self::agent_policy_audit,
        ]);
        handlers.extend(super::rpc_handlers![
            "verifymsg" => Self::verify_msg,
        ]);
        handlers
    }

    fn parse_script_hash(server: &RpcServer, value: &str) -> Result<UInt160, RpcError> {
        if let Ok(hash) = UInt160::from_str(value) {
            return Ok(hash);
        }
        let version = server.system().settings().address_version;
        WalletHelper::to_script_hash(value, version).map_err(invalid_params)
    }

    fn parse_signers(server: &RpcServer, value: &Value) -> Result<Vec<Signer>, RpcError> {
        let array = value
            .as_array()
            .ok_or_else(|| invalid_params("signers must be an array"))?;
        if array.len() > MAX_TRANSACTION_ATTRIBUTES {
            return Err(invalid_params("Max allowed signers exceeded."));
        }
        let mut signers = Vec::with_capacity(array.len());
        for entry in array {
            let addr = entry
                .as_str()
                .ok_or_else(|| invalid_params("signer entries must be strings"))?;
            let hash = Self::parse_script_hash(server, addr)?;
            signers.push(Signer::new(hash, WitnessScope::CALLED_BY_ENTRY));
        }
        Ok(signers)
    }

    fn parse_optional_signers(
        server: &RpcServer,
        params: &[Value],
        index: usize,
    ) -> Result<Option<Vec<Signer>>, RpcError> {
        params
            .get(index)
            .filter(|value| !value.is_null())
            .map(|value| Self::parse_signers(server, value))
            .transpose()
    }
    fn await_wallet_future<T: Send + 'static>(
        future: impl Future<Output = WalletResult<T>> + Send + 'static,
    ) -> Result<T, RpcError> {
        block_on_rpc(async move { future.await.map_err(Self::wallet_failure) })
    }

    /// Maps an unexpected wallet backend failure to a client-safe error.
    ///
    /// R-10: `WalletError` display strings embed filesystem paths and account
    /// material, so the detail is logged under a correlation identifier and the
    /// client only receives a generic message plus that identifier.
    fn wallet_internal_failure(detail: impl ToString) -> RpcError {
        redacted_internal!(
            "neo::rpc::wallet",
            RpcError::wallet_not_supported(),
            "Wallet error",
            detail
        )
    }

    fn wallet_failure(err: WalletError) -> RpcError {
        match err {
            WalletError::InvalidPassword => {
                RpcError::wallet_not_supported().with_data("Invalid password.")
            }
            WalletError::WalletFileNotFound(path) => {
                tracing::warn!(target: "neo::rpc::wallet", %path, "wallet file not found");
                RpcError::wallet_not_found().with_data("Wallet file not found.")
            }
            WalletError::AccountNotFound(hash) => {
                RpcError::unknown_account().with_data(format!("{hash}"))
            }
            WalletError::InsufficientFunds => RpcError::insufficient_funds_wallet(),
            WalletError::Io(err) => {
                tracing::warn!(target: "neo::rpc::wallet", error = %err, "wallet I/O error");
                internal_error("Wallet I/O failure.")
            }
            other => Self::wallet_internal_failure(other),
        }
    }
    fn require_wallet(server: &RpcServer) -> Result<Arc<dyn CoreWallet>, RpcError> {
        server.wallet().ok_or_else(RpcError::no_opened_wallet)
    }

    /// Drives an authorizer chain-port future to completion.
    ///
    /// [`LedgerChainQuery`] answers every port call from the snapshot in a
    /// single poll, so a plain executor is enough; see the type documentation.
    fn drive<T>(future: impl Future<Output = T>) -> T {
        futures::executor::block_on(future)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod signer_opt_tests {
    use super::*;
    use crate::test_support::test_system;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn parse_optional_signers_handles_null_and_missing() {
        let server = RpcServer::new(test_system(), crate::RpcServerConfig::default());
        assert!(
            RpcServerWallet::parse_optional_signers(&server, &[], 0)
                .unwrap()
                .is_none()
        );
        assert!(
            RpcServerWallet::parse_optional_signers(&server, &[Value::Null], 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            RpcServerWallet::parse_optional_signers(&server, &[serde_json::json!([])], 0)
                .unwrap()
                .unwrap()
                .len(),
            0
        );
        let addr = UInt160::zero().to_string();
        let too_many = Value::Array(vec![Value::String(addr); MAX_TRANSACTION_ATTRIBUTES + 1]);
        let err = RpcServerWallet::parse_signers(&server, &too_many).expect_err("too many signers");
        assert_eq!(err.code(), -32602);
    }
}
