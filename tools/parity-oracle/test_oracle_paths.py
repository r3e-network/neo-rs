"""Exercise both parity CLIs with in-memory programs and worker replies."""

import hashlib
import io
import json
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import run_3way_check as three
import run_parity_suite as dual


def single_request(cs, rs, failures):
    dual.compare_case("opcodes", "mock", {"op": "exec_script"}, cs, rs, failures)
    return 1


class OraclePathsTests(unittest.TestCase):
    def setUp(self):
        self.root = Path("mock programs").absolute()
        self.files = {}
        for module, key in (
            (dual, "CSHARP_DLL"), (dual, "RUST_EXE_DEBUG"), (dual, "RUST_EXE_RELEASE"), (three, "GO_EXE"),
        ):
            path = self.root / key
            self.files[path] = key.encode()
            replacement = patch.object(module, key, path)
            replacement.start()
            self.addCleanup(replacement.stop)

    def invoke(self, runner, *argv, expected_code=0, selected=None):
        commands = {}

        def worker(cmd, name):
            commands[name] = cmd
            replies = {
                "capabilities": {"hardforks": ["huyao"], "version": "same-version"},
                "native_surface": {"contracts": []},
                "exec_script": {"fee_consumed": int(expected_code == 1 and name == "neo-parity-oracle")},
            }
            return Mock(call=lambda request: replies[request["op"]])

        def read(path, mode):
            self.assertEqual(mode, "rb")
            if self.files[path] is None:
                raise PermissionError("unreadable mock program")
            return io.BytesIO(self.files[path])

        with (
            patch.object(sys, "argv", ["runner", "--suite", "opcodes", *argv]),
            patch.object(sys, "stdout", io.StringIO()), patch.object(sys, "stderr", io.StringIO()) as err,
            patch.object(Path, "exists", return_value=False),
            patch.object(Path, "is_file", lambda path: path in self.files),
            patch.object(Path, "open", read), patch.object(Path, "write_text") as write,
            patch.object(dual, "Worker", worker), patch.object(dual, "suite_opcodes", single_request),
            patch.dict(dual._NATIVE_HASH_TO_NAME),
        ):
            self.assertEqual(runner.main(), expected_code, err.getvalue())
            if expected_code == 2:
                self.assertEqual(commands, {})
                write.assert_not_called()
                return err.getvalue()
            raw = write.call_args.args[0]
            self.assertNotIn(self.root.name, raw)
            report = json.loads(raw)
            failures = report["counts"]["RS_OUTLIER"] if runner is three else report["total_failures"]
            self.assertEqual(failures, expected_code)
            paths = {"cs": self.root / "CSHARP_DLL", "rs": self.root / "RUST_EXE_DEBUG"}
            if runner is three:
                paths["go"] = self.root / "GO_EXE"
            paths.update(selected or {})
            expected = {
                "csharp-oracle": ["dotnet", str(paths["cs"])],
                "neo-parity-oracle": [str(paths["rs"])],
            }
            if runner is three:
                expected["go-oracle"] = [str(paths["go"])]
            self.assertEqual(commands, expected)
            self.assertEqual(report["oracle_sha256"], {
                key: hashlib.sha256(self.files[path]).hexdigest() for key, path in paths.items()
            })
            return report["oracle_sha256"]

    def test_explicit_paths_win_over_release_and_do_not_change_subsequent_defaults(self):
        for runner in (dual, three):
            paths = {"rs": self.root / "alt rust", "cs": self.root / "alt.dll"}
            args = ["--release", "--rust-exe", "mock programs/alt rust", "--csharp-dll", str(paths["cs"])]
            if runner is three:
                paths["go"] = self.root / "alt go"
                args += ["--go-exe", str(paths["go"])]
            for path in paths.values():
                self.files[path] = path.name.encode()
            self.invoke(runner, *args, selected=paths, expected_code=1)
            self.invoke(runner, "--release", selected={"rs": self.root / "RUST_EXE_RELEASE"})
            self.invoke(runner)

    def test_changed_program_with_same_version_and_path_changes_only_its_digest(self):
        first = self.invoke(three, "--go-exe", str(three.GO_EXE))
        self.files[three.GO_EXE] = b"g" * (1024 * 1024) + b"A"
        second = self.invoke(three)
        self.files[three.GO_EXE] = self.files[three.GO_EXE][:-1] + b"B"
        third = self.invoke(three)
        self.assertNotEqual(first["go"], second["go"])
        self.assertNotEqual(second["go"], third["go"])
        for key in ("cs", "rs"):
            self.assertEqual(first[key], third[key])

    def test_missing_or_unreadable_explicit_program_never_falls_back(self):
        self.files[self.root / "unreadable"] = None
        for runner in (dual, three):
            for flag in ["--rust-exe", "--csharp-dll"] + (["--go-exe"] if runner is three else []):
                for name in ("absent", "unreadable"):
                    with self.subTest(runner=runner.__name__, flag=flag, name=name):
                        error = self.invoke(runner, flag, str(self.root / name), expected_code=2)
                        self.assertIn(flag, error)
                        self.assertIn(name, error)

    def test_missing_default_does_not_hide_missing_explicit_program(self):
        self.files = {}
        error = self.invoke(three, "--go-exe", "missing-go", expected_code=2)
        self.assertIn("--go-exe", error)
        self.assertIn("missing-go", error)


if __name__ == "__main__":
    unittest.main()
