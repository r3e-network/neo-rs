"""Check monitoring rules, documentation and the optional exchange stack offline."""

import json
from pathlib import Path
import re
import unittest

try:
    import yaml
except ImportError:
    yaml = None


ROOT = Path(__file__).resolve().parents[2]
EXCHANGE = ROOT / "deployment/exchange"


def load(relative):
    return yaml.safe_load((EXCHANGE / relative).read_text(encoding="utf-8"))


@unittest.skipUnless(yaml, "requires PyYAML")
class MonitoringGuide(unittest.TestCase):
    def test_guide_lists_each_provisioned_alert_and_severity(self):
        alerts = []
        for path in (ROOT / "monitoring/prometheus/alerts").glob("*.yml"):
            for group in yaml.safe_load(path.read_text(encoding="utf-8"))["groups"]:
                for rule in group["rules"]:
                    if "alert" in rule:
                        alerts.append((rule["alert"], rule["labels"]["severity"]))
        self.assertTrue(alerts)
        guide = (ROOT / "docs/MONITORING.md").read_text(encoding="utf-8")
        section = guide.split("## Alerts\n", 1)[1].split("\n## ", 1)[0]
        rows = re.findall(r"^\| `([^`]+)` \| (\w+) \|", section, re.MULTILINE)
        self.assertCountEqual(rows, alerts)


