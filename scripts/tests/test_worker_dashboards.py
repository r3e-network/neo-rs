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


def panels_for(panels, prefixes):
    return [
        panel for panel in panels
        if any(prefix in target["expr"] for target in panel.get("targets", []) for prefix in prefixes)
    ]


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
            workers = panels_for(panels, POOLS)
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
            # Both rows have an offline stat. Check the worker row's own mappings.
            queries = {t["expr"]: (p, t) for p in panels_for(panels, POOLS) for t in p["targets"]}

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

    def test_block_vm_panels_share_a_separate_row_and_target_states(self):
        configurations = []
        for path in DASHBOARDS:
            panels = json.loads((ROOT / path).read_text(encoding="utf-8"))["panels"]
            vm = panels_for(panels, ("neo_block_vm_",))
            self.assertEqual(len(vm), 3, path)
            self.assertEqual(len({p["gridPos"]["y"] for p in vm}), 1)
            for panel in vm:
                self.assertGreaterEqual(panel["gridPos"]["w"], 7)
                self.assertEqual(panel["datasource"]["uid"], "prometheus")
                self.assertNotIn("txid", json.dumps(panel).lower())
                for target in panel["targets"]:
                    self.assertNotIn("_worker_", target["expr"])
                    self.assertIn("{{instance}}", target["legendFormat"])
                    self.assertFalse(target.get("hide"))
            configurations.append([(p["type"], p["targets"], p["fieldConfig"], p["options"]) for p in vm])

            stat, = [p for p in vm if p["type"] == "stat"]
            text = stat["options"]["text"]
            self.assertGreaterEqual(min(text["titleSize"], text["valueSize"]), 12)
            statuses = {t["expr"]: t["refId"] for t in stat["targets"]}
            self.assertTrue(all(t["instant"] and not t["range"] for t in stat["targets"]))
            self.assertEqual(len(set(statuses.values())), 3)
            for expr, value, expected in [
                (f"neo_block_vm_tracked and {ONLINE}", 0, "Idle"),
                ('up{job="neo-node"} == 0', 0, "Offline"),
                (f"{ONLINE} unless neo_block_vm_tracked", 1, "No metric"),
            ]:
                self.assertEqual(mapped_text(stat, statuses[expr], value), expected)
        self.assertEqual(*configurations)

    def test_block_vm_charts_distinguish_running_age_from_ended_and_untracked(self):
        for path in DASHBOARDS:
            panels = json.loads((ROOT / path).read_text(encoding="utf-8"))["panels"]
            charts = [p for p in panels_for(panels, ("neo_block_vm_",)) if p["type"] == "timeseries"]
            queries = {t["expr"]: (p, t) for p in charts for t in p["targets"]}
            age = f"neo_block_vm_oldest_seconds and {ONLINE}"
            self.assertIn(age, queries.keys(), path)
            defaults = queries[age][0]["fieldConfig"]["defaults"]
            self.assertEqual(defaults["unit"], "s")
            self.assertEqual(defaults["thresholds"]["mode"], "absolute")
            self.assertIn(30, [step["value"] for step in defaults["thresholds"]["steps"]])
            self.assertNotEqual(defaults["custom"]["thresholdsStyle"]["mode"], "off")
            self.assertGreater(defaults["custom"]["axisSoftMax"], 30)
            for chart in charts:
                self.assertFalse(chart["fieldConfig"]["defaults"]["custom"]["spanNulls"])
            legends = set()
            for counter in ("neo_block_vm_slow_total", "neo_block_vm_untracked_total"):
                # Old samples in the range must not mask a missing current series.
                expr = f"increase({counter}[5m]) and {counter} and {ONLINE}"
                self.assertIn(expr, queries.keys(), path)
                panel, target = queries[expr]
                self.assertEqual(panel["fieldConfig"]["defaults"]["unit"], "short")
                legends.add(target["legendFormat"])
            self.assertEqual(len(legends), 2)


if __name__ == "__main__":
    unittest.main()
