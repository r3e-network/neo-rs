// Copyright (C) 2015-2025 The Neo Project.
//
// transaction_manager.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use crate::client::{Nep17Api, RpcClient, RpcError, TransactionManagerFactory};
use neo_cryptography::ECPoint;
use neo_execution::contract::Contract;
use neo_execution::native::{GasToken, NativeContract};
use neo_primitives::UInt160;
use neo_protocol::payloads::{Signer, Transaction, TransactionAttribute};
use neo_wallets::helper::Helper as WalletHelper;
use neo_wallets::{
    AccountSignature, AuthorizationLimits, KeyPair, SignerRequest, TransactionAuthorizationError,
    TransactionAuthorizer, TransactionChainQuery, TransactionSigner,
};
use num_bigint::BigInt;
use std::sync::Arc;

/// Remote chain queries consulted while authorizing a transaction.
///
/// This is the only chain-facing piece of the client: fee estimation and the
/// sender's GAS balance. Signer resolution, witness ordering, completion and
/// funding rules live in [`TransactionAuthorizer`], which `neo-rpc-server`
/// drives the same way from its local ledger.
struct RpcChainQuery {
    /// Connection used for `calculatenetworkfee` and `invokescript`.
    client: Arc<RpcClient>,
}

#[async_trait::async_trait]
impl TransactionChainQuery for RpcChainQuery {
    type Error = RpcError;

    async fn block_height(&self) -> Result<u32, Self::Error> {
        // `getblockcount` reports height + 1.
        Ok(self.client.get_block_count().await?.saturating_sub(1))
    }

    async fn gas_balance(&self, account: &UInt160) -> Result<BigInt, Self::Error> {
        Nep17Api::new(Arc::clone(&self.client))
            .balance_of(&GasToken::new().hash(), account)
            .await
    }

    async fn network_fee(&self, transaction: &Transaction) -> Result<i64, Self::Error> {
        Ok(self.client.calculate_network_fee(transaction).await?)
    }
}

/// Maps an authorization failure onto the client error type.
///
/// The two historical client messages are preserved so callers keep the same
/// diagnostics they had before authorization moved into `neo-wallets`.
fn authorization_error(error: TransactionAuthorizationError) -> RpcError {
    match error {
        TransactionAuthorizationError::Incomplete { .. } => {
            "Please add signature or witness first!".into()
        }
        TransactionAuthorizationError::UnknownSigner(account) => {
            format!("Add SignItem error: Mismatch ScriptHash ({account})").into()
        }
        other => other.to_string().into(),
    }
}

/// Signs on behalf of the manager with the keys registered in its store.
///
/// The contract's verification script decides each signature's slot, so an
/// account the manager holds no key for simply declines to sign and leaves its
/// witness to the caller.
struct KeyStoreSigner<'a> {
    /// Contracts and keys registered through `add_signature`/`add_multi_sig`.
    sign_store: &'a [SignItem],
}

#[async_trait::async_trait]
impl TransactionSigner for KeyStoreSigner<'_> {
    async fn sign(
        &self,
        request: &SignerRequest<'_>,
    ) -> Result<Vec<AccountSignature>, TransactionAuthorizationError> {
        let Some(item) = self
            .sign_store
            .iter()
            .find(|item| item.contract.script_hash() == *request.account)
        else {
            return Ok(Vec::new());
        };
        let mut signatures = Vec::with_capacity(item.key_pairs.len());
        for key in &item.key_pairs {
            let signature = key.sign(&request.sign_data).map_err(|err| {
                TransactionAuthorizationError::SigningFailed(format!("AddSignature failed: {err}"))
            })?;
            signatures.push(AccountSignature::new(
                key.compressed_public_key(),
                signature,
            ));
        }
        Ok(signatures)
    }
}

/// Sign item for transaction signing
#[derive(Debug, Clone)]
struct SignItem {
    /// The contract for signing
    contract: Contract,
    /// The key pairs for signing
    key_pairs: Vec<KeyPair>,
}

impl SignItem {
    /// Creates a new sign item.
    fn new(contract: Contract, key_pairs: Vec<KeyPair>) -> Self {
        Self {
            contract,
            key_pairs,
        }
    }

    /// Adds a key pair to this sign item if it's not already present.
    fn add_key(&mut self, key: KeyPair) {
        let exists = self
            .key_pairs
            .iter()
            .any(|candidate| candidate.private_key() == key.private_key());

        if !exists {
            self.key_pairs.push(key);
        }
    }
}

/// Transaction manager for building and signing transactions via RPC.
///
/// Provides a fluent API for:
/// - Adding signatures (single-sig and multi-sig)
/// - Managing witnesses
/// - Calculating fees
/// - Verifying sufficient balance
///
/// Matches C# `Neo.SmartContract.TransactionManager`.
#[derive(Debug)]
pub struct TransactionManager {
    /// The RPC client instance
    rpc_client: Arc<RpcClient>,

