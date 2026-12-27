use super::*;
use neo_storage::persistence::providers::memory_store_provider::MemoryStoreProvider;

fn next_block(parent: &Block) -> Block {
    let mut header = neo_protocol::payloads::Header::new();
    header.set_index(parent.index() + 1);
    header.set_prev_hash(parent.hash());
    header.set_timestamp(parent.header.timestamp() + 1_000);
    header.set_next_consensus(*parent.header.next_consensus());
    Block {
        header,
        transactions: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execution_rejects_a_disconnected_first_block_before_speculation() {
    let settings = ProtocolSettings::default();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    let temp = tempfile::tempdir().unwrap();
    let executor = NeoExecutor::open_with_provider(
        settings,
        Arc::new(MemoryStoreProvider::new()),
        temp.path(),
    )
    .unwrap();
    let mut wrong_genesis = genesis.clone();
    wrong_genesis.header.set_timestamp(genesis.timestamp() + 1);
    assert!(executor.execute(wrong_genesis).is_err());
    assert_eq!(executor.checkpoint().unwrap(), None);
    executor.execute(genesis.clone()).unwrap();
    let checkpoint = executor.checkpoint().unwrap();

    let first = next_block(&genesis);
    let mut disconnected = first.clone();
    disconnected.header.set_prev_hash(UInt256::zero());
    let pair = vec![disconnected.clone(), next_block(&disconnected)];
    assert!(executor.execute(disconnected).is_err());
    assert!(executor.execute_empty_blocks(pair.clone()).is_err());
    assert!(executor.execute_root_batch(pair).is_err());

    let mut second = next_block(&first);
    second.header.set_prev_hash(genesis.hash());
    assert!(
        executor
            .execute_root_batch(vec![first.clone(), second])
            .is_err()
    );
    assert!(executor.execute_root_batch(vec![first.clone()]).is_err());
    assert_eq!(executor.checkpoint().unwrap(), checkpoint);
    executor.execute(first).unwrap();
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn real_genesis_execution_is_persistent_and_idempotent() {
    let settings = ProtocolSettings::default();
    let temp = tempfile::TempDir::new().unwrap();
    let executor = NeoExecutor::open_with_provider(
        settings.clone(),
        Arc::new(MemoryStoreProvider::new()),
        temp.path(),
    )
    .unwrap();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    let expected_hash = genesis.clone().hash();
    let first = executor.execute(genesis.clone()).unwrap();
    assert_eq!(first.block_hash, expected_hash);
    assert!(first.executions.is_some());
    assert_eq!(executor.height().unwrap(), Some(0));
    let second = executor.execute(genesis).unwrap();
    assert_eq!(second.state_root, first.state_root);
    assert!(second.executions.is_none());
    executor.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn opt_in_profiling_observes_real_stages_without_changing_state() {
    let settings = ProtocolSettings::default();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    let baseline_dir = tempfile::TempDir::new().unwrap();
    let baseline = NeoExecutor::open_with_provider(
        settings.clone(),
        Arc::new(MemoryStoreProvider::new()),
        baseline_dir.path(),
    )
    .unwrap();
    let expected = baseline.execute(genesis.clone()).unwrap();
    assert_eq!(baseline.execution_profile().blocks, 0);
    assert!(!baseline.execution_profile().enabled);
    baseline.shutdown().await.unwrap();

    let profiled_dir = tempfile::TempDir::new().unwrap();
    let profiled = NeoExecutor::open_with_provider(
        settings,
        Arc::new(MemoryStoreProvider::new()),
        profiled_dir.path(),
    )
    .unwrap();
    profiled.set_execution_profiling(true);
    let actual = profiled.execute(genesis).unwrap();
    assert_eq!(actual.state_root, expected.state_root);
    let profile = profiled.execution_profile();
    assert!(profile.enabled);
    assert_eq!(profile.blocks, 1);
    assert_eq!(profile.transaction_executions, 0);
    assert!(!profile.snapshot_open.is_zero());
    assert!(!profile.on_persist.is_zero());
    assert!(!profile.post_persist.is_zero());
    assert!(!profile.participant_precommit.is_zero());
    assert!(!profile.state_change_extraction.is_zero());
    assert!(!profile.mpt.is_zero());
    assert!(!profile.mpt_update.is_zero());
    assert!(!profile.mpt_commit.is_zero());
    assert!(!profile.mpt_root_hash.is_zero());
    assert!(!profile.mpt_hash.is_zero());
    assert!(!profile.mpt_serialization.is_zero());
    assert!(!profile.mpt_hash256.is_zero());
    assert!(!profile.mpt_node_encode.is_zero());
    assert!(!profile.mpt_node_write.is_zero());
    assert!(!profile.store_commit.is_zero());
    profiled.set_execution_profiling(false);
    assert!(!profiled.execution_profile().enabled);
    profiled.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn mdbx_restart_recovers_mpt_and_checkpoint_without_reexecution() {
    let settings = ProtocolSettings::default();
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("validator-store");
    let first = NeoExecutor::open(settings.clone(), &path).unwrap();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    let executed = first.execute(genesis.clone()).unwrap();
    first.shutdown().await.unwrap();
    drop(first);

    let reopened = NeoExecutor::open(settings, &path).unwrap();
    let checkpoint = reopened.checkpoint().unwrap().unwrap();
    assert_eq!(checkpoint.height, 0);
    assert_eq!(checkpoint.block_hash, executed.block_hash);
    assert_eq!(checkpoint.state_root, executed.state_root);
    assert_eq!(
        reopened
            .state_handlers
            .current_root_hash()
            .expect("recovered MPT root"),
        executed.state_root
    );
    let replayed = reopened.execute(genesis).unwrap();
    assert!(replayed.executions.is_none());
    assert_eq!(replayed.state_root, executed.state_root);
    reopened.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn consecutive_blocks_advance_pointer_before_return_and_after_restart() {
    use neo_primitives::UInt160;
    use neo_protocol::payloads::Header;
    use neo_protocol::witness::Witness;

    let settings = ProtocolSettings::default();
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("validator-store");
    let executor = NeoExecutor::open(settings.clone(), &path).unwrap();
    let mut previous = neo_execution::ledger::create_genesis_block(&settings);
    executor.execute(previous.clone()).unwrap();

    let mut final_outcome = None;
    for index in 1..=3 {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous.hash());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let block = Block {
            header,
            transactions: Vec::new(),
        };
        let outcome = executor.execute(block.clone()).unwrap();
        assert_eq!(executor.height().unwrap(), Some(index));
        assert_eq!(executor.checkpoint().unwrap().unwrap().height, index);
        assert_eq!(
            executor.checkpoint().unwrap().unwrap().block_hash,
            block.hash()
        );
        previous = block;
        final_outcome = Some(outcome);
    }
    let final_outcome = final_outcome.unwrap();
    executor.shutdown().await.unwrap();
    drop(executor);

    let reopened = NeoExecutor::open(settings, &path).unwrap();
    assert_eq!(reopened.height().unwrap(), Some(3));
    let checkpoint = reopened.checkpoint().unwrap().unwrap();
    assert_eq!(checkpoint.height, 3);
    assert_eq!(checkpoint.block_hash, previous.hash());
    assert_eq!(checkpoint.state_root, final_outcome.state_root);
    assert_eq!(
        reopened.state_handlers.current_root_hash(),
        Some(final_outcome.state_root)
    );
    let replayed = reopened.execute(previous).unwrap();
    assert!(replayed.executions.is_none());
    assert_eq!(replayed.state_root, final_outcome.state_root);
    reopened.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_block_write_back_matches_every_single_block_result() {
    use neo_primitives::UInt160;
    use neo_protocol::payloads::Header;
    use neo_protocol::witness::Witness;

    let settings = ProtocolSettings::default();
    let baseline_dir = tempfile::TempDir::new().unwrap();
    let batched_dir = tempfile::TempDir::new().unwrap();
    let baseline = NeoExecutor::open_with_provider(
        settings.clone(),
        Arc::new(MemoryStoreProvider::new()),
        baseline_dir.path(),
    )
    .unwrap();
    let batched = NeoExecutor::open_with_provider(
        settings.clone(),
        Arc::new(MemoryStoreProvider::new()),
        batched_dir.path(),
    )
    .unwrap();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    assert_eq!(
        baseline.execute(genesis.clone()).unwrap().state_root,
        batched.execute(genesis.clone()).unwrap().state_root
    );

    let block_count = 2 * settings.committee_members_count() as u32 + 2;
    let mut blocks = Vec::with_capacity(block_count as usize);
    let mut previous = genesis;
    for index in 1..=block_count {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous.hash());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let block = Block {
            header,
            transactions: Vec::new(),
        };
        blocks.push(block.clone());
        previous = block;
    }

    let expected = blocks
        .iter()
        .cloned()
        .map(|block| baseline.execute(block).unwrap())
        .collect::<Vec<_>>();
    let actual = batched.execute_empty_blocks(blocks).unwrap();
    assert_eq!(actual.len(), expected.len());
    for (height, (expected, actual)) in expected.iter().zip(&actual).enumerate() {
        assert_eq!(actual.block_hash, expected.block_hash, "hash at {height}");
        assert_eq!(actual.state_root, expected.state_root, "root at {height}");
        assert_eq!(
            actual.executions, expected.executions,
            "receipts at {height}"
        );
    }
    assert_eq!(
        batched.native_contract_storage(),
        baseline.native_contract_storage()
    );
    assert_eq!(batched.height().unwrap(), baseline.height().unwrap());
    assert_eq!(
        batched.state_handlers.current_root_hash(),
        baseline.state_handlers.current_root_hash()
    );
    baseline.shutdown().await.unwrap();
    batched.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn empty_block_write_back_reopens_every_root_and_is_idempotent() {
    use neo_primitives::UInt160;
    use neo_protocol::payloads::Header;
    use neo_protocol::witness::Witness;

    let settings = ProtocolSettings::default();
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("validator-store");
    let executor = NeoExecutor::open(settings.clone(), &path).unwrap();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    executor.execute(genesis.clone()).unwrap();
    let mut previous = genesis;
    let mut blocks = Vec::new();
    for index in 1..=8 {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous.hash());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let block = Block {
            header,
            transactions: Vec::new(),
        };
        blocks.push(block.clone());
        previous = block;
    }
    let outcomes = executor.execute_empty_blocks(blocks.clone()).unwrap();
    executor.shutdown().await.unwrap();
    drop(executor);

    let reopened = NeoExecutor::open(settings, &path).unwrap();
    for (block, outcome) in blocks.iter().zip(&outcomes) {
        assert_eq!(
            reopened
                .state_handlers
                .get_state_root(block.index())
                .map(|root| root.root_hash),
            Some(outcome.state_root)
        );
    }
    let checkpoint = reopened.checkpoint().unwrap().unwrap();
    assert_eq!(checkpoint.height, 8);
    assert_eq!(checkpoint.block_hash, outcomes[7].block_hash);
    assert_eq!(checkpoint.state_root, outcomes[7].state_root);
    let replayed = reopened.execute(blocks[7].clone()).unwrap();
    assert!(replayed.executions.is_none());
    assert_eq!(replayed.state_root, outcomes[7].state_root);
    reopened.shutdown().await.unwrap();
}

#[cfg(feature = "mdbx")]
#[tokio::test(flavor = "multi_thread")]
async fn empty_block_batch_failure_is_atomic_and_poisons_until_reopen() {
    use neo_primitives::UInt160;
    use neo_protocol::payloads::Header;
    use neo_protocol::witness::Witness;

    struct FailSecondBlock;
    impl neo_system::events::handlers::CommittingHandler for FailSecondBlock {
        fn blockchain_committing_handler(
            &self,
            _system: Option<&neo_system::NeoSystem>,
            _block: &neo_protocol::payloads::Block,
            _snapshot: &neo_storage::persistence::PersistenceDataCache,
            _application_executed_list: &[ApplicationExecuted],
        ) {
        }

        fn try_blockchain_committing_handler(
            &self,
            _system: Option<&neo_system::NeoSystem>,
            block: &neo_protocol::payloads::Block,
            _snapshot: &neo_storage::persistence::PersistenceDataCache,
            _application_executed_list: &[ApplicationExecuted],
        ) -> neo_system::events::handlers::CoreResult<()> {
            if block.index() == 2 {
                return Err(std::io::Error::other("injected empty-batch precommit failure").into());
            }
            Ok(())
        }
    }

    let settings = ProtocolSettings::default();
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().join("validator-store");
    let executor = NeoExecutor::open(settings.clone(), &path).unwrap();
    let genesis = neo_execution::ledger::create_genesis_block(&settings);
    executor.execute(genesis.clone()).unwrap();
    executor
        .system
        .register_committing_handler(Arc::new(FailSecondBlock))
        .unwrap();
    let mut blocks = Vec::new();
    let mut previous = genesis;
    for index in 1..=2 {
        let mut header = Header::new();
        header.set_index(index);
        header.set_prev_hash(previous.hash());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(u64::from(index) * 1_000);
        header.witness = Witness::new();
        let block = Block {
            header,
            transactions: Vec::new(),
        };
        blocks.push(block.clone());
        previous = block;
    }

    let error = executor.execute_empty_blocks(blocks.clone()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected empty-batch precommit failure")
    );
    assert!(
        executor
            .height()
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );
    assert!(
        executor
            .execute(blocks[0].clone())
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );
    assert!(
        executor
            .execute_empty_blocks(blocks.clone())
            .unwrap_err()
            .to_string()
            .contains("poisoned")
    );
    executor.shutdown().await.unwrap();
    drop(executor);

    let reopened = NeoExecutor::open(settings, &path).unwrap();
    assert_eq!(reopened.height().unwrap(), Some(0));
    assert!(reopened.state_handlers.get_state_root(1).is_none());
    assert!(reopened.state_handlers.get_state_root(2).is_none());
    for block in blocks {
        reopened.execute(block).unwrap();
    }
    assert_eq!(reopened.height().unwrap(), Some(2));
    reopened.shutdown().await.unwrap();
}
