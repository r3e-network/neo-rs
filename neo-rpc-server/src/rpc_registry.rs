use super::rpc_server::RpcServer;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use tracing::info;

/// Global registry mapping Neo network magic numbers to active [`RpcServer`] instances.
pub static SERVERS: LazyLock<RwLock<HashMap<u32, Arc<RwLock<RpcServer>>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Unregisters the RPC server associated with `network`, if present.
pub fn remove_server(network: u32) {
    if SERVERS.write().remove(&network).is_some() {
        info!("Removed RPC server for network {network}");
    }
}

/// Registers an [`RpcServer`] instance for `network`, disposing any previously registered instance.
pub fn register_server(network: u32, server: Arc<RwLock<RpcServer>>) {
    let mut guard = SERVERS.write();
    if let Some(previous) = guard.insert(network, Arc::clone(&server)) {
        if cfg!(debug_assertions) {
            panic!("double-registration of RPC server for network {network}");
        } else {
            tracing::error!(
                "Double-registration of RPC server for network {network} — previous instance replaced"
            );
        }
        if let Some(mut previous_guard) = previous.try_write() {
            previous_guard.dispose();
        }
    }
}

/// Returns the registered [`RpcServer`] handle for `network`, if any.
pub fn get_server(network: u32) -> Option<Arc<RwLock<RpcServer>>> {
    SERVERS.read().get(&network).cloned()
}
