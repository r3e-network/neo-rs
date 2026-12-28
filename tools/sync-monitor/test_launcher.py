"""Exercise the source launchers with local stand-ins for neo-node and curl."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


TOOLS = Path(__file__).resolve().parents[1]
if os.name == "nt":
    # Use Git Bash, never the Windows launcher for WSL.
    BASH = Path(shutil.which("git") or ".").parent.parent / "bin" / "bash.exe"
else:
    BASH = Path(shutil.which("bash") or ".")


class LauncherTests(unittest.TestCase):
    def run_fixture(self, windows, config=None, missing=False):
        with tempfile.TemporaryDirectory(prefix="sync runner ") as tmp:
            root = Path(tmp) / "test checkout"
            dest = root / "tools" / "sync-monitor"
            dest.mkdir(parents=True)
            for entry in ("sync-launcher.sh", "sync-launcher.cmd", "sync-monitor/sync.sh",
                          "sync-monitor/sync.bat", "sync-monitor/sync.ps1"):
                shutil.copyfile(TOOLS / entry, root / "tools" / entry)
            if config and not missing:
                p = root / config
                p.parent.mkdir(exist_ok=True)
                p.write_text("[telemetry.metrics]\nenabled = true\nport = 9088\n")
            env = os.environ.copy()
            env.pop("BASH_ENV", None)
            explicit = config and not config.startswith("config/")
            if windows:
                (root / "fake node.cmd").write_text(
                    '@echo %CD%\n@echo %*\n@powershell.exe -NoProfile -Command '
                    '"for ($i=0; $i -lt 80 -and !(Test-Path sampled); $i++) {Start-Sleep -Milliseconds 100}"\n'
                )
                entry = dest / "sync.ps1"
                if missing:
                    # Check the .cmd wrapper and its documented --option spelling.
                    cmd = [os.environ["COMSPEC"], "/d", "/c", "call", str(root / "tools/sync-launcher.cmd"),
                           "--node", "fake node.cmd", "--config", config, "--interval", "1"]
                else:
                    # The local function shadows curl.exe, including its availability check.
                    script = r"""
                        function curl.exe {
                            Set-Content -Path sampled -Value 'ok'
                            if ("$args" -like '*/healthz') { '{"current_height":6,"header_height":8}' }
                            else { '{"result": 5}' }
                        }
                        & $env:FIXTURE -Node 'fake node.cmd' -Interval 1
                    """.strip()
                    if explicit:
                        script += " -Config 'custom test.toml'"
                    env["FIXTURE"] = str(entry)
                    cmd = ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass",
                           "-Command", script + "; exit $LASTEXITCODE"]
            else:
                (root / "fake node").write_bytes(
                    b'#!/bin/sh\npwd\necho "$@"\n'
                    b'i=0; while [ ! -e sampled ] && [ "$i" -lt 80 ]; do sleep 0.1; i=$((i+1)); done\n'
                )
                (root / "fake node").chmod(0o755)
                (Path(tmp) / "stub.sh").write_bytes(
                    b'curl() { : > sampled; case "$*" in */healthz) echo \'{"current_height":6,"header_height":8}\';; '
                    b'*) echo \'{"result": 5}\';; esac; }\n'
                )
                env["BASH_ENV"] = "./stub.sh"
                cmd = [str(BASH), "test checkout/tools/sync-launcher.sh",
                       "--node", "./fake node", "--interval", "1"]
                if explicit:
                    cmd += ["--config", config]
            result = subprocess.run(cmd, cwd=tmp, env=env, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60)
            if missing:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("config not found", result.stdout)
                self.assertFalse((root / "logs").exists())
                return
            self.assertEqual(result.returncode, 0, result.stdout)
            log = next((root / "logs").glob("*.log")).read_text()
            reports = list((root / "reports").glob("*.md"))
            self.assertEqual(len(reports), 1, result.stdout)
            report = reports[0].read_text(encoding="utf-8-sig")
            self.assertIn("test checkout", log.splitlines()[0])
            self.assertIn("--config" if config else "--network testnet", log)
            self.assertIn(Path(config).name if config else "127.0.0.1:20332", result.stdout)
            self.assertIn("block 6  header 8" if config else "block 4  header unknown", result.stdout)
            self.assertIn("Final height: " + ("6" if config else "4"), report)
            if result.stdout.count("  header ") == 1:
                self.assertIn("Average speed between first and last observation: --", report)

    @unittest.skipUnless(BASH.is_file(), "requires Bash")
    def test_bash(self):
        self.check_launches(False)

    @unittest.skipUnless(os.name == "nt", "requires Windows PowerShell")
    def test_powershell(self):
        self.check_launches(True)

    def check_launches(self, windows):
        for config in (None, "config/testnet-production.toml", "custom test.toml", "missing.toml"):
            with self.subTest(config=config):
                self.run_fixture(windows, config, missing=config == "missing.toml")


if __name__ == "__main__":
    unittest.main()
