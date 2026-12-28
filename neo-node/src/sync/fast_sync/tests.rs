//! Unit tests for NCSP and block archive downloads.

use std::{
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    sync::Arc,
    thread,
    time::Duration,
};

use super::{
    DownloadOptions, DownloadTarget, NgdCatalog, NgdNetworkPackages, download_attempt_single,
    download_package_with_options, extract_acc, file_md5_hex, ngd_network_key,
    remove_package_files, resolve_download_target, storage_dir_is_fresh,
};
use crate::config::FastSyncSection;
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use md5::{Digest, Md5};
use neo_cryptography::Hex;
use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

#[cfg(feature = "admin")]
#[path = "progress_console.rs"]
mod progress_console;
#[path = "resume.rs"]
mod resume;

#[test]
fn only_the_default_mainnet_catalog_can_select_the_published_cutoff() {
    use super::{ImportLayout, NgdPackage, catalog_layout, catalog_source};
    let url = catalog_source::NCSP_MAINNET_CATALOG_URL;
    let package = NgdPackage {
        path: "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/mainnet/mainnet-15929943.ncsp"
            .into(),
        sha256: "a6d0262e7c3fd3a2915788015589b8cb00d9506c8b3e818033c2b9ffa674facf".into(),
        end: 15_929_943,
        ..Default::default()
    };
    let settings = FastSyncSection::default();
    let layout = |p: &NgdPackage| catalog_layout(&settings, MAINNET_MAGIC, url, p);
    assert_eq!(layout(&package), ImportLayout::Mainnet15929943);
    for source in [
        FastSyncSection {
            url: Some(url.into()),
            ..Default::default()
        },
        FastSyncSection {
            source_url: Some(url.into()),
            ..Default::default()
        },
    ] {
        assert_eq!(
            catalog_layout(&source, MAINNET_MAGIC, url, &package),
            ImportLayout::V3
        );
    }
    assert_eq!(
        catalog_layout(&settings, TESTNET_MAGIC, url, &package),
        ImportLayout::V3
    );
    assert_eq!(
        catalog_layout(
            &settings,
            MAINNET_MAGIC,
            "https://other.example/config.json",
            &package
        ),
        ImportLayout::V3
    );
    for other in [
        NgdPackage {
            start: 1,
            ..package.clone()
        },
        NgdPackage {
            end: package.end + 1,
            ..package.clone()
        },
        NgdPackage {
            sha256: "0".repeat(64),
            ..package.clone()
        },
        NgdPackage {
            path: format!("{}?other", package.path),
            ..package.clone()
        },
    ] {
        assert_eq!(layout(&other), ImportLayout::V3);
    }
}

/// A minimal HTTP server speaking just enough of the protocol for the download
/// tests: GET, open (`bytes=N-`) and closed (`bytes=N-M`) `Range`, then
/// 200/206/416 with `Content-Length` and `Content-Range`.
///
/// The thread serves `requests` connections and exits, so the tests never need
/// to tear it down.
struct TestHttpServer {
    url: String,
    request_count: Arc<AtomicUsize>,
    served_bytes: Arc<AtomicUsize>,
}

impl TestHttpServer {
    /// Serves `body`; handles both `Range: bytes=N-` and `Range: bytes=N-M`.
    fn serve(body: Arc<Vec<u8>>, requests: usize) -> Self {
        Self::serve_with(body, requests, true, |_| None)
    }

    fn serve_with(
        body: Arc<Vec<u8>>,
        requests: usize,
        send_length: bool,
        mut override_status: impl FnMut(Option<(u64, Option<u64>)>) -> Option<u16> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();
        let request_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&request_count);
        let served_bytes = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::clone(&served_bytes);
        thread::spawn(move || {
            for stream in listener.incoming().flatten().take(requests) {
                counter.fetch_add(1, Ordering::Relaxed);
                let mut stream = stream;
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read until end of the request head (GETs carry no body).
                loop {
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw).to_ascii_lowercase();
                let range = head
                    .lines()
                    .find_map(|line| line.strip_prefix("range: bytes="))
                    .and_then(|value| {
                        let (start_s, end_s) = value.trim().split_once('-')?;
                        let start = start_s.trim().parse::<u64>().ok()?;
                        let end = if end_s.trim().is_empty() {
                            None
                        } else {
                            Some(end_s.trim().parse::<u64>().ok()?)
                        };
                        Some((start, end))
                    });

                let range = match override_status(range) {
                    Some(503) => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    }
                    Some(416) => Some((body.len() as u64, None)),
                    Some(200) => None,
                    None => range,
                    Some(other) => panic!("unexpected test HTTP status {other}"),
                };
                let (status, served_from, served_end_inclusive) = match range {
                    Some((start, _)) if start >= body.len() as u64 => {
                        ("416 Range Not Satisfiable", 0usize, 0usize)
                    }
                    Some((start, Some(end))) => {
                        let s = start as usize;
                        let e = (end as usize).min(body.len().saturating_sub(1));
                        ("206 Partial Content", s, e)
                    }
                    Some((start, None)) => (
                        "206 Partial Content",
                        start as usize,
                        body.len().saturating_sub(1),
                    ),
                    None => ("200 OK", 0usize, body.len().saturating_sub(1)),
                };
                let served = if status.starts_with("416") {
                    &[][..]
                } else {
                    &body[served_from..=served_end_inclusive]
                };
                let mut headers = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
                if send_length {
                    headers.push_str(&format!("Content-Length: {}\r\n", served.len()));
                }
                if range.is_some() {
                    headers.push_str(&format!(
                        "Content-Range: bytes {served_from}-{served_end_inclusive}/{}\r\n",
                        body.len()
                    ));
                }
                headers.push_str("\r\n");
                bytes.fetch_add(served.len(), Ordering::Relaxed);
                let _ = stream.write_all(headers.as_bytes());
                let _ = stream.write_all(served);
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(10));
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/package.zip"),
            request_count,
            served_bytes,
        }
    }
}

fn md5_hex(bytes: &[u8]) -> String {
    Hex::encode(Md5::digest(bytes))
}

fn recording_download() -> SyncProgress {
    let progress = SyncProgress::recording();
    progress.begin(SyncKind::FastSync, Phase::Resolving);
    progress
}

