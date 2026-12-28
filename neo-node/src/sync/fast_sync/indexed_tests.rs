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

mod checkpoint;

const CHILD: &str = "NEO_RS_TEST_INDEXED_DOWNLOAD";

// Environment pins belong to the child only. Concurrent imports in the test
// runner must not inherit this key, reference endpoints or a modified CWD.
fn in_child(name: &str, operator: Option<&MlDsa65KeyPair>) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let directory = tempfile::tempdir().unwrap();
    run_child(name, operator, directory.path(), None);
    false
}

fn run_child(name: &str, operator: Option<&MlDsa65KeyPair>, work_dir: &Path, rpc: Option<&str>) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.current_dir(work_dir)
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
    if let Some(urls) = rpc {
        cmd.env(ncsp::external_roots::STATE_ROOT_RPC_ENV, urls);
    }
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
}

fn profile() -> FastSyncSection {
    toml::from_str::<crate::config::NodeConfig>(
        "[fast_sync]\nenabled = true\ntrust_indexes = true\nconnections = 1",
    )
    .unwrap()
    .fast_sync
}

async fn download(
    system: &Arc<NeoSystem>,
    settings: &FastSyncSection,
    import_only: bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(
        Duration::from_secs(15),
        run_ngd_fast_sync(
            system,
            settings,
            system.settings().network,
            None,
            false,
            import_only,
        ),
    )
    .await
    .expect("local download timed out")
}

