#!/usr/bin/env python3
"""Offline protocol and CLI checks for agent_monitor.py (no listener or node)."""

import contextlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import agent_monitor as monitor
else:
    import agent_monitor as monitor


TOKEN = "offline-monitor-read-token-only-" * 2
PRIVATE = "do not export arbitrary backend text"
META = "io.modelcontextprotocol/"
TIP = "0x" + "e" * 64
HASHES = ["0x" + format(n, "064x") for n in range(10, 75)]
NOW = 100_000


class AgentMonitorTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.token = Path(folder.name) / "read.token"
        self.token.write_bytes((TOKEN + "\r\n").encode())
        self.token.chmod(0o600)
        http = patch.object(monitor.http.client, "HTTPConnection")
        self.addCleanup(http.stop)
        self.http = http.start()
        clock = patch.object(monitor.time, "time_ns", return_value=NOW * 1_000_000)
        self.addCleanup(clock.stop)
        self.clock = clock.start()
        elapsed = patch.object(monitor.time, "monotonic_ns", return_value=0)
        self.addCleanup(elapsed.stop)
        self.elapsed = elapsed.start()
        self.conn = self.http.return_value
        self.conn.getresponse.side_effect = self.reply
        self.calls = []
        self.failed_tool = None
        self.discovery = {
            "resultType": "complete", "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}}, "_meta": {META + "serverInfo": {"readOnly": True}},
        }
        self.tip = {"network_magic": 42, "current_height": 10, "tip_hash": TIP}
        self.node = dict(self.tip, block_count=11, header_lag=0, fast_sync=False,
                         role="candidate", sample_status="fresh", reason="prepare",
                         observed_at_unix_ms=NOW, sample_age_ms=10,
                         role_status={"state": "validating", "ready": True,
                                      "observed_height": 10, "signing_height": 11},
                         next_check=PRIVATE)
        self.consensus = dict(self.node, dbft_state="validating",
                              consensus={"height": 11, "view": 2, "quorum": 3, "commits": 1})
        self.batch = dict(self.tip, mempool_atomic=False, not_found_scope="local_only", statuses=[])
        self.tools = {
            "neo_get_node_status": self.node,
            "neo_get_consensus_status": self.consensus,
            "neo_get_transaction_statuses": self.batch,
        }

    def reply(self):
        method, path, body, headers = self.conn.request.call_args.args
        self.assertEqual((method, path), ("POST", "/mcp"))
        frame = json.loads(body)
        self.assertEqual(frame["jsonrpc"], "2.0")
        params = frame["params"]
        name = params.get("name")
        self.calls.append((name, params.get("arguments")))
        self.assertEqual(headers["Authorization"], "Bearer " + TOKEN)
        self.assertEqual(headers["MCP-Method"], frame["method"])
        self.assertEqual(headers.get("MCP-Name"), name)
        self.assertEqual(headers["MCP-Protocol-Version"], "2026-07-28")
        meta = params["_meta"]
        self.assertEqual(meta[META + "protocolVersion"], headers["MCP-Protocol-Version"])
        for key in ("clientInfo", "clientCapabilities"):
            self.assertIsInstance(meta[META + key], dict)
        if name is None:
            self.assertEqual(frame["method"], "server/discover")
            result = self.discovery
        else:
            self.assertEqual(frame["method"], "tools/call")
            self.assertIn(name, self.tools)
            content = {"type": "text", "text": json.dumps(self.tools[name])}
            result = {"resultType": "complete", "isError": name == self.failed_tool, "content": [content]}
        raw = json.dumps({"id": frame["id"], "jsonrpc": "2.0", "result": result}).encode()
        return Mock(status=200, read=Mock(return_value=raw))

    def run_cli(self, *args, error=None):
        output, logs = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(logs):
            result = monitor.main(["--token-file", str(self.token), *args])
        self.assertEqual(logs.getvalue(), "")
        self.assertNotIn(TOKEN, output.getvalue())
        self.assertNotIn(PRIVATE, output.getvalue())
        lines = [json.loads(line) for line in output.getvalue().splitlines()]
        self.assertTrue(lines)
        self.assertEqual(result, 1 if error else 0)
        for line in lines:
            self.assertGreater(line["observed_at_unix_ms"], 0)
        self.assertEqual(lines[-1]["ok"], error is None)
        self.assertEqual(lines[-1].get("error"), error)
        return lines

    def statuses(self, count):
        self.batch["statuses"] = [
            dict(txid=txid, current_height=10, network_magic=42, status="not_found")
            for txid in HASHES[:count]
        ]
        return self.batch["statuses"]

    def delayed_cli(self, tool, delay_ms, *args):
        self.clock.return_value = NOW * 1_000_000

        def reply():
            response = self.reply()
            if self.calls[-1][0] == tool:
                self.clock.return_value = (NOW + delay_ms) * 1_000_000
            return response

        self.conn.getresponse.side_effect = reply
        line, = self.run_cli(*args)
        return line

    def integrations_report(self):
        report = self.tools["neo_get_integrations"] = {
            "runtime": dict(manager="systemd", os="linux", scope="system", service_name="gate-a",
                            systemd_notify=True, watchdog=False, supervised=True,
                            autoupgrade=True, autoupgrade_active=True),
            "services": [
                dict(id="rpc", state="started", scope="external", port=10332, tls=True),
                dict(id="p2p", state="started", scope="all", port=10333),
                dict(id="web", state="disabled", scope=None, port=None),
                dict(id="agent", state="started", scope="loopback", port=49342),
                dict(id="health", state="started", scope="loopback", port=49344),
                dict(id="metrics", state="unavailable", scope="loopback", port=9090),
                dict(id="webhook", state="started", scope=None, port=None),
                dict(id="explorer", state="disabled", scope=None, port=None),
                dict(id="sidecar", state="disabled", scope=None, port=None),
            ],
            "readiness": dict(network_magic=42, current_height=10, http_status=200, healthy=True,
                              listener_configured=True, readiness_paused=False,
                              sample_status="fresh", sample_age_ms=10),
            "upgrade": dict(
                version="1.3.0", manual_plan=True, apply_at_height=100,
                last_upgraded_at_ms=NOW - 1000, last_rollback_at_ms=None, rollback_available=True,
                autoupgrade=dict(current_version="1.3.0", latest_version=None, result="manual_plan",
                                 checked_at_ms=NOW, next_check_at_ms=NOW + 21_600_000)),
        }
        return report

    def test_integrations_opt_in_order_and_allowlisted_fields(self):
        report = self.integrations_report()
        line, = self.run_cli()
        self.assertNotIn("integrations", line)
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
        self.calls.clear()
        self.statuses(1)
        expected = {
            "runtime": report["runtime"].copy(),
            "services": {s["id"]: {k: v for k, v in s.items() if k != "id"} for s in report["services"]},
            "readiness": dict(same_height=True, **{k: v for k, v in report["readiness"].items()
                                                  if k != "network_magic"}),
            "upgrade": json.loads(json.dumps(report["upgrade"])),
        }
        report["runtime"]["work_dir"] = report["private"] = PRIVATE
        report["readiness"].update(role_status={"note": PRIVATE}, rpc_enabled=True)
        report["upgrade"]["previous_binary"] = report["upgrade"]["autoupgrade"]["url"] = PRIVATE
        for row in report["services"]:
            row.update(loopback_host="127.0.0.1" if row["scope"] == "loopback" else None, address=PRIVATE)
        report["services"][1]["tls"] = True  # Only RPC reports TLS.
        line, = self.run_cli("--tx", HASHES[0], "--consensus", "--integrations", "--network-magic", "42")
        self.assertEqual(self.calls, [
            (None, None), (monitor.NODE, {}), ("neo_get_integrations", {}), (monitor.CONSENSUS, {}),
            (monitor.TRANSACTIONS, {"tx_hashes": HASHES[:1]}),
        ])
        self.assertEqual(line["integrations"], expected)

    def test_integrations_paused_or_at_a_different_height_and_unknown_upgrade(self):
        report = self.integrations_report()
        report["runtime"].update(manager="docker", service_name=None, scope=None, systemd_notify=False)
        report["readiness"].update(http_status=503, healthy=False, readiness_paused=True, readiness_pause_ms=1200)
        report["upgrade"] = None
        line, = self.run_cli("--integrations")
        checks = line["integrations"]
        self.assertIsNone(checks["upgrade"])
        self.assertIn("upgrade_unavailable", line["uncertain"])
        self.assertEqual(checks["runtime"], report["runtime"])
        ready = checks["readiness"]
        self.assertTrue(ready["same_height"])
        self.assertTrue(ready["readiness_paused"])
        self.assertIs(ready["healthy"], False)
        self.assertEqual(ready["http_status"], 503)
        for h in (9, 11):
            report["readiness"]["current_height"] = h
            changed, = self.run_cli("--integrations")
            self.assertIs(changed["integrations"]["readiness"]["same_height"], False)
            self.assertIn("readiness_height_changed", changed["uncertain"])

    def test_integrations_readiness_expires_during_request_or_later_batch(self):
        report = self.integrations_report()
        report["readiness"]["sample_age_ms"] = 4999
        self.statuses(1)
        for delayed, delay, fresh in (
            (monitor.NODE, 100, True), ("neo_get_integrations", 1, True),
            ("neo_get_integrations", 2, False), (monitor.TRANSACTIONS, 2, False),
            (monitor.TRANSACTIONS, -1, False),
        ):
            with self.subTest(delayed=delayed, delay=delay):
                line = self.delayed_cli(delayed, delay, "--integrations", "--tx", HASHES[0])
                ready = line["integrations"]["readiness"]
                self.assertIs(ready["healthy"], True if fresh else None)
                self.assertIs(ready["same_height"], True if fresh else None)
                self.assertEqual(ready["http_status"], 200 if fresh else None)
                self.assertEqual("readiness_sample" in line["uncertain"], not fresh)

    def test_integrations_clock_reversal_after_receiving_readiness_cannot_revive_it(self):
        self.node["sample_age_ms"] = 4901
        self.integrations_report()["readiness"]["sample_age_ms"] = 4901
        self.statuses(1)
        received = []

        def reply():
            response = self.reply()
            tool = self.calls[-1][0]
            offsets = {"neo_get_integrations": 100, monitor.TRANSACTIONS: 99}
            if tool in offsets:
                # Advance the clock exactly when the client receives the response body.
                def read(limit):
                    self.clock.return_value = (NOW + offsets[tool]) * 1_000_000
                    received.append((tool, offsets[tool]))
                    return response.read.return_value[:limit]
                response.read.side_effect = read
            return response

        self.conn.getresponse.side_effect = reply
        line, = self.run_cli("--integrations", "--tx", HASHES[0])
        self.assertEqual(received, [("neo_get_integrations", 100), (monitor.TRANSACTIONS, 99)])
        self.assertEqual(line["observed_at_unix_ms"], NOW + 99)
        # The sample already reached 5001 ms before the clock stepped back.
        self.assertIn("readiness_sample", line["uncertain"])
        for key in ("healthy", "http_status", "same_height"):
            self.assertIsNone(line["integrations"]["readiness"][key])

        self.assertIn("node_sample", line["uncertain"])
        self.assertIsNone(line["node"]["role_status"])

    def test_integrations_elapsed_time_still_counts_when_clock_is_held(self):
        self.node["sample_age_ms"] = 4900
        self.integrations_report()["readiness"]["sample_age_ms"] = 4900
        for ms, expected in ((100, True), (101, None)):
            # No strictly decreasing wall time is visible at either end.
            self.elapsed.side_effect = [0, ms * 1_000_000]
            line, = self.run_cli("--integrations")
            self.assertEqual(line["observed_at_unix_ms"], NOW)
            ready = line["integrations"]["readiness"]
            self.assertEqual(ready["sample_age_ms"], 4900 + ms)
            self.assertIs(ready["healthy"], expected)
            self.assertEqual("node_sample" in line["uncertain"], expected is None)

    def test_integrations_unavailable_or_untimed_health_is_not_current(self):
        report = self.integrations_report()
        report["upgrade"].update(manual_plan=False, apply_at_height=None, autoupgrade=None)
        for status, age in (("stale", 5001), ("unavailable", None), ("fresh", None)):
            report["readiness"].update(sample_status=status, sample_age_ms=age)
            line, = self.run_cli("--integrations")
            self.assertIsNone(line["integrations"]["upgrade"]["autoupgrade"])
            self.assertNotIn("upgrade_unavailable", line["uncertain"])
            self.assertIn("readiness_sample", line["uncertain"])
            for key in ("healthy", "http_status", "same_height"):
                self.assertIsNone(line["integrations"]["readiness"][key])

    def test_integrations_network_change_stops_before_consensus_or_transaction(self):
        self.integrations_report()["readiness"]["network_magic"] = 43
        self.run_cli("--integrations", "--consensus", "--tx", HASHES[0], error="network_mismatch")
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {}), ("neo_get_integrations", {})])

    def test_integrations_invalid_service_or_field_is_not_a_measurement(self):
        report = self.integrations_report()
        rpc = report["services"][0]
        for target, changes in (
            (report, dict(services=[*report["services"], rpc.copy()])),
            (rpc, dict(port=0)), (rpc, dict(port=65536)), (rpc, dict(port=True)),
            (rpc, dict(tls=1)), (report["runtime"], dict(watchdog=1)),
            (report["readiness"], dict(sample_age_ms=True)),
            (report["upgrade"], dict(apply_at_height=2**32)),
            (report["upgrade"]["autoupgrade"], dict(checked_at_ms=-1)),
        ):
            with self.subTest(changes=changes), patch.dict(target, changes):
                self.run_cli("--integrations", error="invalid_response")

    def test_integrations_is_exclusive_to_normal_nodes(self):
        for mode in ("--devnet", "--neofs"):
            self.run_cli(mode, "--integrations", error="invalid_arguments")
        self.http.assert_not_called()

    def test_one_local_observation_and_ordered_batch(self):
        rows = self.statuses(5)
        for row, vm in zip(rows, ["HALT", "FAULT", None]):
            row.update(status="confirmed", vmstate=vm, confirmations=2, blockindex=9,
                       exception=PRIVATE)
        rows[3].update(status="held", local_policy={"held": True, "reason": PRIVATE})
        args = [part for txid in HASHES[:5] for part in ("--tx", txid[2:].upper())]
        line, = self.run_cli("--network-magic", "0x2a", "--port", "49352", "--consensus", *args)
        self.assertEqual(self.calls, [
            (None, None), ("neo_get_node_status", {}), ("neo_get_consensus_status", {}),
            ("neo_get_transaction_statuses", {"tx_hashes": HASHES[:5]}),
        ])
        for call in self.http.call_args_list:
            self.assertEqual(call.args, ("127.0.0.1", 49352))
        self.assertEqual(self.conn.close.call_count, 4)
        self.assertEqual(line["network_magic"], 42)
        self.assertNotIn("local_rebroadcast", line["node"])  # Older Agent.
        self.assertEqual(line["consensus"]["round"]["commits"], 1)
        self.assertEqual(line["node"]["role_status"]["signing_height"], 11)
        self.assertFalse(line["transactions"]["mempool_atomic"])
        self.assertEqual(line["transactions"]["not_found_scope"], "local_only")
        result = line["transactions"]["statuses"]
        self.assertEqual([r["vmstate"] for r in result], ["HALT", "FAULT", None, None, None])
        self.assertEqual([r["execution_unknown"] for r in result], [False, False, True, True, True])
        self.assertTrue(result[3]["local_policy"]["held"])
        self.assertEqual(result[4]["status"], "not_found")

    def progress(self, **changes):
        row = dict(schema="neo-rs.sync.progress.v1", network=42, kind="p2p", state="running",
                   phase="catching_up", unit="blocks", done=8, total=20, target_height=20,
                   percent=40.0, rate_per_second=2.5, eta_seconds=5, elapsed_seconds=12,
                   updated_at_unix=NOW // 1000, download=None)
        row.update(changes)
        self.node["sync_progress"] = row
        return row

    def test_sync_progress_is_optional_and_uses_the_existing_node_request(self):
        self.assertNotIn("sync_progress", self.run_cli()[0]["node"])
        self.node["sync_progress"] = None
        self.assertIsNone(self.run_cli()[0]["node"]["sync_progress"])
        self.calls.clear()
        row = self.progress()
        self.node["sync_progress"] = dict(row, source=PRIVATE)
        line, = self.run_cli()
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
        self.assertEqual(line["node"]["sync_progress"], dict(row, same_height=False, stale=False))
        self.assertEqual(line["node"]["current_height"], 10)
        self.assertEqual(line["uncertain"], [])
        self.tools[monitor.SYNC] = dict(self.tip, sync_progress=row)
        agent = monitor.Agent(49342, TOKEN)
        agent.read()
        self.assertEqual(agent.read(monitor.SYNC)["sync_progress"], row)

    def test_sync_progress_verification_counts_are_not_heights_or_installed_indexes(self):
        for phase, unit, done, total in (("checking_ledger", "blocks", 20, 20),
                                         ("checking_indexes", "rows", 2**64 - 2, 2**64 - 1)):
            row = self.progress(kind="ncsp_v4", phase=phase, unit=unit, done=done, total=total,
                                target_height=19, percent=100 if done == total else 99.99,
                                rate_per_second=None, eta_seconds=None)
            node = self.run_cli()[0]["node"]
            self.assertEqual(node["sync_progress"], dict(row, stale=False))
            self.assertEqual(node["current_height"], 10)
            self.assertNotIn("indexers", node)

    def test_sync_progress_handles_slow_prefix_and_state_only_tasks(self):
        for kind, phase in (("acc", "scanning_prefix"), ("state_bundle", "restoring_state"),
                            ("state_sidecar", "restoring_state"), ("neofs_snapshot", "restoring_state")):
            frame = self.progress(kind=kind, phase=phase, unit="blocks" if kind == "acc" else "rows",
                                  elapsed_seconds=32, unchanged_seconds=24, rate_per_second=None,
                                  eta_seconds=None, target_height=None)
            self.assertEqual(self.run_cli()[0]["node"]["sync_progress"], dict(frame, stale=False))
        self.progress(unchanged_seconds=30, rate_per_second=None, eta_seconds=None)
        self.run_cli(error="invalid_response")

    def test_sync_progress_has_no_invented_target_or_eta(self):
        for phase in ("connecting", "following"):
            row = self.progress(phase=phase, done=10, total=None, target_height=None,
                                percent=None, rate_per_second=None, eta_seconds=None)
            result = self.run_cli()[0]["node"]["sync_progress"]
            self.assertEqual(result, dict(row, same_height=True, stale=False))
        # A completed file download says nothing about index restoration.
        row = self.progress(kind="ncsp_v4", phase="restoring_logs", unit="rows", state="failed",
                            download={"done": 2048, "total": 2048}, rate_per_second=None, eta_seconds=None)
        self.node["sync_progress"] = dict(row, download=dict(row["download"], path=PRIVATE))
        self.assertEqual(self.run_cli()[0]["node"]["sync_progress"], dict(row, stale=False))
        self.progress(kind="fast_sync", phase="downloading", unit="bytes", total=None,
                      percent=None, eta_seconds=None, download={"done": 8, "total": None})
        row = self.run_cli()[0]["node"]["sync_progress"]
        self.assertEqual(row["rate_per_second"], 2.5)
        self.assertIsNone(row["eta_seconds"])
        self.assertIsNone(row["percent"])

    def test_sync_progress_keeps_counts_but_expires_estimates(self):
        self.progress()
        self.statuses(1)
        for delay in (4990, 4991, -1):
            row = self.delayed_cli(monitor.TRANSACTIONS, delay, "--tx", HASHES[0])["node"]["sync_progress"]
            self.assertEqual(row["stale"], delay != 4990)
            self.assertEqual((row["done"], row["target_height"]), (8, 20))
            self.assertEqual((row["rate_per_second"], row["eta_seconds"]),
                             (2.5, 5) if delay == 4990 else (None, None))
        self.clock.return_value = NOW * 1_000_000
        for stamp in (NOW // 1000 - 6, NOW // 1000 + 1):
            self.progress(updated_at_unix=stamp)
            line, = self.run_cli()
            self.assertIn("sync_progress_sample", line["uncertain"])
            self.assertIsNone(line["node"]["sync_progress"]["rate_per_second"])
        self.node["sample_status"] = "unavailable"
        self.progress()
        row = self.run_cli()[0]["node"]["sync_progress"]
        self.assertTrue(row["stale"])
        self.assertIsNone(row["eta_seconds"])
        self.assertEqual(row["done"], 8)

    def test_sync_progress_rejects_invalid_or_unscoped_fields(self):
        for key, invalid in (
            ("schema", PRIVATE), ("network", 43), ("kind", PRIVATE), ("phase", PRIVATE),
            ("state", PRIVATE), ("unit", PRIVATE), ("done", True), ("total", 7),
            ("percent", 100), ("target_height", 19), ("elapsed_seconds", -1),
            ("updated_at_unix", 2**64), ("rate_per_second", float("nan")),
            ("rate_per_second", float("inf")), ("rate_per_second", True),
            ("eta_seconds", PRIVATE), ("download", {"done": PRIVATE, "total": 10}),
        ):
            with self.subTest(key=key, invalid=invalid):
                self.progress(**{key: invalid})
                self.run_cli(error="invalid_response")

    def test_worker_load_uses_only_node_status_and_five_public_counters_per_pool(self):
        legacy = self.run_cli()[0]["node"]
        self.assertNotIn("witness_workers", legacy)
        self.assertNotIn("trial_workers", legacy)
        self.calls.clear()
        idle = dict(capacity=0, in_flight=0, overdue=0, oldest_overdue_ms=0, deferred_total=0)
        busy = dict(capacity=4, in_flight=4, overdue=4, oldest_overdue_ms=0, deferred_total=2**64 - 1)
        self.node.update(witness_workers=dict(busy, digest=PRIVATE), trial_workers=dict(idle, note=PRIVATE))
        line, = self.run_cli()
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
        self.assertEqual(line["node"]["witness_workers"], busy)
        self.assertEqual(line["node"]["trial_workers"], idle)
        self.assertEqual(line["uncertain"], [])
        self.node.pop("trial_workers")
        self.consensus["witness_workers"] = idle
        line, = self.run_cli("--consensus")
        self.assertEqual(line["node"]["witness_workers"], busy)
        self.assertNotIn("trial_workers", line["node"])
        self.assertNotIn("witness_workers", line["consensus"])
        self.assertEqual(line["uncertain"], [])

    def test_worker_load_expires_with_the_node_sample_while_waiting_for_transactions(self):
        workers = dict(capacity=4, in_flight=2, overdue=1, oldest_overdue_ms=17, deferred_total=2)
        self.node.update(witness_workers=workers, trial_workers=workers)
        self.statuses(1)
        for delay in (4990, 4991, -1):
            line = self.delayed_cli(monitor.TRANSACTIONS, delay, "--tx", HASHES[0])
            for key in ("witness_workers", "trial_workers"):
                if delay == 4990:  # Sample age 10 ms plus 4990 ms in transit.
                    self.assertEqual(line["node"][key], workers)
                else:
                    self.assertNotIn(key, line["node"])
            self.assertEqual("node_sample" in line["uncertain"], delay != 4990)
            self.assertEqual(line["transactions"]["statuses"][0]["txid"], HASHES[0])
        for status in ("stale", "unavailable", "height_changed"):
            self.node["sample_status"] = status
            line, = self.run_cli()
            self.assertNotIn("witness_workers", line["node"])
            self.assertNotIn("trial_workers", line["node"])

    def test_worker_load_rejects_invalid_numbers_and_contradictory_counts(self):
        workers = dict(capacity=4, in_flight=2, overdue=1, oldest_overdue_ms=17, deferred_total=2)
        for name in ("witness_workers", "trial_workers"):
            for bad in (None, {}, dict(workers, capacity=True), dict(workers, in_flight=5),
                        dict(workers, overdue=3), dict(workers, overdue=0), dict(workers, overdue=-1),
                        dict(workers, in_flight=2.0), dict(workers, oldest_overdue_ms=None),
                        dict(workers, deferred_total=2**64)):
                with self.subTest(name=name, bad=bad), patch.dict(self.node, {name: bad}):
                    self.run_cli(error="invalid_response")

    def test_block_vm_activity_is_local_execution_evidence_only(self):
        self.assertNotIn("block_vm_activity", self.run_cli()[0]["node"])
        idle = dict(tracked=0, oldest_ms=0, untracked_total=0, slow_total=0,
                    oldest_block=None, oldest_txid=None)
        for row in (idle, dict(idle, tracked=1, oldest_ms=29_999),
                    dict(idle, tracked=1, oldest_ms=30_000, oldest_block=11, oldest_txid=HASHES[0]),
                    dict(idle, tracked=3, oldest_ms=30_001, oldest_block=0, oldest_txid=TIP,
                         slow_total=2**64 - 1, untracked_total=9)):
            self.node["block_vm_activity"] = dict(row, script=PRIVATE, account=PRIVATE)
            self.calls.clear()
            line, = self.run_cli()
            self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
            self.assertEqual(line["node"]["block_vm_activity"], row)
            self.assertEqual(line["node"]["reason"], "prepare")
            self.assertEqual(line["uncertain"], [])
        self.consensus["block_vm_activity"] = idle
        line, = self.run_cli("--consensus")
        self.assertNotIn("block_vm_activity", line["consensus"])
        self.assertEqual(line["uncertain"], [])

    def test_block_vm_activity_expires_without_changing_a_transaction_result(self):
        self.statuses(1)
        self.node["block_vm_activity"] = dict(tracked=2, oldest_ms=31_000, untracked_total=0,
                                              slow_total=0, oldest_block=11, oldest_txid=HASHES[0])
        for delay in (4990, 4991, -1):
            line = self.delayed_cli(monitor.TRANSACTIONS, delay, "--tx", HASHES[0])
            self.assertEqual("block_vm_activity" in line["node"], delay == 4990)
            self.assertEqual(line["transactions"]["statuses"][0]["status"], "not_found")
        for status in ("stale", "unavailable", "height_changed"):
            self.node["sample_status"] = status
            self.assertNotIn("block_vm_activity", self.run_cli()[0]["node"])

    def test_block_vm_activity_rejects_bad_counts_and_inconsistent_slow_execution(self):
        slow = dict(tracked=1, oldest_ms=30_000, untracked_total=0, slow_total=0,
                    oldest_block=11, oldest_txid=TIP)
        for invalid in ({}, dict(slow, tracked=False), dict(slow, tracked=0),
                        dict(slow, tracked=0, oldest_ms=1, oldest_txid=None, oldest_block=None),
                        dict(slow, oldest_ms=29_999), dict(slow, oldest_ms=30_000.0),
                        dict(slow, untracked_total=-1), dict(slow, slow_total=2**64),
                        dict(slow, oldest_block=None), dict(slow, oldest_block=True),
                        dict(slow, oldest_block=2**32), dict(slow, oldest_txid=None),
                        dict(slow, oldest_txid=None, oldest_block=None), dict(slow, oldest_txid=TIP[2:]),
                        dict(slow, oldest_txid=TIP.upper()), dict(slow, oldest_txid=PRIVATE)):
            with self.subTest(invalid=invalid):
                self.node["block_vm_activity"] = invalid
                self.run_cli(error="invalid_response")

    def test_local_rebroadcast_is_only_worker_and_queue_evidence(self):
        stats = self.node["local_rebroadcast"] = dict(
            interval_secs=0, tracked=0, capacity=10000, worker=None, last_cycle=None, note=PRIVATE)
        for interval, tracked in ((0, 0), (15, 10000)):
            stats.update(interval_secs=interval, tracked=tracked)
            line, = self.run_cli()
            self.assertEqual(line["node"]["local_rebroadcast"], dict(
                interval_secs=interval, tracked=tracked, capacity=10000, worker=None, last_cycle=None))

        for state, result, peers, queued in [
            ("starting", "empty", None, 0), ("running", "no_peers", 0, 0),
            ("backing_off", "peers_unavailable", None, 0), ("stopped", "no_eligible", 2, 0),
            ("running", "queued", 1, 1), ("running", "queued", 2, 256),
            ("circuit_broken", "queue_failed", 1, 0),
        ]:
            with self.subTest(state=state, result=result, queued=queued):
                worker = dict(state=state, restarts=2**64 - 1, last_heartbeat_ms=NOW)
                cycle = dict(result=result, at_unix_ms=NOW, peers=peers, queued=queued)
                stats.update(worker=dict(worker, detail=PRIVATE), last_cycle=dict(cycle, peer=PRIVATE))
                line, = self.run_cli()
                self.assertEqual(line["node"]["local_rebroadcast"], dict(
                    interval_secs=15, tracked=10000, capacity=10000, worker=worker, last_cycle=cycle))

    def test_local_rebroadcast_rejects_inconsistent_counts_and_unknown_states(self):
        worker = dict(state="running", restarts=0, last_heartbeat_ms=NOW)
        cycle = dict(result="queued", at_unix_ms=NOW, peers=1, queued=1)
        stats = self.node["local_rebroadcast"] = dict(
            interval_secs=15, tracked=100, capacity=100, worker=worker, last_cycle=cycle)
        for target, changes in [
            (stats, dict(interval_secs=0)), (stats, dict(interval_secs=False)),
            (stats, dict(tracked=101)), (stats, dict(capacity=None)),
            (worker, dict(state=PRIVATE)), (worker, dict(restarts=-1)),
            (worker, dict(last_heartbeat_ms=2**64)), (cycle, dict(at_unix_ms=1.0)),
            (cycle, dict(result=PRIVATE)), (cycle, dict(peers=True)), (cycle, dict(peers=0)),
            (cycle, dict(queued=True)), (cycle, dict(queued=0)), (cycle, dict(queued=257)),
            (cycle, dict(result="empty", queued=0)), (cycle, dict(result="peers_unavailable", queued=0)),
            (cycle, dict(result="no_peers", queued=0)), (cycle, dict(result="queue_failed")),
            (cycle, dict(result="no_eligible", peers=None, queued=0)),
        ]:
            with self.subTest(changes=changes), patch.dict(target, changes):
                self.run_cli(error="invalid_response")

    def test_tracked_not_found_uses_batch_height_for_expiry(self):
        rows = self.statuses(5)
        self.batch["current_height"] = 11  # One block after the separate node observation.
        for row in rows:
            row["current_height"] = 11
        for row, until in zip(rows, (13, 11, 10)):
            row.update(tracked_for_rebroadcast=True, valid_until_block=until,
                       blocks_until_expiry=max(until - 11, 0))
        rows[3].update(status="confirmed", vmstate="HALT", blockindex=10, confirmations=2,
                       valid_until_block=20)
        rows[4].update(valid_until_block=None, blocks_until_expiry=None)
        args = [part for row in rows for part in ("--tx", row["txid"])]
        line, = self.run_cli(*args)
        reported = line["transactions"]["statuses"]
        self.assertEqual([r["blocks_until_expiry"] for r in reported[:3]], [2, 0, 0])
        for row in reported[:3]:
            self.assertEqual(row["status"], "not_found")
            self.assertTrue(row["tracked_for_rebroadcast"])
            self.assertTrue(row["execution_unknown"])
        self.assertNotIn("blocks_until_expiry", reported[3])
        self.assertIsNone(reported[4]["valid_until_block"])
        for until, remaining in [(13, 3), (11, 1), (10, 1), (2**32, 2**32 - 11), (12, True)]:
            with self.subTest(until=until, remaining=remaining):
                rows[0].update(valid_until_block=until, blocks_until_expiry=remaining)
                self.run_cli(*args, error="invalid_response")

    def test_ledger_and_log_evidence_remains_distinct_from_recorded_outcome(self):
        row, = self.statuses(1)
        row.update(status="confirmed", vmstate="HALT", blockindex=9, confirmations=2,
                   blockhash=None, blocktime=None)
        for evidence in ("consistent", "ledger_only", "log_only", "conflict", "ambiguous_log"):
            row["execution_evidence"] = evidence
            line, = self.run_cli("--tx", HASHES[0])
            reported = line["transactions"]["statuses"][0]
            self.assertEqual(reported["execution_evidence"], evidence)
            self.assertEqual(reported["vmstate"], "HALT")
            self.assertIsNone(reported["blockhash"])
            self.assertIsNone(reported["blocktime"])
            self.assertEqual("transaction_evidence" in line["uncertain"],
                             evidence in {"conflict", "ambiguous_log"})
        row.update(vmstate=None, execution_evidence="invalid_ledger")
        line, = self.run_cli("--tx", HASHES[0])
        self.assertIn("transaction_evidence", line["uncertain"])
        row["execution_evidence"] = PRIVATE
        self.run_cli("--tx", HASHES[0], error="invalid_response")

    def test_compact_history_is_independent_of_execution_and_original_witnesses(self):
        row, = self.statuses(1)
        row.update(status="confirmed", blockindex=9, confirmations=2, witnesses=PRIVATE)
        for compact, available, warning, vm, source in (
            (True, True, True, "HALT", "ledger_only"),
            (True, False, None, "FAULT", "log_only"),
            (True, False, None, None, "unknown"),
            (False, True, None, "HALT", "consistent"),
            (None, True, None, "FAULT", "ledger_only"),
        ):
            row.update(compact_history=compact, transaction_available=available,
                       witnesses_may_be_incomplete=warning, vmstate=vm, execution_evidence=source)
            line, = self.run_cli("--tx", HASHES[0])
            tx = line["transactions"]["statuses"][0]
            self.assertIs(tx["compact_history"], compact)
            self.assertIs(tx["witnesses_may_be_incomplete"], warning)
            self.assertIs(tx["transaction_available"], available)
            self.assertEqual((tx["vmstate"], tx["execution_evidence"]), (vm, source))
            self.assertEqual(tx["execution_unknown"], vm is None)
        for name in ("compact_history", "witnesses_may_be_incomplete"):
            with patch.dict(row, {name: 1}):
                self.run_cli("--tx", HASHES[0], error="invalid_response")
            del row[name]
        line, = self.run_cli("--tx", HASHES[0])
        tx = line["transactions"]["statuses"][0]
        self.assertNotIn("compact_history", tx)
        self.assertNotIn("witnesses_may_be_incomplete", tx)

    def imported_history(self):
        history = self.node["snapshot_history"] = dict(
            version=4, network=42, height=8, block_hash=HASHES[0], state_root=HASHES[1],
            ledger_from=1, compact_through=None, full_state=True,
            application_logs=dict(retention_blocks=6, verified_from=3, block_logs=6,
                                  transaction_logs=0),
            tokens_tracker=dict(nep11=True, nep17=True, transfers=True, retention_blocks=None,
                                max_transfers_per_account=40, seed=None),
            state_reads=dict(retention_blocks=None, persistent=True),
            source=dict(snapshot_id="ab" * 32, package_sha256="cd" * 32,
                        operator_key_sha256="ef" * 32, contract_state_sha256="09" * 32,
                        contract_state_rows=2_449_270),
        )
        return history

    def test_snapshot_history_projects_import_facts_separately_from_live_indexers(self):
        self.gateway("archive")
        history = self.imported_history()
        expected = json.loads(json.dumps(history))
        for section in ("source", "application_logs", "tokens_tracker", "state_reads"):
            history[section]["path"] = PRIVATE
        history.update(wallet=PRIVATE, history_complete=True)
        line, = self.run_cli("--network-magic", "42")
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
        self.assertEqual(line["node"]["snapshot_history"], expected)
        self.assertEqual(line["node"]["indexers"]["application_logs"]["indexed_height"], 10)
        self.statuses(1)
        delayed = self.delayed_cli(monitor.TRANSACTIONS, 5001, "--tx", HASHES[0])
        self.assertNotIn("indexers", delayed["node"])
        self.assertEqual(delayed["node"]["snapshot_history"], expected)

    def test_snapshot_history_source_indexes_preserve_package_facts_without_local_stores(self):
        history = self.imported_history()
        history.update(application_logs=None, tokens_tracker=None, state_reads=None, full_state=False)
        indexes = history["source"]["indexes"] = {
            "application_logs": {"rows": 1, "sha256": "ab" * 32},
            "tokens_tracker": {"rows": 2**64 - 1, "sha256": "cd" * 32},
            "state_reads": {"rows": 12, "sha256": "09" * 32},
        }
        expected = json.loads(json.dumps(history))
        for section in indexes.values():
            section.update(path=PRIVATE, active=True)
        indexes["other_index"] = {"rows": 1, "sha256": PRIVATE}
        line, = self.run_cli()
        self.assertEqual(line["node"]["snapshot_history"], expected)
        self.assertNotIn("indexers", line["node"])

    def test_snapshot_history_source_indexes_preserve_missing_and_null(self):
        history = self.imported_history()
        history.update(application_logs=None, tokens_tracker=None, state_reads=None)
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)
        for indexes in (None, {}, {"application_logs": None, "tokens_tracker": None},
                        {"state_reads": {"rows": 1, "sha256": "01" * 32}}):
            with self.subTest(indexes=indexes):
                history["source"]["indexes"] = indexes
                self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)

    def test_snapshot_history_source_indexes_reject_invalid_records_before_tx_lookup(self):
        history = self.imported_history()
        self.statuses(1)
        digest = "a1" * 32
        bad = [[], False, {"application_logs": []}, {"tokens_tracker": {"rows": 1}},
               {"state_reads": {"sha256": digest}}]
        bad.extend({"application_logs": {"rows": count, "sha256": digest}}
                   for count in (0, -1, True, 1.0, "1", None, 2**64))
        bad.extend({"tokens_tracker": {"rows": 1, "sha256": value}}
                   for value in (False, None, digest.upper(), "0x" + digest, digest[1:], "g" * 64))
        for indexes in bad:
            with self.subTest(indexes=indexes):
                history["source"]["indexes"] = indexes
                self.run_cli("--tx", HASHES[0], error="invalid_response")
        self.assertNotIn(monitor.TRANSACTIONS, [tool for tool, _ in self.calls])

    def assured_source(self):
        source = self.imported_history()["source"]
        source["indexes"] = {k: {"rows": 2, "sha256": "ab" * 32}
                             for k in ("application_logs", "state_reads")}
        source["assurance"] = {
            "root_authority": "pinned_checkpoint", "state_validator_witness": False,
            "rpc_origins": 2, "matched_indexes": ["application_logs", "state_reads"],
            "proof": {"mode": "shards", "scope": "contract_state_only",
                      "vkey": "0x" + "ab" * 32, "verifier_sha256": "cd" * 32,
                      "proven_rows": source["contract_state_rows"],
                      "verified_shards": 300, "rows_per_shard": 8192},
        }
        return source

    def test_snapshot_assurance_reports_import_only_and_preserves_optional_proof(self):
        source = self.assured_source()
        self.statuses(1)
        delayed = self.delayed_cli(monitor.TRANSACTIONS, 5001, "--tx", HASHES[0])
        self.assertEqual(delayed["node"]["snapshot_history"]["source"], source)
        check = source["assurance"]
        check.update(root_authority="state_validator", state_validator_witness=True,
                     rpc_origins=1, matched_indexes=[])
        del source["indexes"]
        proof = check["proof"]
        del proof["verified_shards"], proof["rows_per_shard"]
        source["contract_state_rows"] = 8192
        proof.update(mode="single", proven_rows=8192)
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"]["source"], source)
        check["proof"] = None
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"]["source"], source)
        source["assurance"] = None
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"]["source"], source)

    def test_snapshot_assurance_rejects_inconsistent_checkpoint_or_proof_before_tx_lookup(self):
        source = self.assured_source()
        check = source["assurance"]
        self.statuses(1)
        for field, values in {
            "root_authority": ["state_validator", "unknown"],
            "state_validator_witness": [None, 1],
            "rpc_origins": [0, 1, 2.0, True, 2**32],
            "matched_indexes": [None, "application_logs", ["other"], ["tokens_tracker"],
                                ["state_reads", "application_logs"], ["state_reads"] * 2],
            "proof": [False, {}], "unexpected": [PRIVATE],
        }.items():
            for value in values:
                with self.subTest(field=field, value=value), patch.dict(check, {field: value}):
                    self.run_cli("--tx", HASHES[0], error="invalid_response")
        for field, values in {
            "scope": ["execution"], "mode": ["single", "native"], "unexpected": [PRIVATE],
            "vkey": ["ab" * 32, "0x" + "AB" * 32, "0x" + "a" * 63],
            "verifier_sha256": [PRIVATE, "CD" * 32, "0x" + "cd" * 32],
            "proven_rows": [0, True, source["contract_state_rows"] - 1],
            "verified_shards": [None, 0, True, 298, 131073],
            "rows_per_shard": [1, 8193, False, 8192.0],
        }.items():
            for value in values:
                with self.subTest(field=field, value=value), patch.dict(check["proof"], {field: value}):
                    self.run_cli("--tx", HASHES[0], error="invalid_response")
        self.assertNotIn(monitor.TRANSACTIONS, [tool for tool, _ in self.calls])

    def test_snapshot_history_preserves_compact_cutoff_seed_and_unverified_logs(self):
        self.gateway()
        history = self.imported_history()
        history.update(full_state=False, ledger_from=4, compact_through=6, state_reads=None)
        history["application_logs"].update(verified_from=7, block_logs=2)
        seed = dict(height=6, holder_hints=0, nep17_verified=0, nep11_verified=0)
        history["tokens_tracker"].update(seed=seed, nep11=False)
        with patch.dict(seed, {"notes": PRIVATE}):
            result = self.run_cli()[0]["node"]["snapshot_history"]
        self.assertEqual(result, history)
        del history["source"]
        history.update(compact_through=8, tokens_tracker=None)
        history["application_logs"] = dict(retention_blocks=None, verified_from=None,
                                           block_logs=None, transaction_logs=None)
        for version in (2, 3):
            history["version"] = version
            self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)

    def test_snapshot_history_legacy_missing_and_unknown_are_not_full_coverage(self):
        self.assertNotIn("snapshot_history", self.run_cli()[0]["node"])
        self.node["snapshot_history"] = None
        self.assertIsNone(self.run_cli()[0]["node"]["snapshot_history"])
        history = self.imported_history()
        del history["source"], history["state_reads"]
        history.update(block_hash=TIP, height=10, full_state=False, tokens_tracker=None,
                       application_logs={"retention_blocks": None})
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)

    def test_snapshot_history_read_ranges_preserve_gaps_and_ignore_unknown_fields(self):
        history = self.imported_history()
        reads = history["state_reads"]
        coverage = reads["coverage"] = {"continuous_from": 6, "covered_blocks": 5, "ranges": 2}
        with patch.dict(coverage, {"debug": PRIVATE}):
            result = self.run_cli()[0]["node"]["snapshot_history"]
        self.assertEqual(result, history)
        for changes in (dict(continuous_from=9), dict(continuous_from=1), dict(covered_blocks=3),
                        dict(covered_blocks=9), dict(ranges=0), dict(ranges=1),
                        dict(ranges=4), dict(ranges=True)):
            with self.subTest(changes=changes), patch.dict(coverage, changes):
                self.run_cli(error="invalid_response")
        reads["coverage"] = {"continuous_from": 0, "covered_blocks": 9, "ranges": 1}
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)
        reads["coverage"] = None
        self.assertEqual(self.run_cli()[0]["node"]["snapshot_history"], history)

    def test_snapshot_history_rejects_inconsistent_checkpoints_before_tx_lookup(self):
        history = self.imported_history()
        for changes in (dict(network=1), dict(height=11), dict(height=10), dict(height=True),
                        dict(ledger_from=0), dict(ledger_from=2), dict(compact_through=9),
                        dict(compact_through=2), dict(version=3), dict(state_root=PRIVATE),
                        dict(full_state=1), dict(state_reads=[])):
            with self.subTest(changes=changes), patch.dict(history, changes):
                self.run_cli("--tx", HASHES[0], error="invalid_response")
        for section, key, value in (
            ("source", "snapshot_id", "00" * 31),
            ("source", "operator_key_sha256", PRIVATE),
            ("source", "contract_state_rows", 2**64),
            ("application_logs", "verified_from", 9),
            ("application_logs", "verified_from", 2),
            ("application_logs", "transaction_logs", False),
            ("tokens_tracker", "nep17", 1),
            ("tokens_tracker", "seed", {"height": 5}),
            ("tokens_tracker", "max_transfers_per_account", -1),
            ("state_reads", "persistent", PRIVATE),
        ):
            with self.subTest(section=section, key=key), patch.dict(history[section], {key: value}):
                self.run_cli("--tx", HASHES[0], error="invalid_response")
        self.assertNotIn(monitor.TRANSACTIONS, [tool for tool, _ in self.calls])

    def test_watch_and_network_pin(self):
        with patch.object(monitor.time, "sleep") as sleep:
            lines = self.run_cli("--watch", "0.5", "--count", "2")
            self.assertEqual(len(lines), 2)
            self.assertNotIn("consensus", lines[0])
            self.assertNotIn("transactions", lines[0])
            self.assertEqual(self.http.call_args.args, ("127.0.0.1", 49342))
            sleep.assert_called_once_with(0.5)
            sleep.side_effect = lambda _: self.node.update(network_magic=43)
            first, last = self.run_cli("--watch", "1", "--count", "2", error="network_mismatch")
            self.assertTrue(first["ok"])
            self.assertFalse(last["ok"])

    def test_genesis_demo_no_active_round_or_known_transaction(self):
        self.node.update(current_height=0, block_count=1, role="dev", role_status=None,
                         peer_count=0, reason="local_tip", readiness_paused=False)
        self.consensus.update(self.node, dbft_state="not_configured", consensus=None)
        self.batch["current_height"] = 0
        self.statuses(1)[0]["current_height"] = 0
        line, = self.run_cli("--consensus", "--tx", HASHES[0])
        self.assertFalse(line["node"]["readiness_paused"])
        self.assertEqual(line["consensus"]["dbft_state"], "not_configured")
        self.assertIsNone(line["consensus"]["round"])
        self.assertTrue(line["transactions"]["statuses"][0]["execution_unknown"])

    def test_stale_node_and_missing_round_are_not_zero_votes(self):
        self.node.update(sample_status="stale", peer_count=None)
        self.consensus.update(consensus=None, reason="round_unavailable")
        line, = self.run_cli("--consensus")
        self.assertIsNone(line["node"].get("role_status"))
        self.assertIsNone(line["node"]["peer_count"])
        self.assertIsNone(line["consensus"]["round"])
        self.assertEqual(line["uncertain"], ["node_sample", "round_unavailable"])

    def test_council_observers_and_members_are_independent_of_validator_seats(self):
        for member in (None, False, True):
            state = "committee_member" if member else "observer"
            self.node.update(role="council", reason=state, role_status=dict(
                state=state, ready=True, observed_height=10, committee_count=21, committee=member,
                dbft_running=False, signing_height=None, key=PRIVATE))
            self.consensus.update(self.node, dbft_state="not_configured", consensus=None)
            line, = self.run_cli("--consensus")
            self.assertEqual(line["uncertain"], [])
            for sample in (line["node"], line["consensus"]):
                self.assertEqual(sample["role"], "council")
                role = sample["role_status"]
                self.assertEqual(role["state"], state)
                self.assertIs(role["committee"], member)
                self.assertEqual(role["committee_count"], 21)
                self.assertFalse(role["dbft_running"])
                self.assertIsNone(role["signing_height"])
                self.assertNotIn("validator_for_next_block", role)
            self.assertIsNone(line["consensus"]["round"])

    def designated_pair(self, name):
        role = dict(observed_height=10, state="running", ready=True, worker_running=True,
                    service_active=True, designated=True, designated_count=4, required_signatures=3,
                    designation_height=11 if name == "oracle" else 10)
        self.node.update(role=name, reason="local_tip", role_status=role)
        self.consensus.update(self.node, dbft_state="not_configured", consensus=None, role_status=role.copy())
        return role, self.consensus["role_status"]

    def test_designated_oracle_progress_is_public_counters_only(self):
        counters = dict(endpoints=3, in_flight=2, pending=1, submissions_received=5, peer_acks=7,
                        peer_failures=2**64 - 1, relay_queued=10, relay_errors=1, admitted=6,
                        already_known=1, not_admitted=2, retries_queued=1, unconfirmed=1)
        before, after = self.designated_pair("oracle")
        before.update(oracle=dict(counters, last_rejection=PRIVATE, url=PRIVATE, extra=123),
                      voting={"key": PRIVATE}, address=PRIVATE)
        after["oracle"] = dict(counters, in_flight=0, pending=0, admitted=7, unconfirmed=0)
        line, = self.run_cli("--consensus")
        self.assertEqual(line["uncertain"], [])
        first = line["node"]["role_status"]
        self.assertEqual(first["oracle"], counters)
        self.assertNotIn("voting", first)
        self.assertEqual(first["designation_height"], 11)
        self.assertEqual(first["designated_count"], 4)
        self.assertEqual(first["required_signatures"], 3)
        self.assertIs(first["designated"], True)
        self.assertIs(first["service_active"], True)
        self.assertIs(first["worker_running"], True)
        self.assertEqual(line["consensus"]["role_status"]["oracle"], after["oracle"])

    def test_designated_state_voter_can_catch_up_without_changing_role(self):
        voting = dict(active=True, synchronized=True, local_root=10, last_vote=10,
                      last_announcement=None, last_validated=9, pending=1, signing_error=False)
        before, after = self.designated_pair("state-validator")
        before.update(voting=dict(voting, extra_height=123, details=PRIVATE), oracle={"pending": 5})
        after["voting"] = dict(voting, pending=0, last_announcement=10, last_validated=10)
        line, = self.run_cli("--consensus")
        self.assertEqual(line["uncertain"], [])
        first = line["node"]["role_status"]
        self.assertEqual(first["voting"], voting)
        self.assertNotIn("oracle", first)
        self.assertEqual(first["designation_height"], 10)
        self.assertEqual(line["consensus"]["role_status"]["voting"], after["voting"])
        for change in (dict(service_active=False), dict(designated=False), dict(worker_running=False),
                       dict(voting=dict(voting, active=False)), dict(voting=dict(voting, synchronized=False)),
                       dict(voting=dict(voting, signing_error=True))):
            with self.subTest(change=change):
                self.consensus["role_status"] = dict(before, **change)
                self.assertEqual(self.run_cli("--consensus")[0]["uncertain"], ["role_changed"])

    def test_designated_older_servers_and_expired_evidence(self):
        before, after = self.designated_pair("oracle")
        for role in before, after:
            del role["worker_running"], role["required_signatures"]
            role.update(ready=False, designated=None, service_active=False, state="inactive")
        line, = self.run_cli("--consensus")
        self.assertEqual(line["node"]["role_status"], before)
        before["oracle"] = after["oracle"] = {"pending": 2}
        for status in ("stale", "unavailable", "height_changed"):
            self.node["sample_status"] = status
            self.assertIsNone(self.run_cli()[0]["node"]["role_status"])
        self.node["sample_status"] = "fresh"
        before["observed_height"] = 9
        self.assertIsNone(self.run_cli()[0]["node"]["role_status"])
        before["observed_height"] = 10
        line = self.delayed_cli(monitor.CONSENSUS, 4991, "--consensus")
        self.assertIsNone(line["node"]["role_status"])
        self.assertIsNone(line["consensus"]["role_status"])
        self.assertEqual(line["uncertain"], ["node_sample", "consensus_sample"])

    def test_designated_samples_must_match_the_observed_role_and_target(self):
        for name, invalid in [
            ("oracle", {"designation_height": 10}),
            ("state-validator", {"designation_height": 11}),
            ("oracle", {"role": "state-validator"}),
            ("state-validator", {"required_signatures": 5}),
            ("oracle", {"required_signatures": 0}),
            ("state-validator", {"designated_count": 0}),
        ]:
            with self.subTest(role=name, invalid=invalid):
                before, _ = self.designated_pair(name)
                before.update(invalid)
                self.run_cli(error="invalid_response")
        before, _ = self.designated_pair("state-validator")
        before.update(role="state-validator", designated=False, ready=False, service_active=False,
                      designated_count=0, required_signatures=0, state="waiting_for_designation")
        observed = self.run_cli()[0]["node"]["role_status"]
        self.assertEqual(observed["required_signatures"], 0)

    def test_designated_invalid_progress_never_becomes_evidence(self):
        for invalid in (dict(service_active=1), dict(worker_running=None), dict(designated=0),
                        dict(designated_count=-1), dict(required_signatures=True),
                        dict(designation_height=2**32), dict(oracle={"pending": False}),
                        dict(oracle={"admitted": 2**64}), dict(oracle={"peer_acks": PRIVATE}),
                        dict(voting={"local_root": 2**32}), dict(voting={"last_vote": -1}),
                        dict(voting={"pending": None}), dict(voting={"active": 1})):
            with self.subTest(invalid=invalid):
                before, _ = self.designated_pair("state-validator" if "voting" in invalid else "oracle")
                before.update(invalid)
                self.run_cli(error="invalid_response")

    def test_candidate_registration_committee_and_next_seat_are_separate(self):
        role = self.node["role_status"]
        role.update(registered=True, committee=False, votes="10000000",
                    validator_for_next_block=False, ready=True, state="standby",
                    signing_height=None, dbft_running=True, key=PRIVATE)
        row = self.run_cli()[0]["node"]["role_status"]
        self.assertTrue(row["registered"])
        self.assertEqual(row["votes"], "10000000")
        self.assertFalse(row["committee"])
        self.assertFalse(row["validator_for_next_block"])
        self.assertIsNone(row["signing_height"])
        role.update(registered=False, votes=None, committee=True)
        row = self.run_cli()[0]["node"]["role_status"]
        self.assertIsNone(row["votes"])
        self.assertTrue(row["committee"])
        role["votes"] = PRIVATE
        self.run_cli(error="invalid_response")

    @staticmethod
    def recovery(**changes):
        data = dict(enabled=True, state="healthy", heartbeat_age_ms=12, height=10,
                    height_age_ms=320, restarts=2, recovery_requests=3, peer_retries=4,
                    retry_in_ms=None, last_action="request_recovery")
        data.update(changes)
        return data

    def test_consensus_recovery_is_process_evidence_not_an_election_change(self):
        self.assertNotIn("consensus_recovery", self.run_cli()[0]["node"])
        self.node["consensus_recovery"] = self.recovery(extra=PRIVATE)
        second = self.recovery(state="stalled", recovery_requests=4, height_age_ms=90_000)
        self.consensus["consensus_recovery"] = second
        line, = self.run_cli("--consensus")
        self.assertEqual(line["node"]["consensus_recovery"], self.recovery())
        self.assertEqual(line["consensus"]["consensus_recovery"], second)
        self.assertEqual(line["uncertain"], [])
        self.assertEqual(line["consensus"]["round"]["height"], 11)
        self.assertEqual(self.calls[-2:], [(monitor.NODE, {}), (monitor.CONSENSUS, {})])

    def test_consensus_recovery_reports_stopped_and_overdue_workers_without_live_votes(self):
        for state, action in (("starting", None), ("disconnected", "retry_peers"),
                              ("unresponsive", "stop_unresponsive"), ("backoff", "restart_actor"),
                              ("restarting", "restart_actor"), ("exhausted", None), ("stopped", None)):
            with self.subTest(state=state):
                recovery = self.recovery(state=state, last_action=action, enabled=False, height=None,
                                         height_age_ms=None, heartbeat_age_ms=None, retry_in_ms=None)
                if state == "unresponsive":
                    recovery.update(heartbeat_age_ms=6000, height=9, height_age_ms=7500)
                if state == "backoff":
                    recovery.update(enabled=True, retry_in_ms=1500)
                self.node.update(consensus_recovery=recovery, role_status=None)
                self.assertEqual(self.run_cli()[0]["node"]["consensus_recovery"], recovery)

    def test_consensus_recovery_expires_without_claiming_a_stalled_actor_has_recovered(self):
        for source in (self.node, self.consensus):
            source["consensus_recovery"] = self.recovery(heartbeat_age_ms=4900)
        line = self.delayed_cli(monitor.CONSENSUS, 100, "--consensus")
        self.assertEqual(line["node"]["consensus_recovery"]["state"], "healthy")
        line = self.delayed_cli(monitor.CONSENSUS, 101, "--consensus")
        self.assertIn("recovery_sample", line["uncertain"])
        for key in ("node", "consensus"):
            self.assertNotIn("consensus_recovery", line[key])
        line = self.delayed_cli(monitor.CONSENSUS, 5000, "--consensus")
        self.assertNotIn("consensus_recovery", line["node"])
        self.assertNotIn("consensus_recovery", line["consensus"])
        self.consensus["tip_hash"] = HASHES[0]
        line = self.delayed_cli(monitor.CONSENSUS, 0, "--consensus")
        self.assertNotIn("consensus_recovery", line["consensus"])

    def test_consensus_recovery_rejects_invalid_numbers_and_free_form_actions(self):
        for invalid in (dict(enabled=1), dict(state=PRIVATE), dict(last_action=PRIVATE),
                        dict(restarts=True), dict(heartbeat_age_ms=-1), dict(heartbeat_age_ms=None),
                        dict(height=2**32), dict(height=None), dict(height_age_ms=0.5),
                        dict(recovery_requests=2**64), dict(peer_retries=None), dict(retry_in_ms=False)):
            with self.subTest(invalid=invalid):
                self.node["consensus_recovery"] = self.recovery(**invalid)
                self.run_cli(error="invalid_response")

    def test_initial_sync_peer_counts_are_observations_not_identity_changes(self):
        for name in ("candidate", "consensus"):
            for n, data in enumerate((self.node, self.consensus)):
                data.update(role=name, reason="initial_sync_peers", dbft_state="waiting_for_round",
                            peer_count=3, consensus=None, role_status=dict(
                                state="waiting_for_round", ready=False, observed_height=10,
                                dbft_running=True, signing_height=None, initial_sync_peers=n,
                                min_sync_peers=2, diagnostic=PRIVATE))
            line, = self.run_cli("--consensus")
            self.assertEqual(line["uncertain"], [])
            for n, key in enumerate(("node", "consensus")):
                role = line[key]["role_status"]
                self.assertEqual((role["initial_sync_peers"], role["min_sync_peers"]), (n, 2))
                self.assertEqual(line[key]["reason"], "initial_sync_peers")
            self.assertIsNone(line["consensus"]["round"])
        self.consensus.update(header_lag=1, dbft_state="unavailable", reason="headers_ahead")
        self.assertEqual(self.run_cli("--consensus")[0]["consensus"]["reason"], "headers_ahead")
        self.consensus.update(header_lag=0, dbft_state="waiting_for_round", reason="initial_sync_peers")
        line = self.delayed_cli(monitor.CONSENSUS, 4991, "--consensus")
        for key in ("node", "consensus"):
            self.assertIsNone(line[key]["role_status"])
            self.assertIsNone(line[key]["reason"])

    def test_initial_sync_peer_gate_rejects_incomplete_or_contradictory_evidence(self):
        waiting = dict(state="waiting_for_round", ready=False, observed_height=10,
                       dbft_running=True, signing_height=None)
        self.node.update(reason="waiting_for_round", role_status=waiting, peer_count=0)
        self.assertEqual(self.run_cli()[0]["node"]["role_status"], waiting)
        for change in (dict(min_sync_peers=2), dict(initial_sync_peers=1),
                       *[dict(initial_sync_peers=n, min_sync_peers=2) for n in (2, 3, -1, False, 1.0, None)],
                       *[dict(initial_sync_peers=0, min_sync_peers=n) for n in (0, 65536, True, 2.0, None)],
                       *[dict(initial_sync_peers=1, min_sync_peers=2, **extra) for extra in
                         (dict(ready=True), dict(state="standby"), dict(dbft_running=False), dict(signing_height=11))]):
            with self.subTest(change=change):
                self.node["role_status"] = dict(waiting, **change)
                self.run_cli(error="invalid_response")

    def test_candidate_can_start_signing_between_two_reads_at_the_same_tip(self):
        self.node.update(reason="waiting_for_round", role_status=dict(
            self.node["role_status"], state="waiting_for_round", ready=False, signing_height=None))
        self.consensus["role_status"].update(validator_for_next_block=True, detail=PRIVATE)
        line, = self.run_cli("--consensus")
        self.assertEqual(line["uncertain"], ["role_changed"])
        self.assertIsNone(line["node"]["role_status"]["signing_height"])
        second = line["consensus"]
        self.assertTrue(second["same_tip"])
        self.assertEqual(second["role"], "candidate")
        self.assertEqual(second["role_status"]["state"], "validating")
        self.assertTrue(second["role_status"]["validator_for_next_block"])
        self.assertEqual(second["role_status"]["signing_height"], second["round"]["height"])

    def test_slow_batch_expires_earlier_samples_at_output_even_at_the_same_tip(self):
        self.statuses(1)
        self.consensus.update(observed_at_unix_ms=NOW + 100, sample_age_ms=5)
        args = ("--consensus", "--tx", HASHES[0])
        line = self.delayed_cli(monitor.TRANSACTIONS, 4990, *args)
        self.assertEqual(line["uncertain"], [])  # Exactly 5,000 ms for the first sample.
        line = self.delayed_cli(monitor.TRANSACTIONS, 4991, *args)
        self.assertEqual(line["uncertain"], ["node_sample"])
        self.assertEqual(line["node"]["observed_at_unix_ms"], NOW)
        self.assertEqual(line["consensus"]["observed_at_unix_ms"], NOW + 100)
        self.assertIsNone(line["node"]["role_status"])
        self.assertEqual(line["consensus"]["role_status"]["signing_height"], 11)
        self.assertIsNotNone(line["consensus"]["round"])
        line = self.delayed_cli(monitor.TRANSACTIONS, 6000, *args)
        self.assertEqual(line["uncertain"], ["node_sample", "consensus_sample"])
        self.assertEqual(line["consensus"]["sample_status"], "stale")
        self.assertIsNone(line["consensus"]["role_status"])
        self.assertIsNone(line["consensus"]["round"])
        self.assertTrue(line["transactions"]["same_tip"])

    def test_round_can_expire_without_expiring_health_or_the_candidate(self):
        self.statuses(1)
        self.consensus.update(observed_at_unix_ms=NOW + 50)
        self.consensus["consensus"]["sample_age_ms"] = 4900
        args = "--consensus", "--tx", HASHES[0]
        line = self.delayed_cli(monitor.TRANSACTIONS, 151, *args)
        self.assertEqual(line["uncertain"], ["round_stale"])
        self.assertIsNone(line["consensus"]["round"])
        self.assertEqual(line["consensus"]["sample_status"], "fresh")
        self.assertEqual(line["consensus"]["dbft_state"], "validating")
        self.assertEqual(line["consensus"]["role_status"]["signing_height"], 11)
        self.assertEqual(line["node"]["role_status"]["signing_height"], 11)
        line = self.delayed_cli(monitor.TRANSACTIONS, 150, *args)
        self.assertEqual(line["uncertain"], [])
        self.assertEqual(line["consensus"]["round"]["sample_age_ms"], 4900)

    def test_round_age_is_optional_and_must_be_a_nonnegative_integer(self):
        progress = self.consensus["consensus"]
        for age in (None, 0, 5000):
            progress["sample_age_ms"] = age
            line, = self.run_cli("--consensus")
            self.assertEqual(line["uncertain"], [])
            self.assertEqual(line["consensus"]["round"]["sample_age_ms"], age)
        for age in (-1, False, 0.5, "1"):
            progress["sample_age_ms"] = age
            self.run_cli("--consensus", error="invalid_response")

    def test_clock_regression_or_missing_timing_cannot_confirm_a_round(self):
        for field, value in (("observed_at_unix_ms", NOW + 1), ("observed_at_unix_ms", NOW - 1),
                             ("sample_age_ms", None)):
            self.consensus.update(observed_at_unix_ms=NOW, sample_age_ms=10)
            self.consensus[field] = value
            line, = self.run_cli("--consensus")
            self.assertEqual(line["uncertain"], ["consensus_sample"])
            self.assertIsNone(line["consensus"]["round"])

    def test_mismatch_stops_before_transaction_request(self):
        self.run_cli("--network-magic", "0", "--tx", HASHES[0], error="network_mismatch")
        self.assertEqual(self.calls, [(None, None), ("neo_get_node_status", {})])

    def test_height_change_and_stale_round_are_explicit(self):
        self.statuses(1)
        self.consensus["tip_hash"] = self.batch["tip_hash"] = "0x" + "b" * 64
        line, = self.run_cli("--consensus", "--tx", HASHES[0])
        self.assertFalse(line["transactions"]["same_tip"])
        self.assertIn("transaction_tip_changed", line["uncertain"])
        self.assertIsNone(line["consensus"]["round"])
        self.assertIsNone(line["consensus"]["role_status"])
        self.consensus.update(tip_hash=TIP, sample_status="stale")
        line, = self.run_cli("--consensus")
        self.assertIn("consensus_sample", line["uncertain"])
        self.assertIsNone(line["consensus"]["round"])

    def test_wrong_round_or_wrong_signing_height_is_not_current(self):
        self.consensus["consensus"]["height"] = 10
        self.run_cli("--consensus", error="round_mismatch")
        self.consensus["consensus"]["height"] = 11
        self.consensus["role_status"] = dict(self.node["role_status"], signing_height=12)
        self.run_cli("--consensus", error="round_mismatch")

    def test_transaction_identity_and_tip_are_checked(self):
        args = ("--tx", HASHES[0], "--tx", HASHES[1])
        self.statuses(2).reverse()
        self.run_cli(*args, error="transaction_mismatch")
        self.statuses(2)[1]["current_height"] = 9
        self.run_cli(*args, error="transaction_mismatch")
        self.statuses(2)[0]["network_magic"] = 41
        self.run_cli(*args, error="network_mismatch")
        self.statuses(2)[0].update(status="confirmed", blockindex=10, confirmations=True)
        self.run_cli(*args, error="invalid_response")

    def test_cli_and_batch_boundaries(self):
        for args in [("--port", "0"), ("--port", "65536"), ("--network-magic", "4294967296"),
                     ("--tx", HASHES[0][:-1]), ("--url", PRIVATE), ("--token", TOKEN)]:
            self.run_cli(*args, error="invalid_arguments")
        self.run_cli("--count", "2", error="invalid_count")
        for interval in ("0", "nan", "-1", "inf"):
            self.run_cli("--watch", interval, error="invalid_interval")
        self.run_cli("--tx", HASHES[0], "--tx", HASHES[0][2:].upper(),
                     error="invalid_transaction_list")
        args = [part for txid in HASHES for part in ("--tx", txid)]
        self.run_cli(*args, error="invalid_transaction_list")
        self.http.assert_not_called()
        self.statuses(64)
        line, = self.run_cli(*args[:-2])
        self.assertEqual(len(line["transactions"]["statuses"]), 64)

    def test_devnet_view_and_selected_member_receipt(self):
        nodes = [
            {"id": i, "height": 10, "running": True, "sample_status": "fresh",
             "validating": True, "consensus": self.consensus["consensus"],
             "mempool": {"verified": 1}, "profile": PRIVATE} for i in range(1, 5)
        ]
        devnet = self.tools[monitor.DEVNET] = {
            "network_magic": 42, "quorum": 3, "running": 4, "revision": 35,
            "updated_at_unix": NOW // 1000, "fresh_for_secs": 11,
            "stale": False, "busy": False, "nodes": nodes, "common_hash": TIP,
        }
        tx = self.tools[monitor.TRANSACTION] = dict(
            self.tip, txid=HASHES[0], status="confirmed", confirmations=3, blockindex=8,
            blockhash=TIP, vmstate="FAULT", not_found_scope="selected_member", script=PRIVATE,
        )
        options = ("--devnet", "--tx", HASHES[0], "--consensus")
        result, = self.run_cli(*options, "--network-magic", "42")
        self.assertEqual(result["devnet"]["nodes"][1]["round"]["commits"], 1)
        self.assertEqual(result["transaction"]["vmstate"], "FAULT")
        self.assertEqual(result["transaction"]["not_found_scope"], "selected_member")
        self.assertNotIn("execution_evidence", result["transaction"])  # Older supervisor.
        self.assertNotIn("blocktime", result["transaction"])
        self.assertEqual(self.calls[-1], (monitor.TRANSACTION, {"tx_hash": HASHES[0]}))
        self.run_cli(*options, "--network-magic", "1", error="network_mismatch")
        self.assertEqual(self.calls[-1][0], monitor.DEVNET)
        devnet["busy"] = True
        result, = self.run_cli(*options)
        self.assertIsNone(result["devnet"]["nodes"][0]["round"])
        self.assertIn("network_sample", result["uncertain"])
        tx.update(status="mempool", confirmations=0, blockindex=None, blockhash=None, vmstate=None)
        result, = self.run_cli(*options)
        self.assertTrue(result["transaction"]["execution_unknown"])
        tx["network_magic"] = 41
        self.run_cli(*options, error="network_mismatch")
        self.run_cli(*options, "--tx", HASHES[1], error="invalid_transaction_list")

    def test_devnet_receipt_distinguishes_execution_from_confirmation(self):
        member = dict(id=1, running=True, height=10, sample_status="fresh")
        self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=[member], quorum=1, stale=False, busy=False,
            updated_at_unix=NOW // 1000, fresh_for_secs=11)
        tx = self.tools[monitor.TRANSACTION] = dict(
            self.tip, txid=HASHES[0], status="confirmed", blockindex=9, confirmations=2,
            blockhash=None, blocktime=None, not_found_scope="selected_member", exception=PRIVATE)
        args = "--devnet", "--tx", HASHES[0]
        for evidence, vm, review in [
            ("consistent", "FAULT", False), ("ledger_only", "HALT", False),
            ("log_only", "HALT", False), ("unknown", None, False),
            ("conflict", "FAULT", True), ("ambiguous_log", None, True),
            ("invalid_ledger", None, True),
        ]:
            with self.subTest(evidence=evidence):
                tx.update(execution_evidence=evidence, vmstate=vm)
                line, = self.run_cli(*args)
                row = line["transaction"]
                self.assertEqual(line["uncertain"], ["transaction_evidence"] if review else [])
                self.assertEqual((row["execution_evidence"], row["vmstate"]), (evidence, vm))
                self.assertEqual(row["execution_unknown"], vm is None)
                self.assertEqual((row["blockindex"], row["confirmations"]), (9, 2))
                self.assertIsNone(row["blockhash"])
                self.assertIsNone(row["blocktime"])

        for invalid in (False, -1, 2**64, PRIVATE):
            with self.subTest(blocktime=invalid):
                tx["blocktime"] = invalid
                self.run_cli(*args, error="invalid_response")
        tx.update(blockhash=HASHES[1], blocktime=NOW - 2000, execution_evidence="conflict", vmstate="HALT")
        line = self.delayed_cli(monitor.TRANSACTION, 11000, *args)
        self.assertCountEqual(line["uncertain"], ["network_sample", "transaction_evidence"])
        self.assertEqual(line["transaction"]["blocktime"], NOW - 2000)
        self.assertEqual(line["transaction"]["blockhash"], HASHES[1])

    def devnet_waiting_for_initial_peers(self):
        gate = dict(initial_sync_peers=0, min_sync_peers=2, sample_age_ms=4900, note=PRIVATE)
        member = dict(id=4, height=10, headers=10, header_lag=0, peers=3, running=True, dbft_running=True,
                      healthy=False, validating=False, quorum_eligible=False, sample_status="fresh",
                      initial_sync=gate, consensus=None)
        nodes = [dict(id=i, running=True, validating=True, sample_status="fresh") for i in range(1, 4)]
        report = self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=nodes + [member], quorum=3, ready=True, busy=False, stale=False,
            validating=3, quorum_eligible=3, updated_at_unix=NOW // 1000, fresh_for_secs=11)
        return report, member, gate

    def test_devnet_initial_sync_is_per_member_and_expires_during_transaction_lookup(self):
        report, member, gate = self.devnet_waiting_for_initial_peers()
        self.tools[monitor.TRANSACTION] = dict(
            self.tip, txid=HASHES[0], status="not_found", not_found_scope="selected_member")
        args = "--devnet", "--consensus", "--tx", HASHES[0]
        line, = self.run_cli("--devnet")
        self.assertNotIn("initial_sync", line["devnet"]["nodes"][3])
        for tool in (monitor.DEVNET, monitor.TRANSACTION):
            with self.subTest(tool=tool):
                line = self.delayed_cli(tool, 100, *args)
                self.assertTrue(line["devnet"]["ready"])
                self.assertEqual(line["uncertain"], [])
                seats = line["devnet"]["nodes"]
                self.assertIsNone(seats[0].get("initial_sync"))
                self.assertIsNone(seats[3]["round"])
                self.assertEqual(seats[3]["peers"], 3)  # Not the dBFT observation.
                self.assertEqual(seats[3].get("initial_sync"),
                                 dict(initial_sync_peers=0, min_sync_peers=2, sample_age_ms=5000))
                line = self.delayed_cli(tool, 101, *args)
                self.assertIsNone(line["devnet"]["nodes"][3].get("initial_sync"))
                self.assertEqual(line["uncertain"], ["initial_sync_stale"])
                self.assertEqual(line["transaction"]["status"], "not_found")
        for target, key, value in (
            (report, "busy", True), (report, "stale", True), (member, "sample_status", "stale"),
            (member, "running", False), (member, "dbft_running", False), (member, "initial_sync", None),
        ):
            with self.subTest(key=key), patch.dict(target, {key: value}):
                line = self.delayed_cli(monitor.TRANSACTION, 0, *args)
                self.assertIsNone(line["devnet"]["nodes"][3].get("initial_sync"))
        line = self.delayed_cli(monitor.TRANSACTION, 11000, *args)
        self.assertIsNone(line["devnet"]["nodes"][3].get("initial_sync"))
        self.assertEqual(line["uncertain"], ["network_sample"])
        del member["initial_sync"]  # Legacy response.
        line = self.delayed_cli(monitor.TRANSACTION, 0, *args)
        self.assertIsNone(line["devnet"]["nodes"][3].get("initial_sync"))

    def test_devnet_initial_sync_rejects_contradictory_progress_or_malformed_counts(self):
        _, member, gate = self.devnet_waiting_for_initial_peers()
        args = "--devnet", "--consensus"
        for field in ("initial_sync_peers", "min_sync_peers", "sample_age_ms"):
            partial = {k: v for k, v in gate.items() if k != field}
            with self.subTest(missing=field), patch.dict(member, initial_sync=partial):
                self.run_cli(*args, error="invalid_response")
        for target, key, value in (
            (member, "consensus", dict(height=11, quorum=3)), (member, "header_lag", 1),
            (member, "headers", 11), (member, "healthy", True), (member, "validating", True),
            (member, "quorum_eligible", True), (gate, "initial_sync_peers", 2),
            (gate, "initial_sync_peers", False), (gate, "min_sync_peers", 0), (gate, "min_sync_peers", 65536),
            (gate, "min_sync_peers", 2.0), (gate, "sample_age_ms", -1), (gate, "sample_age_ms", None),
        ):
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}):
                self.run_cli(*args, error="invalid_response")

    def test_devnet_progress_is_diagnostic_when_readiness_fails(self):
        # A stalled validator can still show a fresh H+1 round on a 503 health sample.
        progress = dict(height=8, view=0, quorum=3, commits=1, change_view_votes=2,
                        requested_view=1, waiting_for_view=True)
        member = dict(id=1, height=7, running=True, healthy=False, validating=False,
                      quorum_eligible=False, sample_status="fresh", dbft_running=True,
                      consensus=progress)
        nodes = [member] + [dict(id=i, running=False, validating=False, sample_status="unavailable")
                            for i in range(2, 5)]
        report = self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=nodes, quorum=3, ready=False, stale=False, busy=False,
            validating=0, quorum_eligible=0, updated_at_unix=NOW // 1000, fresh_for_secs=11)
        args = "--devnet", "--consensus"
        line, = self.run_cli(*args)
        network = line["devnet"]
        node = network["nodes"][0]
        self.assertEqual(node["round"], progress)
        for key in ("healthy", "validating", "quorum_eligible"):
            self.assertIs(node[key], False)
        self.assertFalse(network["ready"])
        self.assertEqual((network["validating"], network["quorum_eligible"]), (0, 0))

        for target, key, value in [
            (member, "running", False), (member, "dbft_running", False),
            (member, "dbft_running", None), (member, "sample_status", "stale"),
            (member, "consensus", None), (report, "busy", True), (report, "stale", True),
        ]:
            with self.subTest(key=key, value=value), patch.dict(target, {key: value}):
                line, = self.run_cli(*args)
                self.assertIsNone(line["devnet"]["nodes"][0]["round"])
        member["height"] = 8
        self.run_cli(*args, error="round_mismatch")

    def test_devnet_transaction_wait_consumes_the_supervisors_remaining_seconds(self):
        member = dict(id=1, height=10, running=True, validating=True, sample_status="fresh",
                      consensus=dict(height=11, view=0, quorum=1, commits=0, sample_age_ms=4999))
        report = self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=[member], quorum=1, stale=False, ready=True,
            updated_at_unix=NOW // 1000 - 8, fresh_for_secs=3,
        )
        self.tools[monitor.TRANSACTION] = dict(
            self.tip, txid=HASHES[0], status="not_found", not_found_scope="selected_member")
        args = "--devnet", "--tx", HASHES[0], "--consensus"
        line = self.delayed_cli(monitor.TRANSACTION, 2000, *args)
        self.assertEqual(line["devnet"]["fresh_for_secs"], 1)
        self.assertEqual(line["uncertain"], ["round_stale"])
        self.assertIsNone(line["devnet"]["nodes"][0]["round"])
        self.assertTrue(line["devnet"]["ready"])
        self.assertEqual(line["transaction"]["status"], "not_found")
        # The supervisor can stamp its reply after the request's first second.
        report["updated_at_unix"] += 1
        line = self.delayed_cli(monitor.DEVNET, 1000, *args)
        self.assertEqual(line["uncertain"], [])
        self.assertEqual(line["devnet"]["fresh_for_secs"], 3)
        self.assertEqual(line["devnet"]["nodes"][0]["round"]["sample_age_ms"], 4999)
        for delay, difference in [(3000, 0), (-1000, 0), (0, 1)]:
            report["updated_at_unix"] = NOW // 1000 - 8 + difference
            line = self.delayed_cli(monitor.TRANSACTION, delay, *args)
            self.assertEqual(line["uncertain"], ["network_sample"])
            self.assertTrue(line["devnet"]["stale"])
            self.assertFalse(line["devnet"]["ready"])
            self.assertIsNone(line["devnet"]["nodes"][0]["round"])
            self.assertEqual(line["transaction"]["status"], "not_found")

    def test_devnet_ignores_stopped_and_rejects_mismatched_seats(self):
        member = dict(id=1, height=1, running=False, validating=False, sample_status="unavailable",
                      consensus=self.consensus["consensus"])
        self.tools[monitor.DEVNET] = dict(network_magic=42, nodes=[member], quorum=1, stale=False,
                                          updated_at_unix=NOW // 1000, fresh_for_secs=11)
        args = "--devnet", "--consensus"
        result, = self.run_cli(*args)
        self.assertIsNone(result["devnet"]["nodes"][0]["round"])
        member.update(running=True, validating=True, sample_status="fresh")
        self.run_cli(*args, error="round_mismatch")
        member["id"] = 2
        self.run_cli(*args, error="invalid_response")

    def test_neofs_distinguishes_storage_and_network_membership(self):
        storage = self.tools[monitor.NEOFS] = {
            "netmap_status": "unknown", "netmap_online": None, "service_ready": True,
            "ready": False, "stale": False, "shards": 2, "path": PRIVATE,
        }
        result, = self.run_cli("--neofs")
        self.assertIsNone(result["network_magic"])
        self.assertIn("netmap_membership", result["uncertain"])
        storage.update(ready=True)
        self.run_cli("--neofs", error="invalid_response")
        storage.update(netmap_status="online", netmap_online=True)
        result, = self.run_cli("--neofs")
        self.assertEqual(result["uncertain"], [])
        self.assertTrue(result["neofs"]["ready"])
        for flag in (["--network-magic", "0"], ["--devnet"], ["--consensus"], ["--tx", HASHES[0]]):
            self.run_cli("--neofs", *flag, error="invalid_arguments")

    def test_requires_read_only_token(self):
        if os.name == "posix":
            self.token.chmod(0o640)
            self.run_cli(error="token_permissions")
            self.token.chmod(0o600)
        for bad in (b"a" * 31, b"a" * 129, b"x y" * 15):
            self.token.write_bytes(bad)
            self.run_cli(error="token_format")
        self.http.assert_not_called()
        self.token.write_bytes(TOKEN.encode())
        self.discovery["_meta"][META + "serverInfo"]["readOnly"] = False
        self.run_cli(error="read_token_required")
        self.assertEqual(self.calls, [(None, None)])

    def test_transport_and_protocol_errors_stop_without_echo_or_retry(self):
        for response, code in [
            (OSError(TOKEN), "transport_error"),
            (Mock(status=429), "http_429"),
            (Mock(status=200, read=Mock(return_value=TOKEN.encode())), "invalid_response"),
            (Mock(status=200, read=Mock(return_value=b"x" * 1048577)), "response_too_large"),
            (Mock(status=200, read=Mock(return_value=b'{"jsonrpc":"2.0","id":"2"}')),
             "mismatched_reply"),
            (Mock(status=200, read=Mock(return_value=json.dumps(
                {"jsonrpc": "2.0", "id": "1", "error": {"message": PRIVATE}}))), "rpc_error"),
        ]:
            with self.subTest(code=code):
                self.conn.getresponse.side_effect = [response]
                self.run_cli("--watch", "1", "--count", "2", error=code)

    def test_discovery_and_tool_failures_are_not_measurements(self):
        self.discovery["supportedVersions"] = ["2025-11-25"]
        self.run_cli(error="incompatible_agent")
        self.discovery["supportedVersions"] = ["2026-07-28"]
        self.failed_tool = monitor.NODE
        self.tools["neo_get_node_status"] = {"message": PRIVATE}
        self.run_cli(error="tool_error")

    def test_tool_error_exports_only_matching_fixed_codes(self):
        self.failed_tool = monitor.TRANSACTIONS
        for code, reason in [
            (-32602, "invalid_arguments"), (-32601, "unavailable"), (-600, "unavailable"),
            (-32050, "result_too_large"), (-32000, "busy"), (-32001, "busy"),
            (-105, "log_unavailable"), (-32603, "query_failed"), (-101, "query_failed"),
        ]:
            with self.subTest(code=code):
                self.tools[monitor.TRANSACTIONS] = dict(reason=reason, rpc_code=code, message=PRIVATE)
                row, = self.run_cli("--tx", HASHES[0], error="tool_error")
                self.assertEqual((row.get("tool_reason"), row.get("rpc_code")), (reason, code))
        for payload in [
            PRIVATE, None, {}, {"reason": PRIVATE, "rpc_code": -32000},
            {"reason": "busy", "rpc_code": -105}, {"reason": ["busy"], "rpc_code": -32000},
            *({"reason": "busy", "rpc_code": n} for n in (True, -32000.0, "-32000", [], None)),
            {"reason": "query_failed", "rpc_code": -987654},
        ]:
            with self.subTest(payload=payload):
                self.tools[monitor.TRANSACTIONS] = payload
                row, = self.run_cli("--tx", HASHES[0], error="tool_error")
                self.assertNotIn("tool_reason", row)
                self.assertNotIn("rpc_code", row)

    def test_unstructured_tool_error_is_still_generic(self):
        text = json.dumps(dict(reason="busy", rpc_code=-32000, message=PRIVATE))
        for result in [
            {"isError": True}, {"isError": True, "content": []},
            {"isError": 1, "content": [{"type": "text", "text": text}]},
            {"isError": True, "content": [{"type": "text", "text": PRIVATE}]},
            {"isError": True, "content": [{"type": "image", "text": text}]},
        ]:
            with self.subTest(result=result):
                error = monitor.tool_error(result)
                self.assertEqual(str(error), "tool_error")
                self.assertEqual(error.details, {})

    def gateway(self, role="exchange", logs=10, tokens=10, disabled=False, errors=0):
        def cursor(height, disabled=False, errors=0):
            return dict(indexed_height=height, disabled=disabled, error_count=errors,
                        lag=10 - height if height is not None and height <= 10 else None,
                        current=height == 10 and not disabled and not errors, detail=PRIVATE)

        ready = logs == tokens == 10 and not disabled and not errors
        status = dict(role=role, state="running" if ready else "indexing", ready=ready,
                      observed_height=10, application_logs_height=logs, tokens_tracker_height=tokens,
                      indexes_caught_up=ready, path=PRIVATE)
        self.node.update(role=role, role_status=status, reason="local_tip" if ready else "indexing",
                         indexers=dict(application_logs=cursor(logs, disabled, errors),
                                       tokens_tracker=cursor(tokens), other=PRIVATE))
        self.consensus.update(role=role, role_status=status.copy(), dbft_state="not_configured",
                              consensus=None)

    def test_gateway_monitor_distinguishes_the_lagging_index_at_the_same_tip(self):
        for role in ("exchange", "archive"):
            for logs, tokens in ((7, 10), (10, 7), (10, 10), (11, 10), (None, 10)):
                with self.subTest(role=role, logs=logs, tokens=tokens):
                    self.gateway(role, logs, tokens)
                    line, = self.run_cli("--consensus")
                    node = line["node"]
                    status = node["role_status"]
                    self.assertEqual(status, line["consensus"]["role_status"])
                    self.assertEqual(line["uncertain"], [])
                    self.assertIs(status["indexes_caught_up"], logs == tokens == 10)
                    self.assertEqual(set(node["indexers"]), {"application_logs", "tokens_tracker"})
                    for name, height in (("application_logs", logs), ("tokens_tracker", tokens)):
                        self.assertEqual(status[name + "_height"], height)
                        cursor = node["indexers"][name]
                        self.assertEqual(cursor["indexed_height"], height)
                        self.assertIs(cursor["current"], height == 10)
                        lag = 10 - height if height is not None and height <= 10 else None
                        self.assertEqual(cursor["lag"], lag)

    def test_gateway_monitor_preserves_failures_and_unknown_index_coverage(self):
        self.gateway()
        self.node.update(fast_sync=True)
        self.node["role_status"].update(state="indexing", ready=False)
        status = self.run_cli()[0]["node"]["role_status"]
        self.assertTrue(status["indexes_caught_up"])
        self.assertFalse(status["ready"])
        self.node.update(fast_sync=False)
        for disabled, errors in ((True, 0), (False, 2)):
            self.gateway(disabled=disabled, errors=errors)
            node = self.run_cli()[0]["node"]
            self.assertFalse(node["role_status"]["indexes_caught_up"])
            self.assertEqual(node["indexers"]["application_logs"], dict(
                current=False, lag=0, indexed_height=10, disabled=disabled, error_count=errors))
        self.gateway(logs=None)
        self.node["indexers"]["application_logs"] = None
        self.assertIsNone(self.run_cli()[0]["node"]["indexers"]["application_logs"])
        self.node["indexers"]["application_logs"] = {"error_count": 3}
        del self.node["indexers"]["tokens_tracker"]
        self.assertEqual(self.run_cli()[0]["node"]["indexers"], {"application_logs": {"error_count": 3}})
        # Older replies may omit both the service reports and the role cursors.
        del self.node["indexers"]
        self.node["role_status"] = dict(state="indexing", ready=False, observed_height=10)
        node = self.run_cli()[0]["node"]
        self.assertEqual(node["role_status"], self.node["role_status"])
        self.assertNotIn("indexers", node)

    def test_gateway_monitor_expires_both_index_views_together(self):
        self.gateway()
        for state in ("stale", "height_changed", "unavailable"):
            self.node["sample_status"] = state
            self.assertNotIn("indexers", self.run_cli()[0]["node"])
        self.node["sample_status"] = "fresh"
        self.node["role_status"]["observed_height"] = 9
        self.assertNotIn("indexers", self.run_cli()[0]["node"])
        self.gateway()
        self.statuses(1)
        for delay in (4990, 4991):
            line = self.delayed_cli(monitor.TRANSACTIONS, delay, "--tx", HASHES[0])
            self.assertEqual("indexers" in line["node"], delay == 4990)
            self.assertEqual(line["node"]["role_status"] is None, delay == 4991)

    def test_gateway_monitor_rejects_ambiguous_or_inconsistent_cursors(self):
        for key, value in (("indexed_height", True), ("indexed_height", 11), ("lag", 1),
                           ("current", 1), ("disabled", "false"), ("disabled", True),
                           ("error_count", -1), ("error_count", 1), ("error_count", None)):
            with self.subTest(key=key, value=value):
                self.gateway()
                self.node["indexers"]["application_logs"][key] = value
                self.run_cli(error="invalid_response")
        for key, value in (("indexes_caught_up", 1), ("indexes_caught_up", False),
                           ("application_logs_height", 2**32), ("tokens_tracker_height", "10")):
            with self.subTest(key=key, value=value):
                self.gateway()
                self.node["role_status"][key] = value
                self.run_cli(error="invalid_response")
        self.gateway()
        self.node["role_status"].update(ready=False, state="indexing", indexes_caught_up=False)
        self.run_cli(error="invalid_response")  # Both complete service reports say current.

    def test_neofs_status_expires_at_output_even_when_storage_was_online(self):
        self.tools[monitor.NEOFS] = dict(
            updated_at_unix=NOW // 1000 - 10, fresh_for_secs=1, ready=True, stale=False,
            service_ready=True, netmap_online=True, netmap_status="online", shards=2,
        )
        for delay in (0, 999, 1000, 1300):
            with self.subTest(delay=delay):
                line = self.delayed_cli(monitor.NEOFS, delay, "--neofs")
                report = line["neofs"]
                self.assertEqual(line["observed_at_unix_ms"], NOW + delay)
                self.assertEqual(line["uncertain"], ["storage_sample"] if delay >= 1000 else [])
                self.assertIs(report["stale"], delay >= 1000)
                self.assertIs(report["ready"], delay < 1000)
                self.assertEqual(report["fresh_for_secs"], int(delay < 1000))
                self.assertEqual(report["shards"], 2)

    def test_neofs_status_checks_supervisor_clock_and_remaining_time(self):
        storage = self.tools[monitor.NEOFS] = dict(
            ready=True, stale=False, service_ready=True, netmap_online=True, netmap_status="online")
        # Older versions have neither time field. A partial or contradictory pair is not usable.
        self.assertTrue(self.run_cli("--neofs")[0]["neofs"]["ready"])
        now = NOW // 1000
        for timing in (dict(updated_at_unix=now), dict(fresh_for_secs=1),
                       dict(updated_at_unix=now, fresh_for_secs=10),
                       dict(updated_at_unix=now + 1, fresh_for_secs=11),
                       dict(updated_at_unix=now, fresh_for_secs=11, stale=True)):
            with self.subTest(**timing), patch.dict(storage, timing):
                line, = self.run_cli("--neofs")
                self.assertEqual(line["uncertain"], ["storage_sample"])
                self.assertTrue(line["neofs"]["stale"])
                self.assertFalse(line["neofs"]["ready"])
                self.assertEqual(line["neofs"]["fresh_for_secs"], 0)
        storage.update(updated_at_unix=now, fresh_for_secs=11)
        line = self.delayed_cli(monitor.NEOFS, 2000, "--neofs")
        self.assertEqual(line["neofs"]["fresh_for_secs"], 9)
        self.assertTrue(line["neofs"]["ready"])
        line = self.delayed_cli(monitor.NEOFS, -1000, "--neofs")
        self.assertEqual(line["uncertain"], ["storage_sample"])
        self.assertFalse(line["neofs"]["ready"])

    def test_devnet_server_marked_stale_cannot_report_readiness(self):
        self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=[dict(id=1, running=True, sample_status="fresh")], quorum=1,
            updated_at_unix=NOW // 1000, fresh_for_secs=11, ready=True, stale=True)
        line, = self.run_cli("--devnet")
        self.assertEqual(line["uncertain"], ["network_sample"])
        self.assertFalse(line["devnet"]["ready"])
        self.assertEqual(line["devnet"]["fresh_for_secs"], 0)

    def test_devnet_round_lifetime_is_independent_for_each_member(self):
        nodes = []
        for i, age in enumerate((4900, 4901, 5001, None), start=1):
            progress = dict(height=11, view=1, quorum=3, commits=1, change_view_votes=2)
            if age is not None:
                progress["sample_age_ms"] = age
            nodes.append(dict(id=i, running=True, validating=True, height=10,
                              sample_status="fresh", consensus=progress))
        self.tools[monitor.DEVNET] = dict(
            network_magic=42, nodes=nodes, quorum=3, ready=True, stale=False,
            updated_at_unix=NOW // 1000, fresh_for_secs=11)
        self.tools[monitor.TRANSACTION] = dict(
            self.tip, txid=HASHES[0], status="not_found", not_found_scope="selected_member")
        args = "--devnet", "--consensus", "--tx", HASHES[0]
        line = self.delayed_cli(monitor.TRANSACTION, 100, *args)
        self.assertEqual(line["uncertain"], ["round_stale"])
        self.assertTrue(line["devnet"]["ready"])
        seats = line["devnet"]["nodes"]
        self.assertEqual(seats[0]["round"]["sample_age_ms"], 5000)
        self.assertEqual(seats[0]["round"]["change_view_votes"], 2)
        self.assertIsNone(seats[1]["round"])
        self.assertIsNone(seats[2]["round"])
        self.assertNotIn("sample_age_ms", seats[3]["round"])  # Older node.
        for delay in (5000, 5001):
            line = self.delayed_cli(monitor.TRANSACTION, delay, *args)
            self.assertIs(line["devnet"]["nodes"][3]["round"] is None, delay > 5000)
        self.assertEqual(line["uncertain"], ["round_stale"])
        self.assertEqual(line["transaction"]["status"], "not_found")
        # Even a subsecond clock reversal must not make the round younger.
        self.clock.side_effect = [(NOW + offset) * 1_000_000 for offset in (0, 100, 99)]
        line, = self.run_cli(*args)
        self.assertEqual(line["uncertain"], ["network_sample"])
        self.assertTrue(line["devnet"]["stale"])
        self.assertTrue(all(node["round"] is None for node in line["devnet"]["nodes"]))


if __name__ == "__main__":
    unittest.main()
