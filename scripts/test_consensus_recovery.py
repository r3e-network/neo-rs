#!/usr/bin/env python3
"""Offline, disposable one-validator process recovery test (Python 3.11+).

python -B scripts/test_consensus_recovery.py --binary target/release/neo-node

Only an owned supervisor child with a verified OS handle can be interrupted.
There is no PID, endpoint, profile, wallet or data directory input.
"""

import argparse
import contextlib
import http.client
import json
import os
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path


HOST = "127.0.0.1"


class CannotInject(Exception):
    """This environment cannot establish ownership of the generation."""


def require(condition, message):
    # Retain every guard even under python -O.
    if not condition:
        raise AssertionError(message)


@contextlib.contextmanager
def member_ports():
    # devnet member 1 listens on base + 1, +11 and +21.
    for _ in range(32):
        with contextlib.ExitStack() as stack:
            first = stack.enter_context(socket.socket())
            first.bind((HOST, 0))
            base = first.getsockname()[1] - 1
            if not 1024 <= base <= 65508:
                continue
            try:
                for offset in (11, 21):
                    stack.enter_context(socket.socket()).bind((HOST, base + offset))
            except OSError:
                continue
            yield base
            return
    raise RuntimeError("could not allocate three private member ports")


def initialize(source, root, env, base):
    copy = root / ("neo-node.exe" if os.name == "nt" else "neo-node")
    shutil.copyfile(source, copy)
    copy.chmod(0o700)
    subprocess.run(
        [copy, "devnet", "--nodes", "1", "--base-port", str(base), "--directory", "private",
         "--block-time-ms", "3000", "--init-only"],
        cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, check=True, timeout=90,
    )
    member = root / "private/chain/node-1"
    manifest = json.loads((member.parent / "network.json").read_bytes())
    magic = manifest["magic"]
    cfg = tomllib.loads((member / "node.toml").read_text(encoding="utf-8"))
    net, p2p, rpc = cfg["network"], cfg["p2p"], cfg["rpc"]
    health = cfg["telemetry"]["metrics"]
    require(
        magic not in (0, 0x334F454E, 0x3554334E) and net["network_magic"] == magic
        and net["network_type"] == "private" and net["validators_count"] == 1
        and net["standby_committee"] == manifest["validators"] == [cfg["role_public_key"]]
        and cfg["role"] == "consensus" and cfg["dbft"]["min_sync_peers"] == 0
        and p2p["listen_address"] == rpc["bind_address"] == health["bind_address"] == HOST
        and (p2p["listen_port"], rpc["port"], health["port"]) == (base + 1, base + 11, base + 21)
        and p2p["seed_nodes"] == [] and cfg["fast_sync"]["auto"] is False
        and cfg["storage"]["backend"] == "mdbx" and cfg["storage"]["path"] == "data"
        and cfg["unlock_wallet"]["path"] == "wallet.json",
        "unexpected generated private profile",
    )
    return copy.rename(member / copy.name), magic


def rpc(port, method, *params):
    connection = http.client.HTTPConnection(HOST, port, timeout=2)
    try:
        request = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        connection.request("POST", "/", json.dumps(request), {"Content-Type": "application/json"})
        response = connection.getresponse()
        packet = json.loads(response.read(65536))
        require(response.status == 200 and packet.get("id") == 1 and "result" in packet,
                f"{method} failed on the private chain")
        return packet["result"]
    finally:
        connection.close()


def wait_for_blocks(supervisor, port, magic, journal, minimum):
    deadline = time.monotonic() + 90
    height = None
    while time.monotonic() < deadline:
        require(supervisor.poll() is None, f"supervisor exited with {supervisor.returncode}")
        try:
            require(rpc(port, "getversion")["protocol"]["network"] == magic, "wrong private chain")
            height = rpc(port, "getblockcount") - 1
            if height >= minimum:
                block = rpc(port, "getblockhash", height)
                require(re.fullmatch("0x[0-9a-fA-F]{64}", block), "invalid block hash")
                data = journal.read_bytes()
                if data.endswith(b"\n"):
                    slots = [json.loads(line)["slot"] for line in data.splitlines()]
                    require(all(s["kind"] == "consensus" and s["network_id"] == magic
                                for s in slots), "unexpected watermark domain")
                    # Interrupt between blocks, after the local commit has reached the ledger.
                    if max(s["block_height"] for s in slots) == height and any(
                        s["phase"] == "commit_block" and s["block_height"] == height for s in slots
                    ):
                        return height, block, data
        except (OSError, http.client.HTTPException):
            pass  # Startup, a closing old endpoint or an initial journal open.
        time.sleep(0.2)
    raise AssertionError(f"waiting for block and commit watermark >= {minimum}, last height {height}")


