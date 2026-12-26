//! Integration tests for WebSocket event wire formatting and notification serialization.

use neo_primitives::{UInt160, UInt256};
use neo_rpc_server::{WsEvent, WsEventType, WsNotification};
use serde_json::json;

#[test]
fn websocket_event_type_wire_names_roundtrip() {
    let cases = [
        (WsEventType::BlockAdded, "block_added"),
        (WsEventType::TransactionAdded, "transaction_added"),
        (WsEventType::TransactionRemoved, "transaction_removed"),
        (WsEventType::Notification, "notification"),
    ];

    for (event_type, wire_name) in cases {
        assert_eq!(event_type.as_str(), wire_name);
        assert_eq!(event_type.to_string(), wire_name);
        assert_eq!(wire_name.parse::<WsEventType>(), Ok(event_type));
    }

    assert!("unknown".parse::<WsEventType>().is_err());
}

#[test]
fn websocket_notification_reuses_event_type_wire_name() {
    let event = WsEvent::TransactionRemoved {
        hashes: vec!["0x1234".to_string(), "0xabcd".to_string()],
        reason: "expired".to_string(),
    };

    let notification = WsNotification::from_event(&event);
    assert_eq!(
        notification.method,
        WsEventType::TransactionRemoved.as_str()
    );
    assert_eq!(
        notification.params,
        json!({ "hashes": ["0x1234", "0xabcd"], "reason": "expired" })
    );
}

#[test]
fn websocket_notification_keeps_neo_notification_field_names() {
    let event = WsEvent::Notification {
        contract: "0xfeed".to_string(),
        event_name: "Transfer".to_string(),
        state: json!([1, 2, 3]),
        tx_hash: None,
        block_hash: None,
        block_height: None,
        notification_index: None,
    };

    let notification = WsNotification::from_event(&event);
    assert_eq!(notification.method, WsEventType::Notification.as_str());
    assert_eq!(
        notification.params,
        json!({ "contract": "0xfeed", "eventname": "Transfer", "state": [1, 2, 3] })
    );
}

#[test]
fn websocket_detailed_notification_includes_tx_and_block_metadata() {
    let contract = UInt160::from([0x11; 20]);
    let tx_hash = UInt256::from([0x22; 32]);
    let block_hash = UInt256::from([0x33; 32]);
    let event = WsEvent::notification_detailed(
        &contract,
        "Transfer",
        json!(["from", "to", "100"]),
        Some(&tx_hash),
        Some(&block_hash),
        Some(42),
        Some(1),
    );
    let notification = WsNotification::from_event(&event);
    assert_eq!(notification.params["contract"], contract.to_string());
    assert_eq!(notification.params["eventname"], "Transfer");
    assert_eq!(notification.params["txid"], tx_hash.to_string());
    assert_eq!(notification.params["blockhash"], block_hash.to_string());
    assert_eq!(notification.params["blockheight"], 42);
    assert_eq!(notification.params["notification_index"], 1);
}

#[test]
fn websocket_event_constructors_prefix_hashes() {
    let raw_a: Vec<u8> = (0u8..32).collect();
    let raw_b: Vec<u8> = (32u8..64).collect();
    let hash = UInt256::from_bytes(&raw_a).expect("hash");
    let other_hash = UInt256::from_bytes(&raw_b).expect("other hash");
    let expected = hash.to_string();
    let other_expected = other_hash.to_string();
    assert!(expected.starts_with("0x1f1e1d1c"));

    let block = WsEvent::block_added(&hash, 7);
    assert_eq!(
        WsNotification::from_event(&block).params,
        json!({ "hash": expected, "height": 7 })
    );

    let added = WsEvent::transaction_added(&hash);
    assert_eq!(
        WsNotification::from_event(&added).params,
        json!({ "hash": expected })
    );

    let removed = WsEvent::transaction_removed(&[hash, other_hash], "expired");
    assert_eq!(
        WsNotification::from_event(&removed).params,
        json!({ "hashes": [expected, other_expected], "reason": "expired" })
    );

    let contract_raw: Vec<u8> = (0u8..20).collect();
    let contract = UInt160::from_bytes(&contract_raw).expect("contract");
    let expected_contract = contract.to_string();
    assert!(expected_contract.starts_with("0x"));
    assert_eq!(expected_contract.len(), 42);

    let notification = WsEvent::notification(&contract, "Transfer", json!([]));
    assert_eq!(
        WsNotification::from_event(&notification).params,
        json!({ "contract": expected_contract, "eventname": "Transfer", "state": [] })
    );
}
