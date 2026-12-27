"""Offline node integration smoke test for builds with admin, mcp and mdbx.

Run python -B scripts/test_node_system.py --binary PATH. Only render service
plans. Run the actual peerless dev node directly in a temporary directory.
"""

import argparse
import contextlib
import json
import os
import plistlib
import re
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from test_admin_console import closed, request, session, wait_for_node
from test_agent import CONTROL, INIT, INITIALIZED, MAGIC, Fixture, message, tool_data


def image_defaults(binary, root):
    """Check that the entrypoint chooses the ledger used by the real CLI."""
    wrapper = Path(__file__).with_name("docker-entrypoint.sh")
    entry = root / "entrypoint.sh"
    entry.write_text(wrapper.read_text().replace("/data/", "./data/").replace("/tmp/neo_rpc_port", "./rpc_port"))
    (root / "neo-node").symlink_to(binary)
    profile = root / "node.toml"
    # Never start a node or use the operator's environment, volumes or secrets.
    for body, network, args, expected in [
        ("", "", [], (894710606, "./data/testnet", 20332)),
        ("network_type='main'", "testnet", [], (894710606, "./data/testnet", 20332)),
        ("network_type='testnet'", "", ["--network=main"], (860833102, "./data/mainnet", 10332)),
        ("network_type='main'", "", [], (860833102, "./data/mainnet", 10332)),
        ("network_type='private'", "", [], (1313165136, "./data/private-1313165136", None)),
        ("network_magic=123", "", ["--role=dev"], (123, "./data/private-123", None)),
        ("network_type='main'\n[storage]\npath='./old volume'\n[rpc]\nport=44992", "", [],
         (860833102, "./old volume", 44992)),
        ("network_magic=860833102", "testnet", [], None),
        ("network_type='main'", "testnet", ["--role=full"], None),
        ("", "mainnet", ["--network-magic=894710606"], None),
    ]:
        profile.write_text("[network]\n" + body)
        env = {"PATH": str(root) + os.pathsep + os.environ["PATH"], "HOME": str(root),
               "NEO_NETWORK": network, "NEO_BACKEND": ""}
        cmd = ["bash", entry, "--show-role", *args]
        if body:
            cmd += ["--config", profile]
        result = subprocess.run(cmd, env=env, cwd=root, capture_output=True, text=True, timeout=30)
        if expected is None:
            assert result.returncode and "conflict" in result.stderr.lower(), (body, network, args)
        else:
            assert result.returncode == 0, result.stderr
            status = json.loads(result.stdout)
            actual = status["network_magic"], status["storage_path"], status["rpc"]["port"]
            assert actual == expected, (body, network, args, actual, expected)


@contextlib.contextmanager
def occupied(port):
    with socket.socket() as sock:
        if os.name == "nt":
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        sock.bind(("127.0.0.1", port))
        sock.listen(1)
        yield sock.getsockname()[1]


def verify_permissions(path, options):
    if os.name != "nt":
        assert stat.S_IMODE(path.stat().st_mode) == 0o700
        for child in path.iterdir():
            assert stat.S_IMODE(child.stat().st_mode) == 0o600
        return
    # Check both the protected directory and the actual inherited file ACLs.
    script = r"""
$ErrorActionPreference = 'Stop'
$dir = $env:TEST_NEW_DIRECTORY
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$directoryAcl = [System.IO.Directory]::GetAccessControl($dir)
if (-not $directoryAcl.AreAccessRulesProtected) { exit 1 }
$acls = @($directoryAcl)
foreach ($path in [System.IO.Directory]::GetFiles($dir)) {
    $acls += [System.IO.File]::GetAccessControl($path)
}
foreach ($acl in $acls) {
    $rules = @($acl.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]))
    if ($rules.Count -ne 1 -or $rules[0].IdentityReference.Value -ne $sid -or
        $rules[0].AccessControlType -ne 'Allow' -or $rules[0].FileSystemRights -ne 'FullControl') { exit 1 }
}
"""
    subprocess.run(
        [r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
         "-NoProfile", "-NonInteractive", "-Command", script],
        **{**options, "env": dict(options["env"], TEST_NEW_DIRECTORY=str(path))},
        check=True, timeout=30, stdin=subprocess.DEVNULL,
    )


