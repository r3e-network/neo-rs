"""Verify the independent Agent MCP listener on a temporary, peerless memory node.

Usage: python scripts/test_agent.py --binary target/debug/neo-node[.exe]
Requires the admin and mcp features. Only disposable wallets are used.
"""

import argparse
import base64
import contextlib
import hmac
import json
import os
import secrets
import socket
import sys
import subprocess
import tempfile
import time
from pathlib import Path

from test_admin_console import closed, ports, request, session, wait_for_node


MAGIC = 99102612
TX_HASH = "0x" + "a" * 64
CLIENT = {"name": "neo-agent-smoke", "version": "1.0.0"}
VERSION = "2026-07-28"
META = {
    "io.modelcontextprotocol/protocolVersion": VERSION,
    "io.modelcontextprotocol/clientInfo": CLIENT,
    "io.modelcontextprotocol/clientCapabilities": {},
}
READ = {
    "neo_get_node_status", "neo_get_block_count", "neo_get_consensus_status",
    "neo_get_mempool", "neo_get_transaction_status", "neo_get_transaction_statuses",
    "neo_get_validator_set", "neo_get_readiness",
    "neo_inspect_transaction", "neo_review_pending_council_transaction",
}
CONTROL = {
    "neo_hold_transaction", "neo_release_transaction", "neo_recheck_transaction",
    "neo_pause_readiness", "neo_resume_readiness",
}


def message(method, params=None, *, seq=1):
    body = {"jsonrpc": "2.0", "method": method}
    if seq is not None:
        body["id"] = seq
    if params is not None:
        body["params"] = params
    return body


INIT = message("initialize", {
    "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": CLIENT,
})
INITIALIZED = message("notifications/initialized", seq=None)
DISCOVER = message("server/discover", {"_meta": META}, seq="discover")
COUNT = message("tools/call", {
    "name": "neo_get_block_count", "arguments": {}, "_meta": META,
}, seq="count")


def tool_data(reply):
    result = reply["result"]
    assert not result.get("isError", False)
    text = result["content"][0]
    assert text["type"] == "text"
    return json.loads(text["text"])


def check_discovery(reply):
    result = reply["result"]
    assert result["resultType"] == "complete"
    assert VERSION in result["supportedVersions"]
    assert "tools" in result["capabilities"]
    assert result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"]


