#![allow(dead_code, unused_imports)]
//! Tests for the read-only state-root sweep.
//!
//! Fixtures are *test-owned* RocksDB databases created here with
//! `rocksdb::DB::open`; the production binary itself never links a writable
//! open path. Records are written with the canonical schema from
//! `neo_system::state_service::record_schema`, so a schema drift breaks these tests
//! instead of silently producing a sweep against the wrong bytes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Parser;
use neo_primitives::UInt256;
use neo_system::state_service::StateRoot;
use neo_system::state_service::record_schema;

use crate::{Args, EXIT_OK, EXIT_USAGE, EXIT_VERIFICATION_FAILED, OpenMode, run, run_cli};

fn hash_for(height: u32, salt: u8) -> UInt256 {
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&height.to_be_bytes());
    bytes[4] = salt;
    bytes[31] = 0x5a;
    UInt256::from(bytes)
}

fn write_database(dir: &Path, roots: &[(u32, UInt256)], cursor: Option<u32>) {
    use neo_storage::persistence::StoreProvider;
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider};
    use neo_storage::persistence::storage::StorageConfig;
    let provider = MdbxStoreProvider::new(MdbxConfig::from_storage_config(StorageConfig {
        path: dir.to_path_buf(),
        ..StorageConfig::default()
    }));
    let db = provider.get_store("").expect("create fixture database");
    let mut snap = db.snapshot();
    let snap_mut = std::sync::Arc::get_mut(&mut snap).expect("exclusive snapshot");
    for (height, hash) in roots {
        let root = StateRoot::new_current(*height, *hash);
        snap_mut
            .put_sync(
                record_schema::state_root_record_key(*height).to_array(),
                record_schema::encode_state_root_record(&root),
            )
            .expect("write fixture root record");
    }
    if let Some(index) = cursor {
        snap_mut
            .put_sync(
                record_schema::local_root_cursor_key().to_array(),
                record_schema::encode_cursor(index),
            )
            .expect("write fixture local cursor");
    }
    snap_mut.try_commit().expect("commit fixture database");
}

fn write_raw_value(dir: &Path, key: Vec<u8>, value: Vec<u8>) {
    use neo_storage::persistence::StoreProvider;
    use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStoreProvider};
    use neo_storage::persistence::storage::StorageConfig;
    let provider = MdbxStoreProvider::new(MdbxConfig::from_storage_config(StorageConfig {
        path: dir.to_path_buf(),
        ..StorageConfig::default()
    }));
    let db = provider.get_store("").expect("reopen fixture database");
    let mut snap = db.snapshot();
    let snap_mut = std::sync::Arc::get_mut(&mut snap).expect("exclusive snapshot");
    snap_mut.put_sync(key, value).expect("write fixture value");
    snap_mut.try_commit().expect("commit fixture value");
}

fn write_reference(path: &Path, rows: &[(u32, UInt256)]) {
    let mut text = String::new();
    for (height, hash) in rows {
        text.push_str(&format!(
            "{{\"height\": {height}, \"roothash\": \"{hash}\"}}\n"
        ));
    }
    std::fs::write(path, text).expect("write reference file");
}

fn write_reference_lines(path: &Path, lines: &[String]) {
    std::fs::write(path, lines.join("\n") + "\n").expect("write reference file");
}

fn args(db: &Path, reference: &Path, output: &Path) -> Args {
    Args {
        db: db.to_path_buf(),
        reference: reference.to_path_buf(),
        start_height: 0,
        end_height: None,
        output: output.to_path_buf(),
        mode: OpenMode::ReadOnly,
        secondary_path: None,
        stop_on_first_mismatch: true,
        progress_every: 4,
        temp_dir: None,
        keep_temp: false,
        resume: false,
    }
}

fn report(output: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(output).expect("result file exists");
    serde_json::from_str(&text).expect("result file is JSON")
}

/// The production side-car path for an output file.
fn progress_path(output: &Path) -> PathBuf {
    args(Path::new(""), Path::new(""), output).progress_path()
}

/// Every side-car record a file holds; fails on any line that is not one.
fn progress_records(path: &Path) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(path).expect("side-car exists");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("side-car line is one record"))
        .collect()
}

/// Data files of a database directory with their exact bytes.
///
/// `LOG*` is skipped: it is RocksDB's own text status log, which a read-only
/// open may append a status line to. Every data-bearing byte — SST, MANIFEST,
/// WAL (`*.log`), `CURRENT`, `IDENTITY`, `OPTIONS-*` — must match exactly.
fn data_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).expect("read database directory") {
        let path = entry.expect("directory entry").path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with("LOG") {
            continue;
        }
        files.insert(name, std::fs::read(&path).expect("read database file"));
    }
    files
}

fn sequence_number(dir: &Path) -> u64 {
    std::fs::metadata(dir.join("mdbx.dat")).map_or(0, |m| m.len())
}

fn fixture() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("state-root-sweep-")
        .tempdir()
        .expect("temporary directory")
}

fn seeds(from: u32, to: u32, salt: u8) -> Vec<(u32, UInt256)> {
    (from..=to).map(|h| (h, hash_for(h, salt))).collect()
}

/// One side-car record exactly as `ProgressLog` writes it, with no anomalies.
fn progress_line(
    db: &Path,
    reference: &Path,
    start_height: u32,
    height: u32,
    compared: u64,
    matches: u64,
) -> String {
    let db = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
    let reference = crate::provenance(reference).expect("reference provenance");
    serde_json::json!({
        "tool": crate::TOOL,
        "db": db.display().to_string(),
        "reference": reference,
        "start_height": start_height,
        "height": height,
        "compared": compared,
        "matches": matches,
        "mismatches": 0,
        "missing_local": 0,
        "missing_reference": 0,
        "decode_errors": 0,
    })
    .to_string()
}

#[path = "tests/part_1.rs"]
mod part_1;
#[path = "tests/part_2.rs"]
mod part_2;
