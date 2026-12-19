//! Fixtures shared by the native-contract integration tests.

use neo_execution::application_engine::ApplicationEngine;
use neo_execution::composition::default_native_services;
use neo_primitives::trigger_type::TriggerType;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Block, Header, Witness};
use neo_storage::persistence::PersistenceDataCache;
use std::sync::Arc;

/// An empty block at `index` carrying the Neo genesis timestamp.
pub(crate) fn make_test_block(index: u32) -> Block {
    let header = Header::from_parts(
        0,
        UInt256::zero(),
        UInt256::zero(),
        1468595301000,
        0,
        index,
        0,
        UInt160::zero(),
        Witness::empty(),
        None,
    );
    Block::from_parts(header, vec![])
}

/// An application-trigger engine over `snapshot`: default protocol settings,
/// unlimited gas and the default native services.
pub(crate) fn make_test_engine(snapshot: Arc<PersistenceDataCache>) -> ApplicationEngine {
    ApplicationEngine::new(
        TriggerType::Application,
        None,
        snapshot,
        Some(make_test_block(0)),
        ProtocolSettings::default(),
        i64::MAX,
        None,
        default_native_services(),
    )
    .expect("create engine")
}
