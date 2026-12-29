//! Use tiny manifest fixtures. Never open or restore a real chain database.
use super::*;
use neo_keystore::signing::{DoubleSignGuard, DurableSigningStore, WatermarkSlot};
use tempfile::TempDir;

const WATERMARK: &str = "consensus-watermark-00000007.jsonl";

struct Fixture {
    _root: TempDir,
    backup: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("snapshot");
        let target = root.path().join("restore");
        let mut manifest = String::from("format=neo-rs-backup/1\nstores=primary,extra\n");
        for name in ["primary", "extra"] {
            let store = backup.join(name);
            fs::create_dir_all(&store).unwrap();
            let data = store.join("mdbx.dat");
            fs::write(&data, b"snapshot").unwrap();
            let digest = sha256_file_hex(&data).unwrap();
            manifest.push_str(&format!(
                "store.{name}=unused\nsha256.{name}/mdbx.dat={digest}\n"
            ));
            fs::create_dir_all(target.join(name)).unwrap();
            fs::write(target.join(name).join("mdbx.dat"), b"current").unwrap();
        }
        fs::write(backup.join(BACKUP_MANIFEST), manifest).unwrap();
        Self {
            _root: root,
            backup,
            target,
        }
    }

    fn record_checksum(&self, rel: &str) {
        let digest = sha256_file_hex(&self.backup.join(rel)).unwrap();
        let manifest_path = self.backup.join(BACKUP_MANIFEST);
        let mut manifest = fs::read_to_string(&manifest_path).unwrap();
        manifest.push_str(&format!("sha256.{rel}={digest}\n"));
        fs::write(manifest_path, manifest).unwrap();
    }

    fn record_store_files(&self, store: &str) {
        let manifest_path = self.backup.join(BACKUP_MANIFEST);
        let mut manifest = fs::read_to_string(&manifest_path).unwrap();
        for entry in fs::read_dir(self.backup.join(store)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = format!("sha256.{store}/{name}");
            if !manifest.contains(&format!("{key}=")) {
                let digest = sha256_file_hex(&entry.path()).unwrap();
                manifest.push_str(&format!("{key}={digest}\n"));
            }
        }
        fs::write(manifest_path, manifest).unwrap();
    }

    fn assert_refused_before_first_move(&self) {
        for dry_run in [true, false] {
            let err = restore_backup(&self.backup, Some(&self.target), dry_run).unwrap_err();
            assert!(err.contains("signing"), "{err}");
            for name in ["primary", "extra"] {
                assert_eq!(
                    fs::read(self.target.join(name).join("mdbx.dat")).unwrap(),
                    b"current"
                );
            }
            assert_eq!(fs::read_dir(&self.target).unwrap().count(), 2);
        }
    }
}

#[test]
fn ambiguous_store_lists_are_rejected_before_restore() {
    let f = Fixture::new();
    let path = f.backup.join(BACKUP_MANIFEST);
    let original = fs::read_to_string(&path).unwrap();
    for replacement in [
        "stores=primary,extra,",
        "stores=primary,extra,primary",
        "stores=primary\nstores=primary,extra",
        "stores=primary,extra\nstore.primary=other",
    ] {
        fs::write(&path, original.replace("stores=primary,extra", replacement)).unwrap();
        assert!(verify_backup(&f.backup).is_err(), "{replacement}");
        for dry_run in [true, false] {
            assert!(restore_backup(&f.backup, Some(&f.target), dry_run).is_err());
        }
        assert_eq!(
            fs::read(f.target.join("primary/mdbx.dat")).unwrap(),
            b"current"
        );
        assert_eq!(fs::read_dir(&f.target).unwrap().count(), 2);
    }
    fs::write(&path, original.trim_end().replace('\n', "\r\n")).unwrap();
    assert_eq!(verify_backup(&f.backup).unwrap(), 2);
}

