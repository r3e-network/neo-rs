"""Private NeoFS storage integration on Linux. Requires Python 3.11+.

Run with the built neo-node and a directory of matching native v0.59.0
neofs-ir, neofs-node, neofs-adm and neofs-cli executables. This test creates
its own loopback FS chain, test wallets and objects in a temporary directory.
With --web, also exercise an admin-enabled build's local NeoFS console.
With --agent, check read-only MCP monitoring alone or alongside --web.
With --replicas 2, verify local reads on both nodes while the other is down.
"""

import argparse
import base64
import contextlib
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path
from textwrap import dedent


def smoke(neo, tools, work, stack, *, web=False, agent=False, replicas=1):
    procs = {}
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.upper().startswith(
            (
                "NEO",
                "SECURE_SIGN",
                "CREDENTIALS_DIRECTORY",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
            )
        )
    }
    env["NO_PROXY"] = "localhost,127.0.0.1"
    password = secrets.token_hex(16)

    def free_ports(n):
        with contextlib.ExitStack() as listeners:
            sockets = [listeners.enter_context(socket.socket()) for _ in range(n)]
            for sock in sockets:
                sock.bind(("127.0.0.1", 0))
            return [sock.getsockname()[1] for sock in sockets]

    monitored = web or agent
    rpc, p2p, grpc, metrics, *extra = free_ports(
        2 + 2 * replicas + int(monitored) + int(agent)
    )
    identities = {}
    if monitored:
        from test_admin_console import closed, request, session

        port = extra.pop()
    if web:
        token = secrets.token_hex(32)
        token_file = work / "web.token"
        token_file.write_text(token, encoding="ascii")
        token_file.chmod(0o600)
    if agent:
        agent_port = extra.pop()
        reader = secrets.token_hex(32)
        reader_file = work / "agent.token"
        reader_file.write_text(reader, encoding="ascii")
        reader_file.chmod(0o600)

    def clear(s):
        result = str(s).replace(password, "[omitted]")
        if agent:
            result = result.replace(reader, "[omitted]")
        return result.replace(token, "[omitted]") if web else result

    def run(*args, timeout=45, fail=True):
        r = subprocess.run(
            args,
            check=False,
            cwd=work,
            env=env,
            capture_output=True,
            timeout=timeout,
            stdin=subprocess.DEVNULL,
        )
        out = clear((r.stdout + r.stderr).decode("utf8", errors="replace"))
        if fail and r.returncode:
            raise RuntimeError(
                f"{Path(args[0]).name} {args[1:3]} {r.returncode}: {out[-1300:]}"
            )
        return out if not r.returncode else ""

    def adm(*args, **kwargs):
        return run(tools / "neofs-adm", "-c", "adm.yml", "fschain", *args, **kwargs)

    def cli(*args, endpoint=grpc, **kwargs):
        return run(
            tools / "neofs-cli",
            "-c",
            "cli.yml",
            *args,
            "-r",
            f"127.0.0.1:{endpoint}",
            **kwargs,
        )

    def start(name, *args):
        with (work / (name + ".log")).open("wb") as output:
            process = subprocess.Popen(
                args,
                cwd=work,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.STDOUT,
            )
        procs[name] = process

        def close():
            if process.poll() is None:
                process.terminate()
                try:
                    # Allow the supervisor to drain its native child first.
                    process.wait(timeout=70 if monitored and name != "ir" else 12)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()

        stack.callback(close)

    def until(label, check, timeout=90):
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            for name, p in procs.items():
                if p.poll() is not None:
                    out = clear(
                        (work / (name + ".log")).read_text(
                            encoding="utf8", errors="replace"
                        )
                    )
                    raise RuntimeError(f"{name} exited {p.returncode}: {out[-1600:]}")
            result = check()
            if result:
                print(f"{label} ready {time.monotonic() - t0:.1f}s", flush=True)
                return result
            time.sleep(0.9)
        raise TimeoutError(label)

    def login(previous=None):
        status, _, page = request(port, "/")
        assert status == 200 and b"data-neofs" in page
        assert request(port, "/api/neofs", headers=previous)[0] == 401
        headers = session(port, token)
        assert request(port, "/api/neofs", "POST", headers)[0] == 405
        assert request(port, "/api/network/control", "POST", headers)[0] == 404
        assert request(port, "/api/mempool", headers=headers)[0] == 404
        return headers

    def check_public(raw):
        body = raw.decode()
        assert clear(body) == body
        assert b"127.0.0.1" not in raw and str(work).encode() not in raw
        assert all(key.encode() not in raw for key in identities.values())

    def mcp(method, params=None, expected=200):
        headers = {
            "Authorization": f"Bearer {reader}",
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        body = {"jsonrpc": "2.0", "method": method, "params": params or {}, "id": 1}
        status, _, raw = request(agent_port, "/mcp", "POST", headers, body)
        assert status == expected, (method, status)
        check_public(raw)
        if status == 200:
            reply = json.loads(raw)
            assert reply["id"] == 1
            return reply

    def check_agent(headers):
        tools = mcp("tools/list")["result"]["tools"]
        assert [tool["name"] for tool in tools] == ["neo_get_neofs_status"]
        assert tools[0]["annotations"]["readOnlyHint"] is True
        unavailable = mcp("tools/call", {"name": "neo_get_node_status"})
        assert unavailable["error"]["code"] == -32602
        if not web:
            assert closed(port)
            return
        path = "/api/security/access"
        status, _, raw = request(port, path, headers=headers)
        assert status == 200
        policy = json.loads(raw)["policy"]
        assert policy["allow_bearer"] is True
        confirm = {**headers, "X-Neo-Confirm": token}
        for enabled in (False, True):
            policy["allow_bearer"] = enabled
            body = {"action": "set", "policy": policy}
            assert request(port, path, "PUT", confirm, body)[0] == 200
            mcp("tools/list", expected=200 if enabled else 403)

    def check_monitor():
        script = Path(__file__).resolve().with_name("agent_monitor.py")
        result = subprocess.run(
            [sys.executable, "-B", script, "--neofs", "--token-file", reader_file,
             "--port", str(agent_port)],
            cwd=work, env=env, capture_output=True, timeout=20, stdin=subprocess.DEVNULL,
        )
        check_public(result.stdout)
        assert result.returncode == 0, clear(result.stderr.decode(errors="replace"))
        report = json.loads(result.stdout)
        assert report["ok"] is True and report["network_magic"] is None
        assert report["neofs"]["netmap_online"] is True and report["neofs"]["ready"] is True

    def listed(text, endpoint):
        # Match the public key, online state and endpoint on the same row.
        for row in text.splitlines():
            fields = row.split()
            if (len(fields) >= 5 and fields[0] == "Node"
                    and fields[2] == identities[endpoint] and fields[3] == "ONLINE"
                    and f"grpc://127.0.0.1:{endpoint}" in fields[4:]):
                return True
        return False

    def network_snapshot():
        text = cli("netmap", "snapshot", fail=False)
        epoch = re.search(r"\bEpoch:\s*(\d+)", text)
        if not epoch:
            return None
        return int(epoch[1]), listed(text, grpc)

    def observe(label, headers, *, online=None, after=None, size=0, puts=0, gets=0):
        # The latest unchanged map may have been loaded in an earlier epoch.
        # Check the current epoch and map version independently of map age.
        def snapshot():
            if web:
                status, response, raw = request(port, "/api/neofs", headers=headers)
                assert status == 200, (label, status)
                assert response["Cache-Control"] == "no-store"
                check_public(raw)
                data = json.loads(raw)
            if agent:
                result = mcp("tools/call", {"name": "neo_get_neofs_status"})["result"]
                assert result["isError"] is False
                sample = json.loads(result["content"][0]["text"])
                if web:
                    # A fresh sample or an expiry can land between requests.
                    if (sample["updated_at_unix"] != data["updated_at_unix"]
                            or sample["stale"] != data["stale"]):
                        return None
                    assert {**data, "fresh_for_secs": sample["fresh_for_secs"]} == sample
                data = sample
            assert data["network_name"] == "NeoFS"
            healthy = data["service_ready"] is True
            lifetime = data["fresh_for_secs"]
            assert type(lifetime) is int and 0 <= lifetime <= 11
            assert data["stale"] is (lifetime == 0)
            assert data["ready"] is (lifetime > 0 and healthy and data["netmap_online"] is True)
            if not lifetime or not healthy or data["netmap_online"] is None:
                return None
            assert type(data["netmap_epoch"]) is int
            assert type(data["netmap_version"]) is int
            assert data["epoch"] == data["network_epoch"] >= data["netmap_epoch"]
            if after is not None and data["epoch"] <= after:
                return None
            if online is not None and data["netmap_online"] is not online:
                return None
            # On this one-node FS chain, registration can already have been
            # included in an epoch before the first successful status poll.
            # Compare the map and current network information with the CLI.
            expected = network_snapshot()
            if not expected or expected[0] != data["netmap_epoch"]:
                return None
            info = cli("netmap", "netinfo")
            if int(re.search(r"\bEpoch:\s*(\d+)", info)[1]) != data["epoch"]:
                return None
            version = int(re.search(r"Network map version:\s*(\d+)", info)[1])
            if version != data["netmap_version"]:
                return None
            assert data["netmap_online"] is expected[1]
            assert data["netmap_status"] == ("online" if expected[1] else "not_listed")
            assert data["health_code"] == 2 and data["shards"] == 1
            assert data["read_only_shards"] == 0 and data["capacity_bytes"] > 0
            if data["payload_bytes"] != size or data["get_successes"] != gets:
                return None
            assert data["physical_objects"] == data["root_objects"] == int(size > 0)
            assert data["put_requests"] == data["put_successes"] == puts
            assert data["get_requests"] == gets
            # CLI calls can span another sample. Accept a comparison only
            # while this sample and the public readiness probe still agree.
            if web:
                status, _, reply = request(port, "/readyz")
                assert status in (200, 503)
                assert json.loads(reply) == {"ready": status == 200}
                if (status == 200) != data["ready"]:
                    return None
            return data

        data = until(label, snapshot, 40)
        print(f'{label} epoch={data["epoch"]} map_epoch={data["netmap_epoch"]} version={data["netmap_version"]}', flush=True)
        return data["epoch"]

    def execute():
        (work / "alphabet").mkdir()
        (work / "adm.yml").write_text(
            dedent(f"""
    rpc-endpoint: http://127.0.0.1:{rpc}
    alphabet-wallets: ./alphabet
    credentials:
      alphabet0: "{password}"
      contract: "{password}"
    storage:
      storage: "{password}"
      client: "{password}"
    """)
        )
        adm("generate-alphabet", "--size", "1", "--alphabet-wallets", "./alphabet")
        wallet = json.loads((work / "alphabet/alphabet0.json").read_text())
        acc = next(a for a in wallet["accounts"] if a["label"] == "single")
        pub = base64.b64decode(acc["contract"]["script"])[2:35].hex()
        assert len(pub) == 66 and pub[:2] in ("02", "03")
        (work / "ir.yml").write_text(
            dedent(f"""
    logger:
      level: info
      encoding: console
    wallet:
      path: ./alphabet/alphabet0.json
      address: {acc["address"]}
      password: "{password}"
    fschain:
      consensus:
        magic: 99102612
        committee: ["{pub}"]
        storage:
          type: boltdb
          path: ./ir.bolt
        time_per_block: 1s
        rpc:
          listen: ["127.0.0.1:{rpc}"]
        p2p:
          listen: ["127.0.0.1:{p2p}"]
        set_roles_in_genesis: true
    nns:
      system_email: local@example.invalid
    mainnet:
      enabled: false
    node:
      persistent_state:
        path: ./ir-state
    """)
        )
        start("ir", tools / "neofs-ir", "--config", "ir.yml")

        def deployed():
            text = adm("dump-config", timeout=10, fail=False)
            if "epoch" in text.lower():
                return text

        chain = until("FS chain", deployed)
        assert "epoch" in chain.lower()
        exercise()

    def prepare_storage(folder, endpoint, monitor):
        wallet_path = folder / "storage.json"
        adm(
            "generate-storage-wallet", "--label", "storage",
            "--storage-wallet", wallet_path, "--initial-gas", "200",
        )
        account = json.loads(wallet_path.read_text())["accounts"][0]
        key = base64.b64decode(account["contract"]["script"])[2:35].hex()
        assert len(key) == 66 and key[:2] in ("02", "03")
        assert key not in identities.values()
        identities[endpoint] = key

        profile = folder / "node.toml"
        run(neo, "init", "--role", "neofs", "--output", profile)
        config = folder / "neofs-storage.toml"
        native = (
            config.read_text()
            .replace("storage.example.invalid:8080", f"127.0.0.1:{endpoint}")
            .replace("0.0.0.0:8080", f"127.0.0.1:{endpoint}")
            .replace("127.0.0.1:9191", f"127.0.0.1:{monitor}")
            .replace(
                "wss://fschain.example.invalid:51331/ws", f"ws://127.0.0.1:{rpc}/ws"
            )
            .replace("neofs-wallet.json", "storage.json")
        )
        settings = tomllib.loads(native)
        assert settings["fschain"]["endpoints"] == [f"ws://127.0.0.1:{rpc}/ws"]
        assert [g["endpoint"] for g in settings["grpc"]] == [f"127.0.0.1:{endpoint}"]
        assert settings["node"]["addresses"] == [f"grpc://127.0.0.1:{endpoint}"]
        config.write_text(native)
        runtime = [
            "--neofs-binary", tools / "neofs-node", "--neofs-wallet-pass-file", "test.pass",
        ]
        if monitored and endpoint == grpc:
            runtime += ["--admin-port", str(port), "--admin-policy-file", work / "web-policy.json"]
            if web:
                runtime += ["--web", "--admin-token-file", token_file]
            if agent:
                runtime += ["--agent", "--agent-port", str(agent_port), "--agent-token-file", reader_file]
        run(neo, "run", "--role", "neofs", "--neofs-config", config, *runtime, "--check-config")
        cmd = [neo, "run", "--role", "neofs", "--config", profile, *runtime]
        if agent and endpoint == grpc:
            # Preflight validates the configuration without reserving sockets.
            # With both enabled the Web bind fails after Agent reservation.
            with socket.socket() as busy:
                busy.bind(("127.0.0.1", port if web else agent_port))
                busy.listen()
                print(run(*cmd, "--check-config"), flush=True)
                start("conflict", *cmd)
                assert procs["conflict"].wait(timeout=20) != 0
                procs.pop("conflict")
                log = clear((work / "conflict.log").read_text(errors="replace"))
                option = "--web" if web else "--agent"
                assert f"could not start NeoFS {option}" in log, log[-800:]
            assert closed(agent_port) and closed(grpc) and closed(metrics)
        else:
            print(run(*cmd, "--check-config"), flush=True)
        return cmd, [neo, "run", "--config", profile, *runtime]

    def stop_storage(name):
        node = procs.pop(name)
        node.terminate()
        assert node.wait(timeout=70 if monitored else 25) == 0, "native shutdown failure"

    def exercise():
        until(
            "all contracts",
            lambda: (
                "Access Box contract successfully synchronized"
                in (work / "ir.log").read_text(encoding="utf8", errors="ignore")
            ),
        )
        adm(
            "generate-storage-wallet", "--label", "client",
            "--storage-wallet", "client.json", "--initial-gas", "200",
        )
        client = json.loads((work / "client.json").read_text())["accounts"][0][
            "address"
        ]
        adm(
            "mint-balance",
            "--wallet-address",
            client,
            "--amount",
            "10000",
            "--deposit-tx",
            secrets.token_hex(32),
        )
        (work / "cli.yml").write_text(
            f'wallet: ./client.json\npassword: "{password}"\n'
        )
        (work / "test.pass").write_text(password + "\n")
        (work / "test.pass").chmod(0o600)
        cmd, restart = prepare_storage(work, grpc, metrics)
        if replicas == 2:
            replica, replica_metrics = extra
            folder = work / "replica"
            folder.mkdir()
            second, _ = prepare_storage(folder, replica, replica_metrics)
            start("replica", *second)
        start("node", *cmd)

        def ismember():
            text = adm("netmap-candidates", fail=False)
            return all(listed(text, endpoint) for endpoint in identities)

        until("candidate", ismember, 60)
        if monitored:
            headers = login() if web else None
            if agent:
                check_agent(headers)
            first_epoch = observe("registration", headers)
        adm("force-new-epoch")

        def inmap():
            for endpoint in identities:
                text = cli("netmap", "snapshot", endpoint=endpoint, fail=False)
                if not all(listed(text, peer) for peer in identities):
                    return False
            return True

        until("netmap", inmap, 40)
        if monitored:
            observe("netmap status", headers, online=True, after=first_epoch)
        if agent:
            check_monitor()

        def ident(text):
            return re.search(
                r"(?:container ID|OID):\s*([1-9A-HJ-NP-Za-km-z]{43,44})\b", text
            ).group(1)

        cid = ident(
            cli(
                "container",
                "create",
                "--policy",
                f"REP {replicas}",
                "--basic-acl",
                "private",
                "--name",
                "neo-rs-local",
            )
        )
        until("container", lambda: cli("container", "get", "--cid", cid, fail=False))
        data = bytes(range(256)) * 515 + secrets.token_bytes(47)
        (work / "input.bin").write_bytes(data)
        oid = ident(cli("object", "put", "--cid", cid, "--file", "input.bin"))
        cli("object", "get", "--cid", cid, "--oid", oid, "--file", "output.bin")
        assert (work / "output.bin").read_bytes() == data
        if monitored:
            observe("stored", headers, online=True, size=len(data), puts=1, gets=1)
        print(f"PASS: local native storage, {len(data)} bytes identical", flush=True)

        stop_storage("node")
        if monitored:
            assert closed(port) and closed(grpc) and closed(metrics)
        if agent:
            assert closed(agent_port)
        if replicas == 2:
            cli("object", "get", "--cid", cid, "--oid", oid, "--ttl", "1",
                "--file", "replica.bin", endpoint=replica)
            assert (work / "replica.bin").read_bytes() == data
            print("PASS: replica read with original node stopped", flush=True)
            stop_storage("replica")
            del identities[replica]
        # The generated profile must restore the storage role on its own.
        start("restart", *restart)
        until("reopened netmap", inmap, 40)
        if monitored:
            headers = login(headers) if web else None
            observe("reopened", headers, online=True, size=len(data))
        cli("object", "get", "--cid", cid, "--oid", oid, "--ttl", "1", "--file", "output2.bin")
        assert (work / "output2.bin").read_bytes() == data
        if monitored:
            observe("read back", headers, online=True, size=len(data), gets=1)
        if web:
            assert request(port, "/api/session/logout", "POST", headers)[0] == 200
            assert request(port, "/api/neofs", headers=headers)[0] == 401
            print("PASS: authenticated read-only NeoFS monitoring", flush=True)
        if agent:
            print("PASS: read-only NeoFS Agent monitoring", flush=True)
        print("PASS: after restart byte identical", flush=True)

    execute()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("neo_node", type=Path)
    parser.add_argument("tools", type=Path)
    parser.add_argument("--replicas", type=int, choices=(1, 2), default=1)
    parser.add_argument(
        "--web", action="store_true", help="test authenticated storage monitoring"
    )
    parser.add_argument(
        "--agent", action="store_true", help="test read-only NeoFS Agent monitoring"
    )
    args = parser.parse_args()
    if not __debug__ or not sys.platform.startswith("linux"):
        raise SystemExit("Run on Linux without -O")
    tools = args.tools.resolve(strict=True)
    for tool in ["neofs-ir", "neofs-node", "neofs-adm", "neofs-cli"]:
        if not (tools / tool).is_file():
            parser.error(f"Missing {tool} in {tools}")
    with (
        tempfile.TemporaryDirectory(prefix="private-neofs-") as work,
        contextlib.ExitStack() as stack,
    ):
        smoke(args.neo_node.resolve(strict=True), tools, Path(work), stack,
              web=args.web, agent=args.agent, replicas=args.replicas)


if __name__ == "__main__":
    main()
