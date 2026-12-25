use super::{NativeContract, NativeMethod};
use crate::contract_state::ContractState;
use crate::error::CoreError as Error;
use crate::error::CoreResult as Result;
use neo_primitives::UInt160;
use neo_protocol::{Hardfork, ProtocolSettings};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_FEE_WHITELIST_GROUPS: usize = 4_096;
const MAX_CACHED_CONTRACT_STATES: usize = 4_096;
const MAX_CACHED_CONTRACT_QUERIES: usize = 4_096;
const MAX_CACHED_BLOCKED_ACCOUNTS: usize = 16_384;
const MAX_CACHED_CONTRACT_PRESENCE: usize = 16_384;

type FeeWhitelistMap = HashMap<(UInt160, u32), HashMap<String, Option<i64>>>;

/// Cache of native contract method metadata, mirroring the C# NativeContractsCache behaviour.
#[derive(Debug, Default)]
pub struct NativeContractsCache {
    /// Copy-on-write map of immutable native contract method descriptors so speculative
    /// forks copy only an `Arc` refcount bump instead of cloning the hash table.
    entries: Arc<HashMap<i32, Arc<NativeContractsCacheEntry>>>,
    /// Committed-state Faun fee decisions shared by persistence engines (CoW on fork).
    /// Engines that mutate contract or policy state use a private overlay instead.
    fee_whitelist: Arc<FeeWhitelistMap>,
    /// Immutable deployed contract records shared by persistence engines. The
    /// scripts and manifests stay alive across transactions without VM aliasing.
    contract_states: HashMap<UInt160, Arc<ContractState>>,
    /// Immutable ContractManagement.getContract results, including absence.
    contract_query_results: HashMap<UInt160, Option<Vec<u8>>>,
    /// Cached PolicyContract execution/storage pricing settings.
    policy_fees: Option<CachedPolicyFees>,
    /// Cached PolicyContract on-chain hardfork heights keyed by whether
    /// configuration-managed hardforks resolve through Policy storage. Reused
    /// across blocks: every Policy storage write through the engine clears it,
    /// and speculative commits invalidate via `invalidate_contract_states`.
    policy_hardfork_heights: Option<(bool, [Option<u32>; Hardfork::COUNT])>,
    /// Whether `ContractManagement` default `MinimumDeploymentFee` and
    /// `NextAvailableId` keys were verified present in the committed store.
    /// Cleared on ContractManagement storage writes and contract invalidation.
    cm_defaults_verified: bool,
    /// Committed PolicyContract blocked-account checks shared across persistence engines (CoW on fork).
    blocked_accounts: Arc<HashMap<UInt160, bool>>,
    /// Committed ContractManagement existence checks (`true` = deployed contract, `false` = plain account; CoW on fork).
    contract_presence: Arc<HashMap<UInt160, bool>>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CachedPolicyFees {
    pub store_generation: u64,
    pub faun_enabled: bool,
    pub on_persist_transition: bool,
    pub exec_fee_factor: u32,
    pub storage_price: u32,
}

impl NativeContractsCache {
    /// Seed a fresh RPC engine with a native deployment already decoded from
    /// its own read snapshot. The engine's registered contracts still take
    /// priority. Never share this cache across snapshots or with persistence.
    #[must_use]
    pub fn for_rpc_native_contract(contract: Arc<ContractState>) -> Self {
        Self::try_for_rpc_native_contract(contract).unwrap_or_default()
    }

    /// Like [`Self::for_rpc_native_contract`], returning `None` when the contract
    /// state cache is disabled or `contract` is non-native so callers avoid
    /// allocating an unused cache wrapper.
    #[must_use]
    pub fn try_for_rpc_native_contract(contract: Arc<ContractState>) -> Option<Self> {
        if contract.id < 0 && crate::env_flags::contract_state_cache_enabled() {
            let mut cache = Self::default();
            cache.cache_contract_state(contract.hash, contract);
            Some(cache)
        } else {
            None
        }
    }

    /// Clones only the immutable compiled native method descriptors while
    /// leaving all storage-backed caches empty so speculative workers still
    /// record every storage read in `RwSetTracker`.
    #[must_use]
    pub fn fork_immutable_entries(&self) -> Self {
        self.fork_for_speculation(false)
    }