fn download_bytes(progress: &SyncProgress, total: Option<u64>) -> Vec<u64> {
    let events = progress.events();
    let verifying = events.last().unwrap();
    assert_eq!(verifying.phase, Phase::VerifyingDownload);
    let bytes: Vec<_> = events
        .iter()
        .filter(|event| event.phase == Phase::Downloading && event.unit == Some(Unit::Bytes))
        .map(|event| {
            assert_eq!(event.kind, SyncKind::FastSync);
            assert_eq!(event.total, total);
            event.done
        })
        .collect();
    let report = serde_json::to_value(verifying).unwrap();
    assert_eq!(
        report["download"],
        serde_json::json!({"done": bytes.last().unwrap(), "total": total})
    );
    bytes
}

fn assert_cache_hit(progress: &SyncProgress) {
    let phases: Vec<_> = progress.events().iter().map(|event| event.phase).collect();
    assert_eq!(
        phases,
        [Phase::Resolving, Phase::CheckingCache, Phase::Cached]
    );
}

fn sample_catalog() -> NgdCatalog {
    serde_json::from_value(serde_json::json!({
        // Legacy N2 entry: must be ignored by the parser.
        "mainnet": { "full": { "path": "legacy.zip", "md5": "OLD", "start": 0, "end": 9 } },
        "n3mainnet": {
            "full": {
                "path": "https://sync.ngd.network/mainnet/full.zip",
                "md5": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "start": 0,
                "end": 10_000
            },
            "increment": [
                {
                    "path": "https://sync.ngd.network/mainnet/inc1.zip",
                    "md5": "11111111111111111111111111111111",
                    "start": 9_000,
                    "end": 10_000
                },
                {
                    "path": "https://sync.ngd.network/mainnet/inc2.zip",
                    "md5": "22222222222222222222222222222222",
                    "start": 9_500,
                    "end": 10_000
                }
            ]
        }
    }))
    .expect("sample catalog parses")
}

fn packages() -> NgdNetworkPackages {
    let catalog = sample_catalog();
    catalog
        .network("n3mainnet")
        .expect("mainnet packages")
        .clone()
}

#[test]
fn catalog_parses_live_shape_and_ignores_legacy_networks() {
    let catalog = sample_catalog();
    assert!(catalog.network("mainnet").is_none());
    assert!(catalog.network("n3mainnet").is_some());
    assert!(catalog.network("n3testnet").is_none());
}

#[test]
fn catalog_requires_no_n3_networks() {
    // An empty document (or one that only carries N2 packages) parses fine;
    // the fast sync then fails closed with "no packages".
    let catalog: NgdCatalog = serde_json::from_str("{}").expect("empty catalog parses");
    assert!(catalog.network("n3mainnet").is_none());
}

#[test]
fn tip_reports_highest_package_end() {
    assert_eq!(packages().tip(), 10_000);
}

#[test]
fn select_prefers_the_largest_fitting_increment() {
    let packages = packages();
    // Both increments cover 9_600; the one starting later is the smaller payload.
    let selected = packages.select(9_600).expect("increment fits");
    assert_eq!(selected.start, 9_500);
    // Only the first increment covers 9_200.
    assert_eq!(packages.select(9_200).expect("increment fits").start, 9_000);
}

#[test]
fn select_falls_back_to_the_full_archive() {
    let packages = packages();
    // Fresh chain: no increment starts at or below height 0.
    let selected = packages.select(0).expect("full archive fits");
    assert_eq!(selected.start, 0);
    assert_eq!(selected.path, "https://sync.ngd.network/mainnet/full.zip");
}

#[test]
fn select_skips_unusable_increments() {
    let mut catalog = sample_catalog();
    let packages = catalog.n3mainnet.as_mut().expect("mainnet packages");
    // Missing MD5: unusable, so the earlier increment stays the pick at 9_600.
    packages.increment[1].md5 = String::new();
    assert_eq!(packages.select(9_600).expect("increment fits").start, 9_000);
}

#[test]
fn select_rejects_unusable_full_archive() {
    let mut catalog = sample_catalog();
    let packages = catalog.n3mainnet.as_mut().expect("mainnet packages");
    packages.full.md5 = String::new();
    // No increment covers height 0, and the full archive is unusable.
    assert!(packages.select(0).is_none());
}

#[test]
fn ngd_network_key_maps_magics() {
    assert_eq!(ngd_network_key(MAINNET_MAGIC).unwrap(), "n3mainnet");
    assert_eq!(ngd_network_key(TESTNET_MAGIC).unwrap(), "n3testnet");
    assert!(ngd_network_key(0xdeadbeef).is_err());
}

#[test]
fn file_md5_hex_matches_known_digest() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("hello.bin");
    std::fs::write(&path, b"hello").expect("write fixture");
    assert_eq!(
        file_md5_hex(&path).unwrap(),
        "5d41402abc4b2a76b9719d911017c592"
    );
}

#[test]
fn file_md5_hex_streams_large_files() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("large.bin");
    // Larger than one MD5_CHUNK to exercise the streaming loop.
    let payload = vec![0xa5u8; 5 * 1024 * 1024];
    std::fs::write(&path, &payload).expect("write fixture");
    let expected = md5_hex(&payload);
    assert_eq!(file_md5_hex(&path).unwrap(), expected);
}

fn write_package_zip(dir: &Path, acc_bytes: &[u8]) -> std::path::PathBuf {
    let zip_path = dir.join("package.zip");
    let file = std::fs::File::create(&zip_path).expect("create zip");
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    // The NGD archives nest the payload; extraction must flatten it.
    writer
        .start_file("chain/data.acc", options)
        .expect("start acc entry");
    writer.write_all(acc_bytes).expect("write acc entry");
    writer
        .start_file("chain/README.txt", options)
        .expect("start txt");
    writer.write_all(b"readme").expect("write txt entry");
    writer.finish().expect("finish zip");
    zip_path
}

#[test]
fn extract_acc_flattens_nested_entries() {
    let dir = TempDir::new().expect("temp dir");
    let zip_path = write_package_zip(dir.path(), b"acc payload");
    let acc_path = extract_acc(&zip_path, dir.path()).expect("extract");
    // The directory components of the archive entry are dropped.
    assert_eq!(acc_path, dir.path().join("data.acc"));
    let extracted = std::fs::read(&acc_path).expect("read extracted acc");
    assert_eq!(extracted, b"acc payload");
}

#[test]
fn extract_acc_rejects_archives_without_payload() {
    let dir = TempDir::new().expect("temp dir");
    let zip_path = dir.path().join("no-acc.zip");
    let file = std::fs::File::create(&zip_path).expect("create zip");
    let mut writer = zip::ZipWriter::new(file);
    writer
        .start_file("README.txt", zip::write::SimpleFileOptions::default())
        .expect("start entry");
    writer.write_all(b"readme").expect("write entry");
    writer.finish().expect("finish zip");
    assert!(extract_acc(&zip_path, dir.path()).is_err());
}

