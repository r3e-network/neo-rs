//! Standard native composition; the engine only consumes the resulting ports.

use super::{
    ContractManagement, CryptoLib, GasToken, LedgerContract, NativeContract, NeoToken, Notary,
    OracleContract, PolicyContract, RoleManagement, StdLib, TemporaryStorage, TreasuryContract,
};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::Hardfork;
use neo_protocol::payloads::{Block, Extensible, Header, Transaction};
use neo_protocol::signer::Signer;
use neo_smart_contract::application_engine::{
    EngineNativeServices, NativeRegistry, NativeStateReader, WitnessHashResolver,
};
use neo_smart_contract::contract_state::ContractState;
use neo_smart_contract::error::CoreResult;
use neo_storage::persistence::PersistenceDataCache;
use std::sync::{Arc, OnceLock};

/// Registers standard contracts with a fresh ContractManagement for every engine.
pub fn standard_registry() -> NativeRegistry {
    static TEMPLATE: OnceLock<NativeRegistry> = OnceLock::new();
    let mut registry = TEMPLATE
        .get_or_init(|| {
            let stateless = shared_stateless_native_contracts();
            let mut base = NativeRegistry::with_capacity(1 + stateless.len());
            base.register(Arc::new(ContractManagement::new()));
            for contract in stateless {
                base.register(Arc::clone(contract));
            }
            base
        })
        .clone();
    // Replace only slot 0 (`ContractManagement`) with a fresh stateful instance so
    // the 11 stateless native contracts never re-hash or re-insert into the IndexMap.
    registry.register(Arc::new(ContractManagement::new()));
    registry
}

/// Composes native services without depending on a ledger resolver implementation.
pub fn standard_native_services(
    witness_hash_resolver: Arc<dyn WitnessHashResolver>,
) -> EngineNativeServices {
    static STATE_READER: OnceLock<Arc<dyn NativeStateReader>> = OnceLock::new();
    static POLICY_HASH: OnceLock<UInt160> = OnceLock::new();
    EngineNativeServices {
        registry: standard_registry(),
        state_reader: Arc::clone(STATE_READER.get_or_init(|| Arc::new(StandardNativeStateReader))),
        witness_hash_resolver,
        policy_hash: *POLICY_HASH.get_or_init(|| PolicyContract::new().hash()),
        default_exec_fee_factor: PolicyContract::DEFAULT_EXEC_FEE_FACTOR,
        default_storage_price: PolicyContract::DEFAULT_STORAGE_PRICE,
    }
}

/// Standard native services wired with the shared verifying-hash resolver.
///
/// This is **the canonical production composition** used by every
/// verification/wallet engine that needs the full standard native registry. It
/// carries the real snapshot-backed [`StandardNativeStateReader`] and the
/// [`StandardWitnessHashResolver`], so contract state lookups, block height,
/// policy checks and witness resolution behave exactly as on chain. A single
/// shared instance is reused by all native-contract tests instead of per-call
/// stubs.
///
/// It is re-exported as `neo_native_contracts::default_native_services` for
/// convenience. Do not substitute the no-op builder
/// `neo_native_contracts::minimal_native_services_from_registry` here: it has
/// no state reader and resolves no witnesses, which silently breaks oracle
/// response verification and every other witness-dependent engine.
pub fn default_native_services() -> EngineNativeServices {
    static RESOLVER: OnceLock<Arc<dyn WitnessHashResolver>> = OnceLock::new();
    standard_native_services(Arc::clone(
        RESOLVER.get_or_init(|| Arc::new(StandardWitnessHashResolver)),
    ))
}

/// Production [`WitnessHashResolver`] that resolves verifying script hashes by
/// downcasting the container to the concrete `neo_protocol::payloads` types.
///
/// This reproduces the downcast semantics of `neo-core`'s
/// `StandardWitnessHashResolver` (transaction / block / header / extensible),
/// expressed over the protocol crate's payload types so the resolver can live
/// in the decomposed native-contract layer without a `neo-core` dependency.
#[derive(Debug)]
pub struct StandardWitnessHashResolver;

impl WitnessHashResolver for StandardWitnessHashResolver {
    fn resolve(
        &self,
        verifiable: &dyn neo_primitives::Verifiable,
        snapshot: &PersistenceDataCache,
    ) -> Vec<UInt160> {
        if let Some(transaction) = verifiable.as_any().downcast_ref::<Transaction>() {
            return transaction.signer_accounts();
        }
        if let Some(block) = verifiable.as_any().downcast_ref::<Block>() {
            return header_verifying_script_hashes(&block.header, snapshot);
        }
        if let Some(header) = verifiable.as_any().downcast_ref::<Header>() {
            return header_verifying_script_hashes(header, snapshot);
        }
        if let Some(extensible) = verifiable.as_any().downcast_ref::<Extensible>() {
            return vec![extensible.sender];
        }
        Vec::new()
    }
}

