//! Wallet provider for propagating RPC wallet changes into NeoSystem.

use neo_wallets::{Wallet, WalletProvider};
use parking_lot::RwLock;
use std::sync::{Arc, mpsc};
use tracing::warn;

/// Type alias for optional wallet reference.
type OptionalWallet = Option<Arc<dyn Wallet>>;

/// Only changes made after subscription enter the listener queue. During
/// startup the system synchronously replays the current wallet on attachment.
#[derive(Default)]
pub(crate) struct NodeWalletProvider {
    state: RwLock<ProviderState>,
}

#[derive(Default)]
struct ProviderState {
    sender: Option<mpsc::Sender<OptionalWallet>>,
    current: OptionalWallet,
}

impl NodeWalletProvider {
    /// Creates a new provider with an empty wallet.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Updates the current wallet and notifies subscribers.
    pub(crate) fn set_wallet(&self, wallet: Option<Arc<dyn Wallet>>) {
        let mut state = self.state.write();
        state.current.clone_from(&wallet);
        if let Some(sender) = &state.sender {
            let _ = sender.send(wallet);
        }
    }
}

impl WalletProvider for NodeWalletProvider {
    fn wallet_changed(&self) -> mpsc::Receiver<Option<Arc<dyn Wallet>>> {
        let (sender, receiver) = mpsc::channel();
        let mut state = self.state.write();
        if state.sender.is_none() {
            state.sender = Some(sender);
            return receiver;
        }

        warn!(
            target: "neo",
            "wallet provider receiver already taken; returning disconnected receiver"
        );
        receiver
    }

    fn get_wallet(&self) -> Option<Arc<dyn Wallet>> {
        self.state.read().current.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_only_receives_changes_after_subscription() {
        let provider = NodeWalletProvider::new();
        provider.set_wallet(None);
        let listener = provider.wallet_changed();
        assert!(matches!(
            listener.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        provider.set_wallet(None);
        assert!(matches!(listener.try_recv(), Ok(None)));
    }

    #[test]
    fn wallet_changed_can_be_called_more_than_once_without_panicking() {
        let provider = NodeWalletProvider::new();
        let _first = provider.wallet_changed();
        let _second = provider.wallet_changed();
    }
}
