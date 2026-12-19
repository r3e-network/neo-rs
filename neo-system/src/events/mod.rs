//! Lightweight `PluginEvent` for internal event broadcasting (debug logging)
//! and event handler traits for blockchain, remote node, and wallet events.

/// Event handler traits for blockchain, remote node, and wallet events.
pub mod handlers;

use std::any::Any;
use tracing::debug;

use std::sync::Arc;

/// Lightweight plugin event enum for internal event broadcasting.
/// Replaces the previous plugin system with simple logging.
pub enum PluginEvent {
    /// Node has started with system reference
    NodeStarted {
        /// Reference to the NeoSystem (or other system implementation)
        system: Arc<dyn Any + Send + Sync>,
    },
    /// Node is stopping
    NodeStopping,
    /// A block was received
    BlockReceived {
        /// The hash of the received block.
        block_hash: String,
        /// The height of the received block.
        block_height: u32,
    },
    /// A transaction was received from the network.
    TransactionReceived {
        /// The hash of the received transaction.
        tx_hash: String,
    },
    /// Transaction added to mempool.
    MempoolTransactionAdded {
        /// The hash of the added transaction.
        tx_hash: String,
    },
    /// Transactions removed from mempool
    MempoolTransactionRemoved {
        /// The hashes of the removed transactions.
        tx_hashes: Vec<String>,
        /// The reason the transactions were removed.
        reason: String,
    },
    /// A service was added.
    ServiceAdded {
        /// The name of the added service.
        service_name: String,
    },
    /// The active wallet changed.
    WalletChanged {
        /// The name of the new wallet.
        wallet_name: String,
    },
}

impl std::fmt::Debug for PluginEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginEvent::NodeStarted { .. } => write!(f, "NodeStarted {{ system: ... }}"),
            PluginEvent::NodeStopping => write!(f, "NodeStopping"),
            PluginEvent::BlockReceived {
                block_hash,
                block_height,
            } => f
                .debug_struct("BlockReceived")
                .field("block_hash", block_hash)
                .field("block_height", block_height)
                .finish(),
            PluginEvent::TransactionReceived { tx_hash } => f
                .debug_struct("TransactionReceived")
                .field("tx_hash", tx_hash)
                .finish(),
            PluginEvent::MempoolTransactionAdded { tx_hash } => f
                .debug_struct("MempoolTransactionAdded")
                .field("tx_hash", tx_hash)
                .finish(),
            PluginEvent::MempoolTransactionRemoved { tx_hashes, reason } => f
                .debug_struct("MempoolTransactionRemoved")
                .field("tx_hashes", tx_hashes)
                .field("reason", reason)
                .finish(),
            PluginEvent::ServiceAdded { service_name } => f
                .debug_struct("ServiceAdded")
                .field("service_name", service_name)
                .finish(),
            PluginEvent::WalletChanged { wallet_name } => f
                .debug_struct("WalletChanged")
                .field("wallet_name", wallet_name)
                .finish(),
        }
    }
}

impl std::fmt::Display for PluginEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginEvent::NodeStarted { .. } => write!(f, "NodeStarted"),
            PluginEvent::NodeStopping => write!(f, "NodeStopping"),
            PluginEvent::BlockReceived {
                block_hash,
                block_height,
            } => {
                write!(f, "BlockReceived({block_hash}, height={block_height})")
            }
            PluginEvent::TransactionReceived { tx_hash } => {
                write!(f, "TransactionReceived({tx_hash})")
            }
            PluginEvent::MempoolTransactionAdded { tx_hash } => {
                write!(f, "MempoolTransactionAdded({tx_hash})")
            }
            PluginEvent::MempoolTransactionRemoved { tx_hashes, reason } => {
                write!(f, "MempoolTransactionRemoved({tx_hashes:?}, {reason})")
            }
            PluginEvent::ServiceAdded { service_name } => {
                write!(f, "ServiceAdded({service_name})")
            }
            PluginEvent::WalletChanged { wallet_name } => {
                write!(f, "WalletChanged({wallet_name})")
            }
        }
    }
}

/// Broadcasts a plugin event by logging it.
/// This is a no-op replacement for the removed plugin system.
#[inline]
pub fn broadcast_plugin_event(event: &PluginEvent) {
    debug!(target: "neo::events", event = %event, "plugin event");
}