#[test]
fn restore_requires_the_database_and_checksum_of_each_listed_store() {
    for (data, checksum) in [(false, false), (false, true), (true, false)] {
        let f = Fixture::new();
        let file = f.backup.join(BACKUP_MANIFEST);
        let mut text = fs::read_to_string(&file).unwrap();
        text.push_str("primary_store=primary\n");
        if !data {
            fs::remove_file(f.backup.join("extra/mdbx.dat")).unwrap();
        }
        if !checksum {
            text = text
                .lines()
                .filter(|s| !s.starts_with("sha256.extra/"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        fs::write(file, text).unwrap();
        let err = verify_backup(&f.backup).unwrap_err();
        assert!(err.contains("extra") && err.contains("mdbx.dat"), "{err}");
        for dry_run in [true, false] {
            assert!(restore_backup(&f.backup, Some(&f.target), dry_run).is_err());
            assert_eq!(fs::read_dir(&f.target).unwrap().count(), 2);
            for store in ["primary", "extra"] {
                assert_eq!(
                    fs::read(f.target.join(store).join("mdbx.dat")).unwrap(),
                    b"current"
                );
            }
        }
    }
}

#[test]
fn restore_refuses_active_watermark_then_preserves_it_after_stop() {
    let f = Fixture::new();
    let path = f.target.join("extra").join(WATERMARK);
    let guard = DoubleSignGuard::open(&path).unwrap();
    let slot = WatermarkSlot::consensus(7, 42, 1, "commit");
    guard.check_and_record(slot.clone(), [1; 32]).unwrap();
    f.assert_refused_before_first_move();
    drop(guard);
    restore_backup(&f.backup, Some(&f.target), true).unwrap();
    restore_backup(&f.backup, Some(&f.target), false).unwrap();
    assert!(path.with_added_extension("lease").is_file());
    let restored = DoubleSignGuard::open(&path).unwrap();
    assert_eq!(restored.highest_consensus_height(7), Some(42));
    assert!(restored.check_and_record(slot, [2; 32]).is_err());
    drop(restored);
    fs::remove_file(&path).unwrap();
    assert!(DoubleSignGuard::open(&path).is_err());
}

#[test]
fn restore_refuses_missing_leased_watermark_and_nonportable_signing_state() {
    let f = Fixture::new();
    let path = f.target.join("extra").join(WATERMARK);
    drop(DoubleSignGuard::open(&path).unwrap());
    fs::remove_file(&path).unwrap();
    f.assert_refused_before_first_move();
    assert!(!path.exists());
    let f = Fixture::new();
    let state = f.target.join("extra").join("custom dir").join("votes.log");
    drop(DurableSigningStore::open(&state).unwrap());
    f.assert_refused_before_first_move();
    for name in [
        "custom.ndjson.watermark.jsonl",
        "double-sign-watermark.jsonl",
        WATERMARK,
    ] {
        let f = Fixture::new();
        let nested = f.target.join("extra").join("keepers");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join(name), b"legacy").unwrap();
        f.assert_refused_before_first_move();
    }
}

#[test]
fn restore_never_imports_a_signer_lease_from_a_snapshot() {
    let f = Fixture::new();
    let path = f.backup.join("extra").join(WATERMARK);
    drop(DoubleSignGuard::open(&path).unwrap());
    f.record_store_files("extra");
    f.assert_refused_before_first_move();
}

#[test]
fn restore_accepts_legacy_root_watermarks_and_unrelated_runtime_markers() {
    let f = Fixture::new();
    let destination = f.target.join("extra");
    let path = destination.join(WATERMARK);
    fs::write(&path, b"old\nnew\n").unwrap();
    fs::write(destination.join("RUNNING.lock"), b"diagnostic").unwrap();
    fs::write(f.backup.join("extra").join(WATERMARK), b"old\n").unwrap();
    f.record_checksum(&format!("extra/{WATERMARK}"));
    restore_backup(&f.backup, Some(&f.target), true).unwrap();
    assert!(!path.with_added_extension("lease").exists());
    restore_backup(&f.backup, Some(&f.target), false).unwrap();
    assert!(!path.with_added_extension("lease").exists());
    assert_eq!(fs::read(path).unwrap(), b"old\nnew\n");
}

#[test]
fn second_store_failure_restores_the_first_with_or_without_a_previous_store() {
    for original in [false, true] {
        let f = Fixture::new();
        let first = f.target.join("primary");
        if !original {
            fs::rename(&first, f._root.path().join("unused")).unwrap();
        }
        // Fail while merging the final store, after its copy was staged.
        let last = f.target.join("extra");
        fs::write(last.join(WATERMARK), [0xff]).unwrap();
        let err = restore_backup(&f.backup, Some(&f.target), false).unwrap_err();
        assert!(err.contains("watermark"), "{err}");
        assert_eq!(first.exists(), original);
        if original {
            assert_eq!(fs::read(first.join("mdbx.dat")).unwrap(), b"current");
        }
        assert_eq!(fs::read(last.join("mdbx.dat")).unwrap(), b"current");
        assert_eq!(
            fs::read_dir(&f.target).unwrap().count(),
            usize::from(original) + 1
        );
    }
}

#[test]
fn overlapping_store_destinations_are_refused_before_staging() {
    for second in ["primary", "primary/nested"] {
        let f = Fixture::new();
        let path = f.backup.join(BACKUP_MANIFEST);
        let content = fs::read_to_string(&path)
            .unwrap()
            .replace(
                "store.primary=unused",
                &format!("store.primary={}", f.target.join("primary").display()),
            )
            .replace(
                "store.extra=unused",
                &format!("store.extra={}", f.target.join(second).display()),
            );
        fs::write(path, content).unwrap();
        for dry_run in [true, false] {
            let err = restore_backup(&f.backup, None, dry_run).unwrap_err();
            assert!(err.contains("overlap"), "{err}");
        }
        assert_eq!(fs::read_dir(&f.target).unwrap().count(), 2);
    }
}

#[test]
fn restore_preserves_default_consensus_store_in_either_manifest_order() {
    for order in ["primary,extra", "extra,primary"] {
        let f = Fixture::new();
        let path = f.backup.join(BACKUP_MANIFEST);
        let primary = f.target.join("primary");
        let recovery = primary.join("ConsensusState");
        let original = fs::read_to_string(&path)
            .unwrap()
            .replace(
                "stores=primary,extra",
                &format!("stores={order}\nprimary_store=primary"),
            )
            .replace(
                "store.primary=unused",
                &format!("store.primary={}", primary.display()),
            )
            .replace(
                "store.extra=unused",
                &format!("store.extra={}", recovery.display()),
            );
        fs::write(&path, original).unwrap();
        fs::write(f.backup.join("extra").join("recovery.sidecar"), b"recovery").unwrap();
        f.record_checksum("extra/recovery.sidecar");
        fs::create_dir(&recovery).unwrap();
        fs::write(recovery.join("mdbx.dat"), b"old dbft").unwrap();
        let split = f._root.path().join("independent");
        restore_backup(&f.backup, Some(&split), false).unwrap();
        assert!(!split.join("primary/ConsensusState").exists());
        assert!(split.join("extra/recovery.sidecar").is_file());
        restore_backup(&f.backup, None, true).unwrap();
        assert_eq!(fs::read(recovery.join("mdbx.dat")).unwrap(), b"old dbft");
        restore_backup(&f.backup, None, false).unwrap();
        assert_eq!(fs::read(primary.join("mdbx.dat")).unwrap(), b"snapshot");
        assert_eq!(fs::read(recovery.join("mdbx.dat")).unwrap(), b"snapshot");
        assert_eq!(
            fs::read(recovery.join("recovery.sidecar")).unwrap(),
            b"recovery"
        );
        // One saved directory must contain both original stores.
        let saved = fs::read_dir(&f.target)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("primary.pre-restore-")
            })
            .unwrap()
            .path();
        assert_eq!(
            fs::read(saved.join("ConsensusState/mdbx.dat")).unwrap(),
            b"old dbft"
        );
        fs::create_dir(f.backup.join("primary/ConsensusState")).unwrap();
        assert!(
            restore_backup(&f.backup, None, true)
                .unwrap_err()
                .contains("ConsensusState")
        );
    }
}