class Fixture:
    def __init__(self, binary, work):
        self.binary = binary
        self.work = work
        # Reserve all six distinct ports together. Setting the RPC port on
        # the CLI would enable it, so specify it in the disabled profile.
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.rpc = sock.getsockname()[1]
            self.agent, self.web, self.explorer, self.health, p2p = ports()
        (work / "node.toml").write_text(
            f'role="dev"\n[network]\nnetwork_magic={MAGIC}\n'
            f'[rpc]\nenabled=false\nbind_address="127.0.0.1"\nport={self.rpc}\n'
            '[p2p]\nseed_nodes=[]\nlisten_address="127.0.0.1"\nmin_desired_connections=0\n'
            '[storage]\nbackend="memory"\n[fast_sync]\nauto=false\n',
            encoding="utf-8",
        )
        self.url = f"http://127.0.0.1:{self.agent}/mcp"
        self.reader = secrets.token_hex(16)
        self.control = secrets.token_hex(64)
        self.admin = secrets.token_hex(32)
        self.wrong = secrets.token_hex(24)
        self.tokens = [self.reader, self.control, self.admin, self.wrong]
        self.enrollment = None
        self.write_token("read", self.reader)
        self.write_token("control", self.control)
        self.write_token("web", self.admin)
        env = {
            k: v for k, v in os.environ.items()
            if not k.upper().startswith(("NEO_", "NEOFS_"))
            and k.upper() != "CREDENTIALS_DIRECTORY"
        }
        # Exercise the generated node and monitor without inheriting service
        # identity, notification sockets or the operator's upgrade records.
        for key in list(env):
            if key.upper().startswith(("SECURE_SIGN_", "WATCHDOG_", "LISTEN_", "SYSTEMD_")) or (
                key.upper() in {"NOTIFY_SOCKET", "KUBERNETES_SERVICE_HOST"}
            ):
                del env[key]
        env.update(TEMP=str(work), TMP=str(work), TMPDIR=str(work),
                   HOME=str(work), USERPROFILE=str(work), XDG_CONFIG_HOME=str(work))
        self.options = dict(
            cwd=work, env=env, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        self.cmd = [
            binary, "--listen-port", str(p2p),
            "--health-port", str(self.health), "--health-bind", "127.0.0.1",
            "--no-fast-sync", "--stop-on-eof", "--explorer-port", str(self.explorer),
            "--admin-port", str(self.web), "--agent-port", str(self.agent),
            "--upgrade-dir", str(work / "upgrades"),
        ]

    def write_token(self, name, value):
        path = self.work / (name + ".token")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(value + "\n")
        path.chmod(0o600)

    def check_output(self, *chunks):
        if any(t.encode() in chunk for t in self.tokens for chunk in chunks):
            raise AssertionError("A temporary credential appeared in output")

    def check_credentials(self, cmd):
        # Separate files with equal contents must still conflict.
        for name, value, valid in [
            ("read", self.reader, True),
            ("read", secrets.token_hex(16)[:-1], False),
            ("read", secrets.token_hex(64) + "a", False),
            ("read", secrets.token_hex(16) + " x", False),
            ("read", secrets.token_hex(16) + "é", False),
            ("read", self.control, False),
            ("read", self.admin, False),
            ("control", self.admin, False),
        ]:
            self.tokens.append(value)
            self.write_token(name, value)
            result = subprocess.run(
                cmd + ["--check-config"], stdin=subprocess.DEVNULL,
                capture_output=True, timeout=30, **self.options,
            )
            self.check_output(result.stdout, result.stderr)
            assert (result.returncode == 0) == valid, (name, len(value), result.returncode)
            self.write_token(name, self.reader if name == "read" else self.control)

    def configured_args(self, profile="node.toml"):
        return [*self.cmd, "--config", profile]

    @contextlib.contextmanager
    def node(self, *, agent=False, web=False, check_credentials=False, profile="node.toml", policy=None):
        cmd = self.configured_args(profile)
        if policy is not None:
            cmd.extend(["--admin-policy-file", policy])
        if agent:
            cmd.extend([
                "--agent", "--agent-token-file", "read.token",
                "--agent-control-token-file", "control.token",
            ])
        if web:
            cmd.extend(["--web", "--admin-token-file", "web.token"])
        if check_credentials:
            self.check_credentials(cmd)
        log = self.work / "node.log"
        with log.open("wb") as output:
            process = subprocess.Popen(
                cmd, stdin=subprocess.PIPE, stdout=output, stderr=subprocess.STDOUT,
                **self.options,
            )
            try:
                wait_for_node(process, self.health)
                deadline = time.monotonic() + 10
                while (agent and closed(self.agent)) or (web and closed(self.web)):
                    if time.monotonic() > deadline or process.poll() is not None:
                        raise RuntimeError("Expected Agent or Web listener did not start")
                    time.sleep(0.1)
                time.sleep(0.35)
                assert process.poll() is None
                assert closed(self.agent) != agent
                assert closed(self.web) != web
                assert closed(self.explorer) and closed(self.rpc)
                yield
            finally:
                process.stdin.close()
                try:
                    code = process.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
                    raise
                logged = log.read_bytes()
                self.check_output(logged)
                assert not self.enrollment or self.enrollment not in logged
                assert code == 0, f"EOF shutdown exited with {code}"
        assert closed(self.agent) and closed(self.web)
        for path in (self.work / profile, self.work / (policy or Path(profile).with_suffix(".admin.json"))):
            if path.exists():
                self.check_output(path.read_bytes())

    def post(self, body, token, *, expected=200, origin=False):
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if origin:
            headers["Origin"] = f"http://127.0.0.1:{self.agent}"
        params = body.get("params", {})
        if "_meta" in params:
            headers["MCP-Protocol-Version"] = VERSION
            headers["MCP-Method"] = body["method"]
            if body["method"] == "tools/call":
                headers["MCP-Name"] = params["name"]
        status, response, data = request(
            self.agent, "/mcp", "POST", headers, body, timeout=15,
        )
        self.check_output(data, bytes(response))
        assert status == expected, (body["method"], status, expected)
        if status == 202:
            assert not data
        if status != 200:
            return None
        reply = json.loads(data)
        assert reply["jsonrpc"] == "2.0" and reply["id"] == body["id"]
        return reply

    def catalog(self, token, *, expected=200, legacy=False):
        # Tool names must not be shared across credentials or policy changes.
        listing = message("tools/list", {"_meta": META})
        reply = self.post(listing, token, expected=expected)
        if expected != 200:
            return None
        result = reply["result"]
        assert result["resultType"] == "complete"
        assert result["cacheScope"] == "private" and result["ttlMs"] == 0
        names = {t["name"] for t in result["tools"]}
        if legacy:
            old = self.post(message("tools/list"), token)["result"]
            assert set(old) == {"tools"}
            assert names == {t["name"] for t in old["tools"]}
        return names

    def check_agent(self):
        ping = message("ping")
        self.post(ping, None, expected=401)
        self.post(ping, self.wrong, expected=401)
        self.post(ping, self.reader, origin=True, expected=403)
        init = self.post(INIT, self.reader)["result"]
        assert "tools" in init["capabilities"] and init["serverInfo"]["name"]
        self.post(INITIALIZED, self.reader, expected=202)
        assert self.post(ping, self.reader)["result"] == {}
        check_discovery(self.post(DISCOVER, self.reader))

        tools = self.catalog(self.reader, legacy=True)
        assert READ <= tools and tools.isdisjoint(CONTROL)
        assert self.catalog(self.control, legacy=True) == tools | CONTROL
        for name in CONTROL:
            # Only the read credential is used for refused calls. No pool edits.
            body = message("tools/call", {"name": name, "arguments": {}})
            error = self.post(body, self.reader)["error"]
            assert error["code"] == -32602 and "unavailable" in error["message"].lower()

        def call(name, **arguments):
            body = message("tools/call", {"name": name, "arguments": arguments})
            return tool_data(self.post(body, self.reader))

        runtime = call("neo_get_runtime_config")
        assert runtime["consensus_configured"] is False
        assert runtime["autoupgrade"] is False and runtime["autoupgrade_active"] is False
        status = call("neo_get_node_status")
        assert status["network_magic"] == MAGIC and status["current_height"] == 0
        assert status["fast_sync"] is False and status["role"] == "dev"
        relay = status["local_rebroadcast"]
        assert relay["tracked"] == 0 and relay["capacity"] > 0
        assert relay["interval_secs"] == 0
        assert relay["worker"] is None and relay["last_cycle"] is None
        assert tool_data(self.post(COUNT, self.reader))["block_count"] == status["block_count"] == 1
        consensus = call("neo_get_consensus_status")
        assert consensus["current_height"] == 0 and consensus["consensus"] is None
        seats = message("tools/call", {"name": "neo_get_validator_set", "arguments": {}})
        # A custom magic with no initial committee has no provable seats.
        assert self.post(seats, self.reader)["result"]["isError"] is True
        pool = call("neo_get_mempool")
        assert pool["items"] == [] and pool["counts"]["total"] == 0
        tx = call("neo_get_transaction_status", tx_hash=TX_HASH)
        assert tx["txid"] == TX_HASH and tx["status"] == "not_found"
        batch = call("neo_get_transaction_statuses", tx_hashes=[TX_HASH])
        assert batch["statuses"] == [tx] and batch["tip_hash"] == status["tip_hash"]
        assert batch["network_magic"] == MAGIC and batch["current_height"] == 0
        assert batch["mempool_atomic"] is False and batch["not_found_scope"] == "local_only"
        for args in [{"tx_hash": None}, {"tx_hash": TX_HASH, "force": None}]:
            query = message("tools/call", {"name": "neo_get_transaction_status", "arguments": args})
            assert self.post(query, self.reader)["error"]["code"] == -32602
        self.check_readiness(call)

    def check_readiness(self, call):
        def control(name, *, error=False, network=MAGIC, **arguments):
            body = message("tools/call", {
                "name": name, "arguments": {"network_magic": network, **arguments},
            })
            reply = self.post(body, self.control)
            if error:
                assert reply["result"]["isError"] is True
                return
            return tool_data(reply)

        before = call("neo_get_readiness")
        assert before["listener_configured"] is True and not before["readiness_paused"]
        assert before["network_magic"] == MAGIC
        control("neo_pause_readiness", seconds=15, network=MAGIC + 1, error=True)
        control("neo_pause_readiness", seconds=301, error=True)
        paused = control("neo_pause_readiness", seconds=60)
        identifier = paused["pause_id"]
        assert len(identifier) == 32 and paused["readiness_paused"]
        control("neo_pause_readiness", seconds=10, error=True)
        control("neo_resume_readiness", pause_id="0" * 32, error=True)
        ready = call("neo_get_readiness")
        assert ready["http_status"] == 503 and not ready["healthy"]
        assert ready["readiness_paused"] and 0 < ready["readiness_pause_ms"] <= 60_000
        assert not ready["draining"]
        for path in ("/readyz", "/healthz", "/live"):
            code, _, data = request(self.health, path)
            assert code == (200 if path == "/live" else 503)
            assert identifier.encode() not in data
            if path != "/live":
                assert json.loads(data)["readiness_pause_ms"] > 0
        assert call("neo_get_node_status")["readiness_paused"]
        assert not control("neo_resume_readiness", pause_id=identifier)["readiness_paused"]
        control("neo_resume_readiness", pause_id=identifier, error=True)
        restored = call("neo_get_readiness")
        assert not restored["readiness_paused"] and "readiness_pause_ms" not in restored
        code, _, data = request(self.health, "/readyz")
        assert code == restored["http_status"] and "readiness_pause_ms" not in json.loads(data)

    def check_monitor(self):
        script = Path(__file__).resolve().with_name("agent_monitor.py")
        base = [
            sys.executable, "-B", script, "--port", str(self.agent),
            "--token-file", "read.token", "--integrations", "--consensus", "--tx", TX_HASH,
        ]
        for magic in (MAGIC, MAGIC + 1):
            result = subprocess.run(
                [*base, "--network-magic", str(magic), "--watch", "0.2", "--count", "2"],
                capture_output=True, timeout=40, **self.options,
            )
            self.check_output(result.stdout, result.stderr)
            rows = [json.loads(line) for line in result.stdout.splitlines()]
            if magic == MAGIC:
                assert result.returncode == 0 and len(rows) == 2, rows
                for row in rows:
                    assert row["ok"] and row["network_magic"] == MAGIC
                    assert row["node"]["current_height"] == 0 and row["consensus"]["same_tip"]
                    assert row["integrations"]["services"]["agent"]["port"] == self.agent
                    assert row["integrations"]["services"]["web"]["state"] == "disabled"
                    assert row["node"]["local_rebroadcast"]["interval_secs"] == 0
                    tx = row["transactions"]["statuses"][0]
                    assert tx["status"] == "not_found" and tx["execution_unknown"] is True
            else:
                assert result.returncode != 0 and len(rows) == 1
                assert rows[0]["error"] == "network_mismatch"

    def check_stdio(self):
        key = "io.modelcontextprotocol/protocolVersion"
        frames = [
            INIT, INITIALIZED, DISCOVER, message("ping", seq=2),
            message("server/discover", {"_meta": {**META, key: "2099-01-01"}}, seq=3),
            message("server/discover", {"_meta": {key: VERSION}}, seq=4),
            message("initialize", {"_meta": META}, seq=5),
            COUNT,
        ]
        result = subprocess.run(
            [self.binary, "mcp", "--agent-url", self.url, "--token-file", "read.token"],
            input=b"".join(json.dumps(frame).encode() + b"\n" for frame in frames),
            capture_output=True, timeout=40, **self.options,
        )
        self.check_output(result.stdout, result.stderr)
        assert result.returncode == 0, result.returncode
        replies = [json.loads(line) for line in result.stdout.splitlines()]
        assert [r["id"] for r in replies] == [f["id"] for f in frames if "id" in f]
        assert "tools" in replies[0]["result"]["capabilities"]
        check_discovery(replies[1])
        assert replies[2]["result"] == {}
        assert [r["error"]["code"] for r in replies[3:6]] == [-32022, -32020, -32601]
        assert replies[3]["error"]["data"]["supported"] == replies[1]["result"]["supportedVersions"]
        assert tool_data(replies[6])["block_count"] == 1

    def check_access(self, level, bearer=True):
        # A blocked control credential must receive 403 even for a read tool.
        reads = (bearer and level != "off") or level == "mfa_read_only"
        controls = bearer and level == "configured"
        read_names = self.catalog(self.reader, expected=200 if reads else 403)
        control_names = self.catalog(self.control, expected=200 if controls else 403)
        if reads:
            assert READ <= read_names and read_names.isdisjoint(CONTROL)
        if controls:
            assert control_names == read_names | CONTROL
        for token, enabled in [(self.reader, reads), (self.control, controls)]:
            expected = 200 if enabled else 403
            ping = self.post(message("ping"), token, expected=expected)
            reply = self.post(COUNT, token, expected=expected)
            if enabled:
                assert ping["result"] == {}
                assert tool_data(reply)["block_count"] == 1

    def check_policy(self, *, reopened=False):
        headers = session(self.web, self.admin)
        path = "/api/security/access"

        def verify(level, bearer=True, otp=False):
            status, _, data = request(self.web, path, headers=headers)
            assert status == 200
            self.check_output(data)
            assert not self.enrollment or self.enrollment not in data
            report = json.loads(data)
            assert report["agent_configured"] is True and report["agent_control_configured"] is True
            assert report["persistent"] is True and report["otp_enabled"] is otp
            policy = report["policy"]
            assert policy["agent_access"] == level and policy["allow_bearer"] is bearer
            admin = {"Authorization": "Bearer " + self.admin}
            assert request(self.web, "/api/overview", headers=admin)[0] == (200 if bearer else 401)
            self.check_access(level, bearer)
            return policy

        def change(command, otp=None):
            confirm = {**headers, "X-Neo-Confirm": self.admin}
            if otp is not None:
                confirm["X-Neo-OTP"] = otp
            status, _, data = request(self.web, path, "PUT", confirm, command, timeout=10)
            assert status == 200, (command["action"], status)
            self.check_output(data)
            result = json.loads(data)
            if command["action"] != "enroll":
                assert result["ok"] is True
            return result

        if not reopened:
            policy = verify("configured")
            change({"action": "set", "policy": dict(policy, agent_access="read_only")})
            legacy = verify("read_only")
            # An older console can toggle the global switch but must not
            # inadvertently lift the narrower Agent restriction.
            del legacy["agent_access"]
            for enabled in (False, True):
                change({"action": "set", "policy": dict(legacy, allow_bearer=enabled)})
                verify("read_only", bearer=enabled)
            change({"action": "set", "policy": dict(policy, agent_access="off")})
            verify("off")
            return

        # A new Web login still works after an Agent-only restart under off.
        policy = verify("off")
        change({"action": "set", "policy": dict(policy, agent_access="configured")})
        restored = verify("configured")

        # Enroll only this disposable console. Use a new time step for the
        # subsequent edit so the two confirmations never reuse a code.
        self.enrollment = change({"action": "enroll"})["secret"].encode("ascii")
        seed = base64.b32decode(self.enrollment)

        def authenticator(step):
            digest = hmac.digest(seed, step.to_bytes(8, "big"), "sha1")
            offset = digest[-1] & 15
            number = int.from_bytes(digest[offset:offset + 4], "big") & 0x7fffffff
            return f"{number % 1_000_000:06d}"

        step = int(time.time()) // 30
        change({"action": "activate", "code": authenticator(step)})
        verify("configured", bearer=False, otp=True)
        # Sleep uses a monotonic clock. A host clock correction during a
        # container run can leave UTC in the activation step after that sleep.
        # Only submit once, with an observed new UTC step.
        deadline = time.monotonic() + 60
        while (current := int(time.time()) // 30) <= step:
            if time.monotonic() >= deadline:
                raise TimeoutError("UTC did not advance to the next authenticator window")
            time.sleep(0.25)
        # Grant only the independent reader. MFA must keep Web bearer
        # automation disabled even when the submitted policy requested it.
        change({"action": "set", "policy": dict(restored, agent_access="mfa_read_only")},
               otp=authenticator(current))
        verify("mfa_read_only", bearer=False, otp=True)

    def check_policy_handoff(self):
        # Changing --config also changes the default policy path. Reuse the
        # original explicitly, with both listeners, then with the Agent alone.
        profile, policy = "replacement.toml", "node.admin.json"
        (self.work / profile).write_bytes((self.work / "node.toml").read_bytes())
        saved = (self.work / policy).read_bytes()
        with self.node(agent=True, web=True, profile=profile, policy=policy):
            proof = {"Origin": f"http://127.0.0.1:{self.web}", "Authorization": "Bearer " + self.admin}
            status, headers, body = request(self.web, "/api/session/login", "POST", proof)
            self.check_output(body)
            assert status == 403 and "Set-Cookie" not in headers
            assert "authenticator" in json.loads(body)["error"]
            self.check_access("mfa_read_only", bearer=False)
        with self.node(agent=True, profile=profile, policy=policy):
            self.check_access("mfa_read_only", bearer=False)
        assert saved == (self.work / policy).read_bytes()
        assert not (self.work / "replacement.admin.json").exists()

    def check_legacy_progress(self, magic, *, role):
        headers = session(self.web, self.admin)

        def read(name):
            body = message("tools/call", {"name": name, "arguments": {}})
            data = tool_data(self.post(body, self.reader))
            assert data["network_magic"] == magic
            return data

        state = read("neo_get_consensus_status")
        initial = height = state["current_height"]
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            time.sleep(0.4)
            state = read("neo_get_consensus_status")
            height = state["current_height"]
            if state["sample_status"] != "fresh" or height <= initial:
                continue
            # A role readiness sample and a local dBFT vote describe different
            # work. The latter must agree across Web and MCP at the same tip.
            ready = read("neo_get_readiness")
            if (ready["sample_status"] != "fresh" or (role and not ready["role_sample_current"])
                    or ready["current_height"] != height):
                continue
            assert ready["http_status"] == 200 and ready["healthy"]
            if role:
                assert ready["role"] == role and ready["role_status"]["ready"]
                assert ready["role_status"]["observed_height"] == height
            else:
                assert not ready.get("role") and not ready.get("role_status")
            progress = state["consensus"]
            if progress is None:
                continue
            assert state["dbft_state"] == "validating" and state["header_lag"] == 0
            assert not state["fast_sync"] and progress["height"] == height + 1
            assert progress["seat"] == progress["primary"] == 0 and progress["quorum"] == 1
            assert type(progress["sample_age_ms"]) is int and 0 <= progress["sample_age_ms"] <= 5000
            status, _, body = request(self.web, "/api/roles", headers=headers)
            assert status == 200
            self.check_output(body)
            snapshot = json.loads(body)
            assert snapshot["deployment"]["role"] == role and not snapshot.get("consensus")
            if snapshot.get("legacy_height") != height:
                continue
            observed = snapshot["legacy_round"]
            assert 0 <= observed["sample_age_ms"] <= 5000
            for item in ("height", "seat", "primary", "quorum"):
                assert observed[item] == progress[item]
            return
        raise AssertionError(("legacy dBFT did not expose a fresh round after advancing",
                              initial, height, state["sample_status"], state["dbft_state"]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run without -O to enable assertions")
    binary = args.binary.resolve(strict=True)
    for agent, web in [(False, False), (True, False), (True, True)]:
        with tempfile.TemporaryDirectory(prefix="neo-agent-test-") as folder:
            fixture = Fixture(binary, Path(folder))
            with fixture.node(agent=agent, web=web, check_credentials=web):
                if web:
                    fixture.check_policy()
                elif agent:
                    fixture.check_agent()
                    fixture.check_stdio()
                    fixture.check_monitor()
            if web:
                with fixture.node(agent=True):
                    fixture.check_access("off")
                with fixture.node(agent=True, web=True):
                    fixture.check_policy(reopened=True)
                with fixture.node(agent=True):
                    fixture.check_access("mfa_read_only", bearer=False)
                print("PASS Agent limits, legacy edits, Web recovery and persisted MFA read access")
                fixture.check_policy_handoff()
                print("PASS explicit policy retains TOTP and read-only Agent after a profile change")
            print(f"PASS --agent={agent} --web={web} RPC and explorer disabled, clean EOF")
    # The legacy consensus profile can configure the service without starting
    # a signer. The runtime query must use the same resolution as startup.
    with tempfile.TemporaryDirectory(prefix="neo-agent-legacy-") as folder:
        fixture = Fixture(binary, Path(folder))
        # Generate a disposable private committee and wallet. Even with
        # auto_start=false, startup verifies that the wallet owns a seat.
        subprocess.run(
            [binary, "devnet", "--nodes", "1", "--directory", "private", "--init-only"],
            stdin=subprocess.DEVNULL, capture_output=True, check=True, timeout=60,
            **fixture.options,
        )
        manifest = json.loads((fixture.work / "private/chain/network.json").read_bytes())
        config = fixture.work / "node.toml"
        text = config.read_text(encoding="ascii").replace(
            f"network_magic={MAGIC}",
            f'network_type="private"\nnetwork_magic={manifest["magic"]}\n'
            f'validators_count=1\nstandby_committee={json.dumps(manifest["validators"])}',
        )
        config.write_text(text + "[consensus]\nenabled=true\nauto_start=false\n", encoding="ascii")
        fixture.cmd.extend(["--wallet", "private/chain/node-1/wallet.json",
                            "--wallet-password-file", "private/chain/node-1/wallet.password"])
        with fixture.node(agent=True, web=True):
            status, _, body = request(fixture.web, "/api/roles", headers=session(fixture.web, fixture.admin))
            assert status == 200 and not json.loads(body).get("legacy_round")
            query = message("tools/call", {"name": "neo_get_runtime_config", "arguments": {}})
            runtime = tool_data(fixture.post(query, fixture.reader))
            assert runtime["consensus_configured"] is True
            query = message("tools/call", {"name": "neo_get_validator_set", "arguments": {}})
            seats = tool_data(fixture.post(query, fixture.reader))
            assert seats["network_magic"] == manifest["magic"] and seats["current_height"] == 0
            assert seats["quorum"] == seats["validator_count"] == seats["signing_height"] == 1
            assert seats["validators"][0]["public_key"] == manifest["validators"][0]
        print("PASS resolved legacy consensus with automatic signing disabled")
        config.write_text(
            text + "[blockchain]\nblock_time=3000\n[consensus]\nenabled=true\nauto_start=true\n",
            encoding="ascii",
        )
        for role in ("dev", None):
            if role is None:
                config.write_text(config.read_text(encoding="ascii").removeprefix('role="dev"\n'),
                                  encoding="ascii")
            with fixture.node(agent=True, web=True):
                fixture.check_legacy_progress(manifest["magic"], role=role)
            print(f"PASS legacy consensus role={role} advances and reports H+1 in Web and Agent")


if __name__ == "__main__":
    main()
