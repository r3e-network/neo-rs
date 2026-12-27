"""Offline checks for the two provisioned node dashboards."""

import json
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[2]
DASHBOARDS = (
    "monitoring/grafana/dashboards/blockchain.json",
    "deployment/mainnet/monitoring/neo-node-dashboard.json",
)
ONLINE = '(up{job="neo-node"} == 1)'
POOLS = ("neo_witness_worker", "neo_trial_worker")


def mapped_text(panel, ref, value):
    config = panel["fieldConfig"]
    mappings = config["defaults"].get("mappings", [])
    for override in config.get("overrides", []):
        if override["matcher"] == {"id": "byFrameRefID", "options": ref}:
            for prop in override["properties"]:
                if prop["id"] == "mappings":
                    mappings = prop["value"]
    return next(
        mapping["options"][str(value)]["text"]
        for mapping in mappings
        if mapping["type"] == "value" and str(value) in mapping["options"]
    )


class WorkerDashboards(unittest.TestCase):
    def test_worker_panels_match_and_fit_both_grids(self):
        configurations = []
        for path in DASHBOARDS:
            panels = json.loads((ROOT / path).read_text(encoding="utf-8"))["panels"]
            workers = [
                panel for panel in panels
                if any(pool in target["expr"] for target in panel.get("targets", []) for pool in POOLS)
            ]
            self.assertTrue(workers, path)
            self.assertEqual(len(panels), len({p["id"] for p in panels}))
            occupied = set()
            for panel in panels:
                pos = panel["gridPos"]
                self.assertLessEqual(pos["x"] + pos["w"], 24)
                cells = {(pos["x"] + x, pos["y"] + y)
                         for x in range(pos["w"]) for y in range(pos["h"])}
                self.assertTrue(cells.isdisjoint(occupied), (path, panel["id"]))
                occupied.update(cells)
            for panel in workers:
                self.assertEqual(panel["datasource"]["uid"], "prometheus")
                self.assertGreaterEqual(panel["gridPos"]["w"], 10)
                targets = panel["targets"]
                self.assertEqual(len(targets), len({t["refId"] for t in targets}))
                names = {pool: set() for pool in POOLS}
                for target in targets:
                    self.assertFalse(target.get("hide"))
                    self.assertIn("{{instance}}", target["legendFormat"])
                    for pool in POOLS:
                        if pool in target["expr"]:
                            names[pool].add(target["legendFormat"])
                self.assertTrue(all(names.values()))
                self.assertTrue(names[POOLS[0]].isdisjoint(names[POOLS[1]]))
            configurations.append([(p["type"], p["targets"], p["fieldConfig"]) for p in workers])
        self.assertEqual(*configurations)

    def test_worker_series_keep_target_state_and_independent_deadlines(self):
        for path in DASHBOARDS:
            panels = json.loads((ROOT / path).read_text(encoding="utf-8"))["panels"]
            queries = {t["expr"]: (p, t) for p in panels for t in p.get("targets", [])}

            def status(expr, value):
                self.assertIn(expr, queries.keys())
                panel, target = queries[expr]
                self.assertEqual(panel["type"], "stat")
                # Grafana otherwise shrinks status labels below 9px when
                # several instances and both worker types appear together.
                text = panel["options"]["text"]
                self.assertGreaterEqual(text["titleSize"], 12)
                self.assertGreaterEqual(text["valueSize"], 12)
                self.assertTrue(target["instant"])
                self.assertFalse(target["range"])
                return mapped_text(panel, target["refId"], value)

            offline = status('up{job="neo-node"} == 0', 0)
            for prefix in POOLS:
                capacity = f"{prefix}_capacity"
                cold = status(f"{capacity} and {ONLINE}", 0)
                missing = status(f"{ONLINE} unless {capacity}", 1)
                self.assertEqual(len({offline, cold, missing}), 3)
                self.assertIn(f"({prefix}_overdue > 0) and {ONLINE}", queries)

                # A filtering comparison preserves a positive divisor and omits
                # zero. A bool comparison would report the wrong utilization.
                load = f"({prefix}_in_flight / ({capacity} > 0)) and {ONLINE}"
                age = f"{prefix}_oldest_overdue_seconds and {ONLINE}"
                deferred = f"increase({prefix}_deferred_total[5m]) and {ONLINE}"
                for expr, unit in [(load, "percentunit"), (age, "s"), (deferred, "short")]:
                    self.assertIn(expr, queries.keys())
                    chart, _ = queries[expr]
                    self.assertEqual(chart["type"], "timeseries")
                    defaults = chart["fieldConfig"]["defaults"]
                    self.assertEqual(defaults["unit"], unit)
                    self.assertFalse(defaults["custom"]["spanNulls"])
                defaults = queries[age][0]["fieldConfig"]["defaults"]
                self.assertEqual(defaults["thresholds"]["mode"], "absolute")
                self.assertIn(30, [step["value"] for step in defaults["thresholds"]["steps"]])
                self.assertNotEqual(defaults["custom"]["thresholdsStyle"]["mode"], "off")
                self.assertGreater(defaults["custom"]["axisSoftMax"], 30)


if __name__ == "__main__":
    unittest.main()
