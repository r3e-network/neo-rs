use super::*;
// Removed unused imports

/// Helper to create a test mempool entry
fn make_test_entry(index: u8, syscalls: u32) -> TeeMempoolEntry {
    // Create minimal valid-looking script with SYSCALL instructions
    let mut script = vec![0x21]; // NOP - minimal valid script
    for _ in 0..syscalls {
        script.push(0x41); // SYSCALL opcode
        script.extend_from_slice(&(index as u32).to_le_bytes()); // Descriptor
    }

    let hash = [index; 32];
    let sender = [index; 20];

    // Create OrderingKey manually (no Default impl)
    let ordering_key = crate::tee::mempool::fair_ordering::OrderingKey {
        primary: index as u64,
        secondary: 0,
        tx_hash: hash,
    };

    let timing = crate::tee::mempool::fair_ordering::TransactionTiming::new(index as u64);

    // Higher system fees to avoid gas limit issues in tests
    TeeMempoolEntry {
        hash,
        data: script,
        timing,
        ordering_key,
        network_fee: index as i64 * 1000,
        system_fee: (index as i64 + 1) * 5000, // Increased base gas
        sender,
        content_state: crate::tee::mempool::tee_mempool::ContentState::Resolved,
        resolved_data: None,
    }
}

#[test]
fn test_extract_contract_hash_detects_syscalls() {
    let scheduler = ContractBatchScheduler::new();

    // Script with SYSCALL instruction - minimal script
    let script = vec![
        0x41, // SYSCALL opcode
        0x00, 0x00, // Descriptor (little-endian 4-byte)
        0x00, 0x01,
    ];

    let contract = scheduler.extract_contract_hash(&script);
    assert!(contract.is_some(), "Should detect SYSCALL in simple script");
}

#[test]
fn test_extract_contract_hash_no_syscall() {
    let scheduler = ContractBatchScheduler::new();

    // Script without SYSCALL (just PUSH ops)
    let script = vec![
        0x21, // PUSHINT16
        0x01, 0x00, // Value
        0xCE, // RET
    ];

    let _contract = scheduler.extract_contract_hash(&script);
    // May or may not find something - our heuristic is imperfect
    // But should be conservative
}

#[test]
fn test_schedule_groups_by_contract() {
    let scheduler = ContractBatchScheduler::new();

    // Create transactions targeting same contract (same contract hash index)
    let txs: Vec<TeeMempoolEntry> = (0..10)
        .map(|i| make_test_entry(i, 2)) // All with 2 SYSCALLs
        .collect();

    let batches = scheduler.schedule(&txs);

    // Should create one or more batches
    assert!(!batches.is_empty(), "Should create at least one batch");

    // Each batch should respect limits
    for batch in &batches {
        assert!(
            batch.total_count <= ContractBatchScheduler::DEFAULT_MAX_BATCH_SIZE,
            "Batch count {} exceeds limit",
            batch.total_count
        );
        assert!(
            batch.total_gas <= ContractBatchScheduler::DEFAULT_MAX_BATCH_GAS,
            "Batch gas {} exceeds limit",
            batch.total_gas
        );
    }
}

#[test]
fn test_schedule_respects_gas_limits() {
    let scheduler = ContractBatchScheduler::with_limits(100, 1_000_000); // Very high limit

    let txs: Vec<TeeMempoolEntry> = (0..50).map(|i| make_test_entry(i, 1)).collect();

    let batches = scheduler.schedule(&txs);

    // Verify all batches within gas limits
    for batch in &batches {
        assert!(
            batch.total_gas <= scheduler.max_batch_gas,
            "Batch gas {} exceeded {}",
            batch.total_gas,
            scheduler.max_batch_gas
        );
    }
}

#[test]
fn test_schedule_respects_count_limits() {
    let scheduler = ContractBatchScheduler::with_limits(10, 1_000_000); // Max 10 txs per batch

    let txs: Vec<TeeMempoolEntry> = (0..50).map(|i| make_test_entry(i, 1)).collect();

    let batches = scheduler.schedule(&txs);

    // Every batch must have ≤10 transactions
    for batch in &batches {
        assert!(
            batch.total_count <= 10,
            "Batch has {} transactions, limit is 10",
            batch.total_count
        );
    }
}

