//! Ban list persistence, after Bitcoin Core's `banlist.json`.
//!
//! Every ban in force, automatic or issued by an operator, is written on a
//! clean shutdown (and right after an operator changes the list) and read back
//! before the P2P node connects, so a restart does not hand a banned address a
//! clean slate. Nothing here trusts the file: a line that is not a ban, or
//! whose term has already run out, is skipped.

use crate::config::NodeConfig;
use neo_p2p::p2p::{BanEntry, LocalNode};
use neo_system::NeoSystem;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Upper bound on a file the node is willing to read. A ban is about a hundred
/// bytes, so anything near this is not a ban list.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// One line of the file: a ban with its term in seconds.
#[derive(serde::Serialize, serde::Deserialize)]
struct BanRecord {
    ip: IpAddr,
    banned_at: u64,
    duration_secs: u64,
    reason: String,
}

/// Loads the ban list into the local node. A missing file is the normal first
/// start; an unreadable or oversized one is reported and skipped.
pub(crate) fn restore_ban_list(node_config: &NodeConfig, system: &NeoSystem) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            warn!(
                target: "neo",
                path = %path.display(),
                %error,
                "ban list not read; starting with no bans"
            );
            return;
        }
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        warn!(
            target: "neo",
            path = %path.display(),
            bytes = bytes.len(),
            "ban list is larger than the node reads; starting with no bans"
        );
        return;
    }
    let Some(local_node) = local_node(system) else {
        return;
    };
    let (entries, skipped) = decode(&bytes);
    local_node.restore_bans(entries);
    info!(
        target: "neo",
        path = %path.display(),
        banned = local_node.active_ban_count(),
        skipped,
        "ban list restored"
    );
}

/// Writes the bans in force. Called before the system shuts down; a failure is
/// reported and the previous file, if any, is kept.
pub(crate) fn persist_ban_list(node_config: &NodeConfig, system: &NeoSystem) {
    let Some(path) = configured_path(node_config) else {
        return;
    };
    let Some(local_node) = local_node(system) else {
        return;
    };
    write_ban_list(&path, &local_node.banned_entries());
}

/// Writes the given bans, one JSON object per line. Also used right after an
/// operator ban through the admin console, which must survive an unclean stop.
pub(crate) fn write_ban_list(path: &Path, entries: &[BanEntry]) {
    let mut bytes = Vec::new();
    for entry in entries {
        let record = BanRecord {
            ip: entry.ip,
            banned_at: entry.banned_at,
            duration_secs: entry.duration.as_secs(),
            reason: entry.reason.clone(),
        };
        match serde_json::to_vec(&record) {
            Ok(mut line) => {
                line.push(b'\n');
                bytes.extend_from_slice(&line);
            }
            Err(error) => warn!(
                target: "neo",
                %error,
                "ban skipped from the ban list: it does not encode"
            ),
        }
    }
    if let Err(error) = super::mempool_store::write_snapshot(path, &bytes) {
        warn!(
            target: "neo",
            path = %path.display(),
            %error,
            "ban list not written"
        );
        return;
    }
    info!(
        target: "neo",
        path = %path.display(),
        count = entries.len(),
        "ban list written"
    );
}

pub(crate) fn configured_path(node_config: &NodeConfig) -> Option<PathBuf> {
    node_config
        .p2p
        .ban_list_path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

fn local_node(system: &NeoSystem) -> Option<Arc<LocalNode>> {
    system.context().local_node_service().ok().flatten()
}

/// Returns `(entries, skipped)`. Every line stands on its own, so one bad line
/// costs that ban only.
fn decode(bytes: &[u8]) -> (Vec<BanEntry>, usize) {
    let text = String::from_utf8_lossy(bytes);
    let (mut entries, mut skipped) = (Vec::new(), 0);
    for line in text.lines().map(str::trim) {
        let decoded = serde_json::from_str::<BanRecord>(line)
            .ok()
            .map(BanEntry::from);
        match decoded {
            Some(entry) => entries.push(entry),
            None if line.is_empty() => {}
            None => skipped += 1,
        }
    }
    (entries, skipped)
}

impl From<BanRecord> for BanEntry {
    fn from(record: BanRecord) -> Self {
        Self {
            ip: record.ip,
            banned_at: record.banned_at,
            duration: Duration::from_secs(record.duration_secs),
            reason: record.reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_p2p::p2p::BanList;
    use neo_primitives::time_provider::unix_secs;

    fn entry(octet: u8, duration_secs: u64) -> BanEntry {
        BanEntry {
            ip: IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, octet)),
            banned_at: unix_secs(),
            duration: Duration::from_secs(duration_secs),
            reason: format!("ban {octet}"),
        }
    }

    #[test]
    fn written_bans_read_back_with_their_term() {
        let bytes = write_to_temp(&[entry(1, 3600), entry(2, 86_400)]);

        let (entries, skipped) = decode(&bytes);
        let bans = BanList::restore(entries);

        assert_eq!(skipped, 0);
        assert_eq!(bans.active_ban_count(), 2);
        assert_eq!(
            bans.get_ban(&entry(1, 3600).ip)
                .expect("active")
                .expires_at_unix(),
            unix_secs() + 3600
        );
        assert_eq!(
            bans.get_ban(&entry(2, 86_400).ip).expect("active").reason,
            "ban 2"
        );
    }

    #[test]
    fn a_bad_line_costs_its_own_ban_only() {
        let mut bytes = write_to_temp(&[entry(3, 3600)]);
        bytes.extend_from_slice(b"not a ban\n\n");
        bytes.extend(write_to_temp(&[entry(4, 3600)]));

        let (entries, skipped) = decode(&bytes);

        assert_eq!(skipped, 1);
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn nothing_is_written_for_no_bans() {
        assert!(write_to_temp(&[]).is_empty());
    }

    fn write_to_temp(entries: &[BanEntry]) -> Vec<u8> {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("nested").join("banlist.json");
        write_ban_list(&path, entries);
        std::fs::read(&path).expect("written ban list")
    }

    #[test]
    fn configured_path_follows_the_p2p_section_and_ignores_blank_values() {
        let mut blank = NodeConfig::default();
        blank.p2p.ban_list_path = Some("  ".to_owned());
        assert_eq!(configured_path(&blank), None);
        assert_eq!(configured_path(&NodeConfig::default()), None);

        let mut configured = NodeConfig::default();
        configured.p2p.ban_list_path = Some("data/banlist.json".to_owned());
        assert_eq!(
            configured_path(&configured),
            Some(PathBuf::from("data/banlist.json"))
        );
    }
}
