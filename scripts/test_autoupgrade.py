#!/usr/bin/env python3
"""Exercise offline upgrade priority, duplicate plans and Linux supervisor rollback.

Usage: python -B scripts/test_autoupgrade.py --binary target/release/neo-node
No release server is needed. All scenarios can run in a network-disabled container.
"""

import argparse
import contextlib
import filecmp
import hashlib
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


PROFILE = """\
role = "dev"
[network]
network_magic = 99102612
[rpc]
enabled = false
[p2p]
listen_address = "127.0.0.1"
min_desired_connections = 0
seed_nodes = []
[fast_sync]
auto = false
[storage]
backend = "memory"
"""

# Stage probes --version. Only the live canary should reach the exit-78 branch.
CANARY = """\
#!/bin/sh
if [ "$1" = "--version" ]; then
    echo 'neo-node 0.0.0-canary'
    exit 0
fi
echo "$NEO_SUPERVISED_CHILD" >> canary-runs
if [ -f block-rollback ]; then
    mkdir upgrades/upgrade-state.json.tmp || exit 79
fi
exit 78
"""


def live(port):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        connection.request("GET", "/live")
        response = connection.getresponse()
        data = json.loads(response.read())
        return response.status == 200 and data["live"] and not data["draining"]
    except (OSError, http.client.HTTPException):
        return False
    finally:
        connection.close()


def receive(sock, events):
    if sock is None:
        return
    while True:
        try:
            events.extend(sock.recv(4096).decode("ascii", "replace").splitlines())
        except BlockingIOError:
            return


