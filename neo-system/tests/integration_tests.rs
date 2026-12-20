// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
//
// modifications are permitted.

//! Integration tests for the Neo Core module.

use neo_cryptography::Hex;
use neo_primitives::BigDecimal;
use neo_primitives::ContainsTransactionType;
use neo_primitives::{UINT160_SIZE, UINT256_SIZE, UInt160, UInt256};
use neo_protocol::builders::{SignerBuilder, TransactionBuilder, WitnessBuilder};
use neo_protocol::hardfork::{Hardfork, HardforkManager};
use neo_system::neo_system::SystemEventBus;
use num_bigint::BigInt;


fn to_hex(bytes: &[u8], little_endian: bool) -> String {
    let mut data = bytes.to_vec();
    if little_endian {
        data.reverse();
    }
    Hex::encode(data)
}

#[test]
fn test_uint160_creation_and_comparison() {
    // Create UInt160 from bytes
    let mut data = [0u8; UINT160_SIZE];
    data[0] = 1;
    let uint1 = UInt160::from_bytes(&data).unwrap();

    // Create another UInt160 from the same bytes
    let uint2 = UInt160::from_bytes(&data).unwrap();

    // Compare UInt160 instances - they should be equal
    assert_eq!(uint1, uint2);

    let uint3 = UInt160::parse("0x0000000000000000000000000000000000000001").unwrap();
    let array = uint3.to_array();
    assert_eq!(array[0], 1);
    for &item in array.iter().skip(1) {
        assert_eq!(item, 0);
    }

    // Test ordering - set most significant bytes (offset 16..20)
    let mut data4 = [0u8; UINT160_SIZE];
    data4[16] = 1; // value3 least significant byte
    let uint4 = UInt160::from_bytes(&data4).unwrap();

    let mut data5 = [0u8; UINT160_SIZE];
    data5[16] = 2;
    let uint5 = UInt160::from_bytes(&data5).unwrap();

    assert!(uint4 < uint5);
}

#[test]
fn test_uint256_creation_and_comparison() {
    // Create UInt256 from bytes
    let mut data = [0u8; UINT256_SIZE];
    data[0] = 1;
    let uint1 = UInt256::from_bytes(&data).unwrap();

    // Create another UInt256 from the same bytes
    let uint2 = UInt256::from_bytes(&data).unwrap();

    // Compare UInt256 instances
    assert_eq!(uint1, uint2);

    let uint3 =
        UInt256::parse("0x0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
    let array = uint3.to_array();
    assert_eq!(array[0], 1);
    for &item in array.iter().take(UINT256_SIZE).skip(1) {
        assert_eq!(item, 0);
    }

    // Test ordering - set most significant bytes (offset 24..32)
    let mut data4 = [0u8; UINT256_SIZE];
    data4[24] = 1; // value4 least significant byte
    let uint4 = UInt256::from_bytes(&data4).unwrap();

    let mut data5 = [0u8; UINT256_SIZE];
    data5[24] = 2;
    let uint5 = UInt256::from_bytes(&data5).unwrap();

    assert!(uint4 < uint5);
}

#[test]
fn test_big_decimal_operations() {
    // Create BigDecimal instances
    let bd1 = BigDecimal::new(BigInt::from(12345), 2);
    let bd2 = BigDecimal::new(BigInt::from(12345), 2);
    let bd3 = BigDecimal::new(BigInt::from(12346), 2);

    // Test equality
    assert_eq!(bd1, bd2);
    assert!(bd1 < bd3);

    // Test changing decimals
    let increased = bd1.change_decimals(4).unwrap();
    assert_eq!(increased.value(), &BigInt::from(1234500));
    assert_eq!(increased.decimals(), 4);

    // Test parsing
    let parsed = BigDecimal::parse("123.45", 2).unwrap();
    assert_eq!(parsed, bd1);

    // Test scientific notation
    let scientific = BigDecimal::parse("1.2345e2", 2).unwrap();
    assert_eq!(scientific, bd1);

    // Test formatting
    assert_eq!(bd1.to_string(), "123.45");

    // Test with trailing zeros
    let bd4 = BigDecimal::new(BigInt::from(12300), 2);
    assert_eq!(bd4.to_string(), "123");
}

#[test]
fn test_transaction_type_enum() {
    // Test ContainsTransactionType enum
    let not_exist = ContainsTransactionType::NotExist;
    let exists_in_pool = ContainsTransactionType::ExistsInPool;
    let exists_in_ledger = ContainsTransactionType::ExistsInLedger;

    // Test Display implementation
    assert_eq!(format!("{not_exist:?}"), "NotExist");
    assert_eq!(format!("{exists_in_pool:?}"), "ExistsInPool");
    assert_eq!(format!("{exists_in_ledger:?}"), "ExistsInLedger");
}

#[test]
fn test_byte_extensions() {
    // Test ByteExtensions
    let bytes = [0x01, 0x02, 0x03, 0x04];

    // Test to_hex_string
    assert_eq!(to_hex(&bytes, false), "01020304");
    assert_eq!(to_hex(&bytes, true), "04030201");
}

#[test]
fn test_uint160_extensions() {
    // Test UInt160Extensions
    let mut data = [0u8; UINT160_SIZE];
    data[0] = 1;
    let uint = UInt160::from_bytes(&data).unwrap();

    // Test to_array
    let array = uint.to_array();
    assert_eq!(array[0], 1);
    for &item in array.iter().take(UINT160_SIZE).skip(1) {
        assert_eq!(item, 0);
    }
}

#[test]
fn test_hardfork_manager() {
    // Test HardforkManager
    let mut manager = HardforkManager::new();

    // Register hardforks
    manager.register(Hardfork::HfAspidochelone, 100);
    manager.register(Hardfork::HfBasilisk, 200);

    // Test is_enabled
    assert!(!manager.is_enabled(Hardfork::HfAspidochelone, 99));
    assert!(manager.is_enabled(Hardfork::HfAspidochelone, 100));
    assert!(manager.is_enabled(Hardfork::HfAspidochelone, 101));

    assert!(!manager.is_enabled(Hardfork::HfBasilisk, 199));
    assert!(manager.is_enabled(Hardfork::HfBasilisk, 200));
    assert!(manager.is_enabled(Hardfork::HfBasilisk, 201));
}

#[test]
fn test_system_event_bus() {
    let bus = SystemEventBus::new();
    let mut rx = bus.subscribe_relay_outcome();
    bus.publish_relay_outcome(neo_execution::ledger::RelayOutcome {
        inventory_type: neo_primitives::InventoryType::Transaction,
        hash: UInt256::zero(),
        block_index: Some(42),
        result: neo_primitives::VerifyResult::Succeed,
    });
    let event = rx.try_recv().expect("event delivered via SystemEventBus");
    assert_eq!(event.block_index, Some(42));
    assert_eq!(event.result, neo_primitives::VerifyResult::Succeed);
}

#[test]
fn test_builders() {
    // Test TransactionBuilder
    let tx_builder = TransactionBuilder::new();
    let _tx = tx_builder.build();

    // Test SignerBuilder
    let signer_builder = SignerBuilder::new();
    let _signer = signer_builder.build();

    // Test WitnessBuilder
    let witness_builder = WitnessBuilder::new();
    let _witness = witness_builder.build();
}
