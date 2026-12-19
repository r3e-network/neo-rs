//! Real neo-rs block execution and incremental state-root verification.

use crate::validator::upstream::ExecutionReceipt;
use anyhow::{Context, Result, bail};
use neo_execution::ledger_contract::{HashOrIndex, LedgerContract};
use neo_primitives::{TriggerType, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::ApplicationExecuted;
use neo_protocol::payloads::Block;
use neo_storage::persistence::store_provider::StoreProvider;
use neo_system::state_service::{
    StateRootNodeCacheStats, StateServiceCommitHandlers, StateServiceSettings,
    UnhandledExceptionPolicy,
};
use neo_system::{ExecutionMode, ExecutionProfileSnapshot, NeoSystem};
use std::path::Path;
use std::sync::Arc;

/// Result of executing or verifying a single block on the local validator node.
#[derive(Debug)]
pub struct ExecutionOutcome {
    /// Hash of the executed block.
    pub block_hash: UInt256,
    /// Computed state root hash after executing the block.
    pub state_root: UInt256,
    /// `None` means the block was already atomically persisted before a restart.
    /// Remote receipts are still compared with each other, and the persisted
    /// local state root is always verified again.
    pub executions: Option<Vec<ExecutionReceipt>>,
}

/// Abstraction over local deterministic block execution and state-root checkpointing.
pub trait BlockExecutor: Send + Sync {
    /// Returns the highest persisted block height, or `None` if genesis has not run.
    fn height(&self) -> Result<Option<u32>>;
    /// Returns the latest persisted block hash and state root checkpoint, if available.
    fn checkpoint(&self) -> Result<Option<crate::validator::state::VerifiedPoint>>;
    /// Executes `block` locally and returns its hash, state root, and execution receipts.
    fn execute(&self, block: Block) -> Result<ExecutionOutcome>;
}

/// Local `neo-rs` block executor backed by persistent storage and state-root tracking.
pub struct NeoExecutor {
    system: Arc<NeoSystem>,
    state_handlers: Arc<StateServiceCommitHandlers>,
    /// Set after any speculative empty-block batch failure. Physical storage may
    /// still be at the pre-batch checkpoint while committed callbacks advanced
    /// process-local MPT/root state, so only a fresh executor may continue.
    poisoned: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for NeoExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NeoExecutor")
            .field(
                "poisoned",
                &self.poisoned.load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl NeoExecutor {
    /// Opens an MDBX-backed validator executor at `data_path`.
    #[cfg(feature = "mdbx")]
    pub fn open(settings: ProtocolSettings, data_path: &Path) -> Result<Self> {
        use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider};
        use neo_storage::persistence::storage::StorageConfig;

        let config = StorageConfig {
            path: data_path.to_path_buf(),
            ..StorageConfig::default()
        };
        let provider: Arc<dyn StoreProvider> = Arc::new(MdbxStoreProvider::new(
            MdbxConfig::from_storage_config(config),
        ));
        Self::open_with_provider(settings, provider, data_path)
    }

    /// Opens offline replay storage with either durable per-block sync or
    /// catch-up batch durability (`flush_durable` checkpoints each batch).
    #[cfg(feature = "mdbx")]
    pub fn open_with_batch_durability(
        settings: ProtocolSettings,
        data_path: &Path,
        batch_durable: bool,
    ) -> Result<Self> {
        Self::open_with_provider(
            settings,
            Self::batch_durable_provider(data_path, batch_durable),
            data_path,
        )
    }

    /// Opens checkpoint-gated offline replay storage without full historical hydration.
    #[cfg(feature = "mdbx")]
    pub fn open_with_batch_durability_checkpoint_replay(
        settings: ProtocolSettings,
        data_path: &Path,
        batch_durable: bool,
    ) -> Result<Self> {
        Self::open_with_provider_and_hydration(
            settings,
            Self::batch_durable_provider(data_path, batch_durable),
            data_path,
            true,
        )
    }

    /// MDBX provider selecting `CatchUp` (synced per batch via `flush_durable`)
    /// when `batch_durable` is set, otherwise strict `Durable`.
    #[cfg(feature = "mdbx")]
    fn batch_durable_provider(data_path: &Path, batch_durable: bool) -> Arc<dyn StoreProvider> {
        use neo_storage::persistence::providers::mdbx::{
            MdbxConfig, MdbxStoreProvider, MdbxSyncProfile,
        };
        use neo_storage::persistence::storage::StorageConfig;

        let config = StorageConfig {
            path: data_path.to_path_buf(),
            ..StorageConfig::default()
        };
        let profile = if batch_durable {
            MdbxSyncProfile::CatchUp
        } else {
            MdbxSyncProfile::Durable
        };
        Arc::new(MdbxStoreProvider::new(
            MdbxConfig::from_storage_config(config).with_sync_profile(profile),
        ))
    }

    /// Opens an MDBX-backed validator executor at `data_path`.
    #[cfg(not(feature = "mdbx"))]
    pub fn open(_settings: ProtocolSettings, _data_path: &Path) -> Result<Self> {
        bail!("neo-validator was built without the required mdbx feature")
    }

    /// Opens a validator executor using a custom storage [`StoreProvider`].
    pub fn open_with_provider(
        settings: ProtocolSettings,
        provider: Arc<dyn StoreProvider>,
        data_path: &Path,
    ) -> Result<Self> {
        Self::open_with_provider_and_hydration(settings, provider, data_path, false)
    }

    fn open_with_provider_and_hydration(
        settings: ProtocolSettings,
        provider: Arc<dyn StoreProvider>,
        data_path: &Path,
        checkpoint_tip: bool,
    ) -> Result<Self> {
        std::fs::create_dir_all(data_path).with_context(|| {
            format!("failed to create validator storage {}", data_path.display())
        })?;
        let state_settings = StateServiceSettings {
            full_state: false,
            path: data_path.join("state").to_string_lossy().into_owned(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: UnhandledExceptionPolicy::StopNode,
        };
        let system = if checkpoint_tip {
            NeoSystem::new_with_state_service_deferring_genesis_checkpoint_replay(
                settings,
                Some(provider),
                Some(data_path.to_string_lossy().into_owned()),
                Some(state_settings),
            )
        } else {
            NeoSystem::new_with_state_service_deferring_genesis(
                settings,
                Some(provider),
                Some(data_path.to_string_lossy().into_owned()),
                Some(state_settings),
            )
        }
        .map_err(|error| anyhow::anyhow!("failed to open neo-rs validator system: {error}"))?;
        let state_handlers = system
            .state_commit_handlers()
            .ok_or_else(|| anyhow::anyhow!("state-root commit handler was not registered"))?;
        Ok(Self {
            system,
            state_handlers,
            poisoned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn ensure_live(&self) -> Result<()> {
        if self.poisoned.load(std::sync::atomic::Ordering::Acquire) {
            bail!(
                "validator executor is poisoned after an empty-block batch failure; reopen storage"
            )
        }
        Ok(())
    }

    /// Executes a bounded run of empty blocks with one final atomic database commit.
    /// No outcome is returned until every root record is readable from global storage.
    pub fn execute_empty_blocks(&self, mut blocks: Vec<Block>) -> Result<Vec<ExecutionOutcome>> {
        self.ensure_live()?;
        if !(2..=NeoSystem::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS).contains(&blocks.len())
            || blocks.iter().any(|block| !block.transactions.is_empty())
        {
            bail!(
                "empty-block execution requires 2..={} transaction-free blocks",
                NeoSystem::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS
            );
        }

        // Reject malformed input before starting speculative execution. These
        // validation failures do not poison an otherwise unchanged executor.
        let mut expected_height = match self.height()? {
            Some(height) => height
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("block height overflow"))?,
            None => 0,
        };
        let mut previous_hash = None;
        let mut block_hashes = Vec::with_capacity(blocks.len());
        for block in &mut blocks {
            if block.index() != expected_height {
                bail!(
                    "non-contiguous empty block {}; expected {expected_height}",
                    block.index()
                );
            }
            if previous_hash
                .as_ref()
                .is_some_and(|hash| block.prev_hash() != hash)
            {
                bail!(
                    "empty block {} does not extend its predecessor",
                    block.index()
                );
            }
            expected_height = expected_height
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("block height overflow"))?;
            previous_hash = Some(block.hash());
            block_hashes.push(previous_hash.expect("hash was just assigned"));
        }

        let result = (|| {
            let executions = self
                .system
                .persist_consecutive_empty_blocks_without_runtime_cache(blocks.clone())
                .map_err(|error| anyhow::anyhow!("neo-rs empty-block batch failed: {error}"))?;
            if executions.len() != blocks.len() {
                bail!("empty-block batch returned the wrong receipt count");
            }
            if self.height()? != blocks.last().map(neo_execution::ledger::Block::index) {
                bail!("empty-block batch did not advance persistent height to its final block");
            }

            let mut outcomes = Vec::with_capacity(blocks.len());
            for ((block, block_hash), executed) in blocks.iter().zip(block_hashes).zip(executions) {
                let state_root = self
                    .state_handlers
                    .get_state_root(block.index())
                    .map(|root| root.root_hash)
                    .ok_or_else(|| {
                        anyhow::anyhow!("empty-block batch did not persist root {}", block.index())
                    })?;
                outcomes.push(ExecutionOutcome {
                    block_hash,
                    state_root,
                    executions: Some(local_receipts(&executed)),
                });
            }
            if self.state_handlers.current_root_hash()
                != outcomes.last().map(|outcome| outcome.state_root)
            {
                bail!("empty-block batch final in-memory and persisted roots differ");
            }
            Ok(outcomes)
        })();
        if result.is_err() {
            self.poisoned
                .store(true, std::sync::atomic::Ordering::Release);
        }
        result
    }

    /// Selects canonical, automatic direct-native, or dual-execution verification.
    pub fn set_execution_mode(&self, mode: ExecutionMode) {
        self.system.set_execution_mode(mode);
    }

    /// Enables optional wall-clock profiling without changing the execution pipeline.
    pub fn set_execution_profiling(&self, enabled: bool) {
        let stats = self.system.execution_stats();
        stats.set_profiling(enabled);
        if enabled {
            let profile_stats = Arc::clone(&stats);
            let sink: neo_system::state_service::StateRootProfileSink = Arc::new(move |profile| {
                profile_stats.record_state_root_profile(
                    profile.change_extraction,
                    profile.mpt,
                    profile.mpt_detail,
                );
            });
            self.state_handlers.set_profile_sink(Some(sink));
        } else {
            self.state_handlers.set_profile_sink(None);
        }
    }

    /// Enables or bypasses MPT compact-node caching for offline A/B profiling.
    pub fn set_mpt_node_cache_enabled(&self, enabled: bool) {
        self.state_handlers.set_node_cache_enabled(enabled);
    }

    /// Starts a cold MPT-cache experiment with an explicit nonzero capacity.
    /// Call before replay begins; persistent nodes and roots are not modified.
    pub fn reset_mpt_node_cache_capacity(&self, capacity: std::num::NonZeroUsize) {
        self.state_handlers.reset_node_cache_capacity(capacity);
    }

    /// Returns store-scoped MPT cache activity for the current process.
    pub fn mpt_node_cache_stats(&self) -> StateRootNodeCacheStats {
        self.state_handlers.node_cache_stats()
    }

    /// Returns aggregate timings since profiling was enabled.
    pub fn execution_profile(&self) -> ExecutionProfileSnapshot {
        self.system.execution_stats().profile_snapshot()
    }

    /// Synchronizes all accepted writes before a batch audit watermark is flushed.
    pub fn flush_durable(&self) -> Result<()> {
        self.system
            .store()
            .try_flush_durable()
            .map_err(|error| anyhow::anyhow!("durable storage flush failed: {error}"))
    }

    /// Returns the number of transactions actually executed by direct native dispatch.
    pub fn direct_transfer_count(&self) -> u64 {
        self.system.execution_stats().direct_transfer_count()
    }

    /// Returns native-contract state entries for bounded differential diagnostics.
    /// Ledger bookkeeping and state-service internals are deliberately excluded,
    /// matching the storage domain covered by Neo's state-root MPT.
    pub fn native_contract_storage(&self) -> Vec<(i32, Vec<u8>, Vec<u8>)> {
        self.system
            .store_cache()
            .find(
                None,
                neo_storage::persistence::seek_direction::SeekDirection::Forward,
            )
            .filter(|(key, _)| (-100..0).contains(&key.id) && key.id != -4)
            .map(|(key, item)| (key.id, key.key().to_vec(), item.value_bytes().into_owned()))
            .collect()
    }

    /// Gracefully shuts down the underlying `neo-rs` system.
    pub async fn shutdown(&self) -> Result<()> {
        self.system
            .clone()
            .shutdown()
            .await
            .map_err(|error| anyhow::anyhow!("validator system shutdown failed: {error}"))
    }
}

impl BlockExecutor for NeoExecutor {
    fn height(&self) -> Result<Option<u32>> {
        self.ensure_live()?;
        let cache = self.system.store_cache();
        let ledger = LedgerContract::new();
        let genesis = neo_execution::ledger::create_genesis_block(self.system.settings()).hash();
        if !ledger.contains_block(&cache, &genesis) {
            return Ok(None);
        }
        ledger
            .current_index(&cache)
            .map(Some)
            .map_err(|error| anyhow::anyhow!("failed to read validator height: {error}"))
    }

    fn checkpoint(&self) -> Result<Option<crate::validator::state::VerifiedPoint>> {
        let Some(height) = self.height()? else {
            return Ok(None);
        };
        let cache = self.system.store_cache();
        let block = LedgerContract::new()
            .get_block(&cache, HashOrIndex::Index(height))
            .map_err(|error| anyhow::anyhow!("failed to read checkpoint block: {error}"))?
            .ok_or_else(|| anyhow::anyhow!("checkpoint block is missing"))?;
        let state_root = self
            .state_handlers
            .get_state_root(height)
            .map(|root| root.root_hash)
            .ok_or_else(|| anyhow::anyhow!("checkpoint state root is missing"))?;
        Ok(Some(crate::validator::state::VerifiedPoint {
            height,
            block_hash: block.hash(),
            state_root,
        }))
    }

    fn execute(&self, block: Block) -> Result<ExecutionOutcome> {
        self.ensure_live()?;
        let height = block.index();
        let block_hash = block.hash();
        let cache = self.system.store_cache();
        let ledger = LedgerContract::new();
        let existing = ledger
            .get_block(&cache, HashOrIndex::Index(height))
            .map_err(|error| anyhow::anyhow!("failed to read local block: {error}"))?;

        let executions = if let Some(existing) = existing {
            if self.height()? != Some(height) || existing.hash() != block_hash {
                bail!("validator storage is not at the expected contiguous height");
            }
            None
        } else {
            let expected = match self.height()? {
                Some(index) => index
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("block height overflow"))?,
                None => 0,
            };
            if height != expected {
                bail!("non-contiguous block {height}; expected {expected}");
            }
            let executed = self
                .system
                .persist_block_without_runtime_cache(block)
                .map_err(|error| anyhow::anyhow!("neo-rs block execution failed: {error}"))?;
            Some(local_receipts(&executed))
        };

        let state_root = self
            .state_handlers
            .get_state_root(height)
            .map(|root| root.root_hash)
            .ok_or_else(|| anyhow::anyhow!("neo-rs did not persist a state root at {height}"))?;
        Ok(ExecutionOutcome {
            block_hash,
            state_root,
            executions,
        })
    }
}

fn local_receipts(executions: &[ApplicationExecuted]) -> Vec<ExecutionReceipt> {
    executions
        .iter()
        .map(|execution| ExecutionReceipt {
            trigger: trigger_name(execution.trigger).to_owned(),
            vm_state: execution
                .vm_state
                .final_name()
                .unwrap_or("NON_FINAL")
                .to_owned(),
            gas_consumed: execution.gas_consumed,
            has_exception: execution
                .exception
                .as_deref()
                .is_some_and(|message| !message.is_empty()),
        })
        .collect()
}

fn trigger_name(trigger: TriggerType) -> &'static str {
    match trigger {
        TriggerType::ON_PERSIST => "OnPersist",
        TriggerType::POST_PERSIST => "PostPersist",
        TriggerType::VERIFICATION => "Verification",
        TriggerType::APPLICATION => "Application",
        TriggerType::SYSTEM => "System",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests;