def generation(tmp):
    # The parent creates this private lease after spawning its exact child.
    entries = list(tmp.glob("neo-consensus-*/*.live"))
    if len(entries) != 1:
        raise CannotInject("no unique supervisor generation lease")
    marker = entries[0]
    if not (marker.is_file() and not marker.is_symlink() and not marker.parent.is_symlink()
            and marker.resolve().parent.parent == tmp and re.fullmatch("[1-9][0-9]*", marker.stem)):
        raise CannotInject("unexpected supervisor generation lease")
    return marker


@contextlib.contextmanager
def linux_child(pid, parent, image):
    # pidfd pins the process even if its numeric PID is later reused.
    fd = os.pidfd_open(pid)
    try:
        poller = select.poll()
        poller.register(fd, select.POLLIN)
        proc = Path("/proc") / str(pid)

        def matches():
            status = (proc / "status").read_text(encoding="ascii", errors="replace")
            return (re.search(rf"^PPid:\s*{parent}$", status, re.MULTILINE)
                    and (proc / "exe").samefile(image) and (proc / "cwd").samefile(image.parent))

        yield matches, lambda: bool(poller.poll(0)), lambda: signal.pidfd_send_signal(fd, signal.SIGKILL)
    finally:
        os.close(fd)


@contextlib.contextmanager
def windows_child(pid, parent, image):
    import ctypes as c
    from ctypes import wintypes as w

    kernel = c.WinDLL("kernel32", use_last_error=True)
    query = c.WinDLL("ntdll").NtQueryInformationProcess
    query.argtypes = [w.HANDLE, w.ULONG, w.LPVOID, w.ULONG, w.LPVOID]
    query.restype = w.LONG
    kernel.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
    kernel.OpenProcess.restype = w.HANDLE
    kernel.QueryFullProcessImageNameW.argtypes = [w.HANDLE, w.DWORD, w.LPWSTR, c.POINTER(w.DWORD)]
    kernel.WaitForSingleObject.argtypes = [w.HANDLE, w.DWORD]
    kernel.TerminateProcess.argtypes = [w.HANDLE, w.UINT]
    kernel.CloseHandle.argtypes = [w.HANDLE]
    # SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE.
    handle = kernel.OpenProcess(0x101001, False, pid)
    if not handle:
        raise CannotInject("cannot pin the private Windows child")
    try:
        def matches():
            # PROCESS_BASIC_INFORMATION ends in UniqueProcessId and InheritedFromUniqueProcessId.
            info = (c.c_size_t * 6)()
            buf, size = c.create_unicode_buffer(32768), w.DWORD(32768)
            return (query(handle, 0, info, c.sizeof(info), None) == 0
                    and info[4] == pid and info[5] == parent
                    and kernel.QueryFullProcessImageNameW(handle, 0, buf, c.byref(size))
                    and Path(buf.value).parent.samefile(image.parent)
                    and Path(buf.value).samefile(image))

        def exited():
            code = kernel.WaitForSingleObject(handle, 0)
            if code not in (0, 258):  # WAIT_OBJECT_0 or WAIT_TIMEOUT
                raise CannotInject("cannot verify child lifetime")
            return code == 0

        def interrupt():
            require(kernel.TerminateProcess(handle, 1), "failed to interrupt the private Windows child")

        yield matches, exited, interrupt
    finally:
        kernel.CloseHandle(handle)


@contextlib.contextmanager
def owned_child(supervisor, tmp, marker, image):
    pid = int(marker.stem)
    if pid in (1, os.getpid(), supervisor.pid) or supervisor.poll() is not None:
        raise CannotInject("not a live child of this test supervisor")
    reference = windows_child if os.name == "nt" else linux_child
    with reference(pid, supervisor.pid, image) as (matches, exited, interrupt):
        if (not matches() or exited() or generation(tmp) != marker
                or supervisor.poll() is not None):
            raise CannotInject("child ownership could not be established")
        yield interrupt, exited


