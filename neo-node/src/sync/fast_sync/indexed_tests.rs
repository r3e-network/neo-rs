//! Exercise the actual download path with a signed, loopback-only operator mirror.
use super::{FastSyncSection, MAINNET_MAGIC, NeoSystem, TESTNET_MAGIC, run_ngd_fast_sync};
use crate::sync::ncsp::{self, detached_signature};
use axum::{Router, body::Bytes, routing::get};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use neo_cryptography::{Crypto, Hex, pqc::MlDsa65KeyPair};
use neo_primitives::codec::SerializableExtensions;
use neo_storage::persistence::providers::MemoryStore;
use neo_system::snapshot_history::SnapshotHistory;
use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};
use tokio::net::TcpListener;

// Environment pins belong to the child only. Concurrent imports in the test
// runner must not inherit this key, reference endpoints or a modified CWD.
fn in_child(name: &str, operator: Option<&MlDsa65KeyPair>) -> bool {
    const CHILD: &str = "NEO_RS_TEST_INDEXED_DOWNLOAD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let directory = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.current_dir(directory.path())
        .args([
            "--exact",
            &format!("sync::fast_sync::indexed_tests::{name}"),
        ])
        .env(CHILD, "1")
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env_remove("NEO_NCSP_STATE_ROOT_RPC")
        .env_remove("NEO_REFERENCE_ROOTS_RPC")
        .env_remove("NEO_TRUSTED_STATE_ROOT")
        .env_remove(detached_signature::NCSP_ML_DSA_PUBKEY_ENV);
    if let Some(key) = operator {
        cmd.env(
            detached_signature::NCSP_ML_DSA_PUBKEY_ENV,
            Hex::encode(key.public_key()),
        );
    }
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn profile() -> FastSyncSection {
    toml::from_str::<crate::config::NodeConfig>(
        "[fast_sync]\nenabled = true\ntrust_indexes = true\nconnections = 1",
    )
    .unwrap()
    .fast_sync
}

async fn download(system: &Arc<NeoSystem>, settings: &FastSyncSection) -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(15),
        run_ngd_fast_sync(system, settings, system.settings().network, None, false),
    )
    .await
    .expect("local download timed out")
}

