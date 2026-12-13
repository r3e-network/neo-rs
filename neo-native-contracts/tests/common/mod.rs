//! Fixtures shared by the native-contract integration tests.

use neo_native_contracts::composition::default_native_services;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::execution::Block;
use neo_protocol::execution::conversions::convert_ledger_block;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_storage::persistence::PersistenceDataCache;
use std::sync::Arc;

/// An empty block at `index` carrying the Neo genesis timestamp.
pub(crate) fn make_test_block(index: u32) -> Block {
    let header = neo_protocol::execution::BlockHeader::new(
        0,
        UInt256::zero(),
        UInt256::zero(),
        1468595301000,
        0,
        index,
        0,
        UInt160::zero(),
        vec![],
    );
    Block::new(header, vec![])
}

/// An application-trigger engine over `snapshot`: default protocol settings,
/// unlimited gas and the default native services.
pub(crate) fn make_test_engine(snapshot: Arc<PersistenceDataCache>) -> ApplicationEngine {
    ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        Some(convert_ledger_block(make_test_block(0))),
        ProtocolSettings::default(),
        i64::MAX,
        None,
        default_native_services(),
    )
    .expect("create engine")
}