def exercise(supervisor, tmp, image, port, magic):
    journal = image.parent / "data" / f"consensus-watermark-{magic:08x}.jsonl"
    first, block, prefix = wait_for_blocks(supervisor, port, magic, journal, 2)
    injected = False
    try:
        original = generation(tmp)
        with owned_child(supervisor, tmp, original, image) as (interrupt, exited):
            interrupt()
            injected = True
            deadline = time.monotonic() + 15
            while not exited() and time.monotonic() < deadline:
                time.sleep(0.05)
            require(exited(), "original validator did not exit")
    except (OSError, CannotInject) as error:
        if injected:
            raise AssertionError("could not confirm original validator exit") from error
        if isinstance(error, CannotInject):
            raise
        raise CannotInject("stable process ownership or signalling unavailable") from error

    recovered, _, current = wait_for_blocks(supervisor, port, magic, journal, first + 2)
    require(current.startswith(prefix), "previous signed slots changed across recovery")
    require(rpc(port, "getblockhash", first) == block, "restarted ledger lost the old block")
    try:
        replacement = generation(tmp)
        require(replacement.parent != original.parent, "no fresh child generation")
        with owned_child(supervisor, tmp, replacement, image) as (_, exited):
            supervisor.stdin.close()
            deadline = time.monotonic() + 120
            while supervisor.poll() is None and time.monotonic() < deadline:
                require(all(p == replacement for p in tmp.glob("neo-consensus-*/*.live")),
                        "supervisor spawned another child after EOF")
                time.sleep(0.1)
            require(supervisor.poll() == 0 and exited(), "EOF did not stop both processes cleanly")
        require(not list(tmp.glob("neo-consensus-*/*.live")), "generation lease survived EOF")
    except CannotInject as error:
        raise AssertionError("could not verify replacement after interruption") from error
    print(f"PASS private consensus H{first} -> H{recovered}, same chain and watermark, clean EOF")


def startup_failure_checks(image, tmp, env):
    # Use an invalid disposable profile. No ports, ledger or wallet are needed.
    bad = tmp / "invalid.toml"
    bad.write_text("[network\n", encoding="utf-8")

    def start(budget, *extra):
        return subprocess.run(
            [image, "--role", "consensus", "--no-fast-sync", "--config", bad,
             "--supervise", "--max-crash-restarts", str(budget), *extra],
            cwd=tmp, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, timeout=30, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )

    results = []
    for budget in (0, 1):
        attempt = start(budget)
        retries = attempt.stdout.count(b"entering crash-recovery backoff")
        require(retries == budget and b"crash-loop circuit breaker tripped" in attempt.stdout,
                f"expected exactly {budget} supervised retries, observed {retries}")
        results.append(attempt.returncode)
    preflight = start(0, "--check-config")
    watched = b"watchdog started" in preflight.stdout
    require(results == [78, 78] and not watched and preflight.returncode != 0,
            f"expected terminal exit 78 after retry budgets, got {results}, "
            f"preflight supervised={watched}, exit={preflight.returncode}")
    print("PASS startup retry budgets 0/1 stop with 78, configuration check runs only once")


def run(source, root):
    tmp = root / "tmp"
    tmp.mkdir()
    keep = ("PATH", "SystemRoot", "WINDIR", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH")
    env = {key: os.environ[key] for key in keep if key in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), TMP=str(tmp), TEMP=str(tmp), TMPDIR=str(tmp),
               RAYON_NUM_THREADS="2")
    with member_ports() as base:
        image, magic = initialize(source, root, env, base)
    startup_failure_checks(image, tmp, env)
    args = [image, "--role", "consensus", "--config", "node.toml", "--supervise",
            "--stop-on-eof", "--wallet-password-file", "wallet.password", "--no-fast-sync"]
    with (root / "supervisor.log").open("wb") as log:
        supervisor = subprocess.Popen(
            args, cwd=image.parent, env=env, stdin=subprocess.PIPE, stdout=log,
            stderr=subprocess.STDOUT, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        try:
            exercise(supervisor, tmp, image, base + 11, magic)
        finally:
            supervisor.stdin.close()
            try:
                supervisor.wait(timeout=125)
            except subprocess.TimeoutExpired:
                supervisor.kill()  # The Popen object created above, never a PID lookup.
                supervisor.wait(timeout=10)
                raise AssertionError("supervisor did not drain after EOF") from None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--require-injection", action="store_true", help="fail instead of skipping")
    args = parser.parse_args()
    source = args.binary.resolve(strict=True)
    try:
        if os.name != "nt" and not (sys.platform == "linux" and hasattr(os, "pidfd_open")
                                    and hasattr(signal, "pidfd_send_signal")):
            raise CannotInject("need Linux pidfd or Windows process handles")
        with tempfile.TemporaryDirectory(prefix="neo-recovery-") as folder:
            run(source, Path(folder).resolve())
    except CannotInject as error:
        if args.require_injection:
            raise SystemExit(f"FAIL {error}") from None
        print(f"SKIP {error}")


if __name__ == "__main__":
    main()