    /// Clones immutable compiled native method descriptors for a speculative
    /// worker, optionally inheriting cached `PolicyContract` pricing and
    /// hardfork heights when the caller has verified `PolicyContract` has no
    /// pending writes and explicitly records policy init reads into `RwSetTracker`.
    #[must_use]
    pub fn fork_for_speculation(&self, include_policy_cache: bool) -> Self {
        self.fork_for_speculation_with_metadata(include_policy_cache, false)
    }

    /// Clones immutable compiled native method descriptors and wave-clean
    /// read-only metadata (`PolicyContract` pricing/blocks/whitelists and
    /// `ContractManagement` contract presence) for a speculative worker.
    ///
    /// Callers MUST only enable `include_policy_cache` when `PolicyContract` (`-7`)
    /// has no pending writes, and `include_contract_presence` when
    /// `ContractManagement` (`-1`) has no pending writes; every speculative cache
    /// hit records the corresponding storage key in `RwSetTracker`.
    #[must_use]
    pub fn fork_for_speculation_with_metadata(
        &self,
        include_policy_cache: bool,
        include_contract_presence: bool,
    ) -> Self {
        Self {
            entries: Arc::clone(&self.entries),
            policy_fees: include_policy_cache.then_some(self.policy_fees).flatten(),
            policy_hardfork_heights: include_policy_cache
                .then_some(self.policy_hardfork_heights)
                .flatten(),
            fee_whitelist: if include_policy_cache && include_contract_presence {
                Arc::clone(&self.fee_whitelist)
            } else {
                Arc::default()
            },
            blocked_accounts: if include_policy_cache {
                Arc::clone(&self.blocked_accounts)
            } else {
                Arc::default()
            },
            contract_presence: if include_contract_presence {
                Arc::clone(&self.contract_presence)
            } else {
                Arc::default()
            },
            ..Self::default()
        }
    }

    /// Merges read-only metadata learned by a speculative worker back into a
    /// shared block cache when the wave committed with zero writes to the
    /// corresponding native contract (`PolicyContract` / `ContractManagement`).
    pub fn merge_learned_metadata(
        &mut self,
        worker: &Self,
        include_policy_cache: bool,
        include_contract_presence: bool,
    ) {
        if !Arc::ptr_eq(&self.entries, &worker.entries)
            && worker
                .entries
                .keys()
                .any(|id| !self.entries.contains_key(id))
        {
            let target = Arc::make_mut(&mut self.entries);
            for (&id, entry) in worker.entries.iter() {
                target.entry(id).or_insert_with(|| Arc::clone(entry));
            }
        }
        if include_policy_cache {
            if !Arc::ptr_eq(&self.blocked_accounts, &worker.blocked_accounts)
                && worker
                    .blocked_accounts
                    .keys()
                    .any(|account| !self.blocked_accounts.contains_key(account))
            {
                let map = Arc::make_mut(&mut self.blocked_accounts);
                for (&account, &blocked) in worker.blocked_accounts.iter() {
                    if map.contains_key(&account) {
                        continue;
                    }
                    if map.len() >= MAX_CACHED_BLOCKED_ACCOUNTS {
                        break;
                    }
                    map.insert(account, blocked);
                }
            }
            if include_contract_presence
                && !Arc::ptr_eq(&self.fee_whitelist, &worker.fee_whitelist)
                && worker.fee_whitelist.iter().any(|(group_key, methods)| {
                    methods.keys().any(|method| {
                        !self
                            .fee_whitelist
                            .get(group_key)
                            .is_some_and(|m| m.contains_key(method))
                    })
                })
            {
                let map = Arc::make_mut(&mut self.fee_whitelist);
                for (group_key, methods) in worker.fee_whitelist.iter() {
                    for (method, &fee) in methods {
                        if map.len() >= MAX_FEE_WHITELIST_GROUPS && !map.contains_key(group_key) {
                            break;
                        }
                        map.entry(*group_key)
                            .or_default()
                            .entry(method.clone())
                            .or_insert(fee);
                    }
                }
            }
        }
        if include_contract_presence
            && !Arc::ptr_eq(&self.contract_presence, &worker.contract_presence)
            && worker
                .contract_presence
                .keys()
                .any(|hash| !self.contract_presence.contains_key(hash))
        {
            let map = Arc::make_mut(&mut self.contract_presence);
            for (&hash, &present) in worker.contract_presence.iter() {
                if map.contains_key(&hash) {
                    continue;
                }
                if map.len() >= MAX_CACHED_CONTRACT_PRESENCE {
                    break;
                }
                map.insert(hash, present);
            }
        }
    }

