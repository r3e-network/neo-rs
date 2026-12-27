#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
mod assets {
    use super::super::*;
    use serde_json::{Value, json};

    const TAG: &str = "v9.8.7";
    const REPO: &str = "https://github.com/r3e-network/neo-rs";
    const ARCHIVE: &[u8] = b"example release archive";

    fn hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn archive_name() -> String {
        let (target, extension, _) = host_release_target().unwrap();
        format!("neo-rs-{TAG}-{target}.{extension}")
    }

    fn metadata(sidecar: &[u8]) -> Value {
        let asset = |name: String, bytes: &[u8]| {
            json!({
                "name": name,
                "state": "uploaded",
                "size": bytes.len(),
                "digest": format!("sha256:{}", hex(bytes).to_ascii_uppercase()),
                "browser_download_url": format!("{REPO}/releases/download/{TAG}/{name}"),
            })
        };
        json!({
            "id": 42,
            "tag_name": TAG,
            "html_url": format!("{REPO}/releases/tag/{TAG}"),
            "draft": false,
            "prerelease": false,
            "assets": [
                asset(archive_name(), ARCHIVE),
                asset(format!("{}.sha256", archive_name()), sidecar),
                asset("notes.txt".into(), b"release notes"),
            ],
        })
    }

    fn official(json: Value) -> Result<(Package, Integrity)> {
        let release = serde_json::from_value(json).expect("decode release metadata");
        Package::official(&release)
    }

    #[test]
    fn official_package_matches_both_uploaded_assets_by_name() {
        let (target, extension, _) = host_release_target().unwrap();
        let asset = archive_name();
        let digest = hex(ARCHIVE);
        for line in [
            format!("{digest}  {asset}\n"),
            format!("{} *{asset}\r\n", digest.to_ascii_uppercase()),
        ] {
            let mut json = metadata(line.as_bytes());
            json["assets"].as_array_mut().unwrap().reverse();
            let (package, proof) = official(json).unwrap();
            assert_eq!(package.name, format!("neo-rs-{TAG}-{target}"));
            assert_eq!(package.extension, extension);
            assert_eq!(package.asset, asset);
            assert_eq!(
                package.url,
                format!("{REPO}/releases/download/{TAG}/{asset}")
            );
            assert_eq!(proof.archive.size, ARCHIVE.len() as u64);
            assert_eq!(proof.archive.sha256, digest);
            assert_eq!(proof.checksum.size, line.len() as u64);
            assert_eq!(proof.checksum.sha256, hex(line.as_bytes()));
            assert_eq!(
                package.checksum(line.as_bytes(), Some(&proof)).unwrap(),
                digest
            );
        }
    }

    #[test]
    fn both_assets_must_be_unique_uploaded_and_from_the_selected_release() {
        let json = metadata(b"sidecar");
        for i in [0usize, 1] {
            let mut missing = json.clone();
            missing["assets"].as_array_mut().unwrap().remove(i);
            assert!(official(missing).is_err(), "missing asset {i}");
            let mut duplicate = json.clone();
            duplicate["assets"]
                .as_array_mut()
                .unwrap()
                .push(json["assets"][i].clone());
            assert!(official(duplicate).is_err(), "duplicate asset {i}");

            let url = json["assets"][i]["browser_download_url"].as_str().unwrap();
            for (key, value) in [
                ("state", "new".into()),
                (
                    "browser_download_url",
                    url.replace("r3e-network", "another-owner"),
                ),
                ("browser_download_url", url.replace("/v9.8.7/", "/v9.8.6/")),
                ("browser_download_url", format!("{url}.other")),
            ] {
                let mut changed = json.clone();
                changed["assets"][i][key] = json!(value);
                assert!(official(changed).is_err(), "asset {i} with {key}={value}");
            }
        }
    }

