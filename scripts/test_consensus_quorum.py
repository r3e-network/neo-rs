#!/usr/bin/env python3
"""Run a disposable 4 -> 3 -> 2 -> 3 -> 4 validator exercise (Python 3.11+).

python -B scripts/test_consensus_quorum.py --binary target/release/neo-node

Add --prepared-minority to require a view-0 proposal by a surviving validator
and two preparations and two change-view votes before rejoining seat 1.
Requires mdbx, admin and mcp. Only normal EOF stops are used. The four
independent validators have no devnet launcher maintaining their connections.
"""

import argparse
import contextlib
import http.client
import json
import os
import re
import secrets
import socket
import subprocess
import tempfile
import time
import tomllib
from pathlib import Path

if __package__:
    from .agent_monitor import (
        Agent, CONSENSUS, MAX_AGE_MS, project_recovery, round_observation, round_stale, sample_status,
    )
else:
    from agent_monitor import (
        Agent, CONSENSUS, MAX_AGE_MS, project_recovery, round_observation, round_stale, sample_status,
    )


HOST = "127.0.0.1"
SEATS = (1, 2, 3, 4)
OBSERVERS = (3, 4)  # These validators stay running throughout the exercise.
MIN_PEERS = 2
QUIET_SECONDS = 8


def require(ok, message):
    if not ok:
        raise AssertionError(message)


def free_base():
    offsets = [n + i for n in (0, 10, 20) for i in SEATS] + [30 + i for i in OBSERVERS]
    for _ in range(64):
        base = 25000 + secrets.randbelow(20000)
        try:
            with contextlib.ExitStack() as stack:
                for offset in offsets:
                    stack.enter_context(socket.socket()).bind((HOST, base + offset))
                return base
        except OSError:
            continue
    raise RuntimeError("no free loopback port range")


