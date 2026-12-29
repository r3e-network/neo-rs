//! Anti-eclipse anchor peer persistence (Bitcoin Core `anchors.dat` parity).
//!
//! Retains a small, subnet-diverse set of outbound/validated peer addresses
//! across restarts so a node reconnects to previously trusted diverse peers
//! before consulting public DNS seeds.

use crate::config::NodeConfig;
use neo_primitives::durable_fs::write_file_durable;
use neo_primitives::time_provider::unix_secs;
use neo_system::NeoSystem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Default maximum anchor peers retained on disk.
pub(crate) const DEFAULT_MAX_ANCHOR_PEERS: usize = 8;

/// Maximum anchor file size accepted on read (256 KiB).
const MAX_ANCHOR_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AnchorRecord {
    endpoint: SocketAddr,
    last_seen_unix_secs: u64,
}

fn subnet_key(ip: IpAddr) -> IpAddr {
    let norm = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    match norm {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            IpAddr::V4(Ipv4Addr::new(a, b, 0, 0))
        }
        IpAddr::V6(v6) => {
            let [s0, s1, s2, ..] = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s0, s1, s2, 0, 0, 0, 0, 0))
        }
    }
}

/// Selects at most `max_peers` unique anchor endpoints prioritizing `/16`/`/48`
/// subnet diversity (at most one peer per subnet in the primary pass).
#[must_use]
pub(crate) fn select_diverse_anchors(
    candidates: &[SocketAddr],
    max_peers: usize,
) -> Vec<SocketAddr> {
    if max_peers == 0 {
        return Vec::new();
    }
    let mut seen_exact = BTreeSet::new();
    let mut seen_subnets = BTreeSet::new();
    let mut selected = Vec::with_capacity(max_peers.min(candidates.len()));

    for &addr in candidates {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            continue;
        }
        if !seen_exact.insert(addr) {
            continue;
        }
        if seen_subnets.insert(subnet_key(addr.ip())) {
            selected.push(addr);
            if selected.len() == max_peers {
                break;
            }
        }
    }
    selected
}

/// Persists `anchors` atomically as JSONL at `path`.
pub(crate) fn persist_anchor_peers(path: &Path, anchors: &[SocketAddr], now_unix_secs: u64) {
    let diverse = select_diverse_anchors(anchors, DEFAULT_MAX_ANCHOR_PEERS);
    let mut bytes = Vec::new();
    for endpoint in diverse {
        let rec = AnchorRecord {
            endpoint,
            last_seen_unix_secs: now_unix_secs,
        };
        if let Ok(mut line) = serde_json::to_vec(&rec) {
            line.push(b'\n');
            bytes.extend_from_slice(&line);
        }
    }
    if let Err(err) = write_file_durable(path, &bytes) {
        warn!(
            target: "neo",
            path = %path.display(),
            error = %err,
            "failed to persist anti-eclipse anchor peers"
        );
    }
}

/// Reads persisted anchor peers from `path`, skipping malformed or unspecified lines.
#[must_use]
pub(crate) fn restore_anchor_peers(path: &Path) -> Vec<SocketAddr> {
    let Some(bytes) =
        super::mempool_store::read_bounded(path, MAX_ANCHOR_FILE_BYTES, "anchor list")
    else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<AnchorRecord>(trimmed)
            && rec.endpoint.port() != 0
            && !rec.endpoint.ip().is_unspecified()
        {
            out.push(rec.endpoint);
        }
    }
    select_diverse_anchors(&out, DEFAULT_MAX_ANCHOR_PEERS)
}

pub(crate) fn configured_path(node_config: &NodeConfig) -> Option<PathBuf> {
    if node_config
        .storage_backend()
        .is_some_and(|b| b.eq_ignore_ascii_case("memory"))
    {
        return None;
    }
    if let Some(storage) = node_config.storage_path().filter(|s| !s.trim().is_empty()) {
        return Some(PathBuf::from(storage).join("anchors.jsonl"));
    }
    node_config
        .p2p
        .ban_list_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|p| Path::new(p).parent())
        .map(|dir| dir.join("anchors.jsonl"))
}

/// Seeds previously persisted subnet-diverse anchor peers into the local node's
/// unconnected queue before P2P dialing consults DNS seeds.
pub(crate) fn restore_anchors_into_system(node_config: &NodeConfig, system: &NeoSystem) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let anchors = restore_anchor_peers(&path);
    if anchors.is_empty() {
        return;
    }
    let count = anchors.len();
    match system.add_unconnected_peers(anchors) {
        Ok(()) => info!(
            target: "neo",
            path = %path.display(),
            count,
            "anti-eclipse anchor peers restored"
        ),
        Err(err) => warn!(
            target: "neo",
            path = %path.display(),
            error = %err,
            "failed to seed anti-eclipse anchor peers"
        ),
    }
}

/// Persists currently connected peers (subnet-diversified) across clean shutdown.
/// Skips overwriting an existing file when zero peers are connected so a brief
/// offline restart retains its prior anchor set.
pub(crate) async fn persist_anchors_from_system(node_config: &NodeConfig, system: &NeoSystem) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    match system.outbound_peers().await {
        Ok(peers) if !peers.is_empty() => {
            persist_anchor_peers(&path, &peers, unix_secs());
            info!(
                target: "neo",
                path = %path.display(),
                candidates = peers.len(),
                "anti-eclipse anchor peers persisted"
            );
        }
        Ok(_) => {}
        Err(err) => warn!(
            target: "neo",
            path = %path.display(),
            error = %err,
            "failed to query outbound peers for anchor persistence"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_store_enforces_subnet_diversity_and_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("anchors.jsonl");
        let peers: Vec<SocketAddr> = vec![
            "203.0.1.1:10333".parse().unwrap(),
            "203.0.2.2:10333".parse().unwrap(),
            "[::ffff:203.0.3.3]:10333".parse().unwrap(),
            "198.51.1.1:10333".parse().unwrap(),
            "0.0.0.0:10333".parse().unwrap(),
            "192.0.2.1:0".parse().unwrap(),
            "[2001:db8:1111::1]:10333".parse().unwrap(),
        ];
        persist_anchor_peers(&path, &peers, 1_700_000_000);
        let restored = restore_anchor_peers(&path);
        assert_eq!(restored.len(), 3);
        assert_eq!(restored[0], "203.0.1.1:10333".parse().unwrap());
        assert_eq!(restored[1], "198.51.1.1:10333".parse().unwrap());
        assert_eq!(restored[2], "[2001:db8:1111::1]:10333".parse().unwrap());
    }
}
