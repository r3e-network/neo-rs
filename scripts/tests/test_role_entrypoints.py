"""Check private-network test selection without building or starting a node."""

import contextlib
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

with patch.object(sys, "path", [str(Path(__file__).resolve().parents[1]), *sys.path]):
    import verify_roles as roles


class RoleEntrypoints(unittest.TestCase):
    inventory = "".join(f"{name}: test\n" for group in roles.GROUPS.values() for name in group)

    def test_prepared_group_uses_the_same_node_for_rust_and_python(self):
        with tempfile.TemporaryDirectory(prefix="private network ") as tmp:
            directory = Path(tmp).resolve()
            node, suite = directory / roles.NODE, directory / roles.SUITE
            for program in (node, suite):
                program.touch()
                program.chmod(0o700)
            # The suite runs from the repository, and validators from a fresh
            # network directory. A relative path cannot be passed through.
            path = os.path.relpath(directory) if directory.drive == Path.cwd().drive else str(directory)
            argv = ["verify_roles.py", "--prepared", path, "--group", "network"]
            with patch.object(sys, "argv", argv), patch.object(roles.subprocess, "run") as run, \
                    patch.object(roles.subprocess, "check_output", return_value=self.inventory) as inventory:
                roles.main()
            rust, explorer = run.call_args_list
            self.assertEqual(rust.kwargs["env"].get("NEO_TEST_NODE_BINARY"), str(node))
            inventory.assert_called_once_with([suite, "--ignored", "--list"], text=True)
            self.assertEqual(rust.args[0], [suite, "--ignored", "--test-threads=1",
                                            "--exact", *roles.GROUPS["network"]])
            self.assertEqual(explorer.args[0][-2:], [node, "--agent"])
            self.assertTrue(rust.kwargs["check"] and explorer.kwargs["check"])

    def test_recovery_group_requires_both_process_drills(self):
        node = Path("isolated node/neo-node")
        with patch.object(roles.subprocess, "run") as run, \
                patch.object(roles.subprocess, "check_output", return_value=self.inventory):
            roles.run(node, "suite", "recovery")
        self.assertEqual(len(run.call_args_list), 2)
        for call, script, option in zip(run.call_args_list,
                                        ["test_consensus_recovery.py", "test_consensus_quorum.py"],
                                        ["--require-injection", "--prepared-minority"]):
            self.assertEqual(call.args[0], [sys.executable, "-B", roles.ROOT / "scripts" / script,
                                            "--binary", node, option])
            self.assertTrue(call.kwargs["check"])

    def test_missing_prepared_node_cannot_fall_back_to_an_old_build(self):
        with tempfile.TemporaryDirectory() as tmp:
            suite = Path(tmp) / roles.SUITE
            suite.touch()
            suite.chmod(0o700)
            argv = ["verify_roles.py", "--prepared", tmp, "--group", "roles"]
            with patch.object(sys, "argv", argv), contextlib.redirect_stderr(io.StringIO()), \
                    patch.object(roles.subprocess, "check_output", return_value=self.inventory) as inventory, \
                    patch.object(roles.subprocess, "run") as run:
                with self.assertRaises(SystemExit):
                    roles.main()
                inventory.assert_not_called()
                run.assert_not_called()

    def test_optimized_python_cannot_skip_checks(self):
        for name in ("check_agent_sdk.py", "test_autoupgrade.py"):
            with self.subTest(script=name):
                script = roles.ROOT / "scripts" / name
                # Keep optional SDK packages off the path and never supply an
                # executable, even if the entry point loses its -O guard.
                result = subprocess.run(
                    [sys.executable, "-I", "-S", "-B", "-O", script, "--binary", script / "unused"],
                    capture_output=True, timeout=15,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"without -O", result.stderr)


if __name__ == "__main__":
    unittest.main()