mod nested_plugins {
    use super::*;

    const MAGIC: u32 = 0x4e45_4f50;

    // Backup labels can be aliases. Only the original paths identify the slots.
    fn stores(magic: u32) -> [(&'static str, String); 5] {
        [
            ("data", String::new()),
            ("dbft", "ConsensusState".into()),
            (
                "logs",
                format!("Plugins/ApplicationLogs/ApplicationLogs_{magic:08X}"),
            ),
            (
                "tokens",
                format!("Plugins/TokensTracker/TokensBalanceData_{magic:08X}"),
            ),
            (
                "reads",
                format!("Plugins/StateReads/StateReads_{magic:08X}"),
            ),
        ]
    }

    fn fixture(magic: u32, reverse: bool) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("snapshot");
        let target = root.path().join("restore");
        let mut entries = stores(magic);
        if reverse {
            entries.reverse();
        }
        let names = entries.each_ref().map(|(name, _)| *name).join(",");
        let mut manifest = format!(
            "format=neo-rs-backup/1\nnetwork_magic={magic}\nprimary_store=data\nstores={names}\n"
        );
        for (name, slot) in entries {
            let dest = target.join("data").join(slot);
            fs::create_dir_all(&dest).unwrap();
            fs::write(dest.join("mdbx.dat"), format!("old {name}")).unwrap();
            let copy = backup.join(name);
            fs::create_dir_all(&copy).unwrap();
            let file = copy.join("mdbx.dat");
            fs::write(&file, format!("new {name}")).unwrap();
            let digest = sha256_file_hex(&file).unwrap();
            manifest.push_str(&format!(
                "store.{name}={}\nsha256.{name}/mdbx.dat={digest}\n",
                dest.display()
            ));
        }
        fs::write(backup.join(BACKUP_MANIFEST), manifest).unwrap();
        Fixture {
            _root: root,
            backup,
            target,
        }
    }