    /// Clears only contract-body caches while retaining wave-clean presence,
    /// blocked-account, and fee-whitelist caches when the previous speculative
    /// transaction neither mutated `ContractManagement` nor `PolicyContract`.
    pub(crate) fn clear_wave_ephemeral_entries(&mut self) {
        self.contract_states.clear();
        self.contract_query_results.clear();
    }

    /// Gets the cached entry for the given native contract, building it on demand.
    pub fn get_or_build<'a>(
        &'a mut self,
        contract: &dyn NativeContract,
    ) -> &'a NativeContractsCacheEntry {
        let contract_id = contract.id();
        if !self.entries.contains_key(&contract_id) {
            Arc::make_mut(&mut self.entries).insert(
                contract_id,
                Arc::new(NativeContractsCacheEntry::from_contract(contract)),
            );
        }
        self.entries
            .get(&contract_id)
            .expect("inserted entry must exist")
    }

    pub(super) fn whitelisted_fee(
        &self,
        hash: UInt160,
        method: &str,
        parameter_count: u32,
    ) -> Option<Option<i64>> {
        self.fee_whitelist
            .get(&(hash, parameter_count))
            .and_then(|methods| methods.get(method))
            .copied()
    }

    pub(super) fn blocked_account(&self, account: &UInt160) -> Option<bool> {
        self.blocked_accounts.get(account).copied()
    }

    pub(super) fn cache_blocked_account(&mut self, account: UInt160, blocked: bool) {
        if self.blocked_accounts.get(&account) == Some(&blocked) {
            return;
        }
        let map = Arc::make_mut(&mut self.blocked_accounts);
        if map.len() >= MAX_CACHED_BLOCKED_ACCOUNTS && !map.contains_key(&account) {
            map.clear();
        }
        map.insert(account, blocked);
    }

    pub(super) fn invalidate_blocked_accounts(&mut self) {
        if !self.blocked_accounts.is_empty() {
            if let Some(map) = Arc::get_mut(&mut self.blocked_accounts) {
                map.clear();
            } else {
                self.blocked_accounts = Arc::default();
            }
        }
    }

    pub(super) fn invalidate_fee_whitelist(&mut self) {
        if !self.fee_whitelist.is_empty() {
            if let Some(map) = Arc::get_mut(&mut self.fee_whitelist) {
                map.clear();
            } else {
                self.fee_whitelist = Arc::default();
            }
        }
        self.policy_fees = None;
        self.policy_hardfork_heights = None;
        self.invalidate_blocked_accounts();
    }

    pub(super) fn invalidate_policy_fees(&mut self) {
        self.policy_fees = None;
        self.policy_hardfork_heights = None;
    }

    pub(super) fn policy_hardfork_heights(
        &self,
        policy_backed_config: bool,
    ) -> Option<[Option<u32>; Hardfork::COUNT]> {
        self.policy_hardfork_heights
            .and_then(|(backed, heights)| (backed == policy_backed_config).then_some(heights))
    }

    pub(super) fn cache_policy_hardfork_heights(
        &mut self,
        policy_backed_config: bool,
        heights: [Option<u32>; Hardfork::COUNT],
    ) {
        self.policy_hardfork_heights = Some((policy_backed_config, heights));
    }

    pub(super) fn invalidate_policy_hardfork_heights(&mut self) {
        self.policy_hardfork_heights = None;
    }

    /// Returns true when `ContractManagement` initialization keys were verified
    /// present in the committed store.
    pub fn contract_management_defaults_verified(&self) -> bool {
        self.cm_defaults_verified
    }

    /// Records that `ContractManagement` initialization keys are present.
    pub fn mark_contract_management_defaults_verified(&mut self) {
        self.cm_defaults_verified = true;
    }

    pub(super) fn invalidate_contract_management_defaults(&mut self) {
        self.cm_defaults_verified = false;
    }

    pub(super) fn policy_fees(
        &self,
        store_generation: u64,
        faun_enabled: bool,
        on_persist_transition: bool,
    ) -> Option<(u32, u32)> {
        self.policy_fees.and_then(|entry| {
            (entry.store_generation == store_generation
                && entry.faun_enabled == faun_enabled
                && entry.on_persist_transition == on_persist_transition)
                .then_some((entry.exec_fee_factor, entry.storage_price))
        })
    }

    pub(super) fn cache_policy_fees(&mut self, entry: CachedPolicyFees) {
        self.policy_fees = Some(entry);
    }

    pub(super) fn contract_state(&self, hash: &UInt160) -> Option<Arc<ContractState>> {
        self.contract_states.get(hash).cloned()
    }

    pub(super) fn cache_contract_state(&mut self, hash: UInt160, contract: Arc<ContractState>) {
        if self.contract_states.len() >= MAX_CACHED_CONTRACT_STATES
            && !self.contract_states.contains_key(&hash)
        {
            self.contract_states.clear();
        }
        self.contract_states.insert(hash, contract);
    }

    pub(super) fn contract_query_result(&self, hash: &UInt160) -> Option<Option<Vec<u8>>> {
        self.contract_query_results.get(hash).cloned()
    }

    pub(super) fn cache_contract_query_result(&mut self, hash: UInt160, result: Option<Vec<u8>>) {
        if self.contract_query_results.len() >= MAX_CACHED_CONTRACT_QUERIES
            && !self.contract_query_results.contains_key(&hash)
        {
            self.contract_query_results.clear();
        }
        self.contract_query_results.insert(hash, result);
    }

    /// Returns the cached contract-existence flag (`Some(true)` = deployed contract,
    /// `Some(false)` = plain account, `None` = not yet cached).
    #[must_use]
    pub fn contract_presence_cached(&self, hash: &UInt160) -> Option<bool> {
        self.contract_presence.get(hash).copied()
    }

    pub(super) fn contract_presence(&self, hash: &UInt160) -> Option<bool> {
        self.contract_presence.get(hash).copied()
    }

    /// Caches contract presence (`true` = deployed contract, `false` = plain account).
    pub fn cache_contract_presence(&mut self, hash: UInt160, exists: bool) {
        if self.contract_presence.get(&hash) == Some(&exists) {
            return;
        }
        let map = Arc::make_mut(&mut self.contract_presence);
        if map.len() >= MAX_CACHED_CONTRACT_PRESENCE && !map.contains_key(&hash) {
            map.clear();
        }
        map.insert(hash, exists);
    }

    /// Clears cached contract metadata query results and Faun whitelist decisions.
    pub fn invalidate_contract_states(&mut self) {
        self.contract_states.clear();
        self.contract_query_results.clear();
        if !self.contract_presence.is_empty() {
            if let Some(map) = Arc::get_mut(&mut self.contract_presence) {
                map.clear();
            } else {
                self.contract_presence = Arc::default();
            }
        }
        self.cm_defaults_verified = false;
        self.invalidate_fee_whitelist();
    }
}