/// Resolves the verifying script hashes for a payload header: the genesis
/// header (zero previous hash) verifies against its own witness script hash,
/// while later headers verify against the previous block's `next_consensus`.
///
/// This is the canonical header verifying-hash policy: block and header
/// verification, the [`StandardWitnessHashResolver`] and the ledger's
/// witness-hash resolver all delegate here, so consensus-critical witness
/// selection exists in exactly one place.
pub fn header_verifying_script_hashes(
    header: &Header,
    snapshot: &PersistenceDataCache,
) -> Vec<UInt160> {
    if *header.prev_hash() == UInt256::default() {
        return vec![header.witness.script_hash()];
    }
    match LedgerContract::new().get_trimmed_block(snapshot, header.prev_hash()) {
        Ok(Some(previous)) => vec![previous.header.next_consensus],
        Ok(None) => {
            tracing::warn!(
                prev_hash = %header.prev_hash(),
                "previous header not found when verifying header"
            );
            Vec::new()
        }
        Err(err) => {
            tracing::warn!(
                prev_hash = %header.prev_hash(),
                error = %err,
                "failed to fetch previous header when verifying header"
            );
            Vec::new()
        }
    }
}

/// Native-backed reads that preserve the original snapshot and error semantics.
#[derive(Debug)]
pub struct StandardNativeStateReader;

impl NativeStateReader for StandardNativeStateReader {
    fn contract(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> CoreResult<Option<ContractState>> {
        ContractManagement::get_contract_from_snapshot(snapshot, hash)
    }

    fn contract_update_counter(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> CoreResult<Option<u16>> {
        ContractManagement::get_contract_update_counter_from_snapshot(snapshot, hash)
    }

    fn contract_id_and_update_counter(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> CoreResult<Option<(i32, u16)>> {
        ContractManagement::get_contract_id_and_update_counter_from_snapshot(snapshot, hash)
    }

    fn current_index(&self, snapshot: &PersistenceDataCache) -> CoreResult<u32> {
        LedgerContract::new().current_index(snapshot)
    }

    fn is_blocked(&self, snapshot: &PersistenceDataCache, hash: &UInt160) -> CoreResult<bool> {
        PolicyContract::new().is_blocked_snapshot(snapshot, hash)
    }

    fn whitelisted_fee(
        &self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
        method: &str,
        param_count: u32,
    ) -> CoreResult<Option<i64>> {
        PolicyContract::new().get_whitelisted_fee(snapshot, hash, method, param_count)
    }

    fn oracle_original_signers(
        &self,
        snapshot: &PersistenceDataCache,
        id: u64,
    ) -> CoreResult<Option<Vec<Signer>>> {
        let Some(request) = OracleContract::new().get_request(snapshot, id)? else {
            return Ok(None);
        };
        Ok(LedgerContract::new()
            .get_transaction_state(snapshot, &request.original_tx_id)?
            .map(|state| state.transaction().signers().to_vec()))
    }

    fn policy_hardfork_heights(
        &self,
        snapshot: &PersistenceDataCache,
    ) -> CoreResult<Vec<(Hardfork, u32)>> {
        Ok(PolicyContract::all_hardfork_heights(snapshot))
    }

    fn policy_hardfork_heights_for(
        &self,
        snapshot: &PersistenceDataCache,
        hardforks: &[Hardfork],
    ) -> CoreResult<Vec<(Hardfork, u32)>> {
        Ok(PolicyContract::policy_hardfork_heights_for(
            snapshot, hardforks,
        ))
    }
}

/// Process-wide immutable native contracts, in C# `NativeContract.Contracts`
/// order (excluding the stateful `ContractManagement`).
fn shared_stateless_native_contracts() -> &'static [Arc<dyn NativeContract>] {
    static CONTRACTS: OnceLock<Vec<Arc<dyn NativeContract>>> = OnceLock::new();
    CONTRACTS.get_or_init(|| {
        vec![
            Arc::new(StdLib::new()),
            Arc::new(CryptoLib::new()),
            Arc::new(LedgerContract::new()),
            Arc::new(NeoToken::new()),
            Arc::new(GasToken::new()),
            Arc::new(PolicyContract::new()),
            Arc::new(RoleManagement::new()),
            Arc::new(OracleContract::new()),
            Arc::new(Notary::new()),
            Arc::new(TreasuryContract::new()),
            Arc::new(TemporaryStorage::new()),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The genesis header has no previous block, so it must verify against its
    // own witness rather than a ledger lookup.
    #[test]
    fn genesis_header_verifies_against_its_own_witness() {
        let snapshot = PersistenceDataCache::new(true);
        let header = Header::new();
        assert_eq!(
            header_verifying_script_hashes(&header, &snapshot),
            vec![header.witness.script_hash()]
        );
    }

    // Guards the oracle-verification regression: engines that must observe chain
    // state have to be built from the production composition, whose policy hash
    // is the real contract hash, not from the no-op test builder.
    #[test]
    fn production_composition_wires_the_real_policy_contract() {
        let services = default_native_services();
        assert_eq!(services.policy_hash, PolicyContract::new().hash());
        assert_ne!(services.policy_hash, UInt160::zero());
    }

    #[test]
    fn minimal_composition_is_distinguishable_from_production() {
        let services = crate::minimal_native_services_from_registry(standard_registry());
        assert_eq!(services.policy_hash, UInt160::zero());
        assert_ne!(services.policy_hash, default_native_services().policy_hash);
    }
}