    fn check_tree(data: &Path, magic: u32, version: &str) {
        for (name, slot) in stores(magic) {
            assert_eq!(
                fs::read_to_string(data.join(slot).join("mdbx.dat")).unwrap(),
                format!("{version} {name}")
            );
        }
    }

    fn check_original(f: &Fixture) {
        check_tree(&f.target.join("data"), MAGIC, "old");
        assert_eq!(fs::read_dir(&f.target).unwrap().count(), 1);
    }

    fn refused(f: &Fixture) {
        for dry_run in [true, false] {
            restore_backup(&f.backup, None, dry_run).unwrap_err();
            check_original(f);
        }
    }

    #[test]
    fn restore_in_place_or_split_in_either_order() {
        for (magic, reverse) in [(MAGIC, false), (MAGIC, true), (0, false), (u32::MAX, true)] {
            let f = fixture(magic, reverse);
            let split = f._root.path().join("split");
            restore_backup(&f.backup, Some(&split), false).unwrap();
            assert!(!split.join("data/Plugins").exists());
            assert!(!split.join("data/ConsensusState").exists());
            for (name, _) in stores(magic) {
                assert_eq!(
                    fs::read_to_string(split.join(name).join("mdbx.dat")).unwrap(),
                    format!("new {name}")
                );
            }
            restore_backup(&f.backup, None, true).unwrap();
            check_tree(&f.target.join("data"), magic, "old");
            restore_backup(&f.backup, None, false).unwrap();
            check_tree(&f.target.join("data"), magic, "new");
            let saved = fs::read_dir(&f.target)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("data.pre-restore-")
                })
                .unwrap();
            check_tree(&saved, magic, "old");
            assert_eq!(fs::read_dir(&f.target).unwrap().count(), 2);
        }
    }

    #[test]
    fn wrong_magic_and_ambiguous_targets_do_not_publish() {
        let f = fixture(MAGIC, true);
        let path = f.backup.join(BACKUP_MANIFEST);
        let original = fs::read_to_string(&path).unwrap();
        let network = format!("network_magic={MAGIC}\n");
        for replacement in [
            String::new(),
            format!("network_magic={}\n", MAGIC + 1),
            format!("network_magic=0{MAGIC}\n"),
            format!("network_magic=+{MAGIC}\n"),
            "network_magic=4294967296\n".to_owned(),
        ] {
            fs::write(&path, original.replace(&network, &replacement)).unwrap();
            refused(&f);
        }
        fs::write(&path, original.replace("primary_store=data\n", "")).unwrap();
        refused(&f);

        // Two labels cannot own one slot, and a plugin path is not a wildcard.
        let logs = format!("Plugins/ApplicationLogs/ApplicationLogs_{MAGIC:08X}");
        let primary = f.target.join("data");
        let dbft = format!("store.dbft={}", primary.join("ConsensusState").display());
        for slot in [
            logs.clone(),
            format!("{logs}/nested"),
            "Plugins/ApplicationLogs".into(),
        ] {
            let dest = primary.join(slot);
            let text = original.replace(&dbft, &format!("store.dbft={}", dest.display()));
            assert_ne!(text, original);
            fs::write(&path, text).unwrap();
            refused(&f);
        }
    }

    #[test]
    fn occupied_or_signing_slots_do_not_publish() {
        let f = fixture(MAGIC, false);
        let slot = format!("Plugins/ApplicationLogs/ApplicationLogs_{MAGIC:08X}");
        let occupied = f.backup.join("data").join(&slot);
        fs::create_dir_all(&occupied).unwrap();
        fs::write(occupied.join("keep"), b"original").unwrap();
        refused(&f);
        assert_eq!(fs::read(occupied.join("keep")).unwrap(), b"original");

        for ancestor in ["Plugins", "Plugins/ApplicationLogs"] {
            let f = fixture(MAGIC, true);
            let file = f.backup.join("data").join(ancestor);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, b"keep").unwrap();
            refused(&f);
            assert_eq!(fs::read(&file).unwrap(), b"keep");
        }

        for local in [false, true] {
            let f = fixture(MAGIC, false);
            let dir = if local {
                f.target.join("data").join(&slot)
            } else {
                f.backup.join("logs")
            };
            let path = dir.join(WATERMARK);
            fs::write(&path, b"signing state").unwrap();
            refused(&f);
            assert_eq!(fs::read(path).unwrap(), b"signing state");
        }
    }

    #[test]
    fn failed_merge_keeps_the_whole_original_tree() {
        let f = fixture(MAGIC, true);
        let journal = f.target.join("data").join(WATERMARK);
        fs::write(&journal, [0xff]).unwrap();
        let err = restore_backup(&f.backup, None, false).unwrap_err();
        assert!(err.contains("watermark"), "{err}");
        check_original(&f);
        assert_eq!(fs::read(journal).unwrap(), [0xff]);
    }
}

