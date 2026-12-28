"""Exercise --web and --explorer independently using an isolated, peerless dev node.

Usage: python scripts/test_admin_console.py target/debug/neo-node[.exe] [--check-busy-ports]

The port conflict test also requires the mdbx feature.
"""

import contextlib
import http.client
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def ports():
    with contextlib.ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(5)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in listeners]


def closed(number):
    with socket.socket() as probe:
        probe.settimeout(1)
        address = ("127.0.0.1", number)
        # A TCP self-connect can succeed if the OS reuses the released
        # test port for the probe itself. No listener answered in that case.
        return probe.connect_ex(address) != 0 or probe.getsockname() == address


def request(number, path, method="GET", headers=None, body=None, *, timeout=3):
    connection = http.client.HTTPConnection("127.0.0.1", number, timeout=timeout)
    try:
        connection.request(
            method, path, body=json.dumps(body) if body else None, headers=headers or {}
        )
        result = connection.getresponse()
        data = result.read()
        return result.status, result.headers, data
    finally:
        connection.close()


def wait_for_node(process, health):
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline and process.poll() is None:
        try:
            if request(health, "/live")[0] == 200:
                return
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise RuntimeError(f"Dev node failed to start, exit code {process.poll()}")


@contextlib.contextmanager
def node(
    binary, work, *, web=False, explorer=False, ephemeral=False,
    proxy_origin=None, password_file=None, rpc=False,
):
    number, health, p2p, browse, rpc_port = ports()
    base = work / "node.toml"
    if not base.exists():
        base.write_text(
            'role = "dev"\n[network]\nnetwork_magic=99102612\n'
            "[rpc]\nenabled=false\n[p2p]\nseed_nodes=[]\n"
            'listen_address="127.0.0.1"\nmin_desired_connections=0\n'
            '[storage]\nbackend="memory"\n[fast_sync]\nauto=false\n',
            encoding="utf-8",
        )
    token = secrets.token_hex(32)
    token_path = work / "web.token"
    token_path.write_text(token, encoding="ascii")
    token_path.chmod(0o600)
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.upper().startswith(("NEO_", "NEOFS_")) and k != "CREDENTIALS_DIRECTORY"
    }
    env.update(
        NEO_ADMIN_PORT=str(number),
        NEO_ADMIN_TOKEN_FILE=str(token_path),
        NEO_WEB="1",
        NEO_ADMIN_SIGNING="1",
        NEO_EXPLORER="1",
    )
    if ephemeral:
        env.pop("NEO_ADMIN_TOKEN_FILE")
        env.update(TEMP=str(work), TMP=str(work), TMPDIR=str(work))
    cmd = [
        binary,
        "--config",
        str(base),
        "--listen-port",
        str(p2p),
        "--health-port",
        str(health),
        "--no-fast-sync",
        "--stop-on-eof",
        "--explorer-port",
        str(browse),
    ]
    if rpc:
        cmd.extend(["--rpc-bind", "127.0.0.1", "--rpc-port", str(rpc_port)])
    cmd.append("run")
    if password_file:
        cmd.extend(["--wallet-password-file", str(password_file)])
    if web:
        cmd.append("--web")
    if proxy_origin:
        cmd.extend(["--admin-trusted-proxy", "127.0.0.1", "--admin-public-origin", proxy_origin])
    if explorer:
        cmd.append("--explorer")
    log = work / "node.log"
    with log.open("wb") as output:
        process = subprocess.Popen(
            cmd,
            cwd=work,
            env=env,
            stdin=subprocess.PIPE,
            stdout=output,
            stderr=subprocess.STDOUT,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        try:
            wait_for_node(process, health)
            deadline = time.monotonic() + 10
            while (web and closed(number)) or (explorer and closed(browse)):
                if time.monotonic() > deadline or process.poll() is not None:
                    raise RuntimeError("Expected listener did not start")
                time.sleep(0.1)
            time.sleep(0.35)
            assert process.poll() is None
            assert closed(number) != web
            assert closed(browse) != explorer
            if web:
                assert request(number, "/chain/blocks/latest")[0] == 404
            if explorer:
                check_explorer(browse)
            if ephemeral:
                (generated,) = work.glob("neo-admin-*.token")
                if os.name == "posix":
                    assert not (generated.stat().st_mode & 0o077)
                token = generated.read_text(encoding="ascii")
                assert len(token) == 48
            yield number, token
        finally:
            process.stdin.close()
            try:
                assert process.wait(timeout=60) == 0
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
                raise
    assert token not in log.read_text(errors="replace")
    if ephemeral:
        assert not list(work.glob("neo-admin-*.token"))


def session(number, token):
    headers = {
        "Origin": f"http://127.0.0.1:{number}",
        "Authorization": f"Bearer {token}",
    }
    status, response, data = request(number, "/api/session/login", "POST", headers)
    assert status == 200, (status, data[:128])
    cookie = response["Set-Cookie"]
    assert "HttpOnly" in cookie and "SameSite=Strict" in cookie
    assert token.encode() not in data
    return {
        "Origin": headers["Origin"],
        "Cookie": cookie.split(";")[0],
        "X-Neo-CSRF": json.loads(data)["csrf"],
        "Content-Type": "application/json",
    }


def check_explorer(number):
    def get(path):
        status, response, data = request(number, "/chain/" + path)
        assert status == 200, (path, status)
        assert response["Cache-Control"] == "no-store"
        return json.loads(data)

    assert request(number, "/")[0] == 200
    assert request(number, "/explorer.js")[0] == 200
    for path in ("/api/session", "/api/overview", "/api/network"):
        assert request(number, path)[0] == 404
    assert request(number, "/api/network/control", "POST")[0] == 404
    assert request(number, "/chain/blocks/latest", "POST")[0] == 405
    assert request(number, "/chain/lookup/4294967296")[0] == 400
    assert get("lookup/4294967295")["kind"] == "missing"
    genesis = get("lookup/0")
    assert genesis["kind"] == "block" and genesis["network"] == 99102612
    assert genesis["data"]["index"] == 0
    block_hash = genesis["data"]["hash"]
    assert get("lookup/" + block_hash) == genesis
    assert get("blocks/latest")["data"][0]["hash"] == block_hash
    assert get("lookup/" + "12" * 32)["kind"] == "missing"


def smoke(binary, work):
    for explorer in (False, True):
        with node(binary, work, explorer=explorer):
            assert not (work / "node.admin.json").exists()
        print(
            "PASS no admin listener or policy with --web absent, explorer =", explorer
        )
    with node(binary, work, web=True) as (number, token):
        assert request(number, "/")[0] == 200
        assert request(number, "/api/overview")[0] == 401
        headers = session(number, token)
        for endpoint in (
            "overview",
            "roles",
            "keys",
            "mempool",
            "config",
            "security/access",
        ):
            status, response, data = request(
                number, "/api/" + endpoint, headers=headers
            )
            assert status == 200, (endpoint, status, data[:120])
            assert response["Cache-Control"] == "no-store"
            assert token.encode() not in data
        policy = json.loads(data)["policy"]
        policy["loopback_only"] = True
        policy["denied_ips"] = ["192.0.2.10"]
        policy["allow_bearer"] = False
        command = {"action": "set", "policy": policy}
        assert (
            request(number, "/api/security/access", "PUT", headers, command)[0] == 403
        )
        confirm = {**headers, "X-Neo-Confirm": token}
        assert (
            request(number, "/api/security/access", "PUT", confirm, command)[0] == 200
        )
        assert request(number, "/api/session/logout", "POST", headers)[0] == 200
        assert request(number, "/api/overview", headers=headers)[0] == 401
    print("PASS --web login, protected live endpoints, policy confirmation and logout")
    with node(binary, work, web=True, explorer=True) as (number, token):
        assert (
            request(
                number, "/api/overview", headers={"Authorization": f"Bearer {token}"}
            )[0]
            == 401
        )
        status, _, data = request(
            number, "/api/security/access", headers=session(number, token)
        )
        assert status == 200 and json.loads(data)["policy"] == policy
    print(
        "PASS independent listeners, access policy survives restart and token rotation"
    )
    with node(binary, work, web=True, ephemeral=True) as (number, token):
        assert (
            request(number, "/api/overview", headers=session(number, token))[0] == 200
        )
    print("PASS temporary loopback login and cleanup with redirected stderr")


def check_proxy(binary, work):
    """Emulate the configured final proxy hop at the loopback HTTP listener."""
    work.mkdir()
    origin = "https://admin.example.test:8443"
    client = "192.0.2.11"
    with node(binary, work, web=True, proxy_origin=origin) as (number, token):
        login = {"Origin": origin, "Authorization": f"Bearer {token}"}
        endpoint = "/api/session/login"
        assert request(number, endpoint, "POST", login)[0] == 403
        login["X-Forwarded-For"] = client
        status, response, data = request(number, endpoint, "POST", login)
        assert status == 200, status
        cookie = response["Set-Cookie"].split("; ")
        assert {"Secure", "HttpOnly", "Path=/api", "SameSite=Strict"} <= set(cookie)
        session_data = json.loads(data)
        assert session_data["source"] == client
        headers = {
            "Origin": origin,
            "Cookie": cookie[0],
            "X-Neo-CSRF": session_data["csrf"],
            "X-Forwarded-For": client,
            "Content-Type": "application/json",
        }
        status, _, data = request(number, "/api/security/access", headers=headers)
        assert status == 200
        policy = json.loads(data)["policy"]
        policy["allowed_ips"] = ["192.0.2.0/24"]
        policy["denied_ips"] = ["192.0.2.12"]
        confirm = {**headers, "X-Neo-Confirm": token}
        command = {"action": "set", "policy": policy}
        assert request(number, "/api/security/access", "PUT", confirm, command)[0] == 200
        for address in ("192.0.2.12", "198.51.100.1"):
            assert request(number, endpoint, "POST", {**login, "X-Forwarded-For": address})[0] == 403
        assert request(number, "/api/overview", headers=headers)[0] == 200
        assert request(number, "/api/session/logout", "POST", headers)[0] == 200
    print("PASS trusted proxy, HTTPS cookie, IP allowlist and specific deny rule")


def check_wallet_selection(binary, work):
    """Only generated, encrypted test accounts in a fresh peerless node."""
    work.mkdir()
    password = secrets.token_hex(32)
    profile = work / "node.toml"
    backup = work / "node.toml.bak"
    path = "./wallets/multiple.json"

    with node(binary, work, web=True) as (number, token):
        headers = session(number, token)

        def call(name, body=None, expected=200):
            code, response, data = request(
                number, "/api/" + name, "GET" if body is None else "POST",
                headers, body, timeout=60,
            )
            assert password.encode() not in data and token.encode() not in data
            assert code == expected, (name, code)
            assert response["Cache-Control"] == "no-store"
            result = json.loads(data)
            return result["data"] if body is not None and code == 200 else result

        accounts = []
        for name in ("first", "second"):
            single = f"./wallets/{name}.json"
            created = call("wallet/create", {"path": single, "password": password})
            wallet = json.loads((work / single).read_text(encoding="utf-8"))
            (entry,) = wallet["accounts"]
            assert entry["key"] and entry["address"] == created["accounts"][0]["address"]
            entry["isDefault"] = False
            accounts.append(entry)
        wallet["accounts"] = accounts
        (work / path).write_text(json.dumps(wallet), encoding="utf-8")
        (work / path).chmod(0o600)
        credentials = {"path": path, "password": password}
        inspected = call("wallet/open", credentials)
        assert inspected["account_count"] == 2
        first, chosen = inspected["accounts"]
        assert first["script_hash"] != chosen["script_hash"]
        assert all(not a["is_default"] for a in (first, chosen))
        assert "key" not in first and "key" not in chosen
        initial = call("roles")
        assert not any(initial[k] for k in ("profile_changed", "wallet_changed", "signer_changed"))
        p2p = next(s for s in initial["roles"] if s["id"] == "p2p")
        assert p2p["overrides"] == ["listen_port"]
        assert p2p["startup_config"] == p2p["config"]
        limit = 48 if p2p["config"]["max_connections"] == 64 else 64
        call("roles/configure", {"role": "p2p", "max_connections": limit, "revision": initial["revision"]})
        edited = call("roles")
        assert edited["profile_changed"] and edited["deployment"] == edited["next_boot"]
        changed = next(s for s in edited["roles"] if s["id"] == "p2p")
        assert changed["startup_config"] == p2p["config"] and changed["config"]["max_connections"] == limit
        call("wallet/attach", {**credentials, "revision": call("config")["revision"]})
        assert call("roles")["wallet_changed"]
    assert password.encode() not in (work / "node.log").read_bytes()
    secret = work / "wallet.password"
    secret.write_text(password, encoding="ascii")
    secret.chmod(0o600)

    # A profile attachment alone is not a live wallet. Web must not open it
    # on a peerless node that has no wallet consumer.
    with node(binary, work, web=True, password_file=secret) as (number, token):
        headers = session(number, token)
        assert not call("signers")["enabled"]
        assert call("keys").get("wallet") is None
        boot = call("roles")
        assert not boot["profile_changed"] and not boot["wallet_changed"]
        p2p = next(s for s in boot["roles"] if s["id"] == "p2p")
        assert p2p["startup_config"]["max_connections"] == limit
        call("roles/configure", {"role": "rpc", "enabled": True, "revision": call("config")["revision"]})

    # Following a cold start, the ordinary loopback RPC server is now the
    # only wallet consumer. Web should see its actual wallet without a signer.
    with node(binary, work, web=True, password_file=secret, rpc=True) as (number, token):
        headers = session(number, token)
        assert not call("signers")["enabled"]
        assert next(s for s in call("roles")["roles"] if s["id"] == "rpc")["running"]
        active = call("keys").get("wallet")
        assert active is not None, "Web did not report the loaded RPC wallet"
        assert (work / active["path"]).resolve() == (work / path).resolve()
        assert active["account_count"] == 2
        assert {a["address"] for a in active["accounts"]} == {first["address"], chosen["address"]}
        assert all(a["has_key"] and not a["is_locked"] for a in active["accounts"])
        print("PASS Web reports the attached wallet only when RPC loads it")
        call("roles/configure", {"role": "rpc", "enabled": False, "revision": call("config")["revision"]})
        settings = {
            **credentials, "purposes": ["transaction"], "revision": call("config")["revision"],
            "max_fee_units": 10000000, "state_path": "./data/test-signer.jsonl",
        }
        before = profile.read_bytes(), backup.read_bytes()
        error = call("signers/configure", settings, 400)
        assert "account" in error["error"]
        assert before == (profile.read_bytes(), backup.read_bytes())
        result = call("signers/configure", {**settings, "account": chosen["script_hash"]})
        assert result["restart_required"] and result["account"]["address"] == chosen["address"]
        saved = profile.read_text(encoding="utf-8")
        assert chosen["script_hash"] in saved and chosen["public_key_hex"] in saved
        assert first["script_hash"] not in saved and first["public_key_hex"] not in saved
        assert backup.read_bytes() == before[0]
        assert not call("signers")["enabled"]
        pending = call("roles")
        assert pending["local_signer_bindings"] == {"total": 0, "items": []}
        assert pending["signer_changed"] and not pending["wallet_changed"]
        assert chosen["script_hash"] not in json.dumps(pending)

    assert password.encode() not in (work / "node.log").read_bytes()
    with node(binary, work, web=True, password_file=secret) as (number, token):
        headers = session(number, token)
        result = call("signers")
        assert result["enabled"] and result["default_provider"] == "local-nep6"
        assert call("keys")["wallet"]["account_count"] == 2
        actual = call("roles")
        assert not any(actual[k] for k in ("profile_changed", "wallet_changed", "signer_changed"))
        assert actual["local_signer_bindings"] == {
            "total": 1,
            "items": [{
                "purpose": "transaction",
                "script_hash": chosen["script_hash"],
                "address": chosen["address"],
            }],
        }
    for output in (profile, backup, work / "node.log"):
        data = output.read_bytes()
        assert password.encode() not in data
        assert all(a["key"].encode() not in data for a in accounts)
    print("PASS Web signer rejects an ambiguous wallet and activates the chosen account on restart")


def local_sync(binary, root, env):
    output = subprocess.check_output(
        [binary, "sync-status", "--storage", str(root / "data"), "--json"],
        cwd=root, env=env, timeout=15,
    )
    row = json.loads(output)
    assert row["kind"] == "p2p" and row["network"] == 99102612, row
    assert row["unit"] == "blocks" and row["done"] == 0, row
    assert row["rate_per_second"] is None and row["eta_seconds"] is None, row
    return row["state"], row["phase"]


def check_clean_exit(binary, root, env, config):
    # Reopen the same store. The previous failed attempt and a clean exit
    # must never be mistaken for a peer sampler that is still running.
    for _ in range(2):
        listen, health, *_ = ports()
        with subprocess.Popen(
            [binary, "--config", str(config), "--no-fast-sync", "--stop-on-eof",
             "--listen-port", str(listen), "--health-port", str(health)],
            cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        ) as process:
            try:
                wait_for_node(process, health)
                assert local_sync(binary, root, env) == ("running", "connecting")
            finally:
                process.stdin.close()
                try:
                    process.wait(timeout=45)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise
            assert process.returncode == 0
        stopped = local_sync(binary, root, env)
        assert stopped == ("stopped", "stopped"), stopped


def check_busy_ports(binary, work):
    """An unavailable optional UI must not mark a normal cold start as a crash."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.upper().startswith(("NEO_", "NEOFS_")) and k != "CREDENTIALS_DIRECTORY"
    }
    for flag, option in (("--web", "--admin-port"), ("--explorer", "--explorer-port")):
        root = work / flag[2:]
        root.mkdir()
        storage = root / "data"
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1", 0))
            occupied.listen(1)
            config = root / "node.toml"
            config.write_text(
                'role = "dev"\n[network]\nnetwork_magic=99102612\n'
                "[rpc]\nenabled=false\n[p2p]\nseed_nodes=[]\n"
                'listen_address="127.0.0.1"\nmin_desired_connections=0\n'
                '[storage]\nbackend="mdbx"\npath="data"\n'
                'mdbx_max_map_size_gib=8\nmdbx_growth_step_mib=16\n'
                '[fast_sync]\nauto=false\n',
                encoding="utf-8",
            )
            result = subprocess.run(
                [
                    binary, "--config", str(config), "--listen-port", str(ports()[0]),
                    "--no-fast-sync", "--stop-on-eof", flag, option, str(occupied.getsockname()[1]),
                ],
                cwd=root, env=env, timeout=45, stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            assert result.returncode != 0, flag
            assert flag.encode() in result.stdout, (flag, result.stdout[-220:])
            assert not (storage / "RUNNING.lock").exists(), flag
        failed = local_sync(binary, root, env)
        check_clean_exit(binary, root, env, config)
        assert failed == ("failed", "connecting"), (flag, failed)
    print("PASS occupied UI ports stop startup before the running marker")
    print("PASS sync-status reports failed startup, clean exits and restarts")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable assertions")
    if len(sys.argv) < 2 or sys.argv[2:] not in ([], ["--check-busy-ports"]):
        raise SystemExit(__doc__)
    with tempfile.TemporaryDirectory(prefix="neo-admin-test-") as folder:
        binary = str(Path(sys.argv[1]).resolve(strict=True))
        smoke(binary, Path(folder))
        check_proxy(binary, Path(folder) / "proxy")
        check_wallet_selection(binary, Path(folder) / "signers")
        if sys.argv[2:]:
            check_busy_ports(binary, Path(folder))