    #[test]
    fn each_asset_requires_its_own_size_bound_and_api_digest() {
        let json = metadata(b"sidecar");
        for (i, max) in [(0usize, MAX_BINARY_BYTES), (1, MAX_METADATA_BYTES)] {
            for size in [0, 1, max, max + 1] {
                let mut changed = json.clone();
                changed["assets"][i]["size"] = json!(size);
                assert_eq!(
                    official(changed).is_ok(),
                    (1..=max).contains(&size),
                    "asset {i}, size {size}"
                );
            }
            for digest in [
                Value::Null,
                json!(""),
                json!(format!("sha512:{}", "a".repeat(64))),
                json!(format!("sha256:{}", "a".repeat(63))),
                json!(format!("sha256:{}", "a".repeat(65))),
                json!(format!("sha256:{}", "z".repeat(64))),
            ] {
                let mut changed = json.clone();
                changed["assets"][i]["digest"] = digest.clone();
                assert!(official(changed).is_err(), "asset {i}, digest {digest}");
            }
        }
    }

    #[test]
    fn official_checksum_requires_exact_bytes_and_archive_identity() {
        let asset = archive_name();
        let digest = hex(ARCHIVE);
        let line = format!("{digest}  {asset}\n");
        let (package, mut proof) = official(metadata(line.as_bytes())).unwrap();
        // Same fields and byte count, different sidecar bytes.
        let changed = line.replace("  ", " \t");
        assert!(package.checksum(changed.as_bytes(), Some(&proof)).is_err());
        proof.checksum.size += 1;
        assert!(package.checksum(line.as_bytes(), Some(&proof)).is_err());

        // Bind each sample to its own API digest so the content checks run.
        for invalid in [
            digest.clone(),
            format!("{digest} other.zip"),
            format!("{digest} **{asset}"),
            format!("{digest} {asset} extra"),
            format!("{digest} {asset}\n{digest} {asset}"),
            format!("{} {asset}", "0".repeat(64)),
        ] {
            let (package, proof) = official(metadata(invalid.as_bytes())).unwrap();
            assert!(
                package.checksum(invalid.as_bytes(), Some(&proof)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn manual_checksum_accepts_a_bare_digest_without_api_proof() {
        let package = Package::new("example/neo-rs", TAG).unwrap();
        let digest = hex(ARCHIVE);
        for input in [
            digest.to_ascii_uppercase(),
            format!("{digest}  {}", package.asset),
        ] {
            assert_eq!(package.checksum(input.as_bytes(), None).unwrap(), digest);
        }
        for invalid in [
            String::new(),
            " ".into(),
            "a".repeat(63),
            "a".repeat(65),
            "g".repeat(64),
        ] {
            assert!(package.checksum(invalid.as_bytes(), None).is_err());
        }
        assert!(package.checksum(&[0xff], None).is_err());
    }
}

use std::io::Write;
use zip::{ZipWriter, write::SimpleFileOptions};

const MEMBER: &str = "pkg/neo-node.exe";
const WINDOWS_MEMBER: &str = r"pkg\neo-node.exe";
const NODE: &[u8] = b"test node\0";

fn extract(members: &[(&str, Option<&[u8]>)]) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("pkg.zip");
    let dest = dir.path().join("extracted");
    let mut zip = ZipWriter::new(std::fs::File::create(&archive).unwrap());
    let options = SimpleFileOptions::default();
    zip.start_file("pkg/README.txt", options).unwrap();
    zip.write_all(b"notes").unwrap();
    for &(name, data) in members {
        if let Some(bytes) = data {
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        } else {
            zip.add_symlink(name, "README.txt", options).unwrap();
        }
    }
    zip.finish().unwrap();
    super::super::extract_binary_from_zip(&archive, "pkg", "neo-node.exe", &dest)?;
    Ok(std::fs::read(dest).unwrap())
}

#[test]
fn zip_accepts_package_member_with_either_path_separator() {
    for path in [MEMBER, WINDOWS_MEMBER] {
        assert_eq!(extract(&[(path, Some(NODE))]).unwrap(), NODE);
    }
}

#[test]
fn zip_requires_one_nonempty_regular_file_at_the_exact_package_path() {
    for path in [
        "neo-node.exe",
        "other/neo-node.exe",
        "pkg/bin/neo-node.exe",
        "Pkg/neo-node.exe",
        "pkg/Neo-Node.exe",
    ] {
        assert!(extract(&[(path, Some(NODE))]).is_err(), "{path}");
    }
    assert!(extract(&[(MEMBER, Some(b""))]).is_err());
    assert!(extract(&[(MEMBER, None)]).is_err());
    assert!(extract(&[(MEMBER, Some(NODE)), (WINDOWS_MEMBER, Some(NODE))]).is_err());
}
