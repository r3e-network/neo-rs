#!/usr/bin/env python3
"""Offline tests for the multi-node dBFT comparison, including Agent discovery."""

import contextlib
import copy
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import agent_consensus as check
else:
    import agent_consensus as check


NOW = 100_000
PRIVATE = "arbitrary backend text must not leave this process"
A, B, C = 49342, 49343, 49344
META = "io.modelcontextprotocol/serverInfo"
TOOLS = [None, "neo_get_consensus_status", "neo_get_validator_set", "neo_get_consensus_status"]


def sample(h=10, block="A", view=2, seat=1, count=4):
    tip = dict(network_magic=42, current_height=h, tip_hash="0x" + block * 64)
    quorum = count - (count - 1) // 3
    role = dict(state="validating", observed_height=h, signing_height=h + 1, ready=True)
    progress = dict(height=h + 1, view=view, primary=(h + 1 - view) % count, seat=seat,
                    quorum=quorum, preparations=2, commits=1, detail=PRIVATE)
    state = dict(tip, role="consensus", observed_at_unix_ms=NOW, sample_age_ms=10,
                 role_status=role, sample_status="fresh", reason="prepare", next_check=PRIVATE,
                 header_lag=0, fast_sync=False, dbft_state="validating", consensus=progress)
    validators = [{"index": i, "public_key": "02%064x" % (i + 10)} for i in range(count)]
    seats = dict(tip, validator_count=count, quorum=quorum, signing_height=h + 1,
                 view0_primary=(h + 1) % count, validators=validators)
    return [state, seats, copy.deepcopy(state)]


class AgentConsensusTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.paths, self.calls, self.control = {}, {}, set()
        for port in (A, B, C):
            path = Path(temp.name) / f"private-{port}.token"
            path.write_bytes((self.token(port) + "\r\n").encode())
            path.chmod(0o600)
            self.paths[port] = str(path)
        self.replies = {A: sample(), B: sample(block="a", seat=2), C: sample()}
        self.errors = {}
        self.failure = PRIVATE
        http = patch.object(check.monitor.http.client, "HTTPConnection", self.connect)
        clock = patch.object(check.time, "time_ns", return_value=NOW * 1_000_000)
        for p in (http, clock):
            p.start()
            self.addCleanup(p.stop)

    @staticmethod
    def token(port):
        return f"offline-local-credential-fixture-{port}"

    def connect(self, host, port, timeout):
        self.assertEqual(host, "127.0.0.1")
        self.assertEqual(timeout, 15)
        conn = Mock()

        def request(method, path, body, headers):
            self.assertEqual((method, path), ("POST", "/mcp"))
            self.assertEqual(headers["Authorization"], "Bearer " + self.token(port))
            req = json.loads(body)
            tool = req["params"].get("name")
            index = int(req["id"]) - 1
            self.assertEqual(tool, TOOLS[index])
            self.calls.setdefault(port, []).append(tool)
            if (port, tool) in self.errors:
                status, code = self.errors[port, tool]
                body = json.dumps({"jsonrpc": "2.0", "id": req["id"], "error": {
                    "code": code, "message": PRIVATE}}).encode()
                conn.getresponse.return_value = Mock(status=status, read=Mock(return_value=body))
                return
            if tool is None:
                self.assertEqual(req["method"], "server/discover")
                result = {"supportedVersions": [check.monitor.VERSION], "capabilities": {"tools": {}},
                          "_meta": {META: {"readOnly": port not in self.control}}}
            else:
                self.assertEqual(req["params"]["arguments"], {})
                value = self.replies[port][index - 1]
                if isinstance(value, Exception):
                    raise value
                result = {"isError": value is None, "content": [
                    {"type": "text", "text": json.dumps(value if value is not None else self.failure)}]}
            result["resultType"] = "complete"
            body = json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}).encode()
            conn.getresponse.return_value = Mock(status=200, read=Mock(return_value=body))

        conn.request.side_effect = request
        return conn

    def invoke(self, expected, ports=(A, B), args=None):
        self.calls.clear()
        argv = ["--network-magic", "0x2a"] if args is None else args
        for port in ports:
            argv.extend(["--node", str(port), self.paths[port]])
        output, logs = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(logs):
            code = check.main(argv)
        self.assertEqual(logs.getvalue(), "")
        raw = output.getvalue()
        for secret in (PRIVATE, "offline-local-", "private-", "public_key", "02%064x" % 10):
            self.assertNotIn(secret, raw)
        result = json.loads(raw)
        self.assertEqual(code, expected, result)
        self.assertEqual(result["ok"], code == 0)
        return result

    def test_local_reads_stay_separate_and_ordered(self):
        self.replies[B][2]["consensus"]["commits"] = 2
        result = self.invoke(0, (B, A))
        self.assertEqual(self.calls, {A: TOOLS, B: TOOLS})
        self.assertEqual(result["network_magic"], 42)
        self.assertFalse(result["atomic"])
        self.assertEqual(result["comparison"], dict(tip="match", validators="match", view="match"))
        self.assertEqual([n["round"]["commits"] for n in result["nodes"]], [2, 1])
        self.assertNotIn("commits", result)
        self.assertEqual(result["nodes"][1]["signing_height"], 11)
        self.replies[A] = self.replies[B] = sample(count=7, view=255)
        self.assertEqual(self.invoke(0)["nodes"][0]["quorum"], 5)

    def test_comparison_never_equates_different_heights_or_compares_different_tips(self):
        self.replies[B] = sample(h=9, block="b")
        result = self.invoke(2)
        self.assertEqual(result["comparison"]["tip"], "different_heights")
        self.replies[C] = sample(block="c")
        result = self.invoke(2, (A, B, C))
        self.assertEqual(result["comparison"], dict(
            tip="hash_mismatch", validators="not_comparable", view="not_comparable"))

    def test_tips_and_views_changing_during_the_reads(self):
        self.replies[B] = sample(view=3)
        self.assertEqual(self.invoke(2)["comparison"]["view"], "different_views")
        self.replies[B][2] = sample(view=4)[2]
        row = self.invoke(2)["nodes"][1]
        self.assertEqual(row["issues"], ["view_changed"])
        self.assertIsNone(row["round"])
        for index in (0, 1, 2):
            self.replies[B] = sample()
            self.replies[B][index] = sample(block="b")[index]
            result = self.invoke(2)
            self.assertEqual(result["nodes"][1]["issues"], ["tip_changed"])
            self.assertEqual(result["comparison"]["tip"], "unavailable")

    def test_ordered_seat_list_threshold_and_h_plus_one(self):
        vals = self.replies[B][1]["validators"]
        vals[0]["public_key"], vals[1]["public_key"] = vals[1]["public_key"], vals[0]["public_key"]
        self.assertEqual(self.invoke(2)["comparison"]["validators"], "different_sets")
        vals[0]["index"] = True
        self.assertEqual(self.invoke(1)["nodes"][1]["error"], "invalid_response")
        for key, bad in [("quorum", 2), ("view0_primary", 0), ("signing_height", 10)]:
            # Two endpoints returning the same incorrect metadata cannot establish agreement.
            self.replies[A] = self.replies[B] = sample()
            self.replies[B][1][key] = bad
            self.assertEqual(self.invoke(2)["comparison"]["validators"], "inconsistent")

    def test_round_must_fit_the_seats_but_equal_observers_do_not_prove_independence(self):
        self.replies[B] = sample()  # same seat, no evidence of a second signature
        self.invoke(0)
        for change, issue in [
            (dict(quorum=2), "round_quorum_mismatch"),
            (dict(primary=0), "round_primary_mismatch"),
            (dict(seat=4), "round_out_of_range"),
            (dict(commits=5), "round_out_of_range"),
        ]:
            self.replies[B] = sample()
            for index in (0, 2):
                self.replies[B][index]["consensus"].update(change)
            result = self.invoke(2)
            self.assertIn(issue, result["nodes"][1]["issues"])
            self.assertNotEqual(result["comparison"]["view"], "match")

    def test_stale_or_missing_evidence_is_never_a_zero_vote(self):
        for change, issue in [
            (dict(sample_status="stale"), "sample_stale"),
            (dict(sample_status="height_changed"), "height_changed"),
            (dict(observed_at_unix_ms=NOW - 5001), "expired"),
            (dict(observed_at_unix_ms=NOW + 1), "clock_changed"),
            (dict(consensus=None), "round_unavailable"),
            (dict(header_lag=1), "sync_pending"),
        ]:
            self.replies[B] = sample()
            self.replies[B][0].update(change)
            row = self.invoke(2)["nodes"][1]
            self.assertIn(issue, row["issues"])
            self.assertIsNone(row["round"])
        self.replies[B] = sample()
        self.replies[B][0].update(sample_age_ms=4900, observed_at_unix_ms=NOW - 100)
        self.invoke(0)
        self.replies[B][0]["sample_age_ms"] += 1
        self.assertIn("sample_stale", self.invoke(2)["nodes"][1]["issues"])

    def test_only_a_disabled_validator_query_is_missing_evidence(self):
        self.errors[B, check.monitor.VALIDATORS] = (200, -32602)
        result = self.invoke(2)
        self.assertEqual(result["comparison"]["validators"], "unavailable")
        self.assertEqual(result["nodes"][1]["issues"], ["validators_unavailable"])
        self.assertEqual(self.calls[B], TOOLS)
        for code in (-32603, "-32602", -32602.0, None):
            self.errors[B, check.monitor.VALIDATORS] = (200, code)
            self.assertEqual(self.invoke(1)["nodes"][1]["error"], "rpc_error")
            self.assertEqual(self.calls[B], TOOLS[:3])
        self.errors.clear()
        for failure in (None, check.monitor.MonitorError("tool_error")):
            self.replies[B][1] = failure
            self.assertEqual(self.invoke(1)["nodes"][1]["error"], "tool_error")
            self.assertEqual(self.calls[B], TOOLS[:3])
        self.errors[B, check.monitor.CONSENSUS] = (200, -32602)
        self.assertEqual(self.invoke(1)["nodes"][1]["error"], "rpc_error")
        self.assertEqual(self.calls[B], TOOLS[:2])

    def test_tool_error_evidence_stays_on_the_affected_node(self):
        self.failure = dict(rpc_code=-32001, reason="busy", message=PRIVATE)
        self.replies[B][1] = None
        other, failed = self.invoke(1)["nodes"]
        self.assertNotIn("rpc_code", other)
        self.assertEqual(failed, dict(node=2, error="tool_error", tool_reason="busy", rpc_code=-32001))
        self.assertEqual(self.calls[B], TOOLS[:3])

    def test_access_and_rate_limits_are_distinct_from_an_unavailable_tool(self):
        for status in (401, 403, 429):
            self.errors[B, check.monitor.VALIDATORS] = (status, -32602)
            self.assertEqual(self.invoke(1)["nodes"][1]["error"], f"http_{status}")
            self.assertEqual(self.calls[B], TOOLS[:3])

    def test_standby_elected_observer_and_signer_failure_remain_distinct(self):
        for phase, elected, ready in [
            ("standby", False, True), ("elected_observer", True, True),
            ("signer_unavailable", True, False),
        ]:
            for index in (0, 2):
                self.replies[B][index].update(
                    role="candidate", dbft_state=phase, consensus=None,
                    role_status=dict(state=phase, ready=ready, observed_height=10,
                                     validator_for_next_block=elected, signing_height=None,
                                     registered=True, votes="80", committee=True, note=PRIVATE),
                )
            result = self.invoke(2)
            row = result["nodes"][1]
            self.assertEqual(row["dbft_state"], phase)
            self.assertEqual(row["role"], "candidate")
            self.assertEqual(row["role_status"]["ready"], ready)
            self.assertEqual(row["role_status"]["validator_for_next_block"], elected)
            self.assertEqual(row["role_status"]["votes"], "80")
            self.assertIsNone(row["round"])
            self.assertEqual(result["comparison"]["view"], "unavailable")

    def test_initial_sync_peers_explains_only_the_latest_fresh_round_wait(self):
        before, _, after = self.replies[B]
        for sample_state in (before, after):
            sample_state.update(
                role="candidate", dbft_state="waiting_for_round", reason="initial_sync_peers",
                consensus=None, role_status=dict(state="waiting_for_round", ready=False,
                    observed_height=10, dbft_running=True, signing_height=None,
                    validator_for_next_block=True, initial_sync_peers=1, min_sync_peers=2))
        row = self.invoke(2)["nodes"][1]
        self.assertEqual(row["issues"], ["round_unavailable", "initial_sync_peers"])
        self.assertEqual(row["role_status"]["initial_sync_peers"], 1)
        self.assertEqual(row["role_status"]["min_sync_peers"], 2)
        self.assertIsNone(row["round"])
        for override, issue in ((dict(sample_age_ms=5001), "sample_stale"),
                                (dict(header_lag=1, reason="headers_ahead"), "sync_pending"),
                                (dict(draining=True, reason="draining"), "node_transition")):
            self.replies[B][2] = dict(after, **override)
            row = self.invoke(2)["nodes"][1]
            self.assertIn(issue, row["issues"])
            self.assertNotIn("initial_sync_peers", row["issues"])
        self.replies[B][2] = sample()[2]
        self.assertEqual(self.invoke(2)["nodes"][1]["issues"], ["round_unavailable"])

    def test_each_round_must_still_be_fresh_when_compared(self):
        for index, delay in ((0, 110), (2, 10)):
            state = self.replies[B][index]
            state["observed_at_unix_ms"] = NOW - delay
            state["consensus"]["sample_age_ms"] = 5000 - delay
        for index in (0, 2):
            self.replies[B][index]["consensus"]["sample_age_ms"] += 1
            result = self.invoke(2)
            row = result["nodes"][1]
            self.assertEqual(row["issues"], ["round_stale"])
            self.assertEqual(row["sample_status"], "fresh")
            self.assertTrue(row["role_status"]["ready"])
            self.assertIsNone(row["round"])
            self.assertEqual(result["comparison"],
                             dict(tip="match", validators="match", view="unavailable"))
            self.replies[B][index]["consensus"]["sample_age_ms"] -= 1
        self.assertEqual(self.invoke(0)["nodes"][1]["round"]["sample_age_ms"], 4990)
        self.replies[B][0]["consensus"]["sample_age_ms"] = None
        self.invoke(0)  # Older endpoints omit the field or report null.

    def test_pausing_readiness_does_not_stop_consensus_or_expose_an_expired_role(self):
        self.replies[B][2]["readiness_paused"] = True
        row = self.invoke(0)["nodes"][1]
        self.assertTrue(row["readiness_paused"])
        self.assertEqual(row["dbft_state"], "validating")
        self.assertEqual(row["round"]["height"], 11)
        self.replies[B][2]["sample_age_ms"] = 5001
        row = self.invoke(2)["nodes"][1]
        self.assertIsNone(row.get("role_status"))
        self.assertIsNone(row["round"])

    def test_network_and_read_credential_checked_before_continuing(self):
        self.control.add(A)
        self.replies[B][1]["network_magic"] = 43
        rows = self.invoke(1)["nodes"]
        self.assertEqual([r["error"] for r in rows], ["read_token_required", "network_mismatch"])
        self.assertEqual(self.calls, {A: [None], B: TOOLS[:3]})
        self.control.clear()
        self.replies[A][0] = OSError(PRIVATE)
        self.replies[B][0] = check.monitor.MonitorError(PRIVATE)
        rows = self.invoke(1)["nodes"]
        self.assertEqual([r["error"] for r in rows], ["transport_error", "agent_error"])

    def test_cli_rejects_incomplete_or_ambiguous_inputs_without_contacting_an_agent(self):
        for ports, args in [
            ((A,), None), ((A, A), None), ((A, B), []),
            ((A, B), ["--network-magic", "-1"]),
            ((A, B), ["--network-magic", "42", "--node", "http://127.0.0.1", PRIVATE]),
        ]:
            self.assertEqual(self.invoke(1, ports, args)["error"], "invalid_arguments")
            self.assertFalse(self.calls)

    def test_unreadable_and_malformed_token_files_stop_locally(self):
        Path(self.paths[A]).unlink()
        Path(self.paths[B]).write_bytes(b"short")
        rows = self.invoke(1)["nodes"]
        self.assertEqual([r["error"] for r in rows], ["token_file", "token_format"])
        self.assertFalse(self.calls)


if __name__ == "__main__":
    unittest.main()
