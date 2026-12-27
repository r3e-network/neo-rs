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


@unittest.skipUnless(yaml and shutil.which("kubectl"), "requires kubectl, Python 3.11+ and PyYAML")
class KubernetesExample(unittest.TestCase):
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