@unittest.skipUnless(yaml, "requires PyYAML")
class ExchangeMonitoring(unittest.TestCase):
    def setUp(self):
        self.nodes = load("docker-compose.yml")["services"]
        self.monitor = load("compose.monitoring.yml")["services"]

    def test_agent_clients_stay_on_their_gateway_loopback(self):
        agents = load("compose.agent.yml")["services"]
        self.assertEqual(set(agents), {"neo-exchange-a", "neo-exchange-b", "agent-a", "agent-b"})
        clients = ("monitor", "receipt", "scan", "outbox")
        for label in ("a", "b"):
            name = "neo-exchange-" + label
            gateway = agents[name]
            self.assertEqual(set(gateway), {"command", "volumes"})
            self.assertNotIn("--agent", self.nodes[name]["command"])
            self.assertEqual(gateway["command"], self.nodes[name]["command"] + [
                "--agent", "--agent-token-file", "/run/secrets/agent.token",
            ])
            self.assertFalse(any(port.endswith(":49342") for port in self.nodes[name]["ports"]))
            client = agents["agent-" + label]
            self.assertEqual(client["network_mode"], "service:" + name)
            self.assertEqual(client["profiles"], ["agent-tools"])
            self.assertEqual(client["user"], "10001:10001")
            self.assertEqual(client["entrypoint"], ["python3", "-B"])
            self.assertTrue(client["read_only"])
            self.assertEqual(client["cap_drop"], ["ALL"])
            self.assertNotIn("ports", client)
            self.assertNotIn("networks", client)
            self.assertNotIn("environment", client)
            credential, = gateway["volumes"]
            self.assertEqual(credential["source"], f"./secrets/agent-{label}.token")
            self.assertEqual(credential["target"], "/run/secrets/agent.token")
            self.assertIn(credential, client["volumes"])
            for bind in client["volumes"]:
                self.assertEqual(bind["type"], "bind")
                self.assertTrue(bind["read_only"])
                self.assertFalse(bind["bind"]["create_host_path"])
            code = {bind["source"]: bind["target"] for bind in client["volumes"] if bind != credential}
            self.assertEqual(len(client["volumes"]), len(clients) + 1)
            self.assertEqual(code, {f"../../scripts/agent_{key}.py": f"/client/agent_{key}.py"
                                    for key in clients})
            self.assertEqual(client["working_dir"], "/client")
            for path in code:
                self.assertTrue((EXCHANGE / path).is_file())

    def test_additive_loopback_only_and_separate_credentials(self):
        self.assertEqual(set(self.monitor), {"prometheus", "grafana"})
        self.assertEqual(self.monitor["prometheus"]["ports"], ["127.0.0.1:9092:9090"])
        self.assertEqual(self.monitor["grafana"]["ports"], ["127.0.0.1:3000:3000"])
        ports = [entry.split(":")[-2] for service in [*self.nodes.values(), *self.monitor.values()]
                 for entry in service["ports"]]
        self.assertEqual(len(ports), len(set(ports)))
        self.assertNotIn("rpc_pass", str(self.monitor))
        self.assertNotIn("/run/secrets/rpc.pem", str(self.monitor))
        for label in ("a", "b"):
            node = self.nodes[f"neo-exchange-{label}"]
            self.assertIn("/run/secrets/rpc_pass", node["command"])
            cert = node["environment"]["NEO_RPC_TLS_CERT"]
            self.assertEqual(cert, "/run/secrets/rpc.pem")
            private = {v["target"]: v for v in node["volumes"] if isinstance(v, dict)}
            self.assertEqual(set(private), {cert, "/run/secrets/rpc_pass"})
            self.assertEqual(private[cert]["source"], f"./secrets/rpc-{label}.pem")
            self.assertEqual(private["/run/secrets/rpc_pass"]["source"], "./secrets/rpc_pass")
            for volume in private.values():
                self.assertEqual(volume["type"], "bind")
                self.assertTrue(volume["read_only"])
                self.assertFalse(volume["bind"]["create_host_path"])
        grafana = self.monitor["grafana"]
        self.assertEqual(grafana["user"], "472:0")
        password = grafana["environment"]["GF_SECURITY_ADMIN_PASSWORD__FILE"]
        mount, = [v for v in grafana["volumes"] if isinstance(v, dict) and v["target"] == password]
        self.assertTrue(mount["read_only"])
        self.assertFalse(mount["bind"]["create_host_path"])
        self.assertEqual(mount["source"], "./secrets/grafana_admin_password")

    def test_both_live_targets_and_distinct_dashboard_series(self):
        prometheus, grafana = self.monitor["prometheus"], self.monitor["grafana"]
        self.assertTrue(set(prometheus["networks"]) & set(grafana["networks"]))
        targets = set()
        for name, node in self.nodes.items():
            self.assertTrue(set(prometheus["networks"]) & set(node["networks"]))
            self.assertFalse(set(grafana["networks"]) & set(node["networks"]))
            self.assertEqual(node["environment"]["NEO_HEALTH_BIND"], "0.0.0.0")
            targets.add(f"{name}:{node['environment']['NEO_HEALTH_PORT']}")
        self.assertEqual(len(targets), 2)
        config = load("monitoring/prometheus.yml")
        scrape, = config["scrape_configs"]
        self.assertEqual(scrape["job_name"], "neo-node")
        static, = scrape["static_configs"]
        self.assertCountEqual(static["targets"], targets)
        self.assertEqual(config["rule_files"], ["/etc/prometheus/exchange-alerts.yml"])
        self.assertIn("./monitoring/prometheus.yml:/etc/prometheus/prometheus.yml:ro",
                      prometheus["volumes"])
        self.assertIn("./monitoring/alerts.yml:/etc/prometheus/exchange-alerts.yml:ro",
                      prometheus["volumes"])
        rules = load("monitoring/alerts.yml")["groups"][0]["rules"]
        self.assertIn('up{job="neo-node"} == 0', [rule["expr"] for rule in rules])
        source, = load("../../monitoring/grafana/datasources.yml")["datasources"]
        self.assertEqual(source["url"], "http://prometheus:9090")
        provider, = load("../../monitoring/grafana/dashboards.yml")["providers"]
        for name in ("datasources", "dashboards"):
            self.assertIn(f"../../monitoring/grafana/{name}.yml:"
                          f"/etc/grafana/provisioning/{name}/{name}.yml:ro", grafana["volumes"])
        self.assertIn(f"./monitoring/dashboards:{provider['options']['path']}:ro", grafana["volumes"])
        path = EXCHANGE / "monitoring/dashboards/exchange.json"
        dashboard = json.loads(path.read_text(encoding="utf-8"))
        self.assertTrue(dashboard["panels"])
        ready = 'neo_node_role_ready{job="neo-node",role="exchange"}'
        current = 'neo_node_role_sample_current{job="neo-node",role="exchange"}'
        role_alert, = (r for r in rules if r["alert"] == "NeoExchangeRoleUnavailable")
        self.assertIn(ready, role_alert["expr"])
        queries = []
        for panel in dashboard["panels"]:
            self.assertEqual(panel["datasource"]["uid"], source["uid"])
            for target in panel["targets"]:
                self.assertIn("{{instance}}", target["legendFormat"])
                queries.append(target["expr"])
        self.assertIn(ready, queries)
        self.assertIn(current, queries)
        queries.extend(r["expr"] for r in rules)
        metrics = set(re.findall(r"\bneo_\w+", "\n".join(queries)))
        catalog = (ROOT / "docs/METRICS.md").read_text(encoding="utf-8")
        self.assertFalse({m for m in metrics if f"`{m}`" not in catalog})


if __name__ == "__main__":
    unittest.main()
