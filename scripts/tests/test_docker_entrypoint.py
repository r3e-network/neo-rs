"""Exercise the image entrypoint with a local CLI recorder and no Docker daemon."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

try:
    import yaml
except ImportError:
    yaml = None


ENTRYPOINT = Path(__file__).resolve().parents[1] / "docker-entrypoint.sh"


@unittest.skipUnless(yaml, "requires PyYAML")
class DockerComposeTests(unittest.TestCase):
    def test_node_containers_allow_time_to_drain_and_flush(self):
        for relative, names in (
            ("docker-compose.yml", ("neo-node",)),
            ("deployment/mainnet/docker-compose.yml", ("neo-node",)),
            ("deployment/exchange/docker-compose.yml", ("neo-exchange-a", "neo-exchange-b")),
        ):
            path = ENTRYPOINT.parents[1] / relative
            services = yaml.safe_load(path.read_text(encoding="utf-8"))["services"]
            for name in names:
                with self.subTest(template=relative, service=name):
                    node = services[name]
                    self.assertEqual(node.get("stop_grace_period"), "180s")
                    self.assertEqual(node["restart"], "unless-stopped")


@unittest.skipUnless(os.name == "posix" and shutil.which("bash"), "requires POSIX Bash")
class DockerEntrypointTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        # Only redirect the image's fixed writable paths to the disposable cwd.
        script = ENTRYPOINT.read_text().replace("/data/", "./data/")
        self.entry = self.root / "entrypoint.sh"
        self.entry.write_text(script.replace("/tmp/neo_rpc_port", "./neo_rpc_port"))
        recorder = self.root / "neo-node"
        recorder.write_text("""#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
if "--docker-defaults" in args:
    with open("probe.json", "w") as record:
        json.dump(args, record)
    if len(args) != 3 or args[:2] != ["--docker-defaults", "--config"]:
        sys.exit(2)
    if args[2] == "bad.toml":
        sys.exit("invalid TOML")
    print("neofs" if args[2] == "storage profile.toml" else os.getenv("PROFILE_HINT", "n3 - - - -"))
    sys.exit()
empty = [k for k, v in os.environ.items() if k.startswith("NEO_") and v == ""]
print(json.dumps(dict(args=args, empty=empty, network=os.getenv("NEO_NETWORK"),
                      backend=os.getenv("NEO_BACKEND"), port=os.getenv("NEO_RPC_PORT"))))
