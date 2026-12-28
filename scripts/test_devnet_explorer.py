"""Check explorer continuity across validator and supervisor changes on a local devnet.

Usage: python scripts/test_devnet_explorer.py target/debug/neo-node[.exe] [--agent]
Requires admin and mdbx, plus mcp with --agent. Uses a temporary four-validator network.
"""

import contextlib
import http.client
import json
import os
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
from collections import deque
from pathlib import Path

from test_admin_console import closed, request, session


@contextlib.contextmanager
def occupied(port):
    with socket.socket() as sock:
        if os.name != "nt":
            # The validator may have just closed a health connection.
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind(("127.0.0.1", port))
        sock.listen(1)
        yield


def free_base():
    offsets = [group + i for group in (0, 10, 20) for i in range(1, 5)] + [30, 31, 32]
    for _ in range(64):
        base = 30000 + secrets.randbelow(16000)
        try:
            with contextlib.ExitStack() as stack:
                for offset in offsets:
                    stack.enter_context(occupied(base + offset))
                return base
        except OSError:
            pass
    raise RuntimeError("No free block of loopback ports")


def until(process, label, read):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Supervisor exited during {label} ({process.returncode})")
        try:
            result = read()
        except (OSError, http.client.HTTPException):
            result = None
        if result:
            return result
        time.sleep(0.7)
    raise TimeoutError(label)


def network_until(process, label, snapshot, check):
    """Retain a few observations when the temporary devnet goes away on exit."""
    recent = deque(maxlen=4)

    def summary(source, counters, flags):
        # Running and validating are counts on the network but flags on a seat.
        result = {
            field: source[field] for field in counters.split()
            if type(source.get(field)) is int and 0 <= source[field] <= 2**64 - 1
        }
        for field in flags.split():
            if type(source.get(field)) is bool:
                result[field] = source[field]
        return result

    def read():
        data = snapshot()
        sample = summary(
            data, "updated_at_unix running validating quorum_eligible common_height height",
            "ready stale busy consistent",
        )
        sample["nodes"] = []
        for node in data["nodes"][:4]:
            member = summary(
                node, "id height peers header_lag time_ms",
                "running failed healthy dbft_running validating quorum_eligible",
            )
            if node.get("sample_status") in (
                "unavailable", "stale", "draining", "shutting_down", "fatal_error", "fresh",
            ):
                member["sample_status"] = node["sample_status"]
            if isinstance(node.get("initial_sync"), dict):
                member["initial_sync"] = summary(
                    node["initial_sync"], "initial_sync_peers min_sync_peers sample_age_ms", "",
                )
            if isinstance(node.get("consensus"), dict):
                member["consensus"] = summary(
                    node["consensus"], "height view requested_view change_view_votes "
                    "preparations commits height_commits", "block_assembled",
                )
            sample["nodes"].append(member)
        if not recent or recent[-1] != sample:
            recent.append(sample)
        return check(data)

    try:
        return until(process, label, read)
    except TimeoutError as exc:
        evidence = json.dumps(list(recent), separators=(",", ":"))
        raise TimeoutError(f"{label} | recent network samples {evidence}") from exc


class BelowQuorumProgress:
    """Check the two remaining observers without combining their votes."""

    def __init__(self):
        self.pending = None

    def observe(self, data, now):
        assert not data["ready"]
        previous, self.pending = self.pending, None
        if data["busy"] or data["stale"] or data["running"] != 2 or not data["consistent"]:
            return None

        rounds = {}
        for node in data["nodes"]:
            p = node.get("consensus")
            if not node["running"]:
                assert p is None
            elif node["sample_status"] == "fresh" and p:
                assert p["height"] == node["height"] + 1
                assert p["quorum"] == 3
                assert 0 <= p["commits"] <= p["height_commits"] <= 4
                assert 0 <= p["preparations"] <= 4
                if p["requested_view"] is not None:
                    assert p["requested_view"] > p["view"]
                    assert 1 <= p["change_view_votes"] <= 4
                if not p["block_assembled"] and p["commits"] < p["quorum"]:
                    rounds[node["id"]] = p

        if rounds.keys() != {3, 4}:
            return None
        left, right = rounds[3], rounds[4]
        if left["height"] != right["height"] or left["view"] != right["view"]:
            return None
        if any(p["requested_view"] is not None for p in rounds.values()):
            return "change-view request"
        if not all(p["height_commits"] for p in rounds.values()):
            return None

        # A stop can interrupt Commit after all Prepare votes arrived. A signer
        # that already committed retries recovery instead of changing view.
        # Outlast the actor's 5s sample lifetime and require distinct supervisor
        # snapshots, so neither one in-flight block nor a cached reply can pass.
        self.pending = (data["revision"], left["height"], left["view"])
        sampled = data["updated_at_unix"]
        if previous != self.pending or not 0 <= sampled - self.last_sample <= 5:
            self.started, self.first_sample = now, sampled
        self.last_sample = sampled
        window = max(6, 2 * data["block_time_ms"] / 1000)
        if now - self.started >= window and sampled - self.first_sample >= window:
            return "pending commits"
        return None


