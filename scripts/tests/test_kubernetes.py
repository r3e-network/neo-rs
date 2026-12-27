"""Check the public single-node example. No cluster or kubeconfig is required."""

import os
from pathlib import Path
import shutil
import subprocess
import unittest

try:
    import tomllib
    import yaml
except ImportError:
    yaml = None

DIRECTORY = Path(__file__).resolve().parents[2] / "deployment/k8s"


@unittest.skipUnless(yaml, "requires Python 3.11+ and PyYAML")
class KubernetesExample(unittest.TestCase):
    def check_lifecycle(self, pod):
        with self.subTest(phase="shutdown"):
            self.assertGreaterEqual(pod["terminationGracePeriodSeconds"], 180)
        node, = pod["containers"]
        self.assertIn("startupProbe", node)
        startup = node["startupProbe"]
        self.assertGreaterEqual(startup["periodSeconds"] * startup["failureThreshold"], 12 * 3600)

    def test_base_allows_bootstrap_before_the_health_listener_opens(self):
        base = yaml.safe_load((DIRECTORY / "statefulset.yaml").read_text(encoding="utf-8"))
        pod = base["spec"]["template"]["spec"]
        self.check_lifecycle(pod)
        node, = pod["containers"]
        ports = {port["name"]: port["containerPort"] for port in node["ports"]}
        env = {e["name"]: e["value"] for e in node["env"]}
        self.assertEqual(env["NEO_HEALTH_BIND"], "0.0.0.0")
        self.assertEqual(ports["health"], int(env["NEO_HEALTH_PORT"]))
        for name, path in (("startup", "/live"), ("liveness", "/live"), ("readiness", "/readyz")):
            probe = node[name + "Probe"]
            self.assertNotIn("exec", probe)
            self.assertEqual(probe["httpGet"], {"path": path, "port": "health"})

    @unittest.skipUnless(shutil.which("kubectl"), "requires kubectl")
    def test_config_ports_and_probes_in_rendered_pod(self):
        rendered = subprocess.check_output(
            ["kubectl", "kustomize", str(DIRECTORY)],
            env={**os.environ, "KUBECONFIG": os.devnull}, timeout=60,
        )
        objects = list(yaml.safe_load_all(rendered))
        self.assertCountEqual([r["kind"] for r in objects], ["Service", "StatefulSet", "ConfigMap"])
        by_kind = {r["kind"]: r for r in objects}
        service = by_kind["Service"]
        stateful = by_kind["StatefulSet"]["spec"]
        template = stateful["template"]
        pod = template["spec"]
        self.check_lifecycle(pod)
        self.assertEqual(stateful["replicas"], 1)
        self.assertEqual(stateful["serviceName"], service["metadata"]["name"])
        self.assertEqual(service["spec"]["clusterIP"], "None")
        self.assertEqual(service["spec"]["selector"], template["metadata"]["labels"])
        self.assertFalse(pod["automountServiceAccountToken"])
        container, = pod["containers"]
        env = {e["name"]: e["value"] for e in container["env"]}
        self.assertEqual(env["NEO_NETWORK"], "mainnet")
        self.assertEqual(env["NEO_STORAGE"], "/data/mainnet")
        self.assertEqual(env["NEO_HEALTH_BIND"], "127.0.0.1")
        self.assertEqual(container["args"], ["run"])
        self.assertTrue(container["securityContext"]["readOnlyRootFilesystem"])
        self.assertTrue(pod["securityContext"]["runAsNonRoot"])

        config = by_kind["ConfigMap"]
        volumes = {v["name"]: v for v in pod["volumes"]}
        mounts = {v["name"]: v["mountPath"] for v in container["volumeMounts"]}
        self.assertEqual(volumes["config"]["configMap"]["name"], config["metadata"]["name"])
        self.assertEqual(mounts["config"] + "/config.toml", env["NEO_CONFIG"])
        self.assertEqual(mounts["data"], "/data")
        self.assertEqual(stateful["volumeClaimTemplates"][0]["metadata"]["name"], "data")
        profile = tomllib.loads(config["data"]["config.toml"])
        self.assertEqual(profile["role"], "full")
        self.assertFalse(profile["rpc"]["enabled"])
        self.assertFalse(profile["telemetry"]["metrics"]["enabled"])
        p2p, = container["ports"]
        entry, = service["spec"]["ports"]
        self.assertEqual((entry["targetPort"], entry["port"]), ("p2p", 10333))
        self.assertEqual((p2p["name"], p2p["containerPort"]), ("p2p", 10333))

        for name, endpoint in (("startup", "livez"), ("liveness", "livez"), ("readiness", "readyz")):
            probe = container[name + "Probe"]
            self.assertNotIn("httpGet", probe)
            command = probe["exec"]["command"]
            self.assertEqual(command[0], "/usr/bin/curl")
            self.assertIn(f"http://127.0.0.1:{env['NEO_HEALTH_PORT']}/{endpoint}", command)
            self.assertLess(int(command[command.index("--max-time") + 1]), probe["timeoutSeconds"])


if __name__ == "__main__":
    unittest.main()
