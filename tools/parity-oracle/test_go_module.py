"""Check the Go oracle's module selection without fetching or building dependencies."""

import json
import os
import shutil
import subprocess
import unittest
from pathlib import Path


ORACLE = Path(__file__).resolve().parent / "go-oracle"
NEO_GO = "github.com/nspcc-dev/neo-go"


class GoModuleTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("go"), "Go is required to parse go.mod")
    def test_neo_go_uses_the_pinned_module(self):
        env = dict(os.environ, GOWORK="off", GOTOOLCHAIN="local", GOPROXY="off", GOFLAGS="")
        manifest = json.loads(subprocess.check_output(
            ["go", "mod", "edit", "-json"], cwd=ORACLE, env=env, timeout=15,
        ))
        self.assertFalse(
            any(r["Old"]["Path"] == NEO_GO for r in manifest.get("Replace") or []),
            "The Go oracle must resolve the required neo-go version without a replacement",
        )
        versions = [r["Version"] for r in manifest["Require"] if r["Path"] == NEO_GO]
        self.assertEqual(len(versions), 1)
        version = versions[0]
        checksums = (ORACLE / "go.sum").read_text(encoding="utf-8").splitlines()
        for suffix in ("", "/go.mod"):
            prefix = f"{NEO_GO} {version}{suffix} "
            entries = [line[len(prefix):] for line in checksums if line.startswith(prefix)]
            self.assertEqual(len(entries), 1, f"Expected one checksum for {prefix}")
            self.assertRegex(entries[0], r"^h1:[A-Za-z0-9+/]{43}=$")


if __name__ == "__main__":
    unittest.main()