class Network:
    def __init__(self, binary, root):
        self.binary = binary
        self.base = free_base()
        self.processes = {}
        self.agents = {}
        self.prefix = {}
        self.checkpoints = {}
        self.last = {}
        keep = ("PATH", "SystemRoot", "WINDIR", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH")
        self.env = {key: os.environ[key] for key in keep if key in os.environ}
        self.env.update(HOME=str(root), USERPROFILE=str(root), TMP=str(root), TEMP=str(root),
                        TMPDIR=str(root), RAYON_NUM_THREADS="2", TOKIO_WORKER_THREADS="2")
        subprocess.run(
            [binary, "devnet", "--nodes", "4", "--base-port", str(self.base),
             "--block-time-ms", "2000", "--directory", ".", "--init-only"],
            cwd=root, env=self.env, capture_output=True, stdin=subprocess.DEVNULL,
            timeout=120, check=True,
        )
        self.chain = root / "chain"
        manifest = json.loads((self.chain / "network.json").read_bytes())
        self.magic = manifest["magic"]
        keys = manifest["validators"]
        require(self.magic not in (0, 0x334F454E, 0x3554334E) and len(set(keys)) == len(keys) == 4,
                "unexpected private chain")
        for i in SEATS:
            member = self.path(i)
            cfg = tomllib.loads((member / "node.toml").read_text(encoding="utf-8"))
            net, p2p, rpc = cfg["network"], cfg["p2p"], cfg["rpc"]
            health = cfg["telemetry"]["metrics"]
            require(
                net["network_type"] == "private" and net["network_magic"] == self.magic
                and net["validators_count"] == 4 and net["standby_committee"] == keys
                and cfg["role_public_key"] == keys[i - 1] and cfg["role"] == "consensus"
                and cfg["dbft"]["min_sync_peers"] == MIN_PEERS
                and p2p["listen_address"] == rpc["bind_address"] == health["bind_address"] == HOST
                and (p2p["listen_port"], rpc["port"], health["port"])
                == (self.base + i, self.base + 10 + i, self.base + 20 + i)
                and p2p["seed_nodes"] == [f"{HOST}:{self.base + j}" for j in SEATS if j != i]
                and cfg["storage"]["backend"] == "mdbx" and cfg["storage"]["path"] == "data"
                and cfg["fast_sync"]["auto"] is False and cfg["unlock_wallet"]["path"] == "wallet.json",
                f"unexpected generated configuration for node {i}",
            )
            if i in OBSERVERS:
                token = secrets.token_hex(32)
                path = member / "read.token"
                path.write_text(token, encoding="ascii")
                path.chmod(0o600)
                self.agents[i] = Agent(self.base + 30 + i, token)

    def path(self, i):
        return self.chain / f"node-{i}"

    def start(self, i):
        require(i not in self.processes, "validator must exit before restarting")
        args = [self.binary, "--role", "consensus", "--config", "node.toml", "--no-fast-sync",
                "--wallet-password-file", "wallet.password", "--stop-on-eof"]
        if i in self.agents:
            args += ["--agent", "--agent-port", str(self.agents[i].port),
                     "--agent-token-file", "read.token"]
        with (self.path(i) / "node.log").open("ab") as output:
            self.processes[i] = subprocess.Popen(
                args, cwd=self.path(i), env=self.env, stdin=subprocess.PIPE,
                stdout=output, stderr=subprocess.STDOUT,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )

    def stop(self, *ids):
        for i in ids:
            self.processes[i].stdin.close()
        errors = []
        for i in ids:
            child = self.processes.pop(i)
            try:
                if child.wait(timeout=125):
                    errors.append((i, child.returncode))
            except subprocess.TimeoutExpired:
                child.kill()  # Only our direct child after its full drain window.
                child.wait(timeout=10)
                errors.append((i, "timeout"))
        require(not errors, f"unclean EOF stop: {errors}")

    def rpc(self, i, method, *params):
        conn = http.client.HTTPConnection(HOST, self.base + 10 + i, timeout=2)
        try:
            body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
            conn.request("POST", "/", json.dumps(body), {"Content-Type": "application/json"})
            response = conn.getresponse()
            packet = json.loads(response.read(65536))
            require(response.status == 200 and packet.get("id") == 1 and "result" in packet,
                    f"node {i} failed {method}")
            return packet["result"]
        finally:
            conn.close()

    def journal(self, i):
        path = self.path(i) / "data" / f"consensus-watermark-{self.magic:08x}.jsonl"
        raw = path.read_bytes()
        require(raw.startswith(self.prefix.get(i, b"")), f"node {i} lost prior signed slots")
        return raw

    def slots(self, i):
        raw = self.journal(i)
        if not raw.endswith(b"\n"):
            return []
        slots = [json.loads(line)["slot"] for line in raw.splitlines()]
        require(all(s["kind"] == "consensus" and s["network_id"] == self.magic for s in slots),
                f"unexpected watermark domain on node {i}")
        return slots

    def committed_between(self, i, after, height):
        return any(s["phase"] == "commit_block" and after < s["block_height"] <= height
                   for s in self.slots(i))

    def wait(self, phase, probe, timeout=150):
        start = time.monotonic()
        deadline, report = start + timeout, start + 15
        while time.monotonic() < deadline:
            for i, proc in self.processes.items():
                require(proc.poll() is None, f"node {i} exited during {phase}: {proc.returncode}")
            try:
                result = probe()
                if result is not None:
                    return result
            except (OSError, http.client.HTTPException):
                pass  # Nodes can bind the RPC and Agent listeners at different times.
            if time.monotonic() >= report:
                print(f"WAIT {phase}, last samples {self.last}", flush=True)
                report = time.monotonic() + 15
            time.sleep(0.5)
        raise TimeoutError(f"{phase}, last samples {self.last}")

    def observers(self):
        reports = {i: self.agents[i].read(CONSENSUS) for i in OBSERVERS}
        now = time.time_ns() // 1_000_000
        valid = True
        for i, row in reports.items():
            require(row["network_magic"] == self.magic, f"wrong Agent network on {i}")
            sample = {"sample_status": sample_status(row, now)}
            project_recovery(sample, row)
            watch = sample.get("consensus_recovery")
            height = row["current_height"]
            role = row.get("role_status") or {}
            progress = row.get("consensus")
            row["round"] = None
            if (progress and sample["sample_status"] == "fresh"
                    and not round_stale(progress, row["observed_at_unix_ms"], now)):
                row["round"] = round_observation(progress, height)
            self.last[i] = dict(height=height, peers=row["peer_count"], state=row["dbft_state"],
                                sample=sample["sample_status"], watch=watch, round=row["round"])
            if not watch:
                valid = False
                continue
            require(watch["enabled"] and watch["restarts"] == 0,
                    f"node {i} watchdog disabled or actor restarted")
            age = watch["heartbeat_age_ms"]
            if (age is None or age + now - row["observed_at_unix_ms"] > MAX_AGE_MS
                    or watch["height"] != height or row["header_lag"] or row["fast_sync"]
                    or row["dbft_state"] != "validating" or not role.get("dbft_running")
                    or role.get("signing_height") != height + 1):
                valid = False
            row["watch"] = watch
        return reports if valid else None

    def heights(self):
        heights = {}
        for i in self.processes:
            require(self.rpc(i, "getversion")["protocol"]["network"] == self.magic,
                    f"wrong RPC network on {i}")
            heights[i] = self.rpc(i, "getblockcount") - 1
        self.last["heights"] = heights
        return heights

    @staticmethod
    def pending_primary(rows, height):
        # Member directory numbers do not determine the sorted dBFT indices.
        # Select only a fresh H+1 view 0 before any proposal is in flight.
        rounds = [rows[i]["round"] for i in OBSERVERS]
        if any(not p or p["height"] != height + 1 or p["view"] != 0 or p["quorum"] != 3
               or p["seat"] not in range(4) or p["primary"] != (height + 1) % 4
               or p["proposal_received"] or p["preparations"] or p["height_commits"]
               or p["change_view_votes"] for p in rounds):
            return None
        require(rounds[0]["seat"] != rounds[1]["seat"], "duplicate surviving dBFT seat")
        return next((i for i, p in zip(OBSERVERS, rounds) if p["seat"] == p["primary"]), None)

    def advance(self, after, signing, *, select_primary=False):
        def probe():
            # Refresh both round snapshots even when no new block has arrived.
            samples = self.observers()
            heights = self.heights()
            height = min(heights.values())
            if height < after + 2 or any(self.rpc(i, "getconnectioncount") < MIN_PEERS
                                         for i in self.processes):
                return None
            if not samples or any(r["watch"]["state"] != "healthy" or r["peer_count"] < MIN_PEERS
                                  for r in samples.values()):
                return None
            if select_primary and (max(heights.values()) != height
                                   or self.pending_primary(samples, height) is None):
                return None
            if not all(self.committed_between(i, height - 1 if select_primary else after, height)
                       for i in signing):
                return None
            hashes = {self.rpc(i, "getblockhash", height) for i in heights}
            require(len(hashes) == 1, f"members disagree at height {height}")
            block = hashes.pop()
            require(re.fullmatch("0x[0-9a-fA-F]{64}", block), "malformed block hash")
            for old, expected in self.checkpoints.items():
                require(all(self.rpc(i, "getblockhash", old) == expected for i in heights),
                        f"members lost checkpoint {old}")
            self.checkpoints[height] = block
            print(f"PASS {len(heights)}/4 validators advanced to common H{height}", flush=True)
            return height, samples

        return self.wait(f"waiting for {len(self.processes)} validators after H{after}", probe)

    def prepared_minority(self, rows, before, height, primary):
        # Check both observers independently. Two matching preparations on
        # each side demonstrate receipt, while the slots show who sent what.
        for i in OBSERVERS:
            p = rows[i]["round"]
            if (not p or p["height"] != height + 1 or p["view"] != 0 or p["quorum"] != 3
                    or p["seat"] != before[i]["round"]["seat"]
                    or p["primary"] != before[primary]["round"]["seat"]
                    or not p["proposal_received"] or p["proposal_rejected"]
                    or p["missing_transactions"] != 0 or p["preparations"] != 2
                    or p["height_commits"] != 0 or p["requested_view"] != 1
                    or p["change_view_votes"] != 2 or not p["waiting_for_view"]):
                return False
            expected = "prepare_request" if i == primary else "prepare_response"
            if not any(s["block_height"] == height + 1 and s["view_number"] == 0
                       and s["phase"] == expected for s in self.slots(i)):
                return False
        return True

    def below_quorum(self, before, target=None):
        # Wait out disconnect propagation and any already assembled block. Only
        # compare independent live observations once both peers have settled.
        anchor = last = first_height = None

        def probe():
            nonlocal anchor, last, first_height
            rows = self.observers()
            if not rows or any(rows[i]["peer_count"] != 1 or self.rpc(i, "getconnectioncount") != 1
                               for i in OBSERVERS):
                return None
            heights = {r["current_height"] for r in rows.values()}
            if len(heights) != 1:
                return None
            height = heights.pop()
            if target:
                require(height == target[0], f"target H{target[0]} overtaken during EOF at H{height}")
            hashes = {r["tip_hash"] for r in rows.values()}
            require(len(hashes) == 1, f"minority disagreed at H{height}")
            tip = (height, hashes.pop())
            if first_height is None:
                first_height = height
            require(first_height <= height <= first_height + 1, "minority advanced beyond in-flight block")
            now = time.monotonic()
            requests = tuple(r["watch"]["recovery_requests"] for r in rows.values())
            if anchor is None or tip != anchor[0] or now - last > MAX_AGE_MS / 1000:
                anchor = (tip, now, requests)
            last = now
            require(requests == anchor[2], "dBFT recovery broadcast without enough peers")
            if now - anchor[1] < QUIET_SECONDS or any(
                rows[i]["watch"]["peer_retries"] <= before[i]["watch"]["peer_retries"]
                or rows[i]["watch"]["height_age_ms"] < QUIET_SECONDS * 1000 for i in OBSERVERS
            ):
                return None
            height, block = tip
            if target:
                if not self.prepared_minority(rows, before, height, target[1]):
                    return None
                print(f"PASS H{height + 1} view 0 primary node {target[1]}, both observers "
                      "saw 2 preparations, 0 commits and 2 votes for view 1", flush=True)
            require(all(self.rpc(i, "getblockhash", height) == block for i in OBSERVERS),
                    "stopped tip not confirmed on both ledgers")
            require(self.checkpoints.get(height, block) == block, "previous checkpoint changed")
            self.checkpoints[height] = block
            print(f"PASS 2/4 validators paused at H{height}, both retried peers without restart",
                  flush=True)
            return height

        return self.wait("two live validators below quorum", probe, timeout=90)

    def exercise(self, prepared_minority=False):
        try:
            for i in SEATS:
                self.start(i)
            self.advance(0, SEATS)
            self.stop(1)
            self.prefix[1] = self.journal(1)
            live = self.wait("height after first EOF", self.heights)
            height, before = self.advance(max(live.values()), (2, 3, 4),
                                          select_primary=prepared_minority)
            target = (height, self.pending_primary(before, height)) if prepared_minority else None
            self.stop(2)
            self.prefix[2] = self.journal(2)
            if target:
                slots = self.slots(2)
                require(slots and all(s["block_height"] <= height for s in slots),
                        f"node 2 already participated past H{height} before EOF completed")
            stalled = self.below_quorum(before, target)
            # Seat 2 stays offline. The only path to quorum is seat 1 catching
            # up and signing on its original ledger with its original key.
            self.start(1)
            restored, _ = self.advance(stalled, (1, 3, 4))
            self.start(2)
            self.advance(restored, (1, 2))
        finally:
            self.stop(*self.processes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--prepared-minority", action="store_true",
                        help="require a surviving view-0 primary, two preparations and two view changes")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="neo-quorum-") as folder:
        Network(args.binary.resolve(strict=True), Path(folder).resolve()).exercise(args.prepared_minority)
    print("PASS four independent private validators, original signed slots preserved, clean EOF")


if __name__ == "__main__":
    main()
