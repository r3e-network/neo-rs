"""Offline checks for scripts that follow workspace moves."""

import base64
import contextlib
import importlib.util
import io
import json
import re
import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

try:
    import tomllib
except ImportError:
    tomllib = None

SCRIPTS = Path(__file__).resolve().parents[1]
ROOT = SCRIPTS.parent


def load(name):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / name)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class ScriptLayout(unittest.TestCase):
    @unittest.skipUnless(tomllib, "manifest checks require Python 3.11")
    def test_local_lanes_target_workspace_packages_and_features(self):
        def manifest(directory):
            return tomllib.loads((directory / "Cargo.toml").read_text(encoding="utf-8"))

        packages = {}
        for member in manifest(ROOT)["workspace"]["members"]:
            crate = manifest(ROOT / member)
            packages[crate["package"]["name"]] = crate.get("features", {})
        lanes = []
        for script in ("verify-local.sh", "verify-local.ps1", "security-check.sh"):
            text = (SCRIPTS / script).read_text(encoding="utf-8")
            for package in re.findall(r"(?:\s-p |^check_test )(neo-[\w-]+)", text, re.M):
                with self.subTest(script=script, package=package):
                    self.assertIn(package, packages.keys())
            if script.startswith("verify-local"):
                specs = re.findall(r"""['"](neo-[\w-]+ --all-targets --no-default-features[^'"]*)['"]""", text)
                self.assertTrue(specs)
                for spec in specs:
                    package = spec.split()[0]
                    with self.subTest(script=script, spec=spec):
                        self.assertIn(package, packages.keys())
                        if " --features " in spec:
                            for feature in spec.split(" --features ")[1].split(","):
                                self.assertIn(feature, packages[package])
                lanes.append(specs)
        self.assertEqual(lanes[0], lanes[1])

    @unittest.skipUnless(tomllib, "manifest checks require Python 3.11")
    def test_docker_includes_named_cargo_targets_outside_src(self):
        # Cargo validates these paths when building just neo-node, too.
        rules = (ROOT / ".dockerignore").read_text(encoding="utf-8").splitlines()
        members = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["members"]
        checked = []
        for member in members:
            if not member.startswith("neo-"):
                continue
            manifest = tomllib.loads((ROOT / member / "Cargo.toml").read_text(encoding="utf-8"))
            for kind, directory in (("bench", "benches"), ("test", "tests"), ("example", "examples")):
                for target in manifest.get(kind, []):
                    path = Path(member, target.get("path", f"{directory}/{target['name']}.rs"))
                    if path.parts[1] == "src":
                        continue
                    if not (ROOT / path).is_file() and "path" not in target:
                        path = path.with_suffix("") / "main.rs"
                    with self.subTest(path=path):
                        self.assertTrue((ROOT / path).is_file())
                        self.assertIn("!" + path.as_posix(), rules)
                    checked.append(path)
        self.assertTrue(checked)

    def test_dependency_policy_propagates_failures(self):
        for script in ("verify-local.sh", "verify-local.ps1"):
            text = (SCRIPTS / script).read_text(encoding="utf-8")
            self.assertRegex(text, r"(?im)^\s*(?:run )?cargo deny check advisories\s*$")

    def test_block_capture_feeds_chain_vectors(self):
        capture = load("generate-block-test-vectors.py")
        extract = load("gen-chain-vm-vectors.py")
        self.assertEqual(capture.DEFAULT_OUT, extract.BLOCKS)
        self.assertEqual(extract.BLOCKS.parent, ROOT / "target" / "vectors")
        # A 109-byte N3 header, one short witness, no transactions.
        block = bytes(109) + b"\x01\x01\x11\x00\x00"
        replies = [
            {"protocol": {"network": 860833102}, "useragent": "fixture"},
            1,
            base64.b64encode(block).decode("ascii"),
            {"hash": "0x" + "01" * 32, "size": len(block), "merkleroot": "0x" + "00" * 32, "time": 0},
        ]
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stdout(io.StringIO()):
            blocks = Path(tmp) / "blocks.json"
            vectors = Path(tmp) / "vectors.json"
            argv = ["capture", "--out", str(blocks)]
            with patch.object(capture, "rpc", side_effect=replies), patch.object(sys, "argv", argv):
                self.assertEqual(capture.main(), 0)
            saved = blocks.read_bytes()
            with patch.object(sys, "argv", argv), contextlib.redirect_stderr(io.StringIO()):
                # Neither another network nor a response from a different height
                # should overwrite an earlier valid capture.
                with patch.object(capture, "rpc", return_value={"protocol": {"network": 894710606}}):
                    with self.assertRaises(SystemExit) as status:
                        capture.main()
                    self.assertEqual(status.exception.code, 2)
                other = block[:84] + b"\x01" + block[85:]
                replies[2] = base64.b64encode(other).decode("ascii")
                with patch.object(capture, "rpc", side_effect=replies):
                    self.assertEqual(capture.main(), 1)
                self.assertEqual(blocks.read_bytes(), saved)
            with patch.object(sys, "argv", ["extract", "--blocks", str(blocks), "--out", str(vectors)]):
                self.assertEqual(extract.main(), 0)
                output = vectors.read_bytes()
                self.assertEqual([v["script"] for v in json.loads(output)["vectors"]], ["11"])
                blocks.write_text('{"blocks":[]}', encoding="utf-8")
                with contextlib.redirect_stderr(io.StringIO()):
                    self.assertNotEqual(extract.main(), 0)
                self.assertEqual(vectors.read_bytes(), output)

    def test_opcode_table_reads_local_vm(self):
        stream = io.StringIO()
        with patch("subprocess.check_output", side_effect=AssertionError("unexpected cargo invocation")), \
                patch("urllib.request.urlopen", return_value=io.BytesIO(b"[OpCode.PUSH1] = 1 << 3,\n")), \
                contextlib.redirect_stdout(stream):
            runpy.run_path(str(SCRIPTS / "generate_opcode_price_table.py"), run_name="__main__")
        prices = [int(value) for value in stream.getvalue().split(",") if value.strip()]
        self.assertEqual(len(prices), 256)
        self.assertEqual(prices[0x11], 8)

    def test_unified_state_root_runner_requires_all_paths_and_preserves_working_directory(self):
        runner = load("../tools/neo-verify/neo_verify.py")
        compare = ROOT / "tools/state-root-diff/diff_state_roots.py"
        paths = ["rust roots.json", "reference.json", "reports/diff.md"]
        with patch.object(runner.subprocess, "call", return_value=1) as run, \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            with patch.object(sys, "argv", ["neo-verify", "state-root"]):
                with self.assertRaises(SystemExit) as status:
                    runner.main()
                self.assertEqual(status.exception.code, 2)
                run.assert_not_called()
            with patch.object(sys, "argv", ["neo-verify", "state-root", *paths]):
                self.assertEqual(runner.main(), 1)
                run.assert_called_once_with(
                    [sys.executable, str(compare), *(str(Path(p).absolute()) for p in paths)], cwd=ROOT,
                )

    def test_unified_parity_runners_forward_the_selected_builds_and_report(self):
        runner = load("../tools/neo-verify/neo_verify.py")
        for command, script in (("parity", "run_parity_suite.py"), ("3way", "run_3way_check.py")):
            options = {"--csharp-dll": "my oracle.dll", "--rust-exe": "rust", "--report": "out.json"}
            if command == "3way":
                options["--go-exe"] = "go"
            args = ["neo-verify", command, "--suite", "syscalls", "--fuzz-count", "42", "--seed", "7", "--release"]
            for name, value in options.items():
                args.extend((name, value))
            with self.subTest(command=command), patch.object(sys, "argv", args), \
                    patch.object(runner.subprocess, "call", return_value=0) as run, \
                    contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(runner.main(), 0)
                call = run.call_args.args[0]
                self.assertEqual(call[:2], [sys.executable, str(ROOT / "tools/parity-oracle" / script)])
                self.assertIn("--release", call)
                for option, value in options.items():
                    self.assertEqual(call[call.index(option) + 1], str(Path(value).absolute()))
                self.assertEqual(call[call.index("--suite") + 1], "syscalls")
                self.assertEqual(call[call.index("--fuzz-count") + 1], "42")
                self.assertEqual(call[call.index("--seed") + 1], "7")