async fn rejects(system: &Arc<NeoSystem>, settings: &FastSyncSection, expected: &str) {
    let err = download(system, settings).await.unwrap_err();
    assert!(
        format!("{err:#}").contains(expected),
        "expected {expected}, got {err:#}"
    );
    assert_eq!(system.current_block_index(), 0);
    assert!(!ncsp::has_incomplete_ncsp_import(&system.store()));
    assert!(
        SnapshotHistory::read(&system.store_cache())
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_mainnet_download_requires_explicit_operator() {
    if !in_child("indexed_mainnet_download_requires_explicit_operator", None) {
        return;
    }
    let system = NeoSystem::new(neo_protocol::ProtocolSettings::mainnet(), None, None).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut settings = profile();
    settings.url = Some(format!(
        "http://{}/config.json",
        listener.local_addr().unwrap()
    ));
    rejects(&system, &settings, "requires an explicit operator key").await;
    assert!(!Path::new(&settings.cache_dir).exists());
    system.shutdown().await.unwrap();
}

fn file(router: Router, path: &str, bytes: Vec<u8>) -> Router {
    let bytes = Bytes::from(bytes);
    router.route(path, get(move || std::future::ready(bytes.clone())))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_download_binds_signed_catalog_and_restores_only_v4() {
    // A reproducible fixture lets the parent pass only the public pin.
    let key = MlDsa65KeyPair::from_seed([0x43; 32]).unwrap();
    if !in_child(
        "indexed_download_binds_signed_catalog_and_restores_only_v4",
        Some(&key),
    ) {
        return;
    }
    let (source, target, other, path, temp) = ncsp::download_fixture();
    let tip = source.current_block_index();
    assert_eq!(source.settings().network, TESTNET_MAGIC);
    target.persist_genesis_if_absent().unwrap();
    let reads = target.state_reads();
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.set_enabled(true);
    let mut network = target.settings().clone();
    network.network = MAINNET_MAGIC;
    let wrong_network = NeoSystem::new(network, None, None).unwrap();
    assert_eq!(
        wrong_network.genesis_block().hash(),
        target.genesis_block().hash()
    );

    let legacy = temp.path().join("legacy.ncsp");
    ncsp::export_ncsp_v3(
        source.store().as_ref(),
        source.store().as_ref(),
        None,
        source.settings(),
        ncsp::ExportNcspV3Options {
            cutoff_height: tip,
            tip_height: tip,
            traceable_window: None,
            zstd_level: 1,
            token_holder_hints: Vec::new(),
        },
        &legacy,
    )
    .unwrap();
    let genesis = source.genesis_block().to_array().unwrap();
    let mut acc = vec![0, 0, 0, 0, 1, 0, 0, 0];
    acc.extend_from_slice(&(genesis.len() as u32).to_le_bytes());
    acc.extend_from_slice(&genesis);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let package = fs::read(&path).unwrap();
    let digest = Hex::encode(Crypto::sha256(&package));
    let sig = temp.path().join("operator.sig");
    detached_signature::sign_ncsp_file(&path, &sig, &key).unwrap();
    let mut routes = file(Router::new(), "/tip.ncsp", package.clone());
    routes = file(routes, "/tip.ncsp.sig", fs::read(sig).unwrap());
    routes = file(routes, "/other.ncsp", package);
    routes = file(
        routes,
        "/other.ncsp.sig",
        fs::read(path.with_extension("ncsp.sig")).unwrap(),
    );
    routes = file(routes, "/legacy.ncsp", fs::read(legacy).unwrap());
    routes = file(routes, "/genesis.acc", acc);
    for (name, start, end, signer) in [
        ("tip", 0, tip, &key),
        ("main", 0, tip, &key),
        ("empty", 0, 0, &key),
        ("increment", 1, tip, &key),
        ("behind", 0, tip - 1, &key),
        ("ahead", 0, tip + 1, &key),
        ("other", 0, tip, &other),
    ] {
        let full = serde_json::json!({
            "path": format!("{base}/tip.ncsp?mirror=1"), "sha256": digest, "start": start, "end": end
        });
        let bucket = if name == "main" {
            "n3mainnet"
        } else {
            "n3testnet"
        };
        let catalog = serde_json::to_vec(&serde_json::json!({(bucket): {"full": full}})).unwrap();
        let sig = temp.path().join(format!("{name}.json.sig"));
        detached_signature::sign_ncsp_catalog(&catalog, &sig, signer).unwrap();
        routes = file(routes, &format!("/{name}.json"), catalog);
        routes = file(routes, &format!("/{name}.json.sig"), fs::read(sig).unwrap());
    }
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(
                    TokioIo::new(stream),
                    TowerToHyperService::new(routes.clone()),
                )
                .await
                .unwrap();
        }
    });
    let mut settings = profile();
    settings.url = Some(format!("{base}/tip.ncsp"));
    settings.trust_indexes = false;
    rejects(&target, &settings, "requires --trust-ncsp-indexes").await;
    settings.trust_indexes = true;
    for (name, reason) in [
        ("legacy.ncsp", "requires an indexed NCSP v4"),
        ("genesis.acc", "cannot fall back to a block archive"),
        ("other.ncsp", "does not match pinned operator key"),
        ("other.json", "does not match pinned operator key"),
        ("main.json", "no 'n3testnet' packages"),
        ("empty.json", "indexed NCSP catalog is empty"),
        ("increment.json", "catalog must start at genesis"),
        ("behind.json", "height does not match catalog"),
        ("ahead.json", "height does not match catalog"),
    ] {
        settings.url = Some(format!("{base}/{name}"));
        rejects(&target, &settings, reason).await;
    }
    assert!(reads.get_block(tip).is_none());
    settings.url = Some(format!("{base}/main.json"));
    rejects(&wrong_network, &settings, "wrong network or genesis").await;
    settings.url = Some(format!("{base}/tip.json"));
    download(&target, &settings).await.unwrap();
    assert_eq!(target.current_block_index(), tip);
    let history = SnapshotHistory::read_bound(&target.store_cache(), TESTNET_MAGIC, tip)
        .unwrap()
        .unwrap();
    assert_eq!(history.version, 4);
    assert!(history.state_reads.unwrap().persistent);
    assert!(reads.get_block(tip).is_some());
    assert_eq!(
        history.block_hash,
        neo_execution::LedgerContract::new()
            .current_hash(&source.store_cache())
            .unwrap()
            .to_string()
    );
    // The same signed catalog at or below the installed tip is a no-op.
    download(&target, &settings).await.unwrap();
    assert_eq!(target.current_block_index(), tip);
    server.abort();
    wrong_network.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}