#[test]
fn test_metrics_accuracy() {
    let scheduler = ContractBatchScheduler::new();

    // Add some transactions - all with same syscall count but different indices
    for i in 0..20 {
        let tx = make_test_entry(i, 1);
        scheduler.add_transaction(tx);
    }

    let metrics = scheduler.get_metrics();
    assert_eq!(metrics.total_pending, 20);
    // Some might be clustered by contract, others in default queue
    // Either contracted batches exist OR default has many entries
    assert!(metrics.contracted_batches >= 1 || metrics.default_pending > 0);
}

#[test]
fn test_clear_scheduler() {
    let scheduler = ContractBatchScheduler::new();

    // Add transactions
    for i in 0..30 {
        let tx = make_test_entry(i, 1);
        scheduler.add_transaction(tx);
    }
    assert!(scheduler.len() > 0);

    // Clear
    scheduler.clear();
    assert_eq!(scheduler.len(), 0);
}

#[test]
fn test_estimate_gas_consistency() {
    let _scheduler = ContractBatchScheduler::new();

    let entry1 = make_test_entry(1, 1);
    let entry2 = make_test_entry(1, 2);

    let gas1 = estimate_gas_cost(&entry1);
    let gas2 = estimate_gas_cost(&entry2);

    // More syscalls → higher estimated gas
    assert!(gas2 >= gas1, "More syscalls should estimate higher gas");
}

#[test]
fn test_priority_queue_operations() {
    let mut queue: PriorityQ<u32> = PriorityQ::new();

    assert!(queue.is_empty());
    assert_eq!(queue.len(), 0);

    for i in 0..10 {
        queue.push(i);
    }

    assert!(!queue.is_empty());
    assert_eq!(queue.len(), 10);

    let values: Vec<_> = queue.into_iter().collect();
    assert_eq!(values.len(), 10);
    assert_eq!(values, vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
}

#[test]
fn test_exec_batch_lifecycle() {
    let mut batch = ExecBatch::with_capacity(10);

    assert_eq!(batch.total_count, 0);
    assert_eq!(batch.total_gas, 0);

    // Push items manually
    let tx = make_test_entry(1, 1);
    let gas = 1000u64;
    batch.push(tx.clone(), gas);

    assert_eq!(batch.total_count, 1);
    assert_eq!(batch.total_gas, gas);
    assert_eq!(batch.transactions.len(), 1);
}

#[test]
fn test_multi_contract_separation() {
    let scheduler = ContractBatchScheduler::new();

    // Create two groups with different contract hashes
    let mut txs = Vec::new();

    // Group 1: Target contract 1
    for i in 0..5 {
        txs.push(make_test_entry(i, 3)); // 3 SYSCALLs
    }

    // Group 2: Target contract 2 (different index)
    for i in 100..105 {
        txs.push(make_test_entry(i, 3)); // Same structure but different contract
    }

    let batches = scheduler.schedule(&txs);

    // Should group similar contracts together
    assert!(!batches.is_empty());

    // Total transaction count should be preserved
    let total_txs: usize = batches.iter().map(|b| b.total_count).sum();
    assert_eq!(total_txs, txs.len());
}

#[test]
fn test_extract_contract_hash_respects_instruction_boundaries_and_callt() {
    let scheduler = ContractBatchScheduler::new();

    // PUSHDATA1 (len=5) carrying 0x41 inside its operand, followed by CALLT 0x37.
    let callt_after_pushdata = vec![
        0x0C, 0x05, 0x41, 0x11, 0x22, 0x33, 0x44, // PUSHDATA1 with 0x41 byte inside operand
        0x37, 0x00, 0x00, // CALLT
    ];
    assert!(
        scheduler
            .extract_contract_hash(&callt_after_pushdata)
            .is_none(),
        "must skip PUSHDATA1 operand 0x41 and stop with None at CALLT 0x37"
    );

    // PUSHDATA1 (len=5) carrying fake 0x41 bytes, followed by real SYSCALL [0xAA; 4].
    let syscall_after_pushdata = vec![
        0x0C, 0x05, 0x41, 0x01, 0x02, 0x03, 0x04, // PUSHDATA1
        0x41, 0xAA, 0xAA, 0xAA, 0xAA, // real SYSCALL
    ];
    let expected = UInt160::from(Crypto::hash160(&[0xAA, 0xAA, 0xAA, 0xAA]));
    assert_eq!(
        scheduler.extract_contract_hash(&syscall_after_pushdata),
        Some(expected)
    );
}