class System(Fixture):
    def __init__(self, binary, work):
        super().__init__(binary, work)
        self.p2p = int(self.cmd[self.cmd.index("--listen-port") + 1])

    def run_cli(self, args, *, ok=True):
        result = subprocess.run(
            [self.binary, *args], stdin=subprocess.DEVNULL, capture_output=True,
            timeout=40, **self.options,
        )
        self.check_output(result.stdout, result.stderr)
        assert (result.returncode == 0) == ok, (args[:2], result.returncode)
        return result

    def plans(self):
        base = ["service", "plan", "--name", "local-1", "--work-dir", str(self.work)]
        cases = [
            ["--config", "node.toml", "--role", "dev"],
            ["run", "--role", "council", "--storage", "observer data"],
            ["--role", "exchange", "--rpc-user", "reader", "--rpc-pass-file", "rpc.pass"],
            ["--autoupgrade", "run", "--role", "full"],
            ["devnet", "--nodes", "4", "--explorer"],
        ]
        storage = ["--role", "neofs", "--neofs-config", "storage.toml"]
        if os.name != "nt":
            cases.append(storage)
            self.run_cli([*base, "--", "--role", "neofs"], ok=False)
            self.run_cli([*base, "--", *storage, "--agent", "--agent-token-file", "read.token",
                          "--agent-control-token-file", "control.token"], ok=False)
        else:
            self.run_cli([*base, "--", *storage], ok=False)
        for args in cases:
            system = "exchange" in args
            extra = ["--system", "--boot"] if system else []
            plan = json.loads(self.run_cli([*base, *extra, "--", *args]).stdout)
            assert plan["name"] == "local-1" and plan["boot"] is system
            assert plan["scope"] == ("system" if system or os.name == "nt" else "user")
            assert plan["user"] == ("neo" if system and os.name != "nt" else None)
            assert Path(plan["executable"]).samefile(self.binary)
            assert Path(plan["work_dir"]).samefile(self.work)
            assert plan["autoupgrade"] is ("--autoupgrade" in args)
            if plan["autoupgrade"]:
                assert plan["args"][0] == "--upgrade-dir"
                assert Path(plan["args"][1]) == Path(plan["work_dir"]) / "upgrades"
                assert plan["args"][2:] == args
            else:
                assert plan["args"] == args
            definition = plan["definition"]
            notify = sys.platform == "linux" and args[0] != "devnet" and "neofs" not in args
            assert plan["notify"] == notify
            if sys.platform == "linux":
                assert plan["manager"] == "systemd"
                assert ("Type=notify" if notify else "Type=simple") in definition
                assert ("WatchdogSec=" in definition) == (notify and not plan["autoupgrade"])
                line = next(s for s in definition.splitlines() if s.startswith("ExecStart="))
                argv = shlex.split(line.split("=", 1)[1].replace("%%", "%"))
                assert argv == [":" + plan["executable"], *plan["args"]]
                if "dev" in args and shutil.which("systemd-analyze"):
                    unit = self.work / "neo-rs-local-1.service"
                    unit.write_text(definition, encoding="utf-8")
                    subprocess.run(["systemd-analyze", "verify", str(unit)],
                                   check=True, timeout=30, **self.options)
            elif sys.platform == "darwin":
                assert plan["manager"] == "launchd"
                plist = plistlib.loads(definition.encode())
                assert plist["ProgramArguments"] == [plan["executable"], *plan["args"]]
                assert plist["RunAtLoad"] == plan["boot"]
            else:
                assert plan["manager"] == "windows_service"
                assert definition["account"] == r"NT AUTHORITY\LocalService"
                assert definition["dispatcher"] == "__service-host"
                assert definition["service_name"] == "neo-rs-local-1"
        for arg in ("--check-config", "--stop-on-eof", "--show-role"):
            self.run_cli([*base, "--", arg], ok=False)
        for count, port in (("1", "24101"), ("4", "24414"), ("7", "24727")):
            preview = [*base, "--", "devnet", "--nodes", count, "--explorer-port", port]
            self.run_cli(preview)
            self.run_cli([*preview, "--explorer"], ok=False)
        proxy = ["--admin-trusted-proxy", "127.0.0.1"]
        deployments = [["--role", "dev"], ["devnet", "--nodes", "4"]]
        if os.name != "nt":
            deployments.append(storage)
        for entry in deployments:
            preview = [*base, "--", *entry, *proxy]
            self.run_cli(preview)  # Web is off.
            self.run_cli([*preview, "--web"], ok=False)
            web = [*preview, "--web", "--admin-token-file", "unread.token", "--admin-public-origin"]
            self.run_cli([*web, "http://example.test"], ok=False)
            self.run_cli([*web, "https://example.test"])
        # Preview the effective role and overrides, without loading secrets.
        profile = self.work / "preview.toml"
        profile.write_text('role="exchange"\n[rpc]\nport=23900\n', encoding="utf-8")
        preview = [*base, "--", "--config", profile.name]
        signing = ["--web", "--admin-signing", "--admin-token-file", "unread.token"]
        self.run_cli([*preview, *signing], ok=False)
        self.run_cli([*base, "--", "--role", "full", "--rpc-hardened", *signing], ok=False)
        self.run_cli([*base, "--", "--role", "council", *signing])
        self.run_cli([*preview, "--rpc-hardened"], ok=False)
        self.run_cli([*preview, "--health-port", "23900"], ok=False)
        self.run_cli([*preview, "--health-port", "23900", "--rpc-port", "23901"])
        assert not (self.work / ".neo-devnet").exists()
        assert not (self.work / "upgrades").exists()

    def provision(self):
        for control in (False, True):
            directory = self.work / ("operator client" if control else "reader client")
            args = ["agent", "init", "--dir", str(directory), "--port", str(self.agent)]
            if control:
                args.append("--with-control")
            result = self.run_cli(args)
            files = {p.name: p.read_bytes() for p in directory.iterdir()}
            names = {"read.token", "mcp.json"}
            if control:
                names.add("control.token")
            assert set(files) == names
            tokens = [data.decode() for name, data in files.items() if name.endswith(".token")]
            assert all(re.fullmatch("[0-9a-f]{64}", t) for t in tokens)
            assert len(set(tokens)) == len(tokens) and set(tokens).isdisjoint(self.tokens)
            self.tokens.extend(tokens)
            self.check_output(result.stdout, result.stderr, files["mcp.json"])
            verify_permissions(directory, self.options)
            report = json.loads(result.stdout)
            assert report["endpoint"] == self.url
            assert Path(report["client_config"]).samefile(directory / "mcp.json")
            servers = json.loads(files["mcp.json"])["mcpServers"]
            assert list(servers) == ["neo-rs"]
            client = servers["neo-rs"]
            assert Path(client["command"]).samefile(self.binary)
            read = report["node_args"][4]
            assert Path(read).samefile(directory / "read.token")
            assert client["args"] == ["mcp", "--agent-url", self.url, "--token-file", read]
            expected = ["--agent", "--agent-port", str(self.agent), "--agent-token-file", read]
            if control:
                operator = report["node_args"][6]
                assert Path(operator).samefile(directory / "control.token")
                expected += ["--agent-control-token-file", operator]
            assert report["node_args"] == expected
            self.run_cli(args, ok=False)
            assert files == {p.name: p.read_bytes() for p in directory.iterdir()}
        # Exercise the exact provisioned command line with a separate operator
        # token. All queries use the reader selected by the generated client.
        self.reader = files["read.token"].decode()
        self.control = files["control.token"].decode()
        self.agent_args = report["node_args"]
        self.client = [client["command"], *client["args"]]
        empty = self.work / "empty"
        empty.mkdir()
        for path, port in [("", 1), (empty, 1), (empty / "missing" / "leaf", 1), (empty / "zero", 0)]:
            self.run_cli(["agent", "init", "--dir", str(path), "--port", str(port)], ok=False)
        assert not any(empty.iterdir())

    def stdio_report(self, query, tools):
        # Run the generated read-only desktop client exactly as configured,
        # including the absolute path into a directory containing spaces.
        frames = [INIT, INITIALIZED, message("tools/list", seq=2), query]
        process = subprocess.run(
            self.client, input=b"".join(json.dumps(f).encode() + b"\n" for f in frames),
            capture_output=True, timeout=40, **self.options,
        )
        self.check_output(process.stdout, process.stderr)
        assert process.returncode == 0
        init, listing, report = [json.loads(line) for line in process.stdout.splitlines()]
        assert [init["id"], listing["id"], report["id"]] == [1, 2, 3]
        assert "tools" in init["result"]["capabilities"]
        assert {t["name"] for t in listing["result"]["tools"]} == tools
        return tool_data(report)

    def launch_args(self, all_services, *, profile="node.toml"):
        args = self.configured_args(profile)
        pos = args.index("--agent-port")
        args[pos:pos + 2] = self.agent_args
        if all_services:
            args += ["--web", "--admin-token-file", "web.token", "--explorer"]
        else:
            # Intentional unready case. A peerless chain cannot satisfy this.
            args += ["--health-min-peers", "1"]
        return args

    def preflight(self):
        # Bound sockets guarantee a real bind attempt could not silently pass
        # just because the CLI released all listeners before exiting.
        with contextlib.ExitStack() as stack:
            for port in (self.agent, self.web, self.explorer, self.health, self.p2p):
                stack.enter_context(occupied(port))
            self.run_cli([*self.launch_args(True)[1:], "--check-config"])
        assert not (self.work / "node.admin.json").exists()

    def busy_health(self):
        # Memory nodes never write a running marker. Use a disposable MDBX
        # directory here so the absence of a stale marker is meaningful.
        source = (self.work / "node.toml").read_text(encoding="utf-8")
        profile = self.work / "busy-health.toml"
        assert 'backend="memory"' in source
        profile.write_text(source.replace(
            'backend="memory"', 'backend="mdbx"\npath="health-data"\n'
            'mdbx_max_map_size_gib=8\nmdbx_growth_step_mib=16'
        ), encoding="utf-8")
        args = self.launch_args(True, profile=profile.name)[1:]

        def rejected():
            result = self.run_cli(args, ok=False)
            log = result.stdout + result.stderr
            assert b"--health-port" in log, "expected an explicit health listener error"
            assert b"node running" not in log and b"local Agent MCP listener ready" not in log
            assert not (self.work / "health-data" / "RUNNING.lock").exists()

        with occupied(self.health):
            self.run_cli([*args, "--check-config"])
            rejected()
            # A simultaneous UI conflict must not be detected first.
            with occupied(self.web), occupied(self.agent):
                rejected()

    def health_sample(self, healthy):
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            code, _, data = request(self.health, "/readyz")
            health = json.loads(data)
            if health.get("role_sample_current") and health["healthy"] is healthy:
                assert code == (200 if healthy else 503)
                assert health["role"] == "dev" and health["sample_status"] == "fresh"
                assert health["role_status"]["state"] == "running"
                assert health["role_status"]["ready"] and health["role_status"]["observed_height"] == 0
                assert health["peer_count"] == health["current_height"] == 0
                assert health["min_peers"] == (None if healthy else 1)
                assert health["rpc_enabled"] is False
                return health
            time.sleep(0.1)
        raise AssertionError("No current dev readiness sample")

    def monitor(self):
        script = Path(__file__).resolve().with_name("agent_monitor.py")
        result = subprocess.run(
            [sys.executable, "-B", script, "--port", str(self.agent), "--token-file", self.agent_args[4],
             "--network-magic", str(MAGIC), "--integrations", "--consensus"],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=30, **self.options,
        )
        self.check_output(result.stdout, result.stderr)
        observation = json.loads(result.stdout)
        assert result.returncode == 0 and observation["ok"], observation.get("error")
        return observation

    def integrations(self, enabled, metrics):
        health = self.health_sample(enabled)
        assert closed(self.rpc) and closed(self.web) != enabled and closed(self.explorer) != enabled
        self.post(message("ping"), None, expected=401)
        self.post(message("ping"), self.admin, expected=401)
        tools = self.catalog(self.reader)
        assert "neo_get_integrations" in tools and tools.isdisjoint(CONTROL)
        query = message("tools/call", {"name": "neo_get_integrations", "arguments": {}}, seq=3)
        agent = tool_data(self.post(query, self.reader))
        assert agent["readiness"]["network_magic"] == MAGIC
        assert agent["readiness"]["http_status"] == (200 if enabled else 503)
        assert agent["readiness"]["listener_configured"] is True
        runtime = agent["runtime"]
        assert runtime["manager"] in {"unknown", "docker"}
        assert runtime["scope"] is None and runtime["service_name"] is None
        for flag in ("supervised", "autoupgrade", "autoupgrade_active", "systemd_notify", "watchdog"):
            assert runtime[flag] is False
        assert agent["upgrade"]["version"] == health["version"]
        assert not agent["upgrade"]["manual_plan"] and agent["upgrade"]["autoupgrade"] is None
        rows = {row["id"]: row for row in agent["services"]}
        ports = {"agent": self.agent, "p2p": self.p2p, "health": self.health}
        if enabled:
            ports.update(web=self.web, explorer=self.explorer)
        expected = dict.fromkeys(ports, "started")
        if metrics is not None:
            ports["metrics"] = metrics
            expected["metrics"] = "unavailable"
        assert len(rows) == len(agent["services"])
        assert set(rows) == {"web", "explorer", "rpc", "webhook", "sidecar"} | set(ports)
        actual = {name: rows[name]["state"] for name in ports}
        assert actual == expected, (actual, expected)
        for name, row in rows.items():
            assert row["port"] == ports.get(name), name
            if name in ports:
                assert row["scope"] == "loopback" and row["loopback_host"] == "127.0.0.1"
            else:
                assert row["state"] == "disabled" and row["scope"] is row["loopback_host"] is None
        view = self.monitor()["integrations"]
        assert view["runtime"] == runtime and view["upgrade"] == agent["upgrade"]
        assert view["readiness"]["same_height"] is True
        assert view["readiness"]["http_status"] == (200 if enabled else 503)
        assert view["readiness"]["healthy"] is enabled
        assert view["services"] == {
            key: {k: v for k, v in row.items() if k in ("scope", "state", "port", "tls")}
            for key, row in rows.items()
        }
        print("PASS read-only integrations monitor", view["readiness"]["http_status"],
              "metrics", view["services"].get("metrics", {}).get("state", "off"))
        reports = [agent]
        if enabled:
            path = "/api/integrations"
            assert request(self.web, path)[0] == 401
            auth = session(self.web, self.admin)
            code, headers, body = request(self.web, path, headers=auth)
            self.check_output(body)
            assert code == 200 and headers["Cache-Control"] == "no-store"
            reports.extend([json.loads(body), self.stdio_report(query, tools)])
            assert request(self.agent, path)[0] == request(self.explorer, path)[0] == 404
            assert request(self.explorer, "/mcp", "POST")[0] == 404
            assert request(self.web, "/mcp", "POST")[0] == 404
            assert request(self.explorer, "/chain/lookup/0")[0] == 200
            assert request(self.agent, "/chain/lookup/0")[0] == 404
            foreign = {"Host": "example.invalid"}
            assert request(self.explorer, "/", headers=foreign)[0] == 403
            assert request(self.agent, "/mcp", "POST", foreign, query)[0] == 403
        for report in reports:
            for field in ("services", "runtime", "upgrade"):
                assert report[field] == agent[field], field
            # The samples are independent. Do not compare their wall clocks.
            for field in ("role", "role_status", "role_sample_current", "current_height", "peer_count",
                          "healthy", "sample_status", "min_peers", "rpc_enabled"):
                assert report["readiness"][field] == health[field], field

        if enabled:
            # The final launch owns this disposable state directory. A bad
            # upgrade record must not suppress other service/health samples.
            record = self.work / "upgrades" / "upgrade-state.json"
            record.parent.mkdir(exist_ok=True)
            with record.open("xb") as handle:
                handle.write(b"{")
            observation = self.monitor()
            after = observation["integrations"]
            assert after["upgrade"] is None and "upgrade_unavailable" in observation["uncertain"]
            assert after["runtime"] == runtime and after["services"] == view["services"]
            assert after["readiness"]["healthy"] is True and record.read_bytes() == b"{"
            print("PASS unreadable upgrade status preserves independent readiness and services")

    def live(self, enabled, metrics=None):
        if metrics is not None:
            with (self.work / "node.toml").open("a", encoding="utf-8") as profile:
                profile.write('\n[telemetry.metrics]\nenabled=true\nbind_address="127.0.0.1"\n'
                              f'port={metrics}\n')
        log = self.work / "node.log"
        with log.open("wb") as output:
            process = subprocess.Popen(
                self.launch_args(enabled), stdin=subprocess.PIPE, stdout=output,
                stderr=subprocess.STDOUT, **self.options,
            )
            try:
                wait_for_node(process, self.health)
                self.integrations(enabled, metrics)
            finally:
                process.stdin.close()
                try:
                    process.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=10)
                    raise
                self.check_output(log.read_bytes())
                assert process.returncode == 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    if sys.platform.startswith("linux"):
        with tempfile.TemporaryDirectory(prefix="neo image defaults ") as folder:
            image_defaults(binary, Path(folder))
        print("PASS image entrypoint and CLI select the same ledger and RPC port")
    # Reserve the optional metrics port before choosing all other listeners.
    with tempfile.TemporaryDirectory(prefix="neo node system ") as folder, occupied(0) as metrics:
        test = System(binary, Path(folder).resolve())
        test.plans()
        print("PASS native service plans without service registration")
        test.provision()
        test.preflight()
        test.busy_health()
        print("PASS private Agent setup, offline preflight and explicit health bind failure")
        with test.node():
            test.health_sample(True)
            assert not (test.work / "node.admin.json").exists()
        test.live(False)
        test.live(True, metrics)
        print("PASS default, Agent-only and Web/Agent/explorer reports with unavailable metrics")


if __name__ == "__main__":
    main()
