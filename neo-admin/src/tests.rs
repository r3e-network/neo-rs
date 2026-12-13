#![allow(dead_code, unused_imports)]
//! Route-level tests exercising the console through `warp::test`.

use std::sync::Arc;

use crate::api::routes;
use crate::state::{
    AccountInfo, AdminServerConfig, AdminSources, ConfigSource, KeySecurity, KeysReport, LogEntry,
    LogsReport, PeerInfo, SignersReport, TeeReport, WalletInfo,
};
use zeroize::Zeroizing;

const TEST_TOKEN: &str = "test-token-0123456789abcdef";

async fn test_sources(dir: &std::path::Path) -> AdminSources {
    let profile = dir.join("neo_test.toml");
    std::fs::write(
        &profile,
        "[rpc]\nenabled = true\nport = 10332\nrpc_pass = \"hunter2\"\n",
    )
    .expect("write profile");

    build_test_sources(profile).await
}

async fn build_test_sources(profile: std::path::PathBuf) -> AdminSources {
    let keys: crate::state::KeysSource = Arc::new(|| KeysReport {
        wallet: Some(WalletInfo {
            kind: "nep6".to_string(),
            name: "console-test".to_string(),
            path: Some("wallet.json".to_string()),
            account_count: 1,
            accounts: vec![AccountInfo {
                address: "NUuJwXr7C4QE1TQcViSnDqRyNbCc6hoUa3".to_string(),
                label: Some("default".to_string()),
                is_default: true,
                is_locked: true,
                has_key: true,
            }],
        }),
        key_security: KeySecurity {
            security_level: "software".to_string(),
            notes: vec!["NEP-6 keys are decrypted in host memory".to_string()],
        },
    });

    let logs: crate::state::LogsSource = Arc::new(|| LogsReport {
        path: Some("logs/neo-node-test.log".to_string()),
        entries: vec![LogEntry {
            timestamp: Some("2026-11-23T08:00:00Z".to_string()),
            level: "INFO".to_string(),
            target: "neo::admin".to_string(),
            message: "console test entry".to_string(),
        }],
        truncated: false,
    });

    let peers = crate::state::PeerTableStore::new();
    let banned = crate::state::BanInfo {
        address: "203.0.113.7".to_string(),
        banned_at_unix: 1_700_000_000,
        expires_at_unix: 1_700_000_000 + 3600,
        reason: "banned by operator".to_string(),
    };
    peers
        .update(crate::state::PeerTable {
            peers: vec![PeerInfo {
                address: "10.0.0.9:10333".to_string(),
                listen_port: 10333,
                version: 3,
                services: 1,
                last_block_index: 42,
                last_seen_unix: 1,
            }],
            banned: vec![banned],
        })
        .await;

    AdminSources {
        snapshot: crate::api::snapshot_store_for_testing(),
        config: ConfigSource {
            path: profile,
            validator: None,
        },
        keys,
        signers: SignersReport {
            enabled: true,
            default_provider: "local-wallet".to_string(),
            policy_version: "policy-v1".to_string(),
            request_timeout_ms: 5000,
            security_level: "software".to_string(),
            backend: "nep6".to_string(),
            required_purposes: vec!["StateRoot".to_string()],
            providers: vec![],
            principals: vec![],
        },
        tee: TeeReport {
            available: true,
            mode: "simulation".to_string(),
            ..TeeReport::default()
        },
        peers: Some(peers),
        logs: Some(logs),
        metrics: None,
        roles: None,
        monitoring: None,
        ai_agent: None,
        backup: None,
        storage: None,
        actions: crate::state::AdminActions::default(),
    }
}

fn auth_header() -> String {
    format!("Bearer {TEST_TOKEN}")
}

async fn test_state(dir: &std::path::Path) -> Arc<crate::api::AdminState> {
    // SAFETY of construction: the test state mirrors `serve_admin` without
    // the bind step.
    Arc::new(crate::api::AdminState::new_for_testing(
        TEST_TOKEN,
        test_sources(dir).await,
    ))
}

mod listener;
mod part_1;
mod part_2;