class Fixture:
    def __init__(self, source, work):
        self.source = source
        self.work = work
        self.upgrades = work / "upgrades"
        self.node = work / ("neo-node.exe" if os.name == "nt" else "neo-node")
        shutil.copyfile(source, self.node)
        self.node.chmod(0o700)
        (work / "node.toml").write_text(PROFILE, encoding="ascii")
        # Do not inherit deployment options, credentials or host notification sockets.
        keep = ("PATH", "SystemRoot", "WINDIR", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH")
        self.env = {key: os.environ[key] for key in keep if key in os.environ}
        for key in ("HOME", "USERPROFILE", "TMP", "TEMP", "TMPDIR"):
            self.env[key] = str(work)
        with socket.socket() as health, socket.socket() as p2p:
            health.bind(("127.0.0.1", 0))
            p2p.bind(("127.0.0.1", 0))
            self.health = health.getsockname()[1]
            self.p2p = p2p.getsockname()[1]

    def upgrade(self, action, *args):
        return subprocess.run(
            [self.node, "upgrade", action, "--upgrade-dir", "upgrades", *args],
            cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, timeout=60, check=True,
        ).stdout

    def status(self):
        return json.loads(self.upgrade("status", "--json"))

    @contextlib.contextmanager
    def supervisor(self, mode, notify, *options, expected_exit=0):
        args = [self.node, mode, "--upgrade-dir", "upgrades", "--stop-on-eof",
                "--config", "node.toml", "--no-fast-sync", "--listen-port", str(self.p2p),
                "--health-bind", "127.0.0.1", "--health-port", str(self.health), *options]
        env = self.env.copy()
        if notify is not None:
            env.update(NOTIFY_SOCKET=notify.getsockname(), WATCHDOG_USEC="1000000")
            # exec preserves $$ as the outer supervisor's PID across child swaps.
            args = ["/bin/sh", "-c", 'export WATCHDOG_PID=$$; exec "$@"', "watch", *args]
        events = []
        log = self.work / "supervisor.log"
        with log.open("wb") as output:
            proc = subprocess.Popen(
                args, cwd=self.work, env=env, stdin=subprocess.PIPE,
                stdout=output, stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
            )
            try:
                yield proc, events
            finally:
                proc.stdin.close()
                deadline = time.monotonic() + 60
                while proc.poll() is None:
                    # Keep the small Unix datagram queue draining during shutdown.
                    receive(notify, events)
                    if time.monotonic() > deadline:
                        if os.name == "posix":
                            os.killpg(proc.pid, signal.SIGKILL)  # Our isolated process group.
                        else:
                            proc.kill()
                        proc.wait(timeout=5)
                        raise AssertionError("supervisor failed to exit")
                    time.sleep(0.1)
                if proc.returncode != expected_exit:
                    print(log.read_bytes()[-3000:].decode(errors="replace"), file=sys.stderr)
        assert proc.returncode == expected_exit, f"supervisor exited with {proc.returncode}, expected {expected_exit}"
        receive(notify, events)
        assert not list(self.upgrades.glob(".auto-*")), "automatic handoff leaked"
        assert not list(self.work.glob(".neo-recovery-*")), "recovery image leaked"

    @contextlib.contextmanager
    def running(self, mode, notify=None, *, expected_ready=2):
        with self.supervisor(mode, notify) as (proc, events):
            deadline = time.monotonic() + 90
            saw_live = saw_ready = False
            while proc.poll() is None and time.monotonic() < deadline:
                receive(notify, events)
                assert "STOPPING=1" not in events, "service stopped during internal swap"
                if mode == "--autoupgrade":
                    ready = (self.upgrades / "autoupgrade-status.json").is_file()
                else:
                    ready = not (self.upgrades / "upgrade-plan.json").exists()
                    if notify is not None:
                        ready &= events.count("READY=1") >= expected_ready and "WATCHDOG=1" in events
                # Observe health independently: the supervisor can be live
                # before the first check, or die during a canary swap.
                healthy = live(self.health)
                saw_live |= healthy
                saw_ready |= ready
                if ready and healthy:
                    break
                time.sleep(0.1)
            else:
                log = self.work / "supervisor.log"
                print(log.read_bytes()[-3000:].decode(errors="replace"), file=sys.stderr)
                raise AssertionError(
                    f"{mode} startup timeout or exit={proc.poll()}, ever_live={saw_live}, "
                    f"ever_ready={saw_ready}, notifications={events[-10:]}"
                )
            yield events
            receive(notify, events)
            assert "STOPPING=1" not in events, "service stopped before EOF"
            assert proc.poll() is None, "supervisor exited before EOF"
        if notify is not None:
            assert events.count("READY=1") == expected_ready and "WATCHDOG=1" in events, events
            for line in events:
                assert re.fullmatch(
                    r"(READY|WATCHDOG|STOPPING)=1|STATUS=.+|EXTEND_TIMEOUT_USEC=[0-9]+", line
                ), f"unexpected service notification {line!r}"


def manual_priority(fixture):
    fixture.upgrade("stage", "--binary", fixture.node, "--apply-at-height", "12345")
    initial = fixture.status()
    plan = initial["staged_plan"]
    assert plan["apply_at_height"] == 12345 and initial["autoupgrade"] is None
    with fixture.running("--autoupgrade"):
        # The manual-plan branch returns before the release HTTP client is built.
        status = fixture.status()
        check = status["autoupgrade"]
        assert check["result"] == "manual_plan" and check["latest_version"] is None
        assert status["staged_plan"] == plan and status["state"] == initial["state"]
        handoff, = fixture.upgrades.glob(".auto-*")
        assert not list(handoff.iterdir()), "unexpected automatic candidate"
    assert fixture.status()["staged_plan"] == plan
    return "--autoupgrade deferred to the manual height plan and cleaned up on EOF"


def duplicate_plan(fixture):
    # Apply to a separate temporary installation to create a real rollback
    # record. The previous file is just a marker and is never executed.
    installation = fixture.work / ("installed" + fixture.node.suffix)
    previous = b"previous installation"
    installation.write_bytes(previous)
    fixture.upgrade("stage", "--binary", fixture.node)
    fixture.upgrade("apply", "--install-path", installation)
    fixture.node = installation
    fixture.upgrade("stage", "--binary", installation, "--apply-at-height", "0")
    initial = fixture.status()
    assert initial["staged_plan"]["apply_at_height"] == 0
    state = initial["state"]
    assert initial["staged_plan"]["sha256"] == state["active_sha256"]
    backup = Path(state["previous_binary"])
    assert backup.read_bytes() == previous

    notifications = (socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
                     if sys.platform == "linux" else contextlib.nullcontext())
    with notifications as notify:
        if notify is not None:
            notify.bind(str(fixture.work / "notify.sock"))
            notify.setblocking(False)
        # Never enable release checks after the manual plan disappears.
        with fixture.running("--supervise", notify, expected_ready=1) as events:
            status = fixture.status()
            assert status["staged_plan"] is None and status["autoupgrade"] is None
            assert status["state"] == state
    if notify is not None:
        assert "STATUS=Applying node upgrade" not in events, events
    else:
        log = (fixture.work / "supervisor.log").read_bytes()
        assert log.count(b"node running, press Ctrl+C to stop") == 1, "child restarted"
        assert b"beginning graceful drain and live swap" not in log
    assert backup.read_bytes() == previous and fixture.status()["state"] == state
    return "--supervise consumed a duplicate height-zero plan without draining or restarting"


def stage_canary(fixture):
    candidate = fixture.work / "canary"
    candidate.write_text(CANARY, encoding="ascii")
    candidate.chmod(0o700)
    fixture.upgrade("stage", "--binary", candidate)


def stop_during_upgrade(fixture):
    stage_canary(fixture)
    initial = fixture.status()
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.bind(str(fixture.work / "notify.sock"))
        notify.setblocking(False)
        with fixture.supervisor(
            "--supervise", notify, "--shutdown-drain-secs", "15"
        ) as (proc, events):
            deadline = time.monotonic() + 60
            while proc.poll() is None and time.monotonic() < deadline:
                receive(notify, events)
                if "STATUS=Applying node upgrade" in events:
                    # Only the draining child can acknowledge this plan. Until
                    # the supervisor applies it, no other field should change.
                    acknowledged = fixture.status()["staged_plan"]
                    pid = acknowledged["trigger_pid"]
                    assert pid > 0 and pid != proc.pid
                    assert acknowledged == {**initial["staged_plan"], "trigger_pid": pid}
                    # KillMode=mixed signals only the parent. Keep stdin open
                    # until it exits so EOF cannot satisfy the stop request.
                    proc.terminate()
                    break
                time.sleep(0.05)
            else:
                raise AssertionError(f"upgrade did not enter drain: {events[-10:]}")
            deadline = time.monotonic() + 45
            while proc.poll() is None and time.monotonic() < deadline:
                receive(notify, events)
                time.sleep(0.05)
            assert proc.poll() is not None, "supervisor did not stop on SIGTERM"
    assert events.count("READY=1") == 1, events
    assert not (fixture.work / "canary-runs").exists()
    final = fixture.status()
    assert final["state"] == initial["state"]
    assert final["staged_plan"] == acknowledged
    return "SIGTERM during upgrade drain stopped cleanly and preserved the pending plan"


def canary_rollback(fixture):
    stage_canary(fixture)
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.bind(str(fixture.work / "notify.sock"))
        notify.setblocking(False)
        # A manual swap and its rollback must not opt in to release checks.
        with fixture.running("--supervise", notify) as events:
            statuses = [line for line in events if line.startswith("STATUS=")]
            assert statuses[-2:] == ["STATUS=Applying node upgrade", "STATUS=Node running"], events
            assert (fixture.work / "canary-runs").read_text() == "1\n"
            assert not list(fixture.upgrades.glob(".auto-*"))
    status = fixture.status()
    assert status["staged_plan"] is None and status["autoupgrade"] is None
    state = status["state"]
    assert state["last_rollback_from_version"] == "0.0.0-canary"
    assert "78" in state["last_rollback_reason"]
    assert state["active_sha256"] == state["previous_sha256"]
    return "--supervise rolled back exit 78 and retained service notifications"


def failed_canary_rollback(fixture):
    original = hashlib.sha256()
    with fixture.source.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            original.update(chunk)
    stage_canary(fixture)
    staged = fixture.status()["staged_plan"]
    # Only the installed canary creates the blocker, after the swap has committed.
    (fixture.work / "block-rollback").touch()
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
        notify.bind(str(fixture.work / "notify.sock"))
        notify.setblocking(False)
        with fixture.supervisor("--supervise", notify, expected_exit=78) as (proc, events):
            deadline = time.monotonic() + 90
            while proc.poll() is None and time.monotonic() < deadline:
                receive(notify, events)
                time.sleep(0.05)
            assert proc.poll() is not None, "supervisor did not stop after failed rollback"
    assert (fixture.work / "canary-runs").read_text() == "1\n"
    assert events.count("READY=1") == 1 and "STATUS=Applying node upgrade" in events, events
    assert events.index("READY=1") < events.index("STATUS=Applying node upgrade"), events
    state = json.loads((fixture.upgrades / "upgrade-state.json").read_bytes())
    assert not state.get("last_rollback_at_ms")
    assert state["active_sha256"] == staged["sha256"]
    assert filecmp.cmp(fixture.node, fixture.work / "canary", shallow=False)
    assert state["previous_sha256"] == original.hexdigest()
    backup = Path(state["previous_binary"])
    assert backup.parent == fixture.upgrades / "backups"
    assert filecmp.cmp(backup, fixture.source, shallow=False)

    # The failed candidate is still installed. Recover from the stopped state
    # using a separate management binary and only the original installation.
    (fixture.upgrades / "upgrade-state.json.tmp").rmdir()
    subprocess.run(
        [fixture.source, "upgrade", "rollback", "--upgrade-dir", fixture.upgrades,
         "--install-path", fixture.node], cwd=fixture.work, env=fixture.env,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, check=True, timeout=60,
    )
    assert filecmp.cmp(fixture.node, fixture.source, shallow=False)
    assert fixture.status()["state"]["active_sha256"] == original.hexdigest()
    log = (fixture.work / "supervisor.log").read_bytes()
    assert b"automatic canary rollback failed" in log, "rollback failure was not reported"
    assert b"supervised child exited cleanly" not in log, "rollback failure reported as a clean exit"
    return "failed rollback preserved exit 78 and the backup for offline manual recovery"


def expired_canary(fixture):
    # The first child survives its probation, then asks to apply a cancelled
    # plan. Its next run fails. Do not roll back a version that already passed.
    candidate = fixture.work / "accepted"
    candidate.write_text("""\
#!/bin/sh
if [ "$1" = "--version" ]; then
    echo 'neo-node 0.0.0-accepted'
    exit 0
fi
if [ ! -f passed ]; then
    touch passed
    sleep 2
    # A successful child can run indefinitely. Its recovery file should
    # retire at probation expiry, before this process asks for another swap.
    for dir in .neo-recovery-*; do
        tries=0
        while [ -d "$dir" ] && [ "$tries" -lt 100 ]; do
            sleep 0.1
            tries=$((tries+1))
        done
        [ ! -d "$dir" ] || exit 79
    done
    touch retired
    exit 75
fi
exit 78
""", encoding="ascii")
    candidate.chmod(0o700)
    fixture.upgrade("stage", "--binary", candidate)
    cmd = [fixture.node, "--supervise", "--upgrade-dir", "upgrades", "--stop-on-eof",
           "--config", "node.toml", "--no-fast-sync", "--listen-port", str(fixture.p2p)]
    state_path = fixture.upgrades / "upgrade-state.json"
    env = dict(fixture.env, NEO_UPGRADE_CANARY_SECS="1")
    with (fixture.work / "supervisor.log").open("wb") as output, subprocess.Popen(
        cmd, cwd=fixture.work, env=env, stdin=subprocess.PIPE, stdout=output,
        stderr=subprocess.STDOUT, start_new_session=True,
    ) as proc:
        try:
            deadline = time.monotonic() + 60
            while proc.poll() is None and time.monotonic() < deadline:
                if state_path.exists() and json.loads(state_path.read_bytes()).get("last_rollback_at_ms"):
                    raise AssertionError("cancelled plan rearmed an expired canary")
                time.sleep(0.1)
            assert proc.poll() == 78, "expected a permanent config failure"
        finally:
            proc.stdin.close()
            try:
                proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait(timeout=5)
                raise
    assert (fixture.work / "passed").is_file() and (fixture.work / "retired").is_file()
    assert filecmp.cmp(fixture.node, candidate, shallow=False)
    assert not json.loads(state_path.read_bytes()).get("last_rollback_at_ms")
    # Restore the temporary copy via a separate management executable.
    subprocess.run(
        [fixture.source, "upgrade", "rollback", "--upgrade-dir", "upgrades",
         "--install-path", fixture.node], cwd=fixture.work, env=fixture.env,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, check=True, timeout=60,
    )
    return "cancelled plan did not rearm an expired canary"


def main():
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    source = parser.parse_args().binary.resolve(strict=True)
    cases = [manual_priority, duplicate_plan]
    if sys.platform == "linux":
        cases.extend([stop_during_upgrade, canary_rollback, expired_canary, failed_canary_rollback])
    for case in cases:
        with tempfile.TemporaryDirectory(prefix="neo-upgrade-") as root:
            fixture = Fixture(source, Path(root).resolve())
            result = case(fixture)
            assert filecmp.cmp(source, fixture.node, shallow=False), "node was not restored"
        print("PASS", result, flush=True)


if __name__ == "__main__":
    main()
