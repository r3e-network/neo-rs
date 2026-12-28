"""Exercise online backup polling and offline restore planning with local fixtures."""

from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


BASH = shutil.which("bash")
LINUX_FLOCK = sys.platform.startswith("linux") and shutil.which("flock")
SCRIPT = Path(__file__).resolve().parents[1] / "restore-backup.sh"
WATERMARK = "consensus-watermark-00000007.jsonl"
LEASE = b"neo-rs journal lease v1\n"


@unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
class OnlineBackupTests(unittest.TestCase):
    def poll(self, *states):
        # The node's Unix timestamp identifies a job, independently of the
        # client's local elapsed time. No real console, token or sleep is used.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            job = {"target": "/snapshots/example", "started_at_unix": 1750000000}
            replies = [{"ok": True, **job}, *({**job, **state} for state in states)]
            for index, body in enumerate(replies):
                (root / str(index)).write_text(json.dumps(body), encoding="utf8")
            (root / "poll").write_text("0\n")
            curl = root / "curl"
            curl.write_text(f"#!{BASH}\n" + r'''
set -eu
read -r header
[[ "$header" == "Authorization: Bearer test" ]]
index=$(<poll)
if ((index == 0)); then
    [[ ${!#} == */api/backup/start ]]
else
    [[ ${!#} == */api/backup ]]
fi
[[ -e "$index" ]]
printf '%s\n200' "$(<"$index")"
echo "$((index+1))" >poll
''')
            curl.chmod(0o700)
            pause = root / "sleep"
            pause.write_text('#!/bin/sh\ntest "$1" = 1\n')
            pause.chmod(0o700)
            result = subprocess.run(
                [BASH, SCRIPT.with_name("backup-rocksdb.sh"), "--target", "copy", "--poll", "1"],
                cwd=root, text=True, capture_output=True, timeout=10,
                env={"PATH": tmp, "NEO_ADMIN_TOKEN": "test"},
            )
            self.assertEqual(int((root / "poll").read_text()), len(replies), result.stderr)
            return result

    def test_immediate_and_delayed_completion(self):
        done = {"state": "done", "stores": ["live"], "block_height_at_start": 3,
                "block_height_at_end": 5}
        for count in (0, 2):
            with self.subTest(polls=count):
                result = self.poll(*([{"state": "running"}] * count), done)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.count("copying for "), count)
                self.assertNotIn("copying for -", result.stdout)
                self.assertIn("backup complete:", result.stdout)
                self.assertIn("height 3 when the copy started, 5 when it ended", result.stdout)

    def test_running_copy_must_finish_as_the_same_job(self):
        for final, reason in (
            ({"state": "done", "started_at_unix": 1750000001}, "no longer identifies"),
            ({"state": "done", "target": "/snapshots/other"}, "no longer identifies"),
            ({"state": "failed", "error": "copy interrupted"}, "copy interrupted"),
        ):
            with self.subTest(final=final):
                result = self.poll({"state": "running"}, final)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stderr)
                self.assertNotIn("backup complete:", result.stdout)


@unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
class RestoreBackupTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        # Never inspect a real node, service or mount.
        for tool in ("awk", "basename", "cmp", "cp", "date", "dirname", "find", "flock",
                     "mkdir", "mktemp", "mv", "rm", "rmdir", "stat", "sha256sum", "shasum"):
            exe = shutil.which(tool)
            if exe:
                (self.bin / tool).symlink_to(exe)
        self.backup = self.root / "snapshot"
        self.target = self.root / "original data"
        manifest = ["format=neo-rs-backup/1", "stores=primary,extra"]
        for name in ("primary", "extra"):
            source = self.backup / name
            target = self.target / name
            source.mkdir(parents=True)
            target.mkdir(parents=True)
            (source / "mdbx.dat").write_bytes(b"snapshot")
            (target / "mdbx.dat").write_bytes(b"current")
            manifest += [f"store.{name}={target}", f"sha256.{name}/mdbx.dat={sha256(b'snapshot').hexdigest()}"]
        (self.backup / "BACKUP_MANIFEST").write_text("\n".join(manifest) + "\n")
        self.wm = self.target / "extra" / WATERMARK
        self.lease = self.wm.with_suffix(".jsonl.lease")

    def run_restore(self, *args):
        return subprocess.run(
            [BASH, SCRIPT, self.backup, "--yes", *args], cwd=self.root, text=True,
            env={"PATH": str(self.bin), "HOME": str(self.root)}, capture_output=True,
            timeout=10,
        )

    def intercept(self, tool, script):
        exe = self.bin / tool
        exe.rename(exe.with_suffix(".real"))
        exe.write_text(f'#!/bin/sh\n{script}\nexec {tool}.real "$@"\n')
        exe.chmod(0o700)

    def restore(self, *args, refused=False):
        result = self.run_restore(*args)
        if refused:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("signing", result.stderr)
            self.assertEqual(sorted(p.name for p in self.target.iterdir()), ["extra", "primary"])
            for name in ("primary", "extra"):
                self.assertEqual((self.target / name / "mdbx.dat").read_bytes(), b"current")
        else:
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_legacy_watermark_and_normal_runtime_marker_allow_restore(self):
        (self.target / "primary" / "RUNNING.lock").write_bytes(b"diagnostic")
        self.wm.write_bytes(b"older\nnewer\n")
        (self.backup / "extra" / WATERMARK).write_bytes(b"older\n")
        self.restore("--dry-run")
        self.assertFalse(self.lease.exists())
        self.restore()
        self.assertFalse(self.lease.exists())
        self.assertEqual(self.wm.read_bytes(), b"older\nnewer\n")

    def test_protects_arbitrary_signer_names_before_touching_first_store(self):
        nested = self.target / "extra" / "local state"
        nested.mkdir()
        for name in ("votes.log.watermark.jsonl", "double-sign-watermark.jsonl",
                     "custom-state.lease", WATERMARK):
            with self.subTest(name=name):
                path = nested / name
                path.write_bytes(LEASE if name.endswith(".lease") else b"legacy")
                self.restore("--dry-run", refused=True)
                self.restore(refused=True)
                self.assertTrue(path.is_file())
                path.unlink()
        # The old stores can still be left intact by restoring elsewhere.
        (nested / "local.watermark.jsonl").write_bytes(b"old")
        other = self.root / "other"
        self.restore("--to", other)
        self.assertEqual((other / "extra" / "mdbx.dat").read_bytes(), b"snapshot")

    def test_missing_watermark_bad_marker_and_copied_lease_refused(self):
        self.lease.write_bytes(LEASE)
        self.restore(refused=True)
        self.assertFalse(self.wm.exists())
        self.wm.write_bytes(b"original\n")
        for bad in (b"", b"other contents\n", LEASE + b"suffix"):
            self.lease.write_bytes(bad)
            self.restore(refused=True)
            self.assertEqual(self.lease.read_bytes(), bad)
        self.lease.unlink()
        (self.backup / "extra" / self.lease.name).write_bytes(LEASE)
        self.restore(refused=True)

    def check_stage_failure(self, tool):
        current = self.target / "primary"
        (current / WATERMARK).write_bytes(b"latest\n")
        (self.backup / "primary" / WATERMARK).write_bytes(b"old\n")
        self.intercept(tool, 'case "$1" in -a|*seen*) exit 3 ;; esac')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to" if tool == "cp" else "cannot merge", result.stderr)
        self.assertEqual((current / "mdbx.dat").read_bytes(), b"current")
        self.assertEqual((current / WATERMARK).read_bytes(), b"latest\n")
        self.assertFalse(list(self.target.glob(".neo-restore-*")))

    def test_refuses_snapshot_links_before_copying(self):
        for source in (self.backup / "primary" / "history.alias", self.backup / "extra" / "link.dat"):
            with self.subTest(name=source.name):
                source.symlink_to(self.backup / "primary" / "mdbx.dat")
                result = self.run_restore("--dry-run")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("backup file type", result.stderr)
                self.assert_original_stores()
                source.unlink()

    def test_every_database_requires_a_digest_and_a_verifier(self):
        manifest = self.backup / "BACKUP_MANIFEST"
        complete = manifest.read_text()
        missing = [l for l in complete.splitlines() if not l.startswith("sha256.extra/")]
        manifest.write_text("\n".join(missing) + "\n")
        result = self.run_restore("--dry-run")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum", result.stderr)
        manifest.write_text(complete)
        for name in ["sha256sum", "shasum"]:
            (self.bin / name).unlink(missing_ok=True)
        result = self.run_restore("--dry-run")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256", result.stderr)
        self.assert_original_stores()

    def check_invalid_manifest(self, text, reason):
        (self.backup / "BACKUP_MANIFEST").write_text(text)
        for args in (("--dry-run",), ()):
            with self.subTest(args=args), tempfile.TemporaryDirectory(dir=self.root) as tmp:
                destination = Path(tmp) / "restore"
                result = self.run_restore("--to", destination, *args)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(reason, result.stderr)
                self.assertFalse(destination.exists())
                self.assert_original_stores()

    def test_rejects_empty_store_entries_and_repeated_names(self):
        text = (self.backup / "BACKUP_MANIFEST").read_text()
        for stores in ("primary,extra,", ",primary,extra", "primary,,extra"):
            with self.subTest(stores=stores):
                self.check_invalid_manifest(text.replace("primary,extra", stores), "store")
        self.check_invalid_manifest(text.replace("primary,extra", "primary,extra,primary"), "duplicate store")

    def test_rejects_ambiguous_manifest_keys_before_planning(self):
        text = (self.backup / "BACKUP_MANIFEST").read_text()
        for line in ("stores=primary", "store.extra=other", "format=neo-rs-backup/1",
                     f"sha256.extra/mdbx.dat={sha256(b'snapshot').hexdigest()}"):
            with self.subTest(line=line):
                self.check_invalid_manifest(text + line, "duplicate")
        for line in ("=missing key", "missing delimiter"):
            with self.subTest(line=line):
                self.check_invalid_manifest(text + line, "manifest")

    def test_requires_every_listed_database_and_its_own_checksum(self):
        text = (self.backup / "BACKUP_MANIFEST").read_text()
        missing = "\n".join(line for line in text.splitlines() if not line.startswith("sha256.extra/"))
        self.check_invalid_manifest(missing, "checksum")
        (self.backup / "extra" / "mdbx.dat").unlink()
        self.check_invalid_manifest(text, "missing mdbx.dat")
        self.check_invalid_manifest(missing, "missing mdbx.dat")

    def test_literal_store_names_and_source_paths_survive_restore_and_relocation(self):
        names = ("Ledger One", "App\tLogs", "Ledger*", " Ledger[1]? ")
        lines = [" # comment", "", "format=neo-rs-backup/1", "stores=" + ",".join(names)]
        original = self.root / "source=old,chain"
        for name in names:
            store = self.backup / name
            store.mkdir()
            data = name.encode()
            (store / "mdbx.dat").write_bytes(data)
            lines.extend((f"store.{name}={original / name}",
                          f"sha256.{name}/mdbx.dat={sha256(data).hexdigest().upper()}"))
        (self.backup / "BACKUP_MANIFEST").write_bytes("\r\n".join(lines).encode())
        relocated = self.root / "copy,version=2"
        for dest, args in ((relocated, ("--to", relocated)), (original, ())):
            self.restore(*args, "--dry-run")
            self.assertFalse(dest.exists())
            self.restore(*args)
            for name in names:
                self.assertEqual((dest / name / "mdbx.dat").read_bytes(), name.encode())
            self.assert_original_stores()

    def test_copy_failure_keeps_current_watermark_in_place(self):
        self.check_stage_failure("cp")

    def test_merge_failure_keeps_current_watermark_in_place(self):
        self.check_stage_failure("awk")

    def assert_original_stores(self):
        for name in ("primary", "extra"):
            self.assertEqual((self.target / name / "mdbx.dat").read_bytes(), b"current")
        self.assertFalse(list(self.target.glob("*.pre-restore-*")))
        self.assertFalse(list(self.target.glob(".neo-restore-*")))

    def add_recovery(self, child_first=False, primary=True):
        manifest = self.backup / "BACKUP_MANIFEST"
        text = manifest.read_text()
        stores = "recovery,primary,extra" if child_first else "primary,recovery,extra"
        text = text.replace("stores=primary,extra", f"stores={stores}")
        if primary:
            text += "primary_store=primary\n"
        child = self.target / "primary" / "ConsensusState"
        child.mkdir()
        (child / "mdbx.dat").write_bytes(b"current recovery")
        source = self.backup / "recovery"
        source.mkdir()
        (source / "mdbx.dat").write_bytes(b"saved recovery")
        text += f"store.recovery={child}\n"
        text += f"sha256.recovery/mdbx.dat={sha256(b'saved recovery').hexdigest()}\n"
        manifest.write_text(text)
        return child

    def check_recovery(self, child_first):
        child = self.add_recovery(child_first)
        self.restore("--dry-run")
        self.assert_original_stores()
        self.restore()
        self.assertEqual((child / "mdbx.dat").read_bytes(), b"saved recovery")
        original = next(self.target.glob("primary.pre-restore-*"))
        self.assertEqual((original / child.name / "mdbx.dat").read_bytes(), b"current recovery")
        self.assertFalse(list(self.target.glob(".neo-restore-*")))

    def test_default_recovery_store_is_published_with_primary(self):
        self.check_recovery(False)

    def test_recovery_listed_before_primary_is_published_with_it(self):
        self.check_recovery(True)

    def test_later_failure_rolls_back_primary_and_recovery_together(self):
        child = self.add_recovery(True)
        self.intercept("mv", 'case "$1:$2" in */store:*/extra) exit 3 ;; esac')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to publish", result.stderr)
        self.assert_original_stores()
        self.assertEqual((child / "mdbx.dat").read_bytes(), b"current recovery")

    def test_nested_recovery_requires_named_primary_and_original_paths(self):
        child = self.add_recovery(primary=False)
        self.assertNotEqual(self.run_restore("--dry-run").returncode, 0)
        with (self.backup / "BACKUP_MANIFEST").open("a") as manifest:
            manifest.write("primary_store=primary\n")
        for override in (f"recovery={child}", f"primary={child.parent}"):
            result = self.run_restore("--dry-run", "--store", override)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("overlap", result.stderr)
        self.restore("--to", self.root / "separate")
        self.assert_original_stores()
        self.assertEqual((self.root / "separate/recovery/mdbx.dat").read_bytes(), b"saved recovery")

    def test_recovery_must_not_replace_snapshot_files_or_skip_validation(self):
        child = self.add_recovery()
        collision = self.backup / "primary" / child.name
        collision.mkdir()
        self.assertNotEqual(self.run_restore("--dry-run").returncode, 0)
        collision.rmdir()
        (self.backup / "recovery" / "signer.lease").write_bytes(LEASE)
        self.restore("--dry-run", refused=True)
        (self.backup / "recovery" / "signer.lease").unlink()
        (self.backup / "recovery" / "mdbx.dat").write_bytes(b"changed")
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256 mismatch", result.stderr)
        self.assert_original_stores()

    def add_node_layout(self, order="logs,recovery,reads,tokens,primary,extra"):
        primary = self.add_recovery().parent
        magic = 0x00ABCDEF
        children = {"recovery": Path("ConsensusState")}
        plugins = {
            "logs": "ApplicationLogs/ApplicationLogs",
            "tokens": "TokensTracker/TokensBalanceData",
            "reads": "StateReads/StateReads",
        }
        manifest = self.backup / "BACKUP_MANIFEST"
        text = manifest.read_text().replace("primary,recovery,extra", order)
        text += f"network_magic={magic}\n"
        for name, plugin in plugins.items():
            if name not in order.split(","):
                continue
            children[name] = Path(f"Plugins/{plugin}_{magic:08X}")
            child = primary / children[name]
            child.mkdir(parents=True)
            (child / "mdbx.dat").write_bytes(f"current {name}".encode())
            source = self.backup / name
            source.mkdir()
            data = f"saved {name}".encode()
            (source / "mdbx.dat").write_bytes(data)
            text += f"store.{name}={child}\nsha256.{name}/mdbx.dat={sha256(data).hexdigest()}\n"
        manifest.write_text(text)
        return children

    def assert_children(self, parent, children, version="current"):
        for name, rel in children.items():
            self.assertEqual((parent / rel / "mdbx.dat").read_bytes(), f"{version} {name}".encode())

    def test_devnet_plugins_and_consensus_state_move_with_primary(self):
        children = self.add_node_layout("primary,logs,recovery,extra")
        self.restore("--dry-run")
        self.assert_original_stores()
        self.restore()
        self.assert_children(self.target / "primary", children, "saved")
        self.assert_children(next(self.target.glob("primary.pre-restore-*")), children)

    def test_all_plugin_snapshots_before_primary_and_unrelated_override(self):
        children = self.add_node_layout()
        self.restore("--store", f"extra={self.root / 'other'}")
        self.assert_children(self.target / "primary", children, "saved")
        self.assert_children(next(self.target.glob("primary.pre-restore-*")), children)
        self.assertEqual((self.root / "other/mdbx.dat").read_bytes(), b"snapshot")
        self.assertEqual((self.target / "extra/mdbx.dat").read_bytes(), b"current")

    def assert_layout_refused(self, reason, *args):
        for mode in (("--dry-run",), ()):
            with self.subTest(mode=mode):
                result = self.run_restore(*mode, *args)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(reason, result.stderr)
                self.assert_original_stores()

    def test_nested_plugins_require_exact_network_and_original_paths(self):
        children = self.add_node_layout()
        primary = self.target / "primary"
        logs = primary / children["logs"]
        manifest = self.backup / "BACKUP_MANIFEST"
        text = manifest.read_text()
        for dest in (logs / "nested", primary / "Plugins/other", primary / "Plugins",
                     primary / children["tokens"], str(logs).replace("ABCDEF", "abcdef")):
            with self.subTest(dest=dest):
                manifest.write_text(text.replace(f"store.logs={logs}", f"store.logs={dest}"))
                self.assert_layout_refused("overlap")
        for dest in (logs, primary / "other"):
            manifest.write_text(text.replace(f"store.extra={self.target / 'extra'}", f"store.extra={dest}"))
            self.assert_layout_refused("overlap")
        manifest.write_text(text)
        for override in (f"primary={primary}", f"logs={logs}"):
            self.assert_layout_refused("overlap", "--store", override)
        magic = 0x00ABCDEF
        for value in (0, 4294967295):
            manifest.write_text(text.replace(f"network_magic={magic}", f"network_magic={value}")
                                .replace("_00ABCDEF", f"_{value:08X}"))
            self.restore("--dry-run")
        for value in (str(magic + 1), f"0{magic}", f"+{magic}", str(2**32 + magic), None):
            with self.subTest(magic=value):
                line = f"network_magic={value}\n" if value is not None else ""
                manifest.write_text(text.replace(f"network_magic={magic}\n", line))
                self.assert_layout_refused("overlap")
        separate = self.root / "standalone"
        self.restore("--to", separate)
        self.assertFalse((separate / "primary/Plugins").exists())
        self.assert_children(separate, {name: name for name in children}, "saved")
        self.assert_children(primary, children)

    def test_plugin_slots_must_be_free_and_exclude_signing_records(self):
        children = self.add_node_layout()
        slot = self.backup / "primary" / children["logs"]
        slot.parent.mkdir(parents=True)
        slot.mkdir()
        self.assert_layout_refused("already contains")
        slot.rmdir()
        slot.parent.rmdir()
        slot.parent.write_bytes(b"occupied")
        self.assert_layout_refused("already contains")
        slot.parent.unlink()
        for path in (self.backup / "tokens", self.target / "primary" / children["reads"]):
            (path / WATERMARK).write_bytes(b"record")
            self.assert_layout_refused("signing")
            (path / WATERMARK).unlink()
        (self.backup / "logs/mdbx.dat").write_bytes(b"changed")
        self.assert_layout_refused("SHA-256 mismatch")

    def test_plugin_copy_failure_prevents_any_move(self):
        # An unrelated first store must stay staged while copying the last child.
        children = self.add_node_layout("extra,logs,recovery,primary,reads,tokens")
        self.intercept("cp", 'case "$2" in */tokens) exit 3 ;; esac')
        self.intercept("mv", 'echo "unexpected move" >&2')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to stage", result.stderr)
        self.assertNotIn("unexpected move", result.stderr)
        self.assert_original_stores()
        self.assert_children(self.target / "primary", children)

    def test_publish_failure_restores_all_nested_databases(self):
        children = self.add_node_layout()
        self.intercept("mv", 'case "$1:$2" in */store:*/extra) exit 3 ;; esac')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to publish", result.stderr)
        self.assert_original_stores()
        self.assert_children(self.target / "primary", children)

    def test_later_merge_failure_never_moves_the_first_store(self):
        self.wm.write_bytes(b"recent\n")
        (self.backup / "extra" / WATERMARK).write_bytes(b"old\n")
        self.intercept("awk", 'case "$1" in *seen*) exit 3 ;; esac')
        self.intercept("mv", 'echo "unexpected move" >&2')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot merge", result.stderr)
        self.assertNotIn("unexpected move", result.stderr)
        self.assert_original_stores()
        self.assertEqual(self.wm.read_bytes(), b"recent\n")

    def test_later_publish_failure_restores_previous_directories_and_logs(self):
        current = self.target / "primary"
        (current / WATERMARK).write_bytes(b"recent\n")
        (current / "operator.log").write_bytes(b"evidence")
        before = current.stat().st_ino
        self.intercept("mv", 'case "$1:$2" in */store:*/extra) exit 3 ;; esac')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to publish", result.stderr)
        self.assert_original_stores()
        self.assertEqual(current.stat().st_ino, before)
        self.assertEqual((current / WATERMARK).read_bytes(), b"recent\n")
        self.assertEqual((current / "operator.log").read_bytes(), b"evidence")

    def test_later_publish_failure_withdraws_new_target_without_touching_others(self):
        first = self.target / "brand new"
        keep = self.target / ".neo-restore-historical"
        keep.mkdir()
        (keep / "notes").write_bytes(b"evidence")
        self.intercept("mv", 'case "$1:$2" in */store:*/extra) exit 3 ;; esac')
        result = self.run_restore("--store", f"primary={first}")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to publish", result.stderr)
        self.assertFalse(first.exists())
        self.assertEqual((self.target / "extra" / "mdbx.dat").read_bytes(), b"current")
        self.assertEqual((keep / "notes").read_bytes(), b"evidence")
        self.assertEqual(list(self.target.glob(".neo-restore-*")), [keep])

    def test_interrupted_original_rename_reverts_both_targets(self):
        # Simulate a worker interrupted just after rename, before reporting success.
        self.intercept("mv", 'case "$2" in */extra.pre-restore-*) mv.real "$@"; exit 3 ;; esac')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failed to preserve", result.stderr)
        self.assert_original_stores()

    def test_existing_rollback_directory_is_never_reused(self):
        self.intercept("date", "echo 20260101-010203; exit 0")
        existing = self.target / "extra.pre-restore-20260101-010203"
        existing.mkdir()
        (existing / "notes").write_bytes(b"evidence")
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("previous restore already exists", result.stderr)
        self.assertEqual((existing / "notes").read_bytes(), b"evidence")
        self.assertEqual(list(self.target.glob("*.pre-restore-*")), [existing])
        for name in ("primary", "extra"):
            self.assertEqual((self.target / name / "mdbx.dat").read_bytes(), b"current")
        self.assertFalse(list(self.target.glob(".neo-restore-*")))

    def test_overlapping_and_equivalent_targets_are_rejected_during_planning(self):
        alias = self.root / "alias"
        alias.symlink_to(self.target, target_is_directory=True)
        first = self.target / "primary"
        for other in (first, first / "nested", self.target, alias / "primary",
                      self.target / "missing" / ".." / "primary"):
            with self.subTest(other=other):
                result = self.run_restore("--dry-run", "--store", f"extra={other}")
                self.assertNotEqual(result.returncode, 0)
                self.assertRegex(result.stderr, "overlap|two stores")
                self.assert_original_stores()

    def test_rollback_never_replaces_an_unrecognized_directory(self):
        self.intercept("mv", '''case "$1:$2" in */store:*/extra)
  first="${2%/*}/primary"
  mv.real "$first" "$first.other" || exit 4
  mkdir "$first" || exit 4
  echo evidence >"$first/operator.log"
  exit 3 ;; esac''')
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rollback", result.stderr)
        self.assertEqual((self.target / "primary" / "operator.log").read_bytes(), b"evidence\n")
        original = next(self.target.glob("primary.pre-restore-*"))
        self.assertIn(str(original), result.stderr)
        self.assertEqual((original / "mdbx.dat").read_bytes(), b"current")
        self.assertEqual((self.target / "extra" / "mdbx.dat").read_bytes(), b"current")

    @unittest.skipUnless(LINUX_FLOCK, "requires Linux flock")
    def test_publish_failure_reverts_directory_while_holding_original_lease(self):
        current = self.target / "primary"
        (current / WATERMARK).write_bytes(b"latest\n")
        (current / self.lease.name).write_bytes(LEASE)
        self.intercept("mv",
            'case "$1" in */store)\n'
            f'  for lease in "$2".pre-restore-*/{self.lease.name}; do\n'
            '    exec 9<"$lease"\n'
            '    flock -n 9 || echo "lease held during publish" >&2\n'
            '  done\n'
            '  exit 3 ;; esac'
        )
        result = self.run_restore()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("lease held during publish", result.stderr)
        self.assertIn("failed to publish", result.stderr)
        self.assertEqual((current / "mdbx.dat").read_bytes(), b"current")
        self.assertEqual((current / WATERMARK).read_bytes(), b"latest\n")
        self.assertEqual((current / self.lease.name).read_bytes(), LEASE)

    @unittest.skipUnless(LINUX_FLOCK, "requires Linux flock")
    def test_held_watermark_blocks_all_moves_until_stopped(self):
        import fcntl
        self.wm.write_bytes(b"latest\n")
        self.lease.write_bytes(LEASE)
        with self.lease.open("rb") as owner:
            fcntl.flock(owner, fcntl.LOCK_EX)
            self.restore("--dry-run", refused=True)
            self.restore(refused=True)
        self.restore("--dry-run")
        self.restore()
        self.assertEqual(self.wm.read_bytes(), b"latest\n")
        self.assertTrue(self.lease.exists())
        self.assertEqual(self.lease.read_bytes(), LEASE)
        original = next(self.target.glob("extra.pre-restore-*")) / self.lease.name
        self.assertFalse(self.lease.samefile(original))
        with self.lease.open("rb") as marker:
            fcntl.flock(marker, fcntl.LOCK_EX | fcntl.LOCK_NB)