    /// Transaction authorization shared with `neo-rpc-server`
    authorizer: TransactionAuthorizer,

    /// Container for keys that will sign the transaction
    sign_store: Vec<SignItem>,
}

impl TransactionManager {
    /// Creates a new transaction manager.
    ///
    /// # Arguments
    /// * `tx` - The transaction to manage
    /// * `rpc_client` - RPC client for fee calculation and balance checks
    ///
    /// Matches C# `TransactionManager` constructor.
    pub fn new(tx: Transaction, rpc_client: Arc<RpcClient>) -> Self {
        let network = rpc_client.protocol_settings.network;
        let limits =
            AuthorizationLimits::new(rpc_client.protocol_settings.max_valid_until_block_increment);
        Self {
            authorizer: TransactionAuthorizer::new(tx, network, limits),
            rpc_client,
            sign_store: Vec::new(),
        }
    }

    /// Gets the managed transaction.
    pub const fn tx(&self) -> &Transaction {
        self.authorizer.tx()
    }

    /// Helper function for one-off transaction creation.
    ///
    /// Creates a transaction manager with the provided script and signers.
    ///
    /// Matches C# `TransactionManager.MakeTransactionAsync`.
    pub async fn make_transaction(
        rpc_client: Arc<RpcClient>,
        script: &[u8],
        signers: Option<Vec<Signer>>,
        attributes: Option<Vec<TransactionAttribute>>,
    ) -> Result<Self, RpcError> {
        let factory = TransactionManagerFactory::new(rpc_client);
        let signers = signers.unwrap_or_default();
        let attributes = attributes.unwrap_or_default();
        factory
            .make_transaction_with_attributes(script, &signers, &attributes)
            .await
    }

    /// Helper function for one-off transaction creation with explicit system fee.
    ///
    /// Creates a transaction manager and sets the system fee directly instead of
    /// estimating it via RPC.
    ///
    /// Matches C# `TransactionManager.MakeTransactionAsync` with systemFee parameter.
    pub async fn make_transaction_with_fee(
        rpc_client: Arc<RpcClient>,
        script: &[u8],
        system_fee: i64,
        signers: Option<Vec<Signer>>,
        attributes: Option<Vec<TransactionAttribute>>,
    ) -> Result<Self, RpcError> {
        let factory = TransactionManagerFactory::new(rpc_client);
        factory
            .make_transaction_with_fee(
                script,
                system_fee,
                &signers.unwrap_or_default(),
                &attributes.unwrap_or_default(),
            )
            .await
    }

    /// Adds a signature using the provided key pair.
    ///
    /// Creates a single-signature contract from the public key and registers
    /// the key for signing.
    ///
    /// Matches C# `TransactionManager.AddSignature`.
    pub fn add_signature(&mut self, key: &KeyPair) -> Result<&mut Self, RpcError> {
        let public_point = key.get_public_key_point()?;
        let contract = Contract::create_signature_contract(public_point);
        self.add_sign_item(contract, key.clone())?;
        Ok(self)
    }

    /// Adds a multi-signature using a single key pair.
    ///
    /// Creates a multi-sig contract requiring M-of-N signatures and registers
    /// one key for signing.
    ///
    /// Matches C# `TransactionManager.AddMultiSig` with single `KeyPair`.
    pub fn add_multi_sig(
        &mut self,
        key: &KeyPair,
        m: usize,
        public_keys: Vec<ECPoint>,
    ) -> Result<&mut Self, RpcError> {
        let contract = Contract::try_create_multi_sig_contract(m, &public_keys)
            .map_err(RpcError::invalid_params)?;
        self.add_sign_item(contract, key.clone())?;
        Ok(self)
    }

    /// Adds a multi-signature using multiple key pairs.
    ///
    /// Creates a multi-sig contract and registers multiple keys for signing.
    /// Useful when this transaction manager will sign with multiple keys from
    /// the multi-sig set.
    ///
    /// Matches C# `TransactionManager.AddMultiSig` with `KeyPair` array.
    pub fn add_multi_sig_with_keys(
        &mut self,
        keys: Vec<KeyPair>,
        m: usize,
        public_keys: Vec<ECPoint>,
    ) -> Result<&mut Self, RpcError> {
        let contract = Contract::try_create_multi_sig_contract(m, &public_keys)
            .map_err(RpcError::invalid_params)?;

        for key in keys {
            self.add_sign_item(contract.clone(), key)?;
        }

        Ok(self)
    }

    /// Adds a witness directly without signing (for contract accounts).
    ///
    /// Useful when the witness will be provided by a contract account or when
    /// the verification script is known but no signature is needed from this manager.
    ///
    /// Matches C# `TransactionManager.AddWitness` with `Contract`.
    pub fn add_witness(&mut self, contract: Contract) -> Result<&mut Self, RpcError> {
        self.authorizer
            .register_contract(&contract)
            .map_err(authorization_error)?;
        Ok(self)
    }