async fn rejects(system: &Arc<NeoSystem>, settings: &FastSyncSection, expected: &str) {
    let err = download(system, settings, false).await.unwrap_err();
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

fn persist_next(system: &Arc<NeoSystem>) -> neo_primitives::UInt256 {
    let ledger = neo_execution::LedgerContract::new();
    let tip = system.current_block_index();
    let hash = ledger.current_hash(&system.store_cache()).unwrap();
    let header = ledger
        .get_trimmed_block(&system.store_cache(), &hash)
        .unwrap()
        .unwrap()
        .header;
    let mut next = neo_protocol::payloads::Block::new();
    next.header.set_index(tip + 1);
    next.header.set_prev_hash(hash);
    next.header.set_timestamp(header.timestamp() + 15_000);
    next.header.set_next_consensus(*header.next_consensus());
    next.rebuild_merkle_root();
    let next_hash = next.hash();
    system.persist_block(next).unwrap();
    next_hash
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_catalog_restart_keeps_advanced_tip_without_a_download_key() {
    if !in_child(
        "indexed_catalog_restart_keeps_advanced_tip_without_a_download_key",
        None,
    ) {
        return;
    }
    let (source, system, key, path, _temp) = ncsp::download_fixture();
    system.persist_genesis_if_absent().unwrap();
    let pin = Crypto::sha256(&fs::read(&path).unwrap());
    let pinned = |pin| FastSyncSection {
        package_sha256: Some(pin),
        ..profile()
    };
    ncsp::indexed::import_with_key(&system, &path, key.public_key(), None, &pinned(pin)).unwrap();
    let ledger = neo_execution::LedgerContract::new();
    let tip = source.current_block_index();
    let next_hash = persist_next(&system);

    // A service may lack the interactive import shell's key and mirror access.
    let mirror = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    mirror.set_nonblocking(true).unwrap();
    let mut settings = profile();
    settings.source_url = Some(format!(
        "http://{}/catalog.json",
        mirror.local_addr().unwrap()
    ));
    download(&system, &settings, false).await.unwrap();
    let history = SnapshotHistory::read(&system.store_cache())
        .unwrap()
        .unwrap();
    ncsp::set_trusted_state_root(&format!("{tip}:{}", history.state_root));
    settings.package_sha256 = Some(pin);
    assert!(super::check_installed_package_pin(&system, &settings).unwrap());
    assert!(super::check_installed_package_pin(&system, &pinned([0; 32])).is_err());
    assert!(super::check_installed_package_pin(&source, &settings).is_err());
    download(&system, &settings, false).await.unwrap();
    assert_eq!(system.current_block_index(), tip + 1);
    assert_eq!(
        ledger.current_hash(&system.store_cache()).unwrap(),
        next_hash
    );
    assert!(
        download(&system, &settings, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("explicit operator key")
    );
    // A regular P2P ledger and an interrupted import are not completed snapshots.
    assert!(!super::installed_indexed_snapshot(&source, TESTNET_MAGIC, None, &profile()).unwrap());
    assert!(super::installed_indexed_snapshot(&system, MAINNET_MAGIC, None, &profile()).is_err());
    super::tests::mark_interrupted_ncsp(&system);
    assert!(!super::check_installed_package_pin(&system, &settings).unwrap());
    assert_eq!(
        mirror.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!Path::new(&settings.cache_dir).exists());
    source.shutdown().await.unwrap();
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_rotated_direct_package_replaces_stale_cache_before_import() {
    let key = MlDsa65KeyPair::from_seed([0x43; 32]).unwrap();
    if !in_child(
        "indexed_rotated_direct_package_replaces_stale_cache_before_import",
        Some(&key),
    ) {
        return;
    }
    for check_md5 in [false, true] {
        rotate_pinned_package(&key, check_md5).await;
    }
}

async fn rotate_pinned_package(key: &MlDsa65KeyPair, check_md5: bool) {
    let (source, target, _, path, temp) = ncsp::download_fixture();
    target.persist_genesis_if_absent().unwrap();
    let reads = target.state_reads();
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.set_enabled(true);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/latest.ncsp", listener.local_addr().unwrap());
    let mut package = fs::read(&path).unwrap();
    let pin = Crypto::sha256(&package);
    let sig = temp.path().join("latest.sig");
    detached_signature::sign_ncsp_file(&path, &sig, key).unwrap();
    let routes = file(Router::new(), "/latest.ncsp", package.clone());
    let server = serve(
        listener,
        file(routes, "/latest.ncsp.sig", fs::read(sig).unwrap()),
    );

    // Simulate a former revision in a shared download directory. Its header
    // and the legacy URL/size marker agree, but it is not today's package.
    *package.last_mut().unwrap() ^= 1;
    let mut settings = profile();
    settings.keep_package = true;
    settings.url = Some(url.clone());
    settings.cache_dir = temp.path().join("cache").to_string_lossy().into_owned();
    settings.package_sha256 = Some(Crypto::sha256(&package));
    let cached = |s: &FastSyncSection| {
        let super::DownloadTarget::DirectPackage { file_name, .. } =
            super::resolve_download_target(s, TESTNET_MAGIC).unwrap()
        else {
            panic!("expected a direct package")
        };
        Path::new(&s.cache_dir).join(file_name)
    };
    let old = cached(&settings);
    fs::create_dir_all(&settings.cache_dir).unwrap();
    fs::write(&old, &package).unwrap();
    super::write_verified_marker(&old, &url, package.len() as u64).unwrap();
    assert!(super::check_verified_marker(&old, &url));

    settings.package_sha256 = Some(pin);
    // Changing just the approved digest must select a fresh file. Adding
    // a source MD5 must not be what causes the cache miss.
    assert!(settings.md5.is_none());
    let current = cached(&settings);
    assert_ne!(old, current);
    if check_md5 {
        settings.md5 = Some("00".repeat(16));
        rejects(&target, &settings, "MD5 mismatch").await;
        settings.md5 = Some(super::file_md5_hex(&path).unwrap());
        assert_eq!(current, cached(&settings));
    }
    download(&target, &settings, false).await.unwrap();
    assert_eq!(target.current_block_index(), source.current_block_index());
    assert_eq!(Crypto::sha256(&fs::read(current).unwrap()), pin);
    assert_eq!(fs::read(old).unwrap(), package);

    server.abort();
    target.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}

fn file(router: Router, path: &str, bytes: Vec<u8>) -> Router {
    let bytes = Bytes::from(bytes);
    router.route(path, get(move || std::future::ready(bytes.clone())))
}

fn serve(listener: TcpListener, routes: Router) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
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
    })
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
    // Even a correct pin and trusted signature cannot promote ACC or v3.
    // Exercise both a regular ACC path and an ACC renamed to .ncsp.
    fs::write(temp.path().join("chain.acc"), &acc).unwrap();
    fs::write(temp.path().join("renamed.ncsp"), &acc).unwrap();
    for name in ["chain.acc", "renamed.ncsp", "legacy.ncsp"] {
        let input = temp.path().join(name);
        let sig = temp.path().join(format!("{name}.sig"));
        detached_signature::sign_ncsp_file(&input, &sig, &key).unwrap();
        let mut trusted = profile();
        trusted.package_sha256 = Some(Crypto::sha256(&fs::read(&input).unwrap()));
        let err = ncsp::import_local(&target, &input, &trusted).unwrap_err();
        assert!(
            err.to_string()
                .contains("expected a signed indexed NCSP v4 package"),
            "{err:#}"
        );
        assert_eq!(target.current_block_index(), 0);
        assert!(!ncsp::has_incomplete_ncsp_import(&target.store()));
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let package = fs::read(&path).unwrap();
    let pin = Crypto::sha256(&package);
    let digest = Hex::encode(pin);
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
    let server = serve(listener, routes);
    let mut settings = profile();
    settings.package_sha256 = Some(pin);
    rejects(&target, &settings, "explicit indexed NCSP v4 URL").await;
    settings.url = Some(format!("{base}/tip.ncsp"));
    settings.trust_indexes = false;
    rejects(&target, &settings, "requires explicit --trust-ncsp-indexes").await;
    settings.package_sha256 = None;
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
    settings.package_sha256 = Some([0; 32]);
    for name in ["tip.ncsp", "tip.json"] {
        settings.url = Some(format!("{base}/{name}"));
        rejects(&target, &settings, "package SHA-256").await;
    }
    settings.package_sha256 = Some(pin);
    download(&target, &settings, false).await.unwrap();
    assert_eq!(target.current_block_index(), tip);
    assert_eq!(
        target.state_store_typed().unwrap().unwrap().root_indices(),
        (Some(tip), Some(tip))
    );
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
    // A matching catalog height must not mask a different file or a chain
    // that arrived at the same tip without a v4 restore, even in import-only.
    for import_only in [false, true] {
        settings.package_sha256 = Some([0; 32]);
        let err = download(&target, &settings, import_only).await.unwrap_err();
        assert!(err.to_string().contains("package SHA-256"), "{err:#}");
        settings.package_sha256 = Some(pin);
        let err = download(&source, &settings, import_only).await.unwrap_err();
        assert!(err.to_string().contains("package SHA-256"), "{err:#}");
    }
    // The same signed catalog at or below the installed tip is a no-op.
    download(&target, &settings, false).await.unwrap();
    download(&target, &settings, true).await.unwrap();
    // A mirror which rotates while a node is down must not block P2P catchup.
    settings.url = Some(format!("{base}/ahead.json"));
    download(&target, &settings, false).await.unwrap();
    assert!(
        download(&target, &settings, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("refusing to overwrite")
    );
    settings.url = Some(format!("{base}/tip.ncsp"));
    assert!(
        download(&target, &settings, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("refusing to overwrite")
    );
    assert!(
        super::installed_indexed_snapshot(
            &target,
            TESTNET_MAGIC,
            Some(other.public_key()),
            &FastSyncSection {
                package_sha256: Some(pin),
                ..profile()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("pinned operator key")
    );
    ncsp::set_trusted_state_root(&format!("{}:{}", tip + 1, history.state_root));
    settings.url = Some(format!("{base}/tip.json"));
    assert!(
        download(&target, &settings, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("trusted state root")
    );
    assert_eq!(target.current_block_index(), tip);
    server.abort();
    wrong_network.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}
