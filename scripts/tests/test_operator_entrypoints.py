"""Offline shell wiring. No real node, RPC requests, SGX devices or services."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]
BASH = shutil.which("bash")
SYNC = "sync-testnet-full.sh"
TEE = "validate-tee-sgx-runtime.sh"
ROOTS = "validate-stateroot-continuous.sh"
COMPARE = "compare-block-notifications.sh"


@unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
class OperatorEntrypoints(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.scripts = self.root / "scripts"
        self.scripts.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "calls"
        for name in (SYNC, TEE, ROOTS, COMPARE, "continuous-stateroot-validation.py",
                     "find-first-tx-divergence.py",
                     "verify-protocol-consistency.py"):
            shutil.copyfile(SCRIPTS / name, self.scripts / name)
        # Only the allowlist is on PATH. Never forward a signal.
        (self.root / "init").write_text("kill() { return 1; }\n")
        for name in ("cat", "dirname", "grep", "mkdir", "date"):
            (self.bin / name).symlink_to(shutil.which(name))
        self.fake(self.bin / "mktemp", f'exec {shutil.which("mktemp")} "$TMPDIR/stub.XXXXXXXX"')
        for name in ("python3", "curl", "jq", "neo-node"):
            self.fake(self.bin / name, f'exec "{sys.executable}" "$ROOT/record" {name} "$@"')
        self.fake(self.scripts / "download_acc_resume.sh", "exit 92")
        (self.root / "record").write_text("""
import json, os, sys
with open(os.environ["LOG"], "a") as log:
    print(json.dumps(sys.argv[1:]), file=log)
if sys.argv[1] == "neo-node":
    if "--help" in sys.argv:
        print("--tee")
    elif "--check-config" in sys.argv:
        sys.exit(27)  # Stop before any download or launch.
    else:
        sys.exit(91)
elif sys.argv[1] != "python3":
    sys.exit(93)