    /// Adds a witness by script hash (synchronous, creates stub contract).
    ///
    /// Creates a contract stub with the given script hash. Use this when the
    /// verification script is empty (deployed contract) or will be provided
    /// through other means.
    ///
    /// For non-deployed contracts, use `add_witness_with_hash_async` to fetch
    /// the contract from RPC.
    ///
    /// Matches C# `TransactionManager.AddWitness` with `UInt160`.
    pub fn add_witness_with_hash(&mut self, script_hash: &UInt160) -> Result<&mut Self, RpcError> {
        let contract = Contract::create_with_hash(*script_hash, Vec::new());
        self.add_witness(contract)
    }

    /// Adds a witness by resolving the contract via RPC.
    ///
    /// Fetches the contract state from the blockchain and extracts the parameter
    /// list from the verify method. Required for proper witness construction of
    /// deployed contract accounts.
    ///
    /// Matches C# `TransactionManager.AddWitness` with RPC lookup.
    pub async fn add_witness_with_hash_async(
        &mut self,
        script_hash: &UInt160,
    ) -> Result<&mut Self, RpcError> {
        let contract = self.get_contract_async(script_hash).await?;
        self.add_witness(contract)
    }

    /// Signs the transaction and calculates fees.
    ///
    /// This method:
    /// 1. Validates the transaction shape and fee fields
    /// 2. Calculates the network fee by simulating witness verification
    /// 3. Verifies the sender has sufficient GAS balance
    /// 4. Signs the transaction with all registered keys
    /// 5. Assembles the final witnesses in transaction signer order
    ///
    /// Signer resolution, witness ordering, completion and funding rules are
    /// owned by [`TransactionAuthorizer`]; this method only supplies the RPC
    /// chain port and the key material registered on the manager.
    ///
    /// # Returns
    /// The signed transaction with all witnesses attached.
    ///
    /// # Errors
    /// - Insufficient GAS balance
    /// - Missing signatures
    /// - RPC errors during fee calculation or balance check
    ///
    /// Matches C# `TransactionManager.SignAsync`.
    pub async fn sign(&mut self) -> Result<Transaction, RpcError> {
        self.authorizer
            .validate_fees()
            .map_err(authorization_error)?;

        let chain = RpcChainQuery {
            client: Arc::clone(&self.rpc_client),
        };

        // The node prices verification from the verification script, so the
        // estimate runs against placeholder witnesses that the authorizer
        // installs and removes again.
        self.authorizer
            .estimate_network_fee(&chain)
            .await
            .map_err(authorization_error)?;

        if let Err(error) = self.authorizer.ensure_sufficient_funds(&chain).await {
            if matches!(
                error,
                TransactionAuthorizationError::InsufficientFunds { .. }
            ) {
                let address = self
                    .authorizer
                    .tx()
                    .sender()
                    .map(|sender| {
                        WalletHelper::to_address(
                            &sender,
                            self.rpc_client.protocol_settings.address_version,
                        )
                    })
                    .unwrap_or_default();
                return Err(format!("Insufficient GAS in address: {address}").into());
            }
            return Err(authorization_error(error));
        }

        let signer = KeyStoreSigner {
            sign_store: &self.sign_store,
        };
        self.authorizer
            .collect_signatures(&signer)
            .await
            .map_err(authorization_error)?;

        self.authorizer.finalize().map_err(authorization_error)
    }

    // ==================== Private Helper Methods ====================

    /// Adds a signing item to the internal store.
    ///
    /// Registers the contract with the shared authorizer, which rejects a
    /// contract whose script hash is not one of the transaction signers, then
    /// records the key so `sign` can use it.
    fn add_sign_item(&mut self, contract: Contract, key: KeyPair) -> Result<(), RpcError> {
        self.authorizer
            .register_contract(&contract)
            .map_err(authorization_error)?;

        if let Some(item) = self
            .sign_store
            .iter_mut()
            .find(|item| item.contract.script_hash() == contract.script_hash())
        {
            item.add_key(key);
        } else {
            self.sign_store.push(SignItem::new(contract, vec![key]));
        }
        Ok(())
    }

    /// Fetches a contract from the blockchain via RPC.
    ///
    /// Retrieves the contract state and extracts the parameter list from the
    /// `verify` method. This is required for proper witness construction of
    /// deployed contracts.
    async fn get_contract_async(&self, script_hash: &UInt160) -> Result<Contract, RpcError> {
        let state = self
            .rpc_client
            .get_contract_state(&script_hash.to_string())
            .await?;

        let parameter_list = state
            .contract_state
            .manifest
            .abi
            .methods
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case("verify"))
            .map(|method| method.parameters.iter().map(|p| p.param_type).collect())
            .unwrap_or_default();

        Ok(Contract::create_with_hash(*script_hash, parameter_list))
    }
}

#[cfg(test)]
mod tests;