#[cfg(unix)]
#[test]
fn restore_rejects_aliases_under_a_snapshot_and_missing_files_before_moving() {
    let f = Fixture::new();
    let alias = f._root.path().join("alias");
    std::os::unix::fs::symlink(&f.backup, &alias).unwrap();
    assert!(
        restore_backup(&f.backup, Some(&alias.join("future")), true)
            .unwrap_err()
            .contains("overlap")
    );
    assert!(!f.backup.join("future").exists());
    let copy = f.backup.join("extra/mdbx.dat");
    let elsewhere = f._root.path().join("original");
    fs::rename(&copy, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &copy).unwrap();
    for dry_run in [true, false] {
        assert!(restore_backup(&f.backup, Some(&f.target), dry_run).is_err());
        assert_eq!(
            fs::read(f.target.join("primary/mdbx.dat")).unwrap(),
            b"current"
        );
    }
}

#[test]
fn restore_keeps_original_store_if_local_watermark_cannot_be_merged() {
    let f = Fixture::new();
    let dest = f.target.join("primary");
    let path = dest.join(WATERMARK);
    drop(DoubleSignGuard::open(&path).unwrap());
    fs::write(&path, [0xff]).unwrap();
    let error = restore_backup(&f.backup, Some(&f.target), false).unwrap_err();
    assert!(error.contains("watermark"), "{error}");
    assert_eq!(fs::read(dest.join("mdbx.dat")).unwrap(), b"current");
    assert_eq!(fs::read(&path).unwrap(), [0xff]);
    assert!(path.with_added_extension("lease").is_file());
    assert_eq!(fs::read_dir(&f.target).unwrap().count(), 2);
}

#[test]
fn resolve_following_symlinks_accepts_symlinked_storage_and_detects_overlap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real_data = dir.path().join("real_data");
    fs::create_dir(&real_data).unwrap();
    let link_data = dir.path().join("link_data");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_data, &link_data).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&real_data, &link_data).is_err() {
        return;
    }

    let resolved_link = resolve_following_symlinks(&link_data).unwrap();
    let resolved_real = resolve_following_symlinks(&real_data).unwrap();
    assert_eq!(resolved_link, resolved_real);
    let inside = resolve_following_symlinks(&link_data.join("nested_backup")).unwrap();
    assert!(restore::overlaps(&inside, &resolved_link));
    let outside = resolve_following_symlinks(&dir.path().join("safe_backup")).unwrap();
    assert!(!restore::overlaps(&outside, &resolved_link));
}