#[test]
fn remove_package_files_also_removes_the_offset_index() {
    let dir = TempDir::new().expect("temp dir");
    let zip_path = dir.path().join("package.zip");
    let acc_path = dir.path().join("data.acc");
    let offsets_path = dir.path().join("data.acc.offsets");
    std::fs::write(&zip_path, b"zip").expect("write zip");
    std::fs::write(&acc_path, b"acc").expect("write acc");
    std::fs::write(&offsets_path, b"offsets").expect("write offsets");
    remove_package_files(&zip_path, &acc_path);
    assert!(!zip_path.exists());
    assert!(!acc_path.exists());
    assert!(!offsets_path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_attempt_downloads_and_verifies() {
    let dir = TempDir::new().expect("temp dir");
    let body = b"0123456789abcdef".to_vec();
    let digest = md5_hex(&body);
    let server = TestHttpServer::serve(Arc::new(body.clone()), 1);
    let dest = dir.path().join("package.zip");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let progress = recording_download();
    download_attempt_single(&client, &server.url, &dest, Some(&digest), &progress)
        .await
        .expect("download succeeds");
    assert_eq!(std::fs::read(&dest).expect("read download"), body);
    let bytes = download_bytes(&progress, Some(body.len() as u64));
    assert_eq!(bytes.first(), Some(&0));
    assert_eq!(bytes.last(), Some(&(body.len() as u64)));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_attempt_resumes_partial_files() {
    let dir = TempDir::new().expect("temp dir");
    let body: Vec<u8> = (0..64u8).cycle().take(4096).collect();
    let digest = md5_hex(&body);
    let dest = dir.path().join("package.zip");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    for send_length in [true, false] {
        let server = TestHttpServer::serve_with(Arc::new(body.clone()), 1, send_length, |_| None);
        // The full size remains available from the 206 Content-Range alone.
        std::fs::write(&dest, &body[..1024]).expect("write partial");
        let progress = recording_download();
        download_attempt_single(&client, &server.url, &dest, Some(&digest), &progress)
            .await
            .expect("resumed download succeeds");
        assert_eq!(std::fs::read(&dest).expect("read download"), body);
        let bytes = download_bytes(&progress, Some(4096));
        assert_eq!(bytes.first(), Some(&1024));
        assert_eq!(bytes.last(), Some(&4096));
        assert!(bytes.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

#[tokio::test]
async fn download_progress_restarts_at_zero_for_unknown_length_ignored_range() {
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("partial.acc");
    let prefix = b"stale prefix";
    std::fs::write(&dest, prefix).unwrap();
    let body = Arc::new(vec![0x5a; 4096]);
    let server = TestHttpServer::serve_with(Arc::clone(&body), 1, false, move |range| {
        assert_eq!(range, Some((prefix.len() as u64, None)));
        Some(200)
    });
    let progress = recording_download();
    download_attempt_single(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        &server.url,
        &dest,
        Some(&md5_hex(&body)),
        &progress,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), *body);
    let bytes = download_bytes(&progress, None);
    assert_eq!(bytes.first(), Some(&0));
    assert_eq!(bytes.last(), Some(&4096));
}

#[tokio::test(flavor = "multi_thread")]
async fn download_attempt_deletes_corrupt_downloads() {
    let dir = TempDir::new().expect("temp dir");
    let server = TestHttpServer::serve(Arc::new(b"corrupt payload".to_vec()), 1);
    let dest = dir.path().join("package.zip");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let error = download_attempt_single(
        &client,
        &server.url,
        &dest,
        Some("00000000000000000000000000000000"),
        &SyncProgress::default(),
    )
    .await
    .expect_err("MD5 mismatch fails");
    assert!(error.to_string().contains("MD5 mismatch"));
    // A complete-but-corrupt file must not be kept for a (pointless) resume.
    assert!(!dest.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_attempt_discards_file_on_unsatisfiable_range() {
    let dir = TempDir::new().expect("temp dir");
    let body = b"tiny".to_vec();
    let server = TestHttpServer::serve(Arc::new(body), 1);
    let dest = dir.path().join("package.zip");
    // A stale partial file longer than the server's body: 416 territory.
    std::fs::write(&dest, vec![0u8; 1024]).expect("write stale partial");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let error = download_attempt_single(
        &client,
        &server.url,
        &dest,
        Some("00000000000000000000000000000000"),
        &SyncProgress::default(),
    )
    .await
    .expect_err("416 fails");
    assert!(error.to_string().contains("range not satisfiable"));
    assert!(!dest.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_package_reuses_verified_files_without_network() {
    let dir = TempDir::new().expect("temp dir");
    let body = b"verified package".to_vec();
    let digest = md5_hex(&body);
    let dest = dir.path().join("package.zip");
    std::fs::write(&dest, &body).expect("write verified file");

    // The URL never needs to resolve: an already-verified file short-circuits.
    let progress = recording_download();
    download_package_with_options(
        "http://127.0.0.1:1/unreachable",
        &dest,
        Some(&digest),
        DownloadOptions::from_connections(1),
        &progress,
    )
    .await
    .expect("verified file reused");
    assert_cache_hit(&progress);
    assert_eq!(std::fs::read(&dest).expect("read reused file"), body);
}

#[test]
fn ngd_package_is_usable_rejects_non_hex_or_path_traversal_md5() {
    let valid = super::NgdPackage {
        path: "https://sync.ngd.network/mainnet/full.zip".to_string(),
        md5: "0123456789abcdefABCDEF0123456789".to_string(),
        sha256: String::new(),
        start: 0,
        end: 100,
    };
    assert!(valid.is_usable());

    for bad_md5 in [
        "",
        "../outside",
        "../../etc/passwd",
        "0123456789abcdef0123456789abcde",
        "0123456789abcdef0123456789abcdegg",
        "ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ",
    ] {
        let pkg = super::NgdPackage {
            md5: bad_md5.to_string(),
            ..valid.clone()
        };
        assert!(!pkg.is_usable(), "accepted invalid md5 {bad_md5:?}");
    }

    let ncsp_pkg = super::NgdPackage {
        path: "https://mirror.example.org/neo/mainnet-2m.ncsp".to_string(),
        md5: String::new(),
        sha256: "a".repeat(64),
        start: 0,
        end: 2_000_000,
    };
    assert!(ncsp_pkg.is_usable());
    assert_eq!(
        super::catalog_package_file_name(
            &ncsp_pkg.preferred_checksum(),
            &reqwest::Url::parse(&ncsp_pkg.path).unwrap()
        ),
        format!("{}.ncsp", "a".repeat(64))
    );
}

#[test]
fn copy_bounded_accepts_exact_limit_and_rejects_oversized_stream() {
    let mut exact = std::io::Cursor::new(vec![1u8; 8]);
    let mut out = Vec::new();
    assert_eq!(super::copy_bounded(&mut exact, &mut out, 8).unwrap(), 8);
    assert_eq!(out.len(), 8);

    let mut oversized = std::io::Cursor::new(vec![2u8; 9]);
    let mut out2 = Vec::new();
    let err =
        super::copy_bounded(&mut oversized, &mut out2, 8).expect_err("stream over limit must fail");
    assert!(err.to_string().contains("exceeds 8 byte extraction limit"));
}

#[test]
fn parse_content_range_total_parses_valid_and_rejects_unknown() {
    use super::ByteRange;
    assert_eq!(
        ByteRange::parse("bytes 0-0/7121838240").unwrap().total,
        Some(7_121_838_240)
    );
    let range = ByteRange::parse("Bytes 0-10/11").unwrap();
    assert_eq!(range.total, Some(11));
    range.check_segment(10, 11).unwrap();
    assert!(range.check_segment(9, 11).is_err());
    assert!(range.check_segment(10, 12).is_err());
    assert_eq!(ByteRange::parse("bytes 0-0/*").unwrap().total, None);
    for invalid in [
        "items 0-0/10",
        "bytes +1-2/3",
        "bytes 0-0/+1",
        "bytes 0-0/0",
        "bytes 0-18446744073709551615/*",
        "bytes 0-1/18446744073709551616",
        "bytes 1-0/10",
        "bytes 1-2/2",
        "bytes */10",
        "bytes 0-4/",
        "bytes 0-0/10, bytes 1-2/10",
    ] {
        assert!(ByteRange::parse(invalid).is_none(), "{invalid}");
    }
}

#[test]
fn resolve_download_target_defaults_to_ncsp_on_mainnet_and_honors_explicit_ngd() {
    let default_cfg = FastSyncSection::default();
    assert_eq!(
        resolve_download_target(&default_cfg, MAINNET_MAGIC).expect("default target"),
        DownloadTarget::Catalog {
            catalog_url: "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/config.json"
                .to_string()
        }
    );
    assert_eq!(
        resolve_download_target(&default_cfg, TESTNET_MAGIC).expect("testnet default"),
        DownloadTarget::Catalog {
            catalog_url: "https://sync.ngd.network/config.json".to_string()
        }
    );

    let explicit_ngd = FastSyncSection {
        source_url: Some("https://sync.ngd.network/config.json".to_string()),
        ..FastSyncSection::default()
    };
    assert_eq!(
        resolve_download_target(&explicit_ngd, MAINNET_MAGIC).expect("explicit ngd"),
        DownloadTarget::Catalog {
            catalog_url: "https://sync.ngd.network/config.json".to_string()
        }
    );

    let custom_catalog = FastSyncSection {
        url: Some("https://mirror.example.com/custom-config.json".to_string()),
        ..FastSyncSection::default()
    };
    assert_eq!(
        resolve_download_target(&custom_catalog, MAINNET_MAGIC).expect("custom catalog"),
        DownloadTarget::Catalog {
            catalog_url: "https://mirror.example.com/custom-config.json".to_string()
        }
    );

    let custom_direct_no_md5 = FastSyncSection {
        url: Some("https://mirror.example.com/chain.0.acc.zip".to_string()),
        ..FastSyncSection::default()
    };
    match resolve_download_target(&custom_direct_no_md5, MAINNET_MAGIC).expect("custom zip") {
        DownloadTarget::DirectPackage {
            url,
            expected_md5,
            file_name,
        } => {
            assert_eq!(url, "https://mirror.example.com/chain.0.acc.zip");
            assert_eq!(expected_md5, None);
            assert!(file_name.starts_with("custom-"));
            assert!(file_name.ends_with(".zip"));
        }
        other => panic!("unexpected target: {other:?}"),
    }

    let custom_direct_with_md5 = FastSyncSection {
        url: Some("https://mirror.example.com/chain.0.acc".to_string()),
        md5: Some("C3739A405016741BFBB0F042554027A3".to_string()),
        ..FastSyncSection::default()
    };
    assert_eq!(
        resolve_download_target(&custom_direct_with_md5, MAINNET_MAGIC)
            .expect("custom acc with md5"),
        DownloadTarget::DirectPackage {
            url: "https://mirror.example.com/chain.0.acc".to_string(),
            expected_md5: Some("c3739a405016741bfbb0f042554027a3".to_string()),
            file_name: "c3739a405016741bfbb0f042554027a3.acc".to_string(),
        }
    );

    let bad_scheme = FastSyncSection {
        url: Some("file:///etc/passwd".to_string()),
        ..FastSyncSection::default()
    };
    assert!(resolve_download_target(&bad_scheme, MAINNET_MAGIC).is_err());

    let bad_md5 = FastSyncSection {
        url: Some("https://mirror.example.com/chain.0.acc.zip".to_string()),
        md5: Some("not-an-md5".to_string()),
        ..FastSyncSection::default()
    };
    assert!(resolve_download_target(&bad_md5, MAINNET_MAGIC).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_parallel_ranges_reassembles_segments_and_verifies_md5() {
    let dir = TempDir::new().expect("temp dir");
    let body: Vec<u8> = (0..5500usize)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let digest = md5_hex(&body);
    // 1 probe + 6 segments (segment_bytes = 1024 for 5500 bytes)
    let server = TestHttpServer::serve(Arc::new(body.clone()), 10);
    let dest = dir.path().join("parallel.zip");
    let opts = DownloadOptions {
        connections: 4,
        segment_bytes: 1024,
        min_parallel_bytes: 2048,
    };

    let progress = recording_download();
    download_package_with_options(&server.url, &dest, Some(&digest), opts, &progress)
        .await
        .expect("parallel download succeeds");
    assert_eq!(std::fs::read(&dest).expect("read downloaded"), body);
    let bytes = download_bytes(&progress, Some(5500));
    assert_eq!(bytes.first(), Some(&0));
    assert_eq!(bytes.last(), Some(&5500));
    // Completion order can vary. The probe and preallocated space do not count.
    let mut writes: Vec<_> = bytes.windows(2).map(|pair| pair[1] - pair[0]).collect();
    writes.sort_unstable();
    assert_eq!(writes, [380, 1024, 1024, 1024, 1024, 1024]);
    assert_eq!(server.request_count.load(Ordering::Relaxed), 7);
    assert!(!super::part_data_path(&dest).exists());
    assert!(!super::part_meta_path(&dest).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_parallel_ranges_resumes_only_missing_segments() {
    resume_missing_segments(2).await;
}

#[tokio::test]
async fn download_resume_single_worker_reuses_parallel_checkpoint() {
    resume_missing_segments(1).await;
}

async fn resume_missing_segments(connections: usize) {
    let dir = TempDir::new().expect("temp dir");
    let body: Vec<u8> = (0..4096usize)
        .map(|i| ((i * 17 + 3) & 0xff) as u8)
        .collect();
    let digest = md5_hex(&body);
    // 1 probe + 2 missing segments (indices 1 and 3)
    let server = TestHttpServer::serve(Arc::new(body.clone()), 3);
    let dest = dir.path().join("resumed.zip");
    let opts = DownloadOptions {
        connections,
        segment_bytes: 1024,
        min_parallel_bytes: 2048,
    };

    let mut partial = vec![0u8; body.len()];
    partial[0..1024].copy_from_slice(&body[0..1024]);
    partial[2048..3072].copy_from_slice(&body[2048..3072]);
    std::fs::write(super::part_data_path(&dest), &partial).expect("write partial data");
    let meta = super::PartMeta {
        source_sha256: super::source_id(&server.url),
        total_len: body.len() as u64,
        segment_bytes: 1024,
        completed: vec![true, false, true, false],
    };
    super::save_part_meta(&super::part_meta_path(&dest), &meta).expect("write partial meta");

    let progress = recording_download();
    tokio::time::timeout(
        Duration::from_secs(10),
        download_package_with_options(&server.url, &dest, Some(&digest), opts, &progress),
    )
    .await
    .expect("resume timed out")
    .expect("resumed range download succeeds");
    assert_eq!(download_bytes(&progress, Some(4096)), [2048, 3072, 4096]);
    assert_eq!(std::fs::read(&dest).expect("read downloaded"), body);
    assert_eq!(server.request_count.load(Ordering::Relaxed), 3);
    assert_eq!(server.served_bytes.load(Ordering::Relaxed), 1 + 2 * 1024);
    assert!(!super::part_data_path(&dest).exists());
    assert!(!super::part_meta_path(&dest).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_parallel_ranges_retries_only_missing_bytes_after_transient_failure() {
    let dir = TempDir::new().expect("temp dir");
    let body: Vec<_> = (0..4096usize).map(|i| (i / 1024) as u8).collect();
    let digest = Hex::encode(neo_cryptography::Crypto::sha256(&body));
    let attempts = super::SEGMENT_MAX_ATTEMPTS as usize;
    // Probe, three good segments, an exhausted final segment, one recovery request.
    let mut failures = attempts;
    let server =
        TestHttpServer::serve_with(Arc::new(body.clone()), attempts + 5, true, move |range| {
            if range == Some((3072, Some(4095))) && failures > 0 {
                failures -= 1;
                return Some(503);
            }
            None
        });
    let dest = dir.path().join("recover.acc");
    let opts = DownloadOptions {
        connections: 2,
        segment_bytes: 1024,
        min_parallel_bytes: 2048,
    };
    let progress = recording_download();
    download_package_with_options(&server.url, &dest, Some(&digest), opts, &progress)
        .await
        .expect("recover the missing segment");
    assert_eq!(
        download_bytes(&progress, Some(4096)),
        [0, 1024, 2048, 3072, 3072, 4096]
    );
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert_eq!(server.request_count.load(Ordering::Relaxed), attempts + 5);
    assert_eq!(server.served_bytes.load(Ordering::Relaxed), 1 + body.len());
    assert!(!super::part_data_path(&dest).exists());
    assert!(!super::part_meta_path(&dest).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn download_parallel_ranges_falls_back_on_ignored_or_unsatisfiable_ranges_and_bad_data() {
    let opts = DownloadOptions {
        connections: 2,
        segment_bytes: 1024,
        min_parallel_bytes: 2048,
    };
    let body = Arc::new(vec![0x53; 2048]);
    let digest = md5_hex(&body);
    for status in [Some(200), Some(416), None] {
        let dir = TempDir::new().expect("temp dir");
        let dest = dir.path().join("fallback.acc");
        let server = TestHttpServer::serve_with(Arc::clone(&body), 3, true, move |range| {
            if range == Some((1024, Some(2047))) {
                status
            } else {
                None
            }
        });
        // On a normal 206 the stale first segment must still fail the final checksum.
        std::fs::write(super::part_data_path(&dest), vec![0; body.len()]).unwrap();
        super::save_part_meta(
            &super::part_meta_path(&dest),
            &super::PartMeta {
                source_sha256: super::source_id(&server.url),
                total_len: body.len() as u64,
                segment_bytes: opts.segment_bytes,
                completed: vec![true, false],
            },
        )
        .unwrap();

        let progress = recording_download();
        tokio::time::timeout(
            Duration::from_secs(15),
            download_package_with_options(&server.url, &dest, Some(&digest), opts, &progress),
        )
        .await
        .expect("bounded fallback")
        .expect("single-stream recovery");
        let bytes = download_bytes(&progress, Some(2048));
        // The serial GET starts over even if the discarded bitmap had reached 100%.
        assert_eq!(bytes.first(), Some(&1024));
        let restart = bytes.iter().position(|&n| n == 0).expect("fresh GET");
        assert_eq!(
            bytes[restart - 1],
            if status.is_none() { 2048 } else { 1024 }
        );
        assert_eq!(bytes.last(), Some(&2048));
        assert_eq!(std::fs::read(&dest).unwrap(), *body);
        // One probe, one range and one whole-file request.
        assert_eq!(server.request_count.load(Ordering::Relaxed), 3);
        assert!(!super::part_data_path(&dest).exists());
        assert!(!super::part_meta_path(&dest).exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn download_custom_url_without_md5_validates_zip_and_caches_marker() {
    let dir = TempDir::new().expect("temp dir");
    let zip_fixture = write_package_zip(dir.path(), &vec![0x42u8; 4096]);
    let body = std::fs::read(&zip_fixture).expect("read zip fixture");
    let requests = (body.len().div_ceil(1024)) + 4;
    let server = TestHttpServer::serve(Arc::new(body.clone()), requests);
    let dest = dir.path().join("custom.zip");
    let opts = DownloadOptions {
        connections: 4,
        segment_bytes: 1024,
        min_parallel_bytes: 512,
    };

    download_package_with_options(&server.url, &dest, None, opts, &SyncProgress::default())
        .await
        .expect("custom zip download succeeds");
    assert_eq!(std::fs::read(&dest).expect("read downloaded"), body);
    assert!(super::verified_marker_path(&dest).exists());

    let before = server.request_count.load(Ordering::Relaxed);
    let progress = recording_download();
    download_package_with_options(&server.url, &dest, None, opts, &progress)
        .await
        .expect("cached custom zip reused");
    assert_cache_hit(&progress);
    assert_eq!(server.request_count.load(Ordering::Relaxed), before);
}

#[test]
fn download_metadata_tracks_the_source_without_copying_access_urls() {
    use super::{
        check_verified_marker, load_or_init_part_meta, save_part_meta, verified_marker_path,
        write_verified_marker,
    };
    let dir = TempDir::new().unwrap();
    let url = "https://files.example.com/temporary/chain.zip?access=local-test-only";
    let other = "https://files.example.com/temporary/chain.zip?access=rotated";
    let package = write_package_zip(dir.path(), &[0x42; 4096]);
    let len = package.metadata().unwrap().len();
    let marker = verified_marker_path(&package);
    write_verified_marker(&package, url, len).unwrap();
    let contents = std::fs::read_to_string(&marker).unwrap();
    assert!(!contents.contains("temporary") && !contents.contains("local-test-only"));
    assert!(check_verified_marker(&package, url));
    assert!(!check_verified_marker(&package, other));

    // A previous client kept the original URL in both files. It can still
    // resume the matching archive. A new checkpoint drops that literal.
    std::fs::write(
        &marker,
        serde_json::json!({"url":url, "size":len}).to_string(),
    )
    .unwrap();
    assert!(check_verified_marker(&package, url));
    assert!(!check_verified_marker(&package, other));
    let meta = super::part_meta_path(&package);
    let old = serde_json::json!({"url":url, "total_len":2048, "segment_bytes":1024,
                                 "completed":[true, false]});
    std::fs::write(&meta, old.to_string()).unwrap();
    let (saved, resumed) = load_or_init_part_meta(&meta, url, 2048, 1024);
    assert!(resumed && saved.completed == [true, false]);
    save_part_meta(&meta, &saved).unwrap();
    let contents = std::fs::read_to_string(&meta).unwrap();
    assert!(!contents.contains("temporary") && !contents.contains("local-test-only"));
    assert!(load_or_init_part_meta(&meta, url, 2048, 1024).1);
    assert!(!load_or_init_part_meta(&meta, other, 2048, 1024).1);
}

#[tokio::test]
async fn download_metadata_omits_access_url_from_catalog_failures() {
    let server = TestHttpServer::serve_with(Arc::new(vec![0; 16]), 1, true, |_| Some(503));
    let url = format!("{}?access=local-test-only", server.url);
    let error = super::fetch_catalog(&url, None).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("503"), "{text}");
    assert!(!text.contains("local-test-only"));
}

#[test]
fn fresh_storage_is_missing_or_empty_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp.path().join("missing-chain");
    assert!(storage_dir_is_fresh(missing.to_str().unwrap()));

    let empty = tmp.path().join("empty-chain");
    std::fs::create_dir(&empty).expect("empty dir");
    assert!(storage_dir_is_fresh(empty.to_str().unwrap()));

    let lock = empty.join(crate::startup::STORE_WRITER_LOCK);
    std::fs::write(&lock, []).unwrap();
    assert!(storage_dir_is_fresh(empty.to_str().unwrap()));
    std::fs::write(&lock, b"unexpected").unwrap();
    assert!(!storage_dir_is_fresh(empty.to_str().unwrap()));
    std::fs::write(&lock, []).unwrap();
    std::fs::write(empty.join("network.meta"), b"mainnet").expect("marker");
    assert!(!storage_dir_is_fresh(empty.to_str().unwrap()));
}

#[test]
fn fast_sync_requires_pqc_sig_for_production_ncsp_v3() {
    assert!(super::fast_sync_requires_ncsp_pqc_sig(3, false, false));
    assert!(super::fast_sync_requires_ncsp_pqc_sig(3, true, false));
    assert!(!super::fast_sync_requires_ncsp_pqc_sig(3, false, true));
    assert!(super::fast_sync_requires_ncsp_pqc_sig(3, true, true));
    assert!(!super::fast_sync_requires_ncsp_pqc_sig(2, false, false));
    assert!(!super::fast_sync_requires_ncsp_pqc_sig(1, false, false));
}

#[test]
fn ncsp_full_bootstrap_is_blocked_when_local_chain_is_non_empty() {
    assert!(
        super::ensure_ncsp_bootstrap_allowed_for_height(
            "https://mirror.example.com/mainnet.ncsp",
            0,
            0
        )
        .is_ok()
    );
    assert!(
        super::ensure_ncsp_bootstrap_allowed_for_height(
            "https://mirror.example.com/mainnet.ncsp",
            0,
            500
        )
        .is_err()
    );
    // NGD `.acc` archives resume incrementally and remain allowed on a lagging chain.
    assert!(
        super::ensure_ncsp_bootstrap_allowed_for_height(
            "https://sync.ngd.network/mainnet/full.zip",
            0,
            500
        )
        .is_ok()
    );
    // Incremental `.ncsp` packages starting above genesis remain allowed.
    assert!(
        super::ensure_ncsp_bootstrap_allowed_for_height(
            "https://mirror.example.com/inc.ncsp",
            501,
            500
        )
        .is_ok()
    );
}

#[test]
fn fast_sync_ssrf_policy_allows_public_hosts_and_blocks_metadata() {
    let strict = neo_oracle::SsrfHostPolicy::Strict;
    for url in [
        "https://sync.ngd.network/config.json",
        "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev/config.json",
        "https://mirror.example.com/chain.ncsp",
        "http://example.com/package.zip",
    ] {
        super::validate_http_url_with_policy(url, "fast sync", strict)
            .unwrap_or_else(|err| panic!("public URL {url} should be allowed: {err}"));
    }

    for url in [
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.169.254/",
        "http://[fe80::1]/latest",
        "https://metadata.google.internal/",
        "http://127.0.0.1/package.zip",
        "http://10.0.0.5/catalog.json",
        "http://localhost/config.json",
    ] {
        let err = super::validate_http_url_with_policy(url, "fast sync", strict)
            .expect_err(&format!("strict policy must reject {url}"));
        assert!(
            err.to_string().contains("SSRF policy"),
            "unexpected error for {url}: {err}"
        );
    }

    // AllowPrivate still refuses link-local / metadata, matching Oracle HTTPS.
    let allow_private = neo_oracle::SsrfHostPolicy::AllowPrivate;
    super::validate_http_url_with_policy(
        "http://127.0.0.1:9/package.zip",
        "fast sync",
        allow_private,
    )
    .expect("loopback is permitted under AllowPrivate");
    for url in [
        "http://169.254.169.254/latest/meta-data",
        "http://[fe80::1]/",
        "https://metadata.google.internal/computeMetadata/v1/",
    ] {
        assert!(
            super::validate_http_url_with_policy(url, "fast sync", allow_private).is_err(),
            "AllowPrivate must still reject {url}"
        );
    }
}

#[test]
fn resolve_download_target_rejects_metadata_urls() {
    let metadata = FastSyncSection {
        url: Some("http://169.254.169.254/latest/meta-data".to_string()),
        ..FastSyncSection::default()
    };
    let err = resolve_download_target(&metadata, MAINNET_MAGIC)
        .expect_err("metadata package URL must fail closed");
    assert!(err.to_string().contains("SSRF policy"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_catalog_rejects_metadata_url_before_dial() {
    let err = super::fetch_catalog("http://169.254.169.254/config.json", None)
        .await
        .expect_err("metadata catalog URL must fail closed");
    assert!(err.to_string().contains("SSRF policy"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn download_package_rejects_link_local_url_before_dial() {
    let dir = TempDir::new().expect("temp dir");
    let dest = dir.path().join("package.zip");
    let err = download_package_with_options(
        "http://169.254.169.254/chain.acc.zip",
        &dest,
        None,
        DownloadOptions::from_connections(1),
        &SyncProgress::default(),
    )
    .await
    .expect_err("link-local package URL must fail closed");
    assert!(err.to_string().contains("SSRF policy"), "{err}");
    assert!(!dest.exists());
}

/// Serves a single `302 Location` response so redirect SSRF checks can run
/// against a loopback origin.
fn serve_redirect(location: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect listener");
    let port = listener.local_addr().expect("listener addr").port();
    let location = location.to_string();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}/start")
}

#[tokio::test(flavor = "multi_thread")]
async fn fast_sync_client_blocks_redirect_to_metadata() {
    let start = serve_redirect("http://169.254.169.254/latest/meta-data");
    let client = super::fast_sync_http_client_builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("ssrf-guarded client");
    let err = client
        .get(&start)
        .send()
        .await
        .expect_err("redirect to metadata must fail");
    let message = format!("{err:#}");
    assert!(
        message.contains("SSRF") || message.contains("blocked") || message.contains("redirect"),
        "unexpected redirect error: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_fast_sync_client_refuses_loopback_dial() {
    let server = TestHttpServer::serve(Arc::new(b"secret".to_vec()), 1);
    // IP literals skip the DNS resolver, so this probe uses the localhost
    // hostname. Production fetches also reject loopback IP literals in
    // `validate_http_url` before dialing.
    let localhost_url = server.url.replacen("127.0.0.1", "localhost", 1);
    let client =
        super::fast_sync_http_client_builder_with_policy(neo_oracle::SsrfHostPolicy::Strict)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("strict client");
    let err = client
        .get(&localhost_url)
        .send()
        .await
        .expect_err("strict policy must not dial loopback");
    let mut message = format!("{err:#}");
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        message.push_str(" | ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    let lower = message.to_ascii_lowercase();
    assert!(
        lower.contains("ssrf") || lower.contains("blocked") || lower.contains("dns"),
        "unexpected loopback error: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn strict_ssrf_resolver_blocks_localhost_name() {
    use reqwest::dns::Resolve;
    let resolver = neo_oracle::SsrfGuardDnsResolver::STRICT;
    let name: reqwest::dns::Name = "localhost".parse().expect("dns name");
    match resolver.resolve(name).await {
        Ok(_) => panic!("strict resolver must refuse localhost"),
        Err(err) => {
            let message = err.to_string().to_ascii_lowercase();
            assert!(
                message.contains("ssrf") || message.contains("blocked"),
                "unexpected resolver error: {err}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fast_sync_client_follows_redirect_to_allowed_loopback_in_tests() {
    let body = b"redirected-package".to_vec();
    let origin = TestHttpServer::serve(Arc::new(body.clone()), 1);
    let start = serve_redirect(&origin.url);
    let client = super::fast_sync_http_client_builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("ssrf-guarded client");
    let response = client
        .get(&start)
        .send()
        .await
        .expect("allowed redirect should succeed under test policy");
    assert!(response.status().is_success());
    assert_eq!(response.bytes().await.expect("body"), body);
}

fn direct_ncsp_source(
    version: u8,
    requests: usize,
    dir: &Path,
) -> (TestHttpServer, FastSyncSection) {
    // A digest-checked header is sufficient to exercise download and layout checks.
    let mut header = vec![0; 20];
    header[..4].copy_from_slice(b"NCSP");
    header[4] = version;
    let md5 = md5_hex(&header);
    let server = TestHttpServer::serve(Arc::new(header), requests);
    let settings = FastSyncSection {
        url: Some(format!("{}/tip.NcSp?download=1#latest", server.url)),
        md5: Some(md5),
        connections: 1,
        cache_dir: dir.to_str().unwrap().into(),
        ..Default::default()
    };
    (server, settings)
}

fn persist_first_block(system: &neo_system::NeoSystem) {
    let genesis = system.genesis_block();
    let mut block = neo_protocol::payloads::Block::new();
    block.header.set_index(1);
    block.header.set_prev_hash(genesis.hash());
    block
        .header
        .set_timestamp(genesis.header.timestamp() + 15_000);
    block
        .header
        .set_next_consensus(*genesis.header.next_consensus());
    block.rebuild_merkle_root();
    system.persist_block(block).unwrap();
    assert_eq!(system.current_block_index(), 1);
}

pub(super) use crate::sync::ncsp::mark_test_import_interrupted as mark_interrupted_ncsp;

fn record_bootstrap(system: &neo_system::NeoSystem) -> SyncProgress {
    let progress = SyncProgress::recording();
    system
        .add_service::<SyncProgress, _>(progress.clone())
        .unwrap();
    progress
}

async fn expect_bootstrap_error(
    system: &Arc<neo_system::NeoSystem>,
    settings: &FastSyncSection,
    expected: &str,
) {
    let error = super::run_fast_sync(system, settings, TESTNET_MAGIC, None, false, false)
        .await
        .unwrap_err();
    assert!(error.to_string().contains(expected), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_ncsp_rejects_downloaded_acc_before_import() {
    use neo_primitives::codec::SerializableExtensions;

    let system =
        neo_system::NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None).unwrap();
    let progress = record_bootstrap(&system);
    system.persist_genesis_if_absent().unwrap();
    let genesis = system.genesis_block().to_array().unwrap();
    let mut acc = vec![0, 0, 0, 0, 1, 0, 0, 0];
    acc.extend_from_slice(&(genesis.len() as u32).to_le_bytes());
    acc.extend_from_slice(&genesis);
    let digest = md5_hex(&acc);
    let server = TestHttpServer::serve(Arc::new(acc), 1);
    let dir = TempDir::new().unwrap();
    let settings = FastSyncSection {
        url: Some(server.url.replace("package.zip", "genesis.acc")),
        md5: Some(digest),
        connections: 1,
        cache_dir: dir.path().to_str().unwrap().into(),
        ..Default::default()
    };
    mark_interrupted_ncsp(&system);
    expect_bootstrap_error(
        &system,
        &settings,
        "cannot resume an incomplete NCSP import",
    )
    .await;
    assert_eq!(progress.snapshot().unwrap().kind, SyncKind::Acc);
    assert_eq!(server.request_count.load(Ordering::Relaxed), 1);
    assert_eq!(system.current_block_index(), 0);
    assert!(crate::sync::ncsp::has_incomplete_ncsp_import(
        &system.store()
    ));
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_ncsp_refuses_existing_chain_before_cache_or_download() {
    let system =
        neo_system::NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None).unwrap();
    let progress = record_bootstrap(&system);
    persist_first_block(&system);
    let ledger = neo_execution::LedgerContract::new();
    let tip = ledger.current_hash(&system.store_cache()).unwrap();
    let dir = TempDir::new().unwrap();
    let cache = dir.path().join("bootstrap");
    let (server, mut settings) = direct_ncsp_source(3, 1, &cache);
    expect_bootstrap_error(&system, &settings, "existing chain at height 1").await;
    assert_eq!(server.request_count.load(Ordering::Relaxed), 0);
    assert!(!cache.exists());

    // The query alone cannot identify a snapshot. Detect NCSP bytes after GET.
    settings.url = Some(format!("{}/download?name=tip.ncsp", server.url));
    expect_bootstrap_error(&system, &settings, "existing chain at height 1").await;
    assert_eq!(progress.snapshot().unwrap().kind, SyncKind::NcspV3);
    assert_eq!(server.request_count.load(Ordering::Relaxed), 1);
    assert_eq!(system.current_block_index(), 1);
    assert_eq!(ledger.current_hash(&system.store_cache()).unwrap(), tip);
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_ncsp_downloads_at_genesis_and_during_interrupted_import() {
    let system =
        neo_system::NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None).unwrap();
    system.persist_genesis_if_absent().unwrap();
    let dir = TempDir::new().unwrap();
    // An unsupported version stops both downloads before signature or anchor lookup.
    let (server, mut settings) = direct_ncsp_source(2, 2, &dir.path().join("fresh"));
    expect_bootstrap_error(&system, &settings, "unsupported NCSP version 2").await;
    assert_eq!(server.request_count.load(Ordering::Relaxed), 1);
    assert_eq!(system.current_block_index(), 0);

    persist_first_block(&system);
    mark_interrupted_ncsp(&system);
    settings.cache_dir = dir.path().join("retry").to_str().unwrap().into();
    expect_bootstrap_error(&system, &settings, "unsupported NCSP version 2").await;
    assert_eq!(server.request_count.load(Ordering::Relaxed), 2);
    assert_eq!(system.current_block_index(), 1);
    assert!(crate::sync::ncsp::has_incomplete_ncsp_import(
        &system.store()
    ));
    system.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_ncsp_checks_the_package_path_and_allows_interrupted_recovery() {
    let system =
        neo_system::NeoSystem::new(neo_protocol::ProtocolSettings::testnet(), None, None).unwrap();
    let progress = record_bootstrap(&system);
    persist_first_block(&system);
    let dir = TempDir::new().unwrap();
    let cache = dir.path().join("bootstrap");
    let (package, mut settings) = direct_ncsp_source(2, 1, &cache);
    let digest = settings.md5.take().unwrap();
    let source = settings.url.take().unwrap();
    // The later increment cannot restore an empty or interrupted store.
    // Report the selected package's end, not the highest advertised height.
    let catalog = serde_json::json!({
        "n3testnet": {
            "full": { "path": source, "md5": digest, "start": 0, "end": 2 },
            "increment": [{ "path": source, "md5": digest, "start": 2, "end": 5 }]
        }
    });
    let index = TestHttpServer::serve(Arc::new(serde_json::to_vec(&catalog).unwrap()), 2);
    settings.url = Some(format!("{}/config.json?name=tip.ncsp", index.url));

    expect_bootstrap_error(&system, &settings, "existing chain at height 1").await;
    assert_eq!(index.request_count.load(Ordering::Relaxed), 1);
    assert_eq!(package.request_count.load(Ordering::Relaxed), 0);
    assert!(!cache.exists());
    assert!(
        !progress
            .events()
            .iter()
            .any(|e| e.phase == Phase::Downloading)
    );

    mark_interrupted_ncsp(&system);
    expect_bootstrap_error(&system, &settings, "unsupported NCSP version 2").await;
    assert_eq!(index.request_count.load(Ordering::Relaxed), 2);
    assert_eq!(package.request_count.load(Ordering::Relaxed), 1);
    assert!(cache.join(format!("{digest}.ncsp")).is_file());
    let events = progress.events();
    let mut bytes = events
        .iter()
        .filter(|e| e.phase == Phase::Downloading && e.unit == Some(Unit::Bytes));
    assert_eq!(
        bytes.next().expect("download started").target_height,
        Some(2)
    );
    assert!(bytes.all(|e| e.target_height == Some(2)));
    assert!(crate::sync::ncsp::has_incomplete_ncsp_import(
        &system.store()
    ));
    system.shutdown().await.unwrap();
}
