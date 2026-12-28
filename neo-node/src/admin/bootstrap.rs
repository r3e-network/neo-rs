//! Only the session and read-only progress surface are available until
//! bootstrap succeeds. The same listener then serves the full console.

use super::BoundAdmin;
use crate::config::NodeRole;
use crate::sync::backup::network_name;
use crate::sync::progress::{SyncProgress, Unit};
use anyhow::{Context, Result};
use neo_primitives::time_provider::unix_secs;
use neo_rpc_server::admin::JsonSource;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::oneshot;

pub(crate) struct BootstrapWeb {
    stop: oneshot::Sender<()>,
    serving: tokio::task::JoinHandle<BoundAdmin>,
}

fn report(progress: SyncProgress, network: u32, role: Option<NodeRole>) -> JsonSource {
    let started = unix_secs();
    Arc::new(move || {
        let now = unix_secs();
        let event = progress.snapshot();
        // A ledger scan also counts blocks but is not a committed height.
        let height = event
            .as_ref()
            .filter(|e| {
                e.unit == Some(Unit::Blocks) && e.phase == crate::sync::progress::Phase::Replaying
            })
            .map(|e| e.done);
        json!({
            "bootstrap": true, "ready": false, "updated_at_unix": now,
            "role": role.map(|r|r.to_string()),
            "capabilities": {},
            "snapshot": {
                "version": env!("CARGO_PKG_VERSION"),
                "network_name": network_name(network),
                "network_magic": format!("0x{network:08x}"),
                "started_at_unix": started, "updated_at_unix": now,
                "block_height": height, "is_syncing": true,
                "sync_progress": event
            },
            "uptime_secs": now.saturating_sub(started),
            "server_time_unix": now
        })
    })
}

impl BoundAdmin {
    pub(crate) fn monitor(
        self,
        progress: SyncProgress,
        network: u32,
        role: Option<NodeRole>,
    ) -> BootstrapWeb {
        let source = report(progress, network, role);
        let (stop, stopped) = oneshot::channel();
        // Dropping the sender on any startup error closes this listener too.
        let serving = tokio::spawn(async move {
            self.listener
                .serve_bootstrap(source, async move {
                    let _ = stopped.await;
                })
                .await;
            self
        });
        BootstrapWeb { stop, serving }
    }
}

impl BootstrapWeb {
    pub(crate) async fn finish(self) -> Result<BoundAdmin> {
        drop(self.stop);
        self.serving
            .await
            .context("startup progress console failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::progress::{Phase, SyncKind};

    #[test]
    fn bootstrap_overview_only_uses_committed_replay_heights() {
        let progress = SyncProgress::recording();
        let read = report(progress.clone(), 123, Some(NodeRole::Exchange));
        progress.begin(SyncKind::NcspV4, Phase::VerifyingPolicy);
        progress.update(Phase::CheckingLedger, Unit::Blocks, 23, Some(40));
        let view = read();
        assert_eq!(view["role"], "exchange");
        assert_eq!(view["bootstrap"], true);
        assert_eq!(view["ready"], false);
        assert!(view["snapshot"]["block_height"].is_null());
        assert_eq!(view["snapshot"]["sync_progress"]["done"], 23);
        assert_eq!(view["snapshot"]["sync_progress"]["kind"], "ncsp_v4");
        assert_eq!(view["capabilities"], json!({}));
        progress.begin(SyncKind::Acc, Phase::Replaying);
        progress.update(Phase::Replaying, Unit::Blocks, 17, None);
        assert_eq!(read()["snapshot"]["block_height"], 17);
    }
}
