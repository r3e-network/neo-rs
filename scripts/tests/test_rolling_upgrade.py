"""Run the rolling upgrade script with isolated, local command recorders."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "rolling-upgrade.sh"
BASH = shutil.which("bash")
URL = "http://127.0.0.1:5100{}/healthz"

# The probe fixture follows the observed operations. A node reports the old
# version until its own restart, even after a shared executable is replaced.
RECORDER = r'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

tool, args = Path(sys.argv[0]).name, sys.argv[1:]
log = Path("calls.jsonl")
history = [json.loads(line)[0] for line in log.read_text().splitlines()]
if tool == "curl":
    url = next(v for v in args if "http://" in v)
    node = "A" if ":51001/" in url else "B"
    action = "probe " + node
    phase, nth = "start", 1
    for event in reversed(history):
        if not event.startswith("probe "):
            phase = event
            break
        nth += event == action
    faults = json.loads(os.environ["FAULTS"])
    key = phase + "/" + node
    fault = faults.get(key + "/" + str(nth), faults.get(key))
    updated = "restart " + node in history and fault != "old"
    body = {"healthy": fault != "unhealthy", "version": "1.3.0" if updated else "1.2.0"}
    if fault == "nested":
        body["details"] = {"version": body.pop("version")}
    if isinstance(fault, dict):
        body.update(fault)
    print("{" if fault == "invalid" else json.dumps(body), end="")
    if any("%{http_code}" in v for v in args):
        print("\n" + ("302" if fault == "redirect" else "200"), end="")
elif tool == "neo-node":
    action = "stage" if "stage" in args else "apply"
    if "--upgrade-dir" in args:
        directory = Path(args[args.index("--upgrade-dir") + 1]).resolve()
        assert directory.is_dir() and Path.cwd() in directory.parents
        if action == "stage" and "latest" in args:
            (directory / "upgrade-plan.json").write_text('{"target_version":"v1.3.0"}')
elif tool == "docker" and "pull" in args:
    action = "pull"
else:
    assert ("up" if tool == "docker" else "restart") in args
    action = "restart " + next(v for v in args if v in ("A", "B"))
with log.open("a") as out:
    print(json.dumps([action, args]), file=out)
if tool == "docker":
    assert os.environ["NEO_IMAGE"] == "example:1.3.0"
    if json.loads(os.environ["FAULTS"]).get(action) == "fail":
        sys.exit(1)
'''


@unittest.skipUnless(os.name == "posix" and BASH, "requires POSIX Bash")
class RollingUpgradeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.plans = self.root / "watched plans"
        self.plans.mkdir()
        self.log = self.root / "calls.jsonl"
        # Nothing outside this allowlist is on PATH, even if a fake fails.
        (self.bin / "python3").symlink_to(sys.executable)
        for name in ("mkdir", "mktemp", "sed", "grep"):
            (self.bin / name).symlink_to(shutil.which(name))
        for name in ("curl", "docker", "systemctl", "neo-node"):
            self.fake(name, RECORDER)
        # Advance the deadline deterministically without sleeping.
        self.fake("date", '#!/bin/sh\nread now < clock\necho "$now"\n')
        self.fake("sleep", '#!/bin/sh\nread now < clock\necho $((now + $1)) > clock\n')

    def fake(self, name, script):
        path = self.bin / name
        path.write_text(script)
        path.chmod(0o700)

    def launch(self, mode, *, success=True, faults=None, service_b="B", port_b=2,
               default_dir=False, version="v1.3.0", expected=None, extra=()):
        self.log.write_text("")
        (self.root / "clock").write_text("0\n")
        env = dict(PATH=str(self.bin), HOME=str(self.root), TMPDIR=str(self.root),
                   FAULTS=json.dumps(faults or {}))
        if not default_dir:
            env["NEO_UPGRADE_DIR"] = str(self.plans)
        if mode == "docker":
            target = ["--image", "example:1.3.0", "--expect-version", "1.3.0"]
        else:
            target = ["--version", version]
            if expected:
                target.extend(["--expect-version", expected])
        result = subprocess.run(
            [BASH, SCRIPT, mode, *target, "--timeout", "20",
             "--service-a", "A", "--service-b", service_b,
             "--health-a", URL.format(1), "--health-b", URL.format(port_b), *extra],
            cwd=self.root, env=env, capture_output=True, text=True, timeout=15,
        )
        self.calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.events = [action for action, _ in self.calls]
        self.actions = [v for v in self.events if not v.startswith("probe ")]
        self.assertEqual(result.returncode == 0, success, (self.events, result.stderr))

    def test_both_nodes_rechecked_at_each_transition(self):
        for mode, prepare in [("docker", ["pull"]), ("systemd", ["stage", "apply"])]:
            with self.subTest(mode=mode):
                self.launch(mode)
                self.assertEqual(self.actions, [*prepare, "restart A", "restart B"])
                ready = self.events.index(prepare[0])
                switch = self.events.index("apply" if mode == "systemd" else "restart A")
                pair = ["probe A", "probe B"]
                self.assertCountEqual(self.events[:ready], pair)
                self.assertCountEqual(self.events[ready + 1:switch], pair)
                a = self.events.index("restart A")
                b = self.events.index("restart B")
                if mode == "systemd":
                    self.assertCountEqual(self.events[switch + 1:a], pair)
                for probes, node in [(self.events[a + 1:b], "A"), (self.events[b + 1:], "B")]:
                    self.assertEqual(probes[:3], ["probe " + node] * 3)
                    self.assertCountEqual(probes[3:], pair)

    def test_compose_preserves_the_same_project_and_file_order_for_each_step(self):
        default = ["-f", "deployment/exchange/docker-compose.yml"]
        project = ["--project-name", "custody_1"]
        files = ["--compose-file", "site/base.yml", "--compose-file", "site/notify ops.yml"]
        ordered = ["-f", "site/base.yml", "-f", "site/notify ops.yml"]
        for options, expected in [
                ([], default), (project, [*project, *default]),
                (files[:2], ordered[:2]), (files, ordered),
                ([*files, *project, "--compose-file", "monitoring.yml"],
                 [*project, *ordered, "-f", "monitoring.yml"])]:
            with self.subTest(options=options):
                self.launch("docker", extra=options)
                compose = ["compose", *expected]
                commands = [args for action, args in self.calls if not action.startswith("probe ")]
                self.assertEqual(commands, [
                    [*compose, "pull", "A", "B"],
                    [*compose, "up", "-d", "--no-deps", "A"],
                    [*compose, "up", "-d", "--no-deps", "B"]])

    def test_compose_failure_stops_the_rollout(self):
        options = ["--project-name", "custody", "--compose-file", "base.yml",
                   "--compose-file", "webhook.yml"]
        for action, ran in [("pull", ["pull"]), ("restart A", ["pull", "restart A"])]:
            with self.subTest(action=action):
                self.launch("docker", success=False, extra=options, faults={action: "fail"})
                self.assertEqual(self.actions, ran)
                self.assertEqual(self.events[-1], action)

    def test_bad_compose_options_stop_before_probes(self):
        for extra in (["--compose-file"], ["--compose-file", ""], ["--compose-file", "-"],
                      ["--project-name"], ["--project-name", ""], ["--project-name", "bad name"],
                      ["--project-name", "one", "--project-name", "two"]):
            with self.subTest(extra=extra):
                self.launch("docker", success=False, extra=extra)
                self.assertEqual(self.events, [])
        self.launch("systemd", success=False, extra=["--compose-file", "base.yml"])
        self.assertEqual(self.events, [])

    def test_stage_and_apply_share_a_fresh_retained_directory(self):
        seen = set()
        for default in (False, False, True):
            self.launch("systemd", default_dir=default)
            commands = {action: args for action, args in self.calls}
            self.assertIn("v1.3.0", commands["stage"])
            paths = []
            for action in ("stage", "apply"):
                args = commands[action]
                self.assertIn("--upgrade-dir", args)
                paths.append(self.root / args[args.index("--upgrade-dir") + 1])
            self.assertEqual(paths[0], paths[1])
            path = paths[0]
            self.assertEqual(path.parent, self.root / ".neo-upgrade" if default else self.plans)
            self.assertRegex(path.name, r"^rolling\..+")
            self.assertNotIn(path, seen)
            seen.add(path)
        self.assertTrue(all(path.is_dir() for path in seen))

    def test_invalid_readiness_prevents_changes(self):
        for fault in ("redirect", "unhealthy", "invalid"):
            with self.subTest(fault=fault):
                self.launch("docker", success=False, faults={"start/B": fault})
                self.assertIn("probe B", self.events)
                self.assertEqual(self.actions, [])

    def test_disabled_rpc_blocks_rollout_even_when_healthy(self):
        for mode, prepare in [("docker", ["pull"]), ("systemd", ["stage", "apply"])]:
            with self.subTest(mode=mode):
                # A restarted legacy node may have no named role at all.
                self.launch(mode, success=False, faults={"restart A/A": {"rpc_enabled": False}})
                self.assertEqual(self.actions, [*prepare, "restart A"])

    def test_incompatible_gateway_role_prevents_second_restart(self):
        for mode, prepare in [("docker", ["pull"]), ("systemd", ["stage", "apply"])]:
            with self.subTest(mode=mode):
                # A healthy read-only RPC peer cannot relay withdrawals.
                self.launch(mode, success=False, faults={
                    "restart A/B": {"rpc_enabled": True, "role": "rpc"}})
                self.assertEqual(self.actions, [*prepare, "restart A"])

    def test_invalid_gateway_probe_fields_prevent_staging(self):
        for data in ({"rpc_enabled": "false"}, {"rpc_enabled": 1}, {"rpc_enabled": None},
                     {"rpc_enabled": True, "role": "oracle"}):
            with self.subTest(data=data):
                self.launch("docker", success=False, faults={"start/A": data})
                self.assertEqual(self.actions, [])

    def test_legacy_and_explicit_rpc_exchange_profiles_remain_compatible(self):
        # Earlier health responses omit role. --rpc-exchange can also be
        # applied to named full and archive profiles.
        for mode in ("docker", "systemd"):
            with self.subTest(mode=mode):
                self.launch(mode, faults={
                    "start/A": {"rpc_enabled": True},
                    "start/B": {"rpc_enabled": True, "role": "exchange"},
                    "restart A/A": {"rpc_enabled": True, "role": "full"},
                    "restart B/B": {"rpc_enabled": True, "role": "archive"},
                })
                self.assertEqual(self.actions[-2:], ["restart A", "restart B"])

    def test_peer_loss_during_preparation_prevents_install(self):
        for mode, action in [("docker", "pull"), ("systemd", "stage")]:
            with self.subTest(mode=mode):
                self.launch(mode, success=False, faults={action + "/B": "unhealthy"})
                self.assertEqual(self.actions, [action])

    def test_peer_loss_after_install_prevents_restarts(self):
        self.launch("systemd", success=False, faults={"apply/B": "unhealthy"})
        self.assertEqual(self.actions, ["stage", "apply"])

    def test_a_failed_probe_resets_the_success_streak(self):
        self.launch("docker", faults={"restart A/A/2": "unhealthy"})
        a = self.events.index("restart A")
        b = self.events.index("restart B")
        # One success, one failure, three new successes, then the pair check.
        self.assertEqual(self.events[a + 1:b].count("probe A"), 6)

    def test_recheck_failures_prevent_second_restart_or_success(self):
        for key, fault in [("restart A/B", "unhealthy"), ("restart A/A/4", "old"),
                           ("restart B/A", "old"), ("restart B/B/4", "old")]:
            with self.subTest(key=key):
                self.launch("docker", success=False, faults={key: fault})
                expected = ["pull", "restart A"]
                if key.startswith("restart B"):
                    expected.append("restart B")
                self.assertEqual(self.actions, expected)

    def test_systemd_requires_the_resolved_version_on_the_node(self):
        for tag, fault in [("v1.3.0", "old"), ("latest", "old"), ("latest", "nested")]:
            with self.subTest(tag=tag, fault=fault):
                self.launch("systemd", version=tag, success=False, faults={"restart A/A": fault})
                self.assertEqual(self.actions, ["stage", "apply", "restart A"])
        self.launch("systemd", version="latest")
        self.assertEqual(self.actions, ["stage", "apply", "restart A", "restart B"])

    def test_mismatched_expected_version_stops_before_install(self):
        for tag, actions in [("v1.3.0", []), ("latest", ["stage"])]:
            with self.subTest(tag=tag):
                self.launch("systemd", version=tag, expected="1.3.1", success=False)
                self.assertEqual(self.actions, actions)

    def test_duplicate_gateway_is_rejected_before_preparation(self):
        for duplicate in (dict(service_b="A"), dict(port_b=1)):
            with self.subTest(**duplicate):
                self.launch("systemd", success=False, **duplicate)
                self.assertEqual(self.actions, [])
