//! Fixtures shared by the persistence benchmarks.

use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::block::Block;
use neo_system::NeoSystem;

/// A block with no transactions and no witness, identified by its header
/// fields only.
pub(crate) fn empty_block(index: u32, prev_hash: UInt256, timestamp: u64) -> Block {
    let mut block = Block::new();
    block.header.set_index(index);
    block.header.set_prev_hash(prev_hash);
    block.header.set_merkle_root(UInt256::zero());
    block.header.set_timestamp(timestamp);
    block.header.set_next_consensus(UInt160::zero());
    block
}

/// The multi-thread tokio runtime every persistence benchmark enters.
pub(crate) fn bench_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// The chain state every persistence benchmark starts from: the current ledger
/// height, the genesis hash it extends, and the shared base timestamp.
pub(crate) fn bench_chain_state(system: &NeoSystem) -> (u32, UInt256, u64) {
    let genesis = system.genesis_block().as_ref().clone();
    (
        system.context().ledger().current_height(),
        genesis.hash(),
        1_700_000_000_000,
    )
}
