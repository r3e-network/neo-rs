//! WebSocket event types and serialization

use neo_primitives::{UInt160, UInt256};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Types of events that can be subscribed to
macro_rules! ws_event_types {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $wire:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )+
        }

        impl $name {
            /// All event types in stable JSON-RPC/WebSocket wire order.
            pub const ALL: &'static [Self] = &[
                $(
                    Self::$variant,
                )+
            ];

            /// Returns the JSON-RPC/WebSocket wire name for this event type.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(
                        Self::$variant => $wire,
                    )+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $(
                        $wire => Ok(Self::$variant),
                    )+
                    _ => Err(format!("unknown event type: {s}")),
                }
            }
        }
    };
}

ws_event_types! {
    /// Types of events that can be subscribed to over WebSocket.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum WsEventType {
        /// New block added to the chain
        BlockAdded => "block_added",
        /// Transaction added to mempool
        TransactionAdded => "transaction_added",
        /// Transaction(s) removed from mempool
        TransactionRemoved => "transaction_removed",
        /// Contract notification event
        Notification => "notification",
    }
}

fn prefixed_hash(hash: &UInt256) -> String {
    hash.to_string()
}

/// WebSocket event payload
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "method", content = "params")]
#[serde(rename_all = "snake_case")]
pub enum WsEvent {
    /// Block added event
    BlockAdded {
        /// Block hash (hex encoded with 0x prefix)
        hash: String,
        /// Block height
        height: u32,
    },
    /// Transaction added to mempool
    TransactionAdded {
        /// Transaction hash (hex encoded with 0x prefix)
        hash: String,
    },
    /// Transaction(s) removed from mempool
    TransactionRemoved {
        /// Transaction hashes (hex encoded with 0x prefix)
        hashes: Vec<String>,
        /// Removal reason
        reason: String,
    },
    /// Contract notification
    Notification {
        /// Contract script hash (hex encoded with 0x prefix)
        contract: String,
        /// Event name
        event_name: String,
        /// Event state (JSON value)
        state: serde_json::Value,
        /// Transaction hash that emitted this notification (`None` for block-level triggers)
        #[serde(skip_serializing_if = "Option::is_none")]
        tx_hash: Option<String>,
        /// Block hash in which this notification was committed
        #[serde(skip_serializing_if = "Option::is_none")]
        block_hash: Option<String>,
        /// Block height in which this notification was committed
        #[serde(skip_serializing_if = "Option::is_none")]
        block_height: Option<u32>,
        /// Zero-based notification index within the emitting execution
        #[serde(skip_serializing_if = "Option::is_none")]
        notification_index: Option<u32>,
    },
}

impl WsEvent {
    /// Get the event type
    #[must_use]
    pub const fn event_type(&self) -> WsEventType {
        match self {
            Self::BlockAdded { .. } => WsEventType::BlockAdded,
            Self::TransactionAdded { .. } => WsEventType::TransactionAdded,
            Self::TransactionRemoved { .. } => WsEventType::TransactionRemoved,
            Self::Notification { .. } => WsEventType::Notification,
        }
    }

    /// Create a block added event
    #[must_use]
    pub fn block_added(hash: &UInt256, height: u32) -> Self {
        Self::BlockAdded {
            hash: prefixed_hash(hash),
            height,
        }
    }

    /// Create a transaction added event
    #[must_use]
    pub fn transaction_added(hash: &UInt256) -> Self {
        Self::TransactionAdded {
            hash: prefixed_hash(hash),
        }
    }

    /// Create a transaction removed event
    #[must_use]
    pub fn transaction_removed(hashes: &[UInt256], reason: &str) -> Self {
        Self::TransactionRemoved {
            hashes: hashes.iter().map(prefixed_hash).collect(),
            reason: reason.to_string(),
        }
    }

    /// Create a notification event
    #[must_use]
    pub fn notification(contract: &UInt160, event_name: &str, state: serde_json::Value) -> Self {
        Self::Notification {
            contract: contract.to_string(),
            event_name: event_name.to_string(),
            state,
            tx_hash: None,
            block_hash: None,
            block_height: None,
            notification_index: None,
        }
    }

    /// Create a commit-correlated contract notification event carrying transaction,
    /// block, and execution notification index metadata for idempotent consumers.
    #[must_use]
    pub fn notification_detailed(
        contract: &UInt160,
        event_name: &str,
        state: serde_json::Value,
        tx_hash: Option<&UInt256>,
        block_hash: Option<&UInt256>,
        block_height: Option<u32>,
        notification_index: Option<u32>,
    ) -> Self {
        Self::Notification {
            contract: contract.to_string(),
            event_name: event_name.to_string(),
            state,
            tx_hash: tx_hash.map(prefixed_hash),
            block_hash: block_hash.map(prefixed_hash),
            block_height,
            notification_index,
        }
    }
}

/// JSON-RPC 2.0 WebSocket notification message
#[derive(Debug, Serialize)]
pub struct WsNotification {
    /// JSON-RPC version
    pub jsonrpc: &'static str,
    /// Event method name
    pub method: String,
    /// Event parameters
    pub params: serde_json::Value,
}

impl WsNotification {
    /// Create a new notification from an event
    #[must_use]
    pub fn from_event(event: &WsEvent) -> Self {
        let params = match event {
            WsEvent::BlockAdded { hash, height } => {
                serde_json::json!({ "hash": hash, "height": height })
            }
            WsEvent::TransactionAdded { hash } => {
                serde_json::json!({ "hash": hash })
            }
            WsEvent::TransactionRemoved { hashes, reason } => {
                serde_json::json!({ "hashes": hashes, "reason": reason })
            }
            WsEvent::Notification {
                contract,
                event_name,
                state,
                tx_hash,
                block_hash,
                block_height,
                notification_index,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("contract".to_string(), serde_json::json!(contract));
                map.insert("eventname".to_string(), serde_json::json!(event_name));
                map.insert("state".to_string(), state.clone());
                if let Some(txid) = tx_hash {
                    map.insert("txid".to_string(), serde_json::json!(txid));
                }
                if let Some(bhash) = block_hash {
                    map.insert("blockhash".to_string(), serde_json::json!(bhash));
                }
                if let Some(height) = block_height {
                    map.insert("blockheight".to_string(), serde_json::json!(height));
                }
                if let Some(index) = notification_index {
                    map.insert("notification_index".to_string(), serde_json::json!(index));
                }
                serde_json::Value::Object(map)
            }
        };

        Self {
            jsonrpc: "2.0",
            method: event.event_type().as_str().to_string(),
            params,
        }
    }

    /// Serialize to JSON string
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_type_parsing() {
        assert_eq!(
            "block_added".parse::<WsEventType>(),
            Ok(WsEventType::BlockAdded)
        );
        assert_eq!(
            "transaction_added".parse::<WsEventType>(),
            Ok(WsEventType::TransactionAdded)
        );
        assert!("unknown".parse::<WsEventType>().is_err());
    }

    #[test]
    fn test_notification_serialization() {
        let event = WsEvent::BlockAdded {
            hash: "0x1234".to_string(),
            height: 100,
        };
        let notification = WsNotification::from_event(&event);
        let json = notification.to_json();
        assert!(json.contains("block_added"));
        assert!(json.contains("100"));
    }
}