""")

    def fake(self, path, body):
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o700)

    def run_script(self, script, *args, **env):
        self.log.write_text("")
        result = subprocess.run(
            [BASH, self.scripts / script, *args], cwd=self.root, timeout=30,
            env=dict(PATH=str(self.bin), ROOT=str(self.root), TMPDIR=str(self.root),
                     LOG=str(self.log), BASH_ENV=str(self.root / "init"), **env),
            text=True, capture_output=True,
        )
        self.calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        return result

    def test_preflight_uses_builtin_profiles_before_any_download(self):
        for script, option, network in ((SYNC, "--node-bin", "testnet"),
                                         (TEE, "--binary", "mainnet")):
            with self.subTest(script=script):
                result = self.run_script(script, option, self.bin / "neo-node",
                                         *self.isolated_paths(script))
                self.assertEqual(result.returncode, 27, result.stderr)
                args = self.calls[-1]
                self.assertEqual(args[args.index("--network") + 1], network)
                self.assertIn("--no-fast-sync", args)
                self.assertIn("--check-config", args)
                self.assertNotIn("--config", args)
                self.assertIn("--storage", args)

    def isolated_paths(self, script):
        return ["--tee-data-path", self.root / "evidence"] if script == TEE else []

    def test_explicit_profiles_are_checked_before_use(self):
        for script, option in ((SYNC, "--node-bin"), (TEE, "--binary")):
            with self.subTest(script=script):
                profile = self.root / f"{script} profile.toml"
                args = [option, self.bin / "neo-node", "--config", profile.name,
                        *self.isolated_paths(script)]
                result = self.run_script(script, *args)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(profile.name, result.stderr)
                self.assertEqual(self.calls, [])
                profile.write_text("[rpc]\nenabled=true\n")
                result = self.run_script(script, *args)
                self.assertEqual(result.returncode, 27, result.stderr)
                self.assertIn(profile.name, self.calls[-1])

    def test_state_root_ignores_stale_template_and_honors_explicit_profile(self):
        (self.root / "neo_mainnet_node.toml").touch()
        result = self.run_script(ROOTS)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("--local-config", self.calls[0])
        result = self.run_script(ROOTS, LOCAL_CONFIG="absent.toml")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("absent.toml", result.stderr)
        self.assertEqual(self.calls, [])
        (self.root / "ops.toml").touch()
        result = self.run_script(ROOTS, "50", "0.5", LOCAL_CONFIG="ops.toml")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = self.calls[0]
        self.assertEqual(args[args.index("--local-config") + 1], "ops.toml")
        self.assertEqual(args[args.index("--poll-interval") + 1], "0.5")

    def test_report_uses_fresh_journal_and_never_imports(self):
        directory = self.root / "data" / "mainnet"
        directory.mkdir(parents=True)
        keep = directory / "keep"
        keep.write_text("unchanged")
        journals = set()
        endpoints = dict(LOCAL_RPC="http://127.0.0.1:20001", CSHARP_RPC="http://127.0.0.1:20002")
        for _ in range(2):
            result = self.run_script(COMPARE, "11-12", "--verbose", **endpoints)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(len(self.calls), 1)
            args = self.calls[0]
            self.assertEqual(Path(args[1]).name, "verify-protocol-consistency.py")
            self.assertEqual(args[2], "compare-applogs")
            for name, value in (("--local", endpoints["LOCAL_RPC"]),
                                ("--reference", endpoints["CSHARP_RPC"]),
                                ("--start", "11"), ("--end", "12")):
                self.assertEqual(args[args.index(name) + 1], value)
            self.assertIn("--verbose", args)
            journals.add(args[args.index("--journal") + 1])
            self.assertEqual(keep.read_text(), "unchanged")
        self.assertEqual(len(journals), 2)

    def test_trace_only_needs_no_binary_config_or_acc(self):
        (self.root / "old trace").write_text("TRACE: tx execution result\n")
        result = self.run_script(COMPARE, "9", "--json", SKIP_IMPORT="1",
                                 TRACE_LOG="old trace", CSHARP_RPC="http://127.0.0.1:20002")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = self.calls[0]
        self.assertEqual(Path(args[1]).name, "find-first-tx-divergence.py")
        self.assertEqual(args[args.index("--rust-log") + 1], "old trace")
        self.assertIn("--json", args)

    def test_missing_inputs_fail_before_invoking_any_tool(self):
        for script, args, env in (
            (COMPARE, ("1",), {}),
            (COMPARE, ("1-2-3",), dict(LOCAL_RPC="http://a", CSHARP_RPC="http://b")),
            (COMPARE, ("1",), dict(SKIP_IMPORT="1", TRACE_LOG="missing", CSHARP_RPC="http://b")),
            (TEE, ("--config",), {}),
            (SYNC, ("--config",), {}),
        ):
            with self.subTest(script=script, args=args):
                result = self.run_script(script, *args, **env)
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("unbound variable", result.stderr)
                self.assertEqual(self.calls, [])

    def stub_runtime(self):
        # Exercise the actual jq selectors. All data sources remain shell stubs.
        jq = shutil.which("jq")
        if not jq:
            self.skipTest("runtime projections require jq")
        self.fake(self.bin / "jq", f'exec "{jq}" "$@"')
        self.fake(self.bin / "sleep", "exit 0")
        for name in ("seq", "tail"):
            (self.bin / name).symlink_to(shutil.which(name))
        (self.root / "init").write_text('kill() { [[ "$1" == -0 ]]; }\n')
        self.fake(self.bin / "neo-node", r'''
echo "$*" >>"$ROOT/node.log"
case "$*" in
  *--help*) echo "--tee" ;;
  *--check-config*|*--import-only*) exit 0 ;;
  *--show-role*) printf '{"network_magic":%s,"rpc":{"enabled":true,"port":39201}}\n' "$MAGIC" ;;
  *)
    echo "verified SGX quote and sealing key binding in strict mode"
    echo "TEE enclave initialized in SGX hardware mode"
    echo "TEE startup self-checks passed"
    echo "TEE wallet adapter enabled for signing"
    echo "0123456789abcdef TEE accounts cannot export WIF"
esac
''')
        self.fake(self.bin / "curl", r'''
case "$*" in
  *config.json*) echo '{"n3testnet":{"full":{"path":"offline","md5":"fixture"}}}' ;;
  *getversion*39201*) echo '{"result":{"protocol":{"network":894710606}}}' ;;
  *getblockcount*|*getblockheadercount*|*getconnectioncount*) echo '{"result":2}' ;;
  *getblock*) echo '{"result":{"tx":[{"hash":"sample"}]}}' ;;
  *getapplicationlog*) echo '{"result":{"executions":[{"vmstate":"HALT"}]}}' ;;
  *invokefunction*) echo '{"result":{"state":"HALT","stack":[{"value":"123"}]}}' ;;
  *listaddress*) echo '{"result":[{"address":"fixture","haskey":true}]}' ;;
  *dumpprivkey*) printf '{"error":{"code":-32603,"data":"Internal error. Reference: %s"}}\n' "$REF" ;;
  *) exit 95 ;;
esac
''')

    def test_sync_rejects_other_network_then_imports_exact_zip_and_tails(self):
        self.stub_runtime()
        self.fake(self.scripts / "download_acc_resume.sh", 'printf "stub" > "$2"')
        args = [SYNC, "--node-bin", self.bin / "neo-node"]
        result = self.run_script(*args, MAGIC="860833102")
        self.assertIn("TestNet profile", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "data").exists())
        result = self.run_script(*args, MAGIC="894710606")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("total_supply(local): 123", result.stdout)
        calls = (self.root / "node.log").read_text().splitlines()
        self.assertIn("chain.0.acc.zip --import-only", calls[-2])
        self.assertNotIn("--import", calls[-1])
        for args in calls[-2:]:
            self.assertIn("--network testnet", args)
            self.assertIn("--no-fast-sync", args)
            self.assertIn("/data/testnet-full", args)

    def test_sgx_preserves_partial_evidence_and_requires_matching_log(self):
        self.stub_runtime()
        path = self.root / "evidence"
        path.mkdir()
        quote = path / "sgx.quote"
        quote.write_text("fixture")
        args = [TEE, "--binary", self.bin / "neo-node", "--tee-data-path", path,
                "--iterations", "1", "--startup-timeout", "15"]
        result = self.run_script(*args, MAGIC="894710606")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("incomplete SGX evidence", result.stderr)
        self.assertEqual(quote.read_text(), "fixture")
        (path / "sgx.sealing_key").write_text("fixture")
        result = self.run_script(*args, MAGIC="894710606", REF="1111111111111111")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("export denial", result.stderr)
        result = self.run_script(*args, MAGIC="894710606", REF="0123456789abcdef")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("iterations_passed:   1", result.stdout)
