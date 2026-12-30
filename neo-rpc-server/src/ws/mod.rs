//! WebSocket subscription support for real-time events
//!
//! Provides WebSocket endpoint for subscribing to blockchain events:
//! - `block_added` - New block committed
//! - `transaction_added` - Transaction added to mempool
//! - `transaction_removed` - Transaction removed from mempool
//! - `notification` - Contract notification events

mod bridge;
mod events;
mod handler;
mod subscription;

pub use bridge::{
    DEFAULT_WS_REPLAY_BUFFER_LEN, SharedWsEventBridge, WsEventBridge, stack_item_to_ws_json,
};
pub use events::{WsEvent, WsEventType, WsNotification};
pub(crate) use handler::ws_handler_cached_sequenced;
pub use handler::{
    ws_handler, ws_handler_sequenced, ws_handler_with_replay, ws_handler_with_replay_timeout,
};
pub use subscription::{SubscriptionId, SubscriptionManager};
