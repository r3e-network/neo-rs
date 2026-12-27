"""Check shipped service examples without installing or starting a service."""

import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")


class ServiceRestartTests(unittest.TestCase):
    def test_node_units_respect_clean_exit_and_manual_intervention(self):
        for relative in (
            "deployment/systemd/neo-node.service",
            "deployment/mainnet/scripts/install.sh",
            "docs/DEPLOYMENT.md",
        ):
            with self.subTest(template=relative):
                text = (ROOT / relative).read_text(encoding="utf-8")
                unit = text.split("[Service]\n", 1)[1].split("[Install]\n", 1)[0]
                self.assertIn("ExecStart=", unit)
                for key, expected in (
                    ("Restart", "on-failure"),
                    ("RestartPreventExitStatus", "78"),
                    ("KillMode", "mixed"),
                    ("KillSignal", "SIGTERM"),
                    ("TimeoutStopSec", "180s"),
                ):
                    values = [line for line in unit.splitlines() if line.startswith(key + "=")]
                    self.assertEqual(values, [f"{key}={expected}"])

    @unittest.skipUnless(POWERSHELL, "requires PowerShell")
    def test_windows_plan_only_supervises_on_request(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            recorder = work / "record arguments.ps1"
            output = work / "args.json"
            recorder.write_text(
                '[IO.File]::WriteAllText((Join-Path $PSScriptRoot "args.json"), '
                '(ConvertTo-Json -InputObject $args -Compress))\nexit 0\n',
                encoding="utf-8",
            )
            command = [
                POWERSHELL, "-NoProfile", "-NonInteractive", "-File",
                ROOT / "deployment/windows/install-service.ps1",
                "-ServiceName", "neo-rs-example", "-BinaryPath", recorder,
                "-ConfigPath", work / "node config.toml", "-StoragePath", work / "data",
            ]
            for options in (
                ["Plan"],
                ["Plan", "-Supervise", "-Manual"],
                ["Install", "-WhatIf", "-Supervise"],
            ):
                with self.subTest(options=options):
                    result = subprocess.run(
                        [*command, "-Action", *options], cwd=work,
                        capture_output=True, timeout=20,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    args = json.loads(output.read_bytes())
                    output.unlink()
                    self.assertEqual(args[:4], ["service", "plan", "--name", "example"])
                    self.assertEqual("--boot" in args, "-Manual" not in options)
                    self.assertNotIn("--start", args)
                    expected = [
                        "run", "--config", str(work / "node config.toml"),
                        "--storage", str(work / "data"), "--health-port", "9090",
                    ]
                    if "-Supervise" in options:
                        expected.append("--supervise")
                    self.assertEqual(args[args.index("--") + 1:], expected)
            invalid = subprocess.run(
                [*command, "-Action", "Status", "-Supervise"], cwd=work,
                capture_output=True, timeout=20,
            )
            self.assertNotEqual(invalid.returncode, 0)
            self.assertFalse(output.exists())