def smoke(binary, work, agent=False):
    base = free_base()
    admin, explorer = base + 30, base + 31
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.upper().startswith(("NEO", "CREDENTIALS_DIRECTORY", "NOTIFY_SOCKET", "WATCHDOG_"))
    }
    env.update(RAYON_NUM_THREADS="2", TOKIO_WORKER_THREADS="2")
    token = secrets.token_hex(32)
    secret = work / "admin.token"
    secret.write_text(token, encoding="ascii")
    secret.chmod(0o600)
    args = [
        "--directory", ".", "--nodes", "4", "--stop-on-eof",
        "--admin-port", str(admin), "--explorer-port", str(explorer),
    ]
    web = ["--web", "--admin-token-file", str(secret)]
    agent_port = base + 32
    read = work / "read.token"
    mcp = []
    if agent:
        read.write_text(secrets.token_hex(32), encoding="ascii")
        read.chmod(0o600)
        args.extend(["--agent-port", str(agent_port)])
        mcp = ["--agent", "--agent-token-file", str(read)]
    settings = ["--base-port", str(base), "--block-time-ms", "1800"]
    options = dict(
        cwd=work, env=env, stderr=subprocess.STDOUT,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )

    def check(*extra, error=None):
        result = subprocess.run(
            [binary, "devnet", *args, *extra], timeout=90,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, **options,
        )
        if error:
            assert result.returncode != 0 and error in result.stdout, (extra, error)
        else:
            assert result.returncode == 0, extra

    @contextlib.contextmanager
    def launch(*command):
        with (work / "supervisor.log").open("ab") as log:
            process = subprocess.Popen(
                [binary, *command, *args], stdin=subprocess.PIPE, stdout=log,
                start_new_session=os.name != "nt", **options,
            )
        try:
            yield process
        finally:
            process.stdin.close()
            try:
                status = process.wait(timeout=140)  # Includes up to 120s for parallel validator shutdown.
            except subprocess.TimeoutExpired:
                if os.name == "nt":
                    subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], check=False)
                else:
                    os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=10)
                raise
            assert status == 0, status

    @contextlib.contextmanager
    def watch_first_member():
        # Keep one reader open across stops, atomic file replacements and rejoin.
        path = work / "member-1.ndjson"
        storage = manifest.parent / "node-1" / "data"
        with path.open("xb") as out:
            viewer = subprocess.Popen(
                [binary, "sync-status", "--storage", str(storage), "--follow", "--json"],
                stdin=subprocess.DEVNULL, stdout=out, **options,
            )

        def wait_for(state, minimum):
            def latest():
                assert viewer.poll() is None, ("sync-status exited", viewer.returncode)
                # The reader may race the last write. Use only terminated lines.
                lines = path.read_bytes().split(b"\n")
                if len(lines) < 2:
                    return None
                sample = json.loads(lines[-2])
                assert sample["network"] == magic and sample["kind"] == "p2p"
                if sample["state"] == state and sample["done"] >= minimum:
                    return sample
            return until(process, f"member 1 {state} at height {minimum} or later", latest)

        try:
            yield wait_for
        finally:
            if viewer.poll() is None:
                viewer.terminate()
            try:
                viewer.wait(timeout=10)
            except subprocess.TimeoutExpired:
                viewer.kill()
                viewer.wait(timeout=5)
                raise

    def view(path, minimum=0):
        def read():
            status, response, raw = request(explorer, "/chain/" + path)
            if status == 503:
                return None
            assert status == 200, (path, status)
            assert response["Cache-Control"] == "no-store"
            data = json.loads(raw)
            assert data["network"] == magic
            return data if data["height"] >= minimum else None

        return until(process, "explorer " + path, read)

    def expect_error(path, code, message):
        status, response, raw = request(explorer, "/chain/" + path)
        assert status == code and response["Cache-Control"] == "no-store", (path, status)
        assert json.loads(raw) == {"error": message}

    def snapshot():
        status, _, raw = request(admin, "/api/network", headers=headers)
        assert status == 200
        data = json.loads(raw)
        assert data["magic"] == magic and data["block_time_ms"] == 1800
        return data

    def access(level, *, configured, bearer=True):
        status, _, raw = request(admin, "/api/security/access", headers=headers)
        assert status == 200
        report = json.loads(raw)
        assert report["agent_configured"] is configured
        assert report["agent_control_configured"] is False
        policy = report["policy"]
        assert policy["agent_access"] == level and policy["allow_bearer"] is bearer
        return policy

    def set_access(policy):
        confirm = {**headers, "X-Neo-Confirm": token}
        command = {"action": "set", "policy": policy}
        status, _, raw = request(admin, "/api/security/access", "PUT", confirm, command, timeout=10)
        assert status == 200 and json.loads(raw)["ok"] is True

    def monitor_report(*extra):
        monitor = Path(__file__).resolve().with_name("agent_monitor.py")
        result = subprocess.run(
            [sys.executable, "-B", monitor, "--devnet", "--token-file", read,
             "--port", str(agent_port), "--network-magic", str(magic), "--consensus", *extra],
            env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=35, check=True,
        )
        report = json.loads(result.stdout)
        assert report["ok"] and report["network_magic"] == magic
        return report

    def check_recovery(data):
        assert all(n.get("initial_sync") is None for n in data["nodes"])
        if agent:
            observed = observer.read(DEVNET)
            assert observed["revision"] == data["revision"] and observed["running"] == data["running"]
            assert all(n.get("initial_sync") is None for n in observed["nodes"])
            monitored = monitor_report()["devnet"]
            assert monitored["revision"] == data["revision"] and monitored["running"] == data["running"]
            assert all(n.get("initial_sync") is None for n in monitored["nodes"])

    def check_agent_catalog(enabled):
        auth = {"Authorization": "Bearer " + read_token(read), "Content-Type": "application/json"}

        def call(method):
            command = {"jsonrpc": "2.0", "id": 1, "method": method}
            status, _, raw = request(agent_port, "/mcp", "POST", auth, command)
            assert status == (200 if enabled else 403)
            return json.loads(raw)["result"] if enabled else None

        ping = call("ping")
        catalog = call("tools/list")
        if enabled:
            assert ping == {}
            tools = catalog["tools"]
            names = {tool["name"] for tool in tools}
            assert {"neo_get_devnet_status", "neo_get_transaction_status"} <= names
            assert "neo_devnet_validator" not in names
            assert all(tool["annotations"]["readOnlyHint"] is True for tool in tools)

    def progressing(count, minimum):
        def advanced(data):
            if (
                data["ready"]
                and data["running"] == data["validating"] == data["quorum_eligible"] == count
                and data["consistent"] and data["common_height"] >= minimum
            ):
                return data
        return network_until(
            process, f"{count} validators advancing past {minimum - 1}", snapshot, advanced,
        )

    def send_control(action, node, confirm, revision):
        command = {"revision": revision, "action": action, "id": node, "confirm_halt": confirm}
        # The supervisor replies within 65s even if a slow stop is still in progress.
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", admin, timeout=70)) as conn:
            conn.request("POST", "/api/network/control", json.dumps(command), headers)
            response = conn.getresponse()
            return response.status, json.loads(response.read())

    def control(action, node=None, *, confirm=False, expected=200, reason=None):
        status, body = send_control(action, node, confirm, snapshot()["revision"])
        assert status == expected, (action, status, body.get("error"))
        if reason:
            assert reason in body["error"], (action, body["error"])
        return body.get("data")

    def stop_after_rejoin(live):
        # A member can miss the supervisor's next probe during rejoin.
        # Keep the same revision and never override the quorum guard.
        revision = live["revision"]
        for attempt in range(3):
            if attempt:
                live = progressing(4, live["common_height"] + 1)
                assert live["revision"] == revision
            status, body = send_control("stop", 1, False, revision)
            if status == 200:
                assert body["data"]["running"] == 3
                return live
            assert status == 400 and body.get("error") == (
                "this operation may halt consensus. Confirm the quorum impact"
            ), (status, body.get("error"))
        raise AssertionError("Three fresh observations could not confirm a safe stop")

    def check_history():
        by_height = view(f"lookup/{anchor['index']}")
        by_hash = view("lookup/" + anchor["hash"].upper())
        assert by_height["kind"] == by_hash["kind"] == "block"
        assert by_height["data"] == by_hash["data"] == anchor

    def members_live():
        return all(request(base + 20 + i, "/live")[0] == 200 for i in range(1, 5))

    def check_read_only():
        assert request(explorer, "/api/network")[0] == 404
        assert request(explorer, "/chain/blocks/latest", "POST")[0] == 405

    @contextlib.contextmanager
    def rotated_log(node):
        log = manifest.parent / f"node-{node}" / "node.log"
        archive = log.with_suffix(".old")
        log.rename(archive)
        try:
            yield log
        finally:
            if log.is_dir():
                log.rmdir()
            archive.rename(log)

    manifest = work / "chain" / "network.json"
    with occupied(base + 12):
        check(*settings, error=f"port {base + 12} unavailable".encode())
        assert not manifest.parent.exists()
    with occupied(explorer):
        check(*settings, "--explorer", "--init-only")
        original = manifest.read_bytes()
        magic = json.loads(original)["magic"]
        check("--explorer", error=f"--explorer on 127.0.0.1:{explorer}".encode())
    if agent:
        with occupied(agent_port):
            check(*web, *mcp, "--explorer", error=f"--agent on 127.0.0.1:{agent_port}".encode())
            assert closed(admin) and closed(explorer)
    with occupied(admin):
        check(*web, *mcp, "--explorer", error=f"--web on 127.0.0.1:{admin}".encode())
        assert closed(agent_port)
        assert closed(explorer)  # reserved first, released if management fails
    assert not list(manifest.parent.glob("node-*/node.log"))
    mismatch = b"settings do not match"
    check("--init-only", "--block-time-ms", "1900", error=mismatch)
    check("--init-only", "--base-port", str(base + 1), error=mismatch)
    assert manifest.read_bytes() == original
    print("PASS failed launches preserve the saved network and release its lock", flush=True)

    # Force a child to exit *after* spawn. Both placeholders are new files
    # inside this test's fresh private network, never existing storage.
    blocks = [manifest.parent / f"node-{i}" / "data" for i in (3, 4)]
    for path in blocks:
        path.touch(exist_ok=False)

    def waiting_for_peers(data):
        if data["busy"] or data["stale"] or data["running"] != 2:
            return None
        live, failed = data["nodes"][:2], data["nodes"][2:]
        if not all(n["failed"] and not n["running"] for n in failed):
            return None
        for n in live:
            gate = n.get("initial_sync")
            if not gate or gate["initial_sync_peers"] != 1:
                return None
            assert n["running"] and n["dbft_running"] and not n["validating"]
            assert not n["quorum_eligible"] and n.get("consensus") is None
            assert gate["min_sync_peers"] == 2 and 0 <= gate["sample_age_ms"] <= 5000
        assert all(n.get("initial_sync") is None for n in failed)
        assert not data["ready"] and data["validating"] == 0
        return data

    with launch("devnet", *web, *mcp) as process:
        until(process, "recovery console", lambda: request(admin, "/")[0] == 200)
        headers = session(admin, token)
        blocked = network_until(process, "initial dBFT peer check", snapshot, waiting_for_peers)
        assert request(admin, "/readyz")[0] == 503
        if agent:
            from agent_monitor import Agent, DEVNET, read_token
            observer = Agent(agent_port, read_token(read))
            observer.read()
            state = until(process, "Agent peer check", lambda: waiting_for_peers(observer.read(DEVNET)))
            assert state["revision"] == blocked["revision"]
            assert all("public_key" not in node for node in state["nodes"])
            seats = monitor_report()["devnet"]["nodes"]
            for member in seats[:2]:
                gate = member["initial_sync"]
                assert gate["initial_sync_peers"] == 1 and gate["min_sync_peers"] == 2
                assert member["round"] is None
        blocks[0].unlink()
        control("start", 3)
        recovered = progressing(3, 1)
        assert recovered["nodes"][3]["failed"]
        check_recovery(recovered)
        blocks[1].unlink()
        status, body = send_control("start", 4, False, blocked["revision"])
        assert status == 400 and "network state changed" in body["error"]
        assert snapshot()["revision"] == recovered["revision"]
        control("start", 4)
        full = progressing(4, recovered["common_height"] + 1)
        assert all(not n["failed"] for n in full["nodes"])
        check_recovery(full)
        assert manifest.read_bytes() == original
    print("PASS initial dBFT wait at 1/2, failed children, stale request and recovery with 3 then 4 seats", flush=True)

    # The supervisor binds optional listeners before starting the validators.
    # Wait for the children so a slow start cannot look like a closed port.
    with launch("devnet") as process:
        until(process, "validators without either UI", members_live)
        assert closed(admin) and closed(explorer) and closed(agent_port)
    if agent:
        with launch("devnet", *mcp) as process:
            until(process, "validators with only Agent enabled", members_live)
            assert closed(admin) and closed(explorer)
            assert request(agent_port, "/")[0] == 404
            assert request(agent_port, "/mcp", "POST")[0] == 401
            observer = Agent(agent_port, read_token(read))
            observer.read()
            until(process, "Agent-only progress", lambda: observer.read(DEVNET)["ready"])
            report = monitor_report("--tx", "f" * 64)
            assert len(report["devnet"]["nodes"]) == 4
            assert report["transaction"]["status"] == "not_found"
            assert report["transaction"]["not_found_scope"] == "selected_member"
        assert closed(agent_port)
        print("PASS read-only Agent and transaction monitoring without either UI", flush=True)
    with launch("devnet", *web) as process:
        until(process, "validators with Web only", members_live)
        headers = session(admin, token)
        until(process, "Web-only network status", lambda: snapshot()["running"] == 4)
        assert closed(explorer)
        assert request(admin, "/chain/blocks/latest", headers=headers)[0] == 404
        if agent:
            # Setting an Agent port alone never enables a listener. Save an
            # explicit pause before the next start of this same private chain.
            assert closed(agent_port)
            policy = access("configured", configured=False)
            set_access(dict(policy, agent_access="off"))
            access("off", configured=False)
    assert closed(admin)
    print("PASS explicit ports do not enable either UI and --web keeps the explorer off", flush=True)

    with launch("devnet", *web, *mcp, "--explorer") as process, watch_first_member() as member:
        until(process, "management", lambda: request(admin, "/")[0] == 200)
        headers = session(admin, token)
        first = progressing(4, 1)
        initial = member("running", first["common_height"])
        if agent:
            policy = access("off", configured=True)
            check_agent_catalog(False)
            # This supervisor has a read credential only. Lifting a policy
            # restriction cannot give it control over a validator.
            for level, bearer in [
                ("read_only", True), ("read_only", False), ("read_only", True),
                ("off", True), ("configured", True),
            ]:
                set_access(dict(policy, agent_access=level, allow_bearer=bearer))
                access(level, configured=True, bearer=bearer)
                check_agent_catalog(bearer and level != "off")
            assert snapshot()["revision"] == first["revision"]
            assert observer.read(DEVNET)["network_magic"] == magic
            print("PASS saved and live Web policy pause and restore read-only Agent access", flush=True)
        check_read_only()
        check("--init-only", error=b"another devnet is using this directory")
        anchor = view("lookup/" + first["common_hash"])["data"]
        assert anchor["index"] == first["common_height"]
        missing = view("lookup/" + "f" * 64)
        assert missing["kind"] == "missing" and missing["data"] is None
        expect_error("lookup/4294967296", 400, "invalid height or hash")
        expect_error("blocks/-1", 400, "invalid height or hash")

        # A rotated log path cannot be reopened. Refuse the restart while the
        # original process and its still-open log are available.
        with rotated_log(1) as log:
            log.mkdir()
            control("restart", 1, confirm=True, expected=400, reason="node-1/node.log")
            unchanged = snapshot()
            assert unchanged["revision"] == first["revision"] and unchanged["running"] == 4
            assert not unchanged["nodes"][0]["failed"]
        restart = control("restart", 1, confirm=True)
        assert restart["running"] == 4 and restart["revision"] != first["revision"]
        # Wait for the restarted member to rejoin before stopping one.
        live = stop_after_rejoin(progressing(4, first["height"] + 1))
        stopped = member("stopped", max(initial["done"], live["common_height"]))
        assert stopped["phase"] == "stopped"
        assert all(stopped[key] is None for key in ("total", "target_height", "rate_per_second", "eta_seconds"))
        # An advancing network must not advance the stopped member's ledger.
        remaining = progressing(3, max(8, live["height"] + 2, stopped["done"] + 1))
        assert member("stopped", stopped["done"])["done"] == stopped["done"]
        checkpoint = remaining["common_height"]
        status, _, raw = request(
            base + 13, "/", "POST", {"Content-Type": "application/json"},
            {"jsonrpc": "2.0", "method": "getblockhash", "params": [checkpoint], "id": 1},
        )
        assert status == 200 and json.loads(raw)["result"] == remaining["common_hash"]
        assert view(f"lookup/{checkpoint}")["data"]["hash"] == remaining["common_hash"]
        latest = view("blocks/latest", checkpoint)
        height = latest["height"]
        assert [b["index"] for b in latest["data"]] == list(range(height, height - 8, -1))
        older = view(f"blocks/{height - 8}")["data"][0]
        edge = view(f"lookup/{height - 7}")["data"]
        assert edge["hash"] == latest["data"][-1]["hash"]
        assert edge["previousblockhash"] == older["hash"]
        check_history()
        print("PASS three validators advance with contiguous pages and the original history", flush=True)

        # Preparing a replacement can create a new log. Refusing the quorum
        # impact must leave the log path and process generation untouched.
        with rotated_log(2) as log:
            control("restart", 2, expected=400, reason="Confirm the quorum impact")
            assert not log.exists() and snapshot()["revision"] == remaining["revision"]
        below = control("stop", 2, confirm=True)
        assert below["running"] == 2 and not below["ready"]
        assert request(admin, "/readyz")[0] == 503

        progress = BelowQuorumProgress()
        evidence = network_until(
            process, "consensus progress below quorum", snapshot,
            lambda data: progress.observe(data, time.monotonic()),
        )
        print(f"PASS stopped seats have no votes and active seats report {evidence}", flush=True)
        check_history()
        with occupied(base + 22):
            control("start_all", expected=400, reason=f"node-2 port {base + 22} unavailable")
            failed = snapshot()
            assert failed["revision"] != below["revision"]
            assert [n["id"] for n in failed["nodes"] if n["running"]] == [3, 4]
            check_history()
        control("start_all")
        restored = progressing(4, height + 1)
        member("running", restored["common_height"])
        print("PASS one sync-status viewer followed member 1 through stop, network advance and rejoin", flush=True)
        check_history()
        print("PASS historical reads below quorum and after a failed start_all", flush=True)

        paused = control("stop_all", confirm=True)
        assert paused["running"] == 0 and request(explorer, "/")[0] == 200
        # Preserve the distinction between an unavailable ledger and an
        # unknown transaction. Even a previously known block needs a reader.
        for path in ("blocks/latest", "lookup/0", "lookup/" + anchor["hash"], "lookup/" + "f" * 64):
            expect_error(path, 503, "ledger unavailable")

    assert closed(admin) and closed(explorer) and closed(agent_port)
    with launch("localnet", "--explorer") as process:
        minimum = restored["height"] + 1
        view("blocks/latest", minimum)
        assert closed(admin) and closed(agent_port)
        check_read_only()
        check_history()
        assert manifest.read_bytes() == original
    assert closed(explorer) and all(closed(base + 10 + i) for i in range(1, 5))
    print("PASS explorer-only recovery on the same network without a management listener")


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) < 2 or sys.argv[2:] not in ([], ["--agent"]):
        raise SystemExit(__doc__)
    with tempfile.TemporaryDirectory(prefix="neo-devnet-explorer-") as folder:
        smoke(Path(sys.argv[1]).resolve(strict=True), Path(folder), bool(sys.argv[2:]))