/// Cached metadata for a single native contract.
#[derive(Debug)]
pub struct NativeContractsCacheEntry {
    methods_by_name: HashMap<String, Vec<Arc<NativeMethod>>>,
}

impl NativeContractsCacheEntry {
    fn from_contract(contract: &dyn NativeContract) -> Self {
        let mut methods_by_name: HashMap<String, Vec<Arc<NativeMethod>>> = HashMap::new();
        for method in contract.methods() {
            methods_by_name
                .entry(method.name.clone())
                .or_default()
                .push(Arc::new(method.clone()));
        }

        Self { methods_by_name }
    }

    fn find_method_with(
        &self,
        name: &str,
        parameter_count: usize,
        hf_checker: impl Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Result<Option<&Arc<NativeMethod>>> {
        let Some(candidates) = self.methods_by_name.get(name) else {
            return Ok(None);
        };

        let mut active = candidates.iter().filter(|method| {
            method.parameters.len() == parameter_count
                && method.is_active_with(&hf_checker, block_height)
        });

        let Some(selected) = active.next() else {
            return Ok(None);
        };

        if active.next().is_some() {
            return Err(Error::invalid_operation(format!(
                "Ambiguous native method '{name}({parameter_count})' at height {block_height}"
            )));
        }

        Ok(Some(selected))
    }

    fn find_method(
        &self,
        name: &str,
        parameter_count: usize,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Result<Option<&Arc<NativeMethod>>> {
        self.find_method_with(
            name,
            parameter_count,
            |hf, h| settings.is_hardfork_enabled(hf, h),
            block_height,
        )
    }

    /// Gets the method metadata entry matching `name`, `parameter_count`, and activation state.
    pub fn get_method(
        &self,
        name: &str,
        parameter_count: usize,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Result<Option<&NativeMethod>> {
        Ok(self
            .find_method(name, parameter_count, settings, block_height)?
            .map(AsRef::as_ref))
    }

    /// Gets shared immutable metadata using an explicit hardfork checker (including Policy state).
    pub fn get_method_shared_with(
        &self,
        name: &str,
        parameter_count: usize,
        hf_checker: impl Fn(Hardfork, u32) -> bool,
        block_height: u32,
    ) -> Result<Option<Arc<NativeMethod>>> {
        Ok(self
            .find_method_with(name, parameter_count, hf_checker, block_height)?
            .cloned())
    }

    /// Gets shared immutable metadata so callers can release the cache lock
    /// without deep-cloning method names and parameter vectors on every call.
    pub fn get_method_shared(
        &self,
        name: &str,
        parameter_count: usize,
        settings: &ProtocolSettings,
        block_height: u32,
    ) -> Result<Option<Arc<NativeMethod>>> {
        self.get_method_shared_with(
            name,
            parameter_count,
            |hf, h| settings.is_hardfork_enabled(hf, h),
            block_height,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::ContractParameterType;
    use neo_protocol::Hardfork;

    fn overload(
        cpu_fee: i64,
        active: Option<Hardfork>,
        deprecated: Option<Hardfork>,
    ) -> Arc<NativeMethod> {
        let mut method = NativeMethod::new(
            "balanceOf".to_string(),
            cpu_fee,
            true,
            0,
            vec![ContractParameterType::Hash160],
            ContractParameterType::Integer,
        )
        .with_parameter_names(vec!["account".to_string()]);
        method.active_in = active;
        method.deprecated_in = deprecated;
        Arc::new(method)
    }

    #[test]
    fn shared_lookup_preserves_overload_activation_and_metadata_identity() {
        let legacy = overload(1, None, Some(Hardfork::HfFaun));
        let faun = overload(2, Some(Hardfork::HfFaun), None);
        let entry = NativeContractsCacheEntry {
            methods_by_name: HashMap::from([(
                "balanceOf".to_string(),
                vec![Arc::clone(&legacy), Arc::clone(&faun)],
            )]),
        };
        let mut settings = ProtocolSettings::default();
        settings.hardforks.insert(Hardfork::HfFaun, 10);

        let before = entry
            .get_method_shared("balanceOf", 1, &settings, 9)
            .expect("legacy lookup")
            .expect("legacy method");
        let after = entry
            .get_method_shared("balanceOf", 1, &settings, 10)
            .expect("Faun lookup")
            .expect("Faun method");
        let after_again = entry
            .get_method_shared("balanceOf", 1, &settings, 11)
            .expect("repeated Faun lookup")
            .expect("Faun method");

        assert!(Arc::ptr_eq(&before, &legacy));
        assert!(Arc::ptr_eq(&after, &faun));
        assert!(Arc::ptr_eq(&after, &after_again));
        assert_eq!(before.cpu_fee, 1);
        assert_eq!(after.cpu_fee, 2);
        assert_eq!(after.parameters, vec![ContractParameterType::Hash160]);
        assert_eq!(after.parameter_names, vec!["account".to_string()]);
        assert!(after.safe);
        assert_eq!(after.return_type, ContractParameterType::Integer);
        assert!(std::ptr::eq(
            entry
                .get_method("balanceOf", 1, &settings, 10)
                .expect("borrowed lookup")
                .expect("borrowed method"),
            after.as_ref()
        ));
        assert!(
            entry
                .get_method_shared("balanceOf", 2, &settings, 10)
                .expect("parameter-count lookup")
                .is_none()
        );
    }

    #[test]
    fn shared_lookup_still_rejects_ambiguous_active_overloads() {
        let method = overload(1, None, None);
        let entry = NativeContractsCacheEntry {
            methods_by_name: HashMap::from([(
                "balanceOf".to_string(),
                vec![Arc::clone(&method), method],
            )]),
        };

        let error = entry
            .get_method_shared("balanceOf", 1, &ProtocolSettings::default(), 0)
            .expect_err("duplicate active overloads must fail");
        assert!(error.to_string().contains("Ambiguous native method"));
    }
}