""")
        recorder.chmod(0o700)

    def launch(self, *args, fails=False, **overrides):
        env = dict(PATH=f"{self.root}:{os.environ['PATH']}", HOME=str(self.root))
        env.update(overrides)
        result = subprocess.run(["bash", self.entry, *args], cwd=self.root, env=env,
                                capture_output=True, text=True, timeout=10)
        if fails:
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")
            return result
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.startswith("{"), result.stdout)
        return result

    def invoke(self, *args, **overrides):
        return json.loads(self.launch(*args, **overrides).stdout)

    def test_standalone_commands_skip_n3_setup(self):
        for args in (["agent", "init", "--dir", "new client", "--with-control"],
                     ["service", "plan", "--work-dir", "/data", "--", "--config", "node.toml",
                      "--web", "--admin-token-file", "web token", "--autoupgrade"],
                     ["service", "status", "--name", "node"],
                     ["sync-status", "--storage", "local ledger", "--json"],
                     ["sync-status", "--storage", "local ledger", "--json", "--follow"],
                     ["devnet", "--nodes", "1", "--init-only"],
                     ["localnet", "--nodes", "4", "--web", "--explorer"],
                     ["--web", "--admin-port", "49340", "devnet", "--nodes", "1"],
                     ["devnet", "--nodes", "7", "--agent", "--agent-token-file", "read.token"],
                     ["devnet", "--role", "full"], ["roles"], ["init", "--role", "exchange"],
                     ["--init-config=neofs"], ["--upgrade-dir", "new plans", "upgrade", "status"]):
            with self.subTest(args=args):
                self.assertEqual(self.invoke(*args, NEO_CONFIG="unused.toml")["args"], args)
        self.assertFalse((self.root / "data").exists())
        self.assertFalse((self.root / "neo_rpc_port").exists())

    def test_all_non_run_commands_bypass_the_image_profile(self):
        (self.root / "bad.toml").write_text("[")
        for command in (
            "devnet localnet agent service sync-status init roles doctor decode-id export-acc export-ncsp "
            "import-ncsp dump-storage migrate-engine tui attach mcp db snapshot wallet ncsp "
            "verify-audit rebuild-mpt snap-sync prune-history snapshot-export snapshot-import "
            "neofs-snap-sync upgrade help"
        ).split():
            with self.subTest(command=command):
                result = self.launch(command, NEO_CONFIG="bad.toml")
                self.assertEqual(json.loads(result.stdout)["args"], [command])
                self.assertEqual(result.stderr, "")
        self.assertFalse((self.root / "probe.json").exists())
        self.assertFalse((self.root / "data").exists())

    def test_upgrade_and_mcp_preserve_only_the_callers_arguments(self):
        (self.root / "node.toml").write_text('role = "full"\n')
        for args in (["upgrade", "check", "--json"],
                     ["upgrade", "status", "--upgrade-dir", "plans", "--json"],
                     ["upgrade", "stage", "--binary", "candidate", "--config", "node.toml"],
                     ["upgrade", "apply"], ["upgrade", "rollback"],
                     ["mcp", "--agent-url", "http://127.0.0.1:49342/mcp",
                      "--token-file", "private token"]):
            with self.subTest(args=args):
                result = self.launch(*args, NEO_CONFIG="node.toml" if "status" in args else "")
                self.assertEqual(json.loads(result.stdout)["args"], args)
                self.assertEqual(result.stderr, "")
        self.assertFalse((self.root / "data").exists())

    def test_read_only_install_warns_without_changing_startup_or_preflight(self):
        self.assertNotIn("replace the container image", self.launch("--autoupgrade").stderr)
        installation = self.root / "image bin"
        installation.mkdir()
        (self.root / "neo-node").rename(installation / "neo-node")
        installation.chmod(0o555)
        self.addCleanup(installation.chmod, 0o700)
        if os.access(installation, os.W_OK):
            self.skipTest("requires an unprivileged account")
        path = f"{installation}:{os.environ['PATH']}"
        args = ["run", "--autoupgrade", "--upgrade-dir", "./upgrades", "--agent",
                "--agent-token-file", "private token"]
        result = self.launch(*args, PATH=path)
        self.assertEqual(json.loads(result.stdout)["args"][-len(args):], args)
        self.assertIn("replace the container image", result.stderr)
        for command in [args + ["--check-config"], ["--check-config", *args], []]:
            with self.subTest(command=command):
                self.assertNotIn("replace the container image", self.launch(*command, PATH=path).stderr)

    def test_neofs_preserves_explicit_options(self):
        wrapper = "storage profile.toml"
        (self.root / wrapper).write_text('role = "neofs"\n')
        for args, env in [
            (["--role", "neofs", "--check-config"], {}),
            (["--role", "neofs", "--agent", "--agent-token-file", "read.token"], {}),
            (["run", "--role=NeoFS", "--web", "--network", "testnet"], {}),
            (["--check-config"], {"NEO_ROLE": "neofs"}),
            (["run", "-c", wrapper, "--check-config"], {}),
            ([f"--config={wrapper}", "--web"], {}),
            (["--show-role"], {"NEO_CONFIG": wrapper}),
        ]:
            with self.subTest(args=args):
                result = self.invoke(*args, **env)
                self.assertEqual(result["args"], args)
                self.assertIsNone(result["network"])
                self.assertIsNone(result["backend"])
                self.assertIsNone(result["port"])
        for network, backend in (("mainnet", "memory"), ("testnet", "mdbx")):
            result = self.invoke("--role=neofs", NEO_NETWORK=network, NEO_BACKEND=backend)
            self.assertEqual((result["network"], result["backend"]), (network, backend))
        self.assertFalse((self.root / "data").exists())

    def test_n3_defaults_and_overrides(self):
        # Clap treats an image ENV just like an explicit operator selection.
        dockerfile = (ENTRYPOINT.parents[1] / "Dockerfile").read_text()
        self.assertNotRegex(dockerfile, r"(?m)^\s*(?:ENV\s+)?NEO_(?:NETWORK|BACKEND)=")
        self.assertEqual(self.invoke()["args"], [
            "--network", "testnet", "--storage", "./data/testnet",
            "--health-bind", "127.0.0.1", "--health-port", "8080", "--backend", "mdbx",
        ])
        result = self.invoke("--role", "candidate", "--show-role")
        self.assertEqual(result["args"], [
            "--network", "testnet", "--storage", "./data/testnet",
            "--health-bind", "127.0.0.1", "--health-port", "8080",
            "--backend", "mdbx", "--role", "candidate", "--show-role",
        ])
        self.assertEqual(result["port"], "20332")
        (self.root / "neofs").write_text('role = "full"\n')
        args = ["--config", "neofs", "--storage", "devnet", "--backend=memory",
                "--health-port", "9000", "--health-bind=127.0.0.1", "--show-role"]
        self.assertEqual(self.invoke(*args)["args"], ["--network", "testnet", *args])

    def test_network_selects_default_store_and_port(self):
        for args in (["--network", "mainnet"], ["run", "--network=mainnet"], ["--network", " Main "]):
            with self.subTest(args=args):
                result = self.invoke(*args)
                self.assertEqual(result["args"][-len(args):], args)
                self.assertIn("./data/mainnet", result["args"])
                self.assertNotIn("./data/testnet", result["args"])
                self.assertEqual(result["port"], "10332")
        result = self.invoke("--network=testnet", NEO_NETWORK="mainnet")
        self.assertIn("./data/testnet", result["args"])
        self.assertEqual(result["port"], "20332")
        self.assertIn("./data/mainnet", self.invoke(NEO_NETWORK="MAIN")["args"])

    def test_compose_empty_values_are_omitted(self):
        empty = dict(NEO_CONFIG="", NEO_STORAGE="", NEO_RPC_PORT="", NEO_LISTEN_PORT="",
                     NEO_RPC_USER="", NEO_RPC_PASS="", NEO_NETWORK="", NEO_BACKEND="")
        for args in ([], ["roles"], ["devnet", "--init-only"], ["--role", "neofs"]):
            with self.subTest(args=args):
                self.assertEqual(self.invoke(*args, **empty)["empty"], [])

    def test_effective_config_and_explicit_storage(self):
        (self.root / "node.toml").write_text('[rpc]\nport = 45454\n')
        args = ["run", "--network=mainnet", "--config", "node.toml", "--show-role"]
        result = self.invoke(*args, NEO_CONFIG="stale.toml", PROFILE_HINT="n3 - - - 45454")
        self.assertIn("./data/mainnet", result["args"])
        # No injected environment port overriding the selected TOML.
        self.assertIsNone(result["port"])
        self.assertEqual((self.root / "neo_rpc_port").read_text().strip(), "45454")
        result = self.invoke("--network", "mainnet", NEO_CONFIG="node.toml",
                             NEO_RPC_PORT="43210", NEO_STORAGE="./pinned")
        self.assertIn("./pinned", result["args"])
        self.assertEqual(result["port"], "43210")
        result = self.invoke("--network", "mainnet", "--storage=chosen", "--rpc-port", "41234",
                             NEO_RPC_PORT="43210", NEO_STORAGE="./wrong")
        self.assertIn("--storage=chosen", result["args"])
        self.assertFalse((self.root / "wrong").exists())
        self.assertEqual((self.root / "neo_rpc_port").read_text().strip(), "41234")

    def test_magic_selects_storage_without_an_implicit_public_profile(self):
        for args, env, expected in [
            (["--role", "full", "--network-magic", "1234"], {}, 1234),
            (["run", "--role=full", "--network-magic=0900"], {"NEO_NETWORK_MAGIC": "42"}, 900),
            (["--role=exchange", "--web"], {"NEO_NETWORK_MAGIC": "4294967295"}, 4294967295),
            (["run", "--network-magic=384"], {"NEO_ROLE": "full"}, 384),
        ]:
            with self.subTest(args=args):
                result = self.invoke(*args, **env)
                self.assertNotIn("--network", result["args"])
                self.assertIsNone(result["network"])
                self.assertIsNone(result["port"])
                self.assertIn(f"./data/private-{expected}", result["args"])
                self.assertEqual(result["args"][-len(args):], args)
        self.assertFalse((self.root / "data/testnet").exists())
        self.assertFalse((self.root / "data/mainnet").exists())
        self.assertIn("--role", self.launch("--network-magic", "1234", fails=True).stderr)

    def test_named_network_precedes_inferred_type_in_legacy_profiles(self):
        (self.root / "profile").write_text("[network]\nnetwork_type='mainnet'\n")
        for args, env, inferred, expected in [
            ([], {"NEO_NETWORK": "testnet"}, 860833102, "testnet"),
            (["run", "--network=main"], {}, 894710606, "mainnet"),
            (["--network", "test"], {}, 1313165136, "testnet"),
            (["--network", "testnet"], {"NEO_NETWORK": "mainnet"}, 860833102, "testnet"),
            ([], {}, 860833102, "mainnet"),
        ]:
            with self.subTest(args=args, env=env, inferred=inferred):
                result = self.invoke(*args, NEO_CONFIG="profile",
                                     PROFILE_HINT=f"n3 type-{inferred} - - -", **env)
                self.assertIn(f"./data/{expected}", result["args"])
                if args:
                    self.assertEqual(result["args"][-len(args):], args)

    def test_conflicting_explicit_networks_fail_before_creating_storage(self):
        (self.root / "profile").write_text("[network]\nnetwork_magic=860833102\n")
        for args, env in [
            (["--network=main", "--network-magic=894710606"], {}),
            (["--role=full", "--network", "test", "--network-magic", "860833102"], {}),
            (["--network-magic=860833102"], {"NEO_NETWORK": "testnet"}),
            (["--network=main"], {"NEO_NETWORK_MAGIC": "00123"}),
            (["-cprofile", "--network=testnet"], {"PROFILE_HINT": "n3 860833102 - - -"}),
            (["-cprofile", "--network-magic=123"], {"PROFILE_HINT": "n3 860833102 - - -"}),
        ]:
            with self.subTest(args=args, env=env):
                self.assertIn("conflicts", self.launch(*args, fails=True, **env).stderr)
                self.assertFalse((self.root / "data").exists())
        args = ["--network", " Main ", "--network-magic", "00860833102"]
        self.assertIn("./data/mainnet", self.invoke(*args)["args"])

    def test_private_type_without_a_role_matches_the_inferred_network(self):
        (self.root / "private.toml").write_text('[network]\nnetwork_type = "private"\n')
        profile = dict(NEO_CONFIG="private.toml", PROFILE_HINT="n3 type-1313165136 - - -")
        result = self.invoke(**profile)["args"]
        self.assertEqual(result[result.index("--network-magic") + 1], "1313165136")
        self.assertIn("./data/private-1313165136", result)
        for options, env, magic in [
            ([], dict(NEO_NETWORK_MAGIC="719"), "719"),
            (["--network-magic=812"], {}, "812"),
            (["--role", "dev"], {}, "1313165136"),
        ]:
            with self.subTest(options=options):
                result = self.invoke(*options, **profile, **env)["args"]
                self.assertNotIn("--network-magic", result)
                self.assertIn("./data/private-" + magic, result)
                if "dev" in options:
                    self.assertNotIn("--backend", result)
        bad = ["--network", "testnet", "run", "--network", "mainnet"]
        self.assertEqual(self.invoke(*bad, **profile)["args"][-len(bad):], bad)

    def test_private_profile_overrides_remain_explicit_for_rust(self):
        (self.root / "private.toml").write_text('role="dev"\n[network]\nnetwork_magic=55\n')
        profile = dict(NEO_CONFIG="private.toml", PROFILE_HINT="n3 55 set set -",
                       NEO_STORAGE="specific dir", NEO_BACKEND="memory")
        used = self.invoke(**profile)
        self.assertIn("specific dir", used["args"])
        self.assertIn("memory", used["args"])
        args = ["--storage", "service", "--backend=mdbx", "--admin-token-file", "devnet", "--web"]
        used = self.invoke(*args, **profile)
        self.assertEqual(used["args"][-len(args):], args)
        self.assertIn("--health-port", used["args"])
        self.assertNotIn("specific dir", used["args"])
        self.assertNotIn("--backend", used["args"])
        failure = self.launch(*args, **profile, NEO_NETWORK="testnet", fails=True)
        self.assertIn("conflicts", failure.stderr)
        self.assertFalse((self.root / "data/testnet").exists())

    def test_invalid_magic_cannot_become_a_ledger_path(self):
        for magic in ("-2", "4294967296", "1.2", "1/2"):
            with self.subTest(magic=magic):
                self.launch("--role", "dev", "--network-magic=" + magic, fails=True)
        self.assertFalse((self.root / "data").exists())

    def test_builtin_magic_and_ordinary_profiles(self):
        (self.root / "profile").write_text('role = "full"\n')
        for args, metadata, network, port in [
            (["run", "-cprofile"], "n3 - - - -", "testnet", 20332),
            (["-c=profile"], "n3 860833102 - - -", "mainnet", 10332),
            (["--config=profile"], "n3 894710606 - - -", "testnet", 20332),
            (["--network-magic=860833102"], "", "mainnet", 10332),
            (["--network-magic", "894710606"], "", "testnet", 20332),
        ]:
            with self.subTest(args=args):
                result = self.invoke(*args, PROFILE_HINT=metadata)
                self.assertIn(f"./data/{network}", result["args"])
                self.assertIn(network, result["args"])
                self.assertEqual((self.root / "neo_rpc_port").read_text().strip(), str(port))

    def test_profile_storage_and_backend_are_independent(self):
        name = "private chain.toml"
        (self.root / name).write_text('[network]\nnetwork_type = "private"\n')
        args = ["run", "--role=full", "--network-magic", "512", "--agent",
                "--agent-token-file", "client token", "--web"]
        for path in ("set", "-"):
            for backend in ("set", "-"):
                with self.subTest(path=path, backend=backend):
                    hints = f"n3 type-1313165136 {path} {backend} 31332"
                    result = self.invoke(*args, NEO_CONFIG=name, PROFILE_HINT=hints)
                    self.assertEqual(json.loads((self.root / "probe.json").read_text()),
                                     ["--docker-defaults", "--config", name])
                    self.assertEqual(result["args"][-len(args):], args)
                    self.assertEqual("--storage" in result["args"], path == "-")
                    self.assertEqual("./data/private-512" in result["args"], path == "-")
                    self.assertEqual("--backend" in result["args"], backend == "-")
                    self.assertNotIn("--network", result["args"])
                    self.assertIsNone(result["port"])
                    self.assertIsNone(result["backend"])
                    self.assertEqual((self.root / "neo_rpc_port").read_text().strip(), "31332")
        # With a private committee in the TOML, no public --network is allowed.
        result = self.invoke("-c", name, PROFILE_HINT="n3 99102612 - set -")
        self.assertIn("./data/private-99102612", result["args"])
        self.assertNotIn("--network", result["args"])
        self.assertNotIn("--backend", result["args"])
        self.assertFalse((self.root / "data/testnet").exists())

    def test_profile_probe_failure_never_falls_back_to_public_defaults(self):
        (self.root / "bad.toml").write_text("[")
        self.assertIn("invalid TOML", self.launch("-c", "bad.toml", fails=True).stderr)
        (self.root / "ok.toml").write_text('role = "full"\n')
        for invalid in ("", "n3 opaque - - -", "n3 1 unknown - -", "n3 1 set set 3 extra"):
            with self.subTest(invalid=invalid):
                self.launch("-c", "ok.toml", fails=True, PROFILE_HINT=invalid)
        self.assertFalse((self.root / "data").exists())

    def test_write_checks_only_remove_their_own_files(self):
        paths = ["chosen storage", "plugins"]
        for path in paths:
            (self.root / path).mkdir()
            (self.root / path / ".write_test").write_text("keep")
        self.invoke("--storage", paths[0], NEO_PLUGINS_DIR=paths[1])
        for path in paths:
            directory = self.root / path
            self.assertEqual([p.name for p in directory.iterdir()], [".write_test"])
            self.assertEqual((directory / ".write_test").read_text(), "keep")
