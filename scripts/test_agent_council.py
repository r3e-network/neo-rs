#!/usr/bin/env python3
"""Offline Council review through the real read-only Agent with a stub transport."""

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import agent_council as council
else:
    import agent_council as council

monitor = council.monitor
TOKEN = "offline-only-council-" * 2
RAW = '{"type":"Neo.Network.P2P.Payloads.Transaction","data":"masked-input"}\n'
TX, TIP = ("0x" + c * 64 for c in "ab")
REV = "ab" * 32
INSPECT = "neo_inspect_transaction"
PENDING = "neo_review_pending_council_transaction"
POLICY = "0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b"
NEO = "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5"
MANAGEMENT = "0xfffdc93764dbaddd97c48f252a53ea4643faa3fd"
NOTARY = "0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b"
SETTERS = (
    (MANAGEMENT, "setMinimumDeploymentFee", [], 0, 9_223_372_036_854_775_807),
    (POLICY, "setAttributeFee", ["17"], 0, 1_000_000_000),
    (POLICY, "setMaxValidUntilBlockIncrement", [], 1, 86_400),
    (POLICY, "setMaxTraceableBlocks", [], 1, 2_102_400),
    (NOTARY, "setMaxNotValidBeforeDelta", [], 1, 4_294_967_295),
    (POLICY, "setTemporaryStorageMaxTTL", [], 0, 31_536_000_000),
)


class CouncilTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.token = Path(folder.name) / "read.token"
        self.token.write_text(TOKEN)
        self.token.chmod(0o600)
        self.argv = ["--token-file", str(self.token), "--port", "35111", "--network", "0x2a"]
        self.calls = []
        self.read_only = True
        self.before = dict(network_magic=42, current_height=0, block_count=1, tip_hash=TIP,
                           role="council", role_status={"ready": False}, peer_count=0,
                           sample_status="fresh", fast_sync=False, header_height=0, header_lag=0)
        self.after = self.before.copy()
        self.time = dict(method="setMillisecondsPerBlock", contract=POLICY, flags=11,
                         arguments=["3000"], current="15000", memo=TOKEN)
        self.rate = dict(method="setGasPerBlock", contract=NEO, flags=3,
                         arguments=["100000000"], current="500000000")
        self.role = dict(method="designateAsRole",
                         contract="0x49cf4e5378ffcd4dec034fd98a174c5491e395e2", flags=11,
                         arguments=["8", ["03" + "1" * 64]], role_name="Oracle",
                         current=1, active_keys=["02" + "2" * 64])
        self.issue = dict(target_ms=15000, proposed_target_ms=3000, gas_per_block="500000000",
                          scheduled_gas_per_block=None, proposed_gas_per_block="100000000",
                          daily_datoshi="2880000000000", proposed_daily_datoshi="2880000000000",
                          direction="unchanged", description=TOKEN)
        self.sim = dict(vmstate="HALT", timed_out=False, gasconsumed="1000",
                        rpc_gas_capped=True, system_fee_sufficient=True, exception=TOKEN)
        self.data = dict(read_only=True, network_magic=42, hash=TX, block_height=0,
                         block_hash=TIP, valid_until_block=1, scope="CalledByEntry",
                         committee_hash="0x" + "c" * 40, committee_address="N" + "x" * 33,
                         member_count=1, threshold=1, signature_count=0, system_fee="9007199254740993",
                         network_fee="101", min_network_fee="101", total_fees="9007199254741094",
                         work_limit="100000000", timeout_ms=200, simulation=self.sim,
                         calls=[self.time, self.rate, self.role], issuance=self.issue,
                         challenge=TOKEN, script=RAW, signatures=[TOKEN])
        http = patch.object(monitor.http.client, "HTTPConnection")
        self.addCleanup(http.stop)
        self.http = http.start()
        self.conn = self.http.return_value
        self.conn.getresponse.side_effect = self.reply

    def reply(self):
        self.http.assert_called_with("127.0.0.1", 35111, timeout=15)
        method, path, body, headers = self.conn.request.call_args.args
        self.assertEqual((method, path, headers["Authorization"]), ("POST", "/mcp", "Bearer " + TOKEN))
        req = json.loads(body)
        params = req["params"]
        name = params.get("name")
        self.calls.append(name)
        result = {"resultType": "complete"}
        if name is None:
            self.assertEqual(req["method"], "server/discover")
            result.update(supportedVersions=[monitor.VERSION], capabilities={"tools": {}},
                          _meta={"io.modelcontextprotocol/serverInfo": {"readOnly": self.read_only}})
        else:
            self.assertEqual(req["method"], "tools/call")
            if name == monitor.NODE:
                self.assertEqual(params["arguments"], {})
                data = self.before if self.calls.count(name) == 1 else self.after
            elif name == INSPECT:
                self.assertEqual(params["arguments"], {"tx_hash": TX})
                data = self.detail if self.calls.count(name) == 1 else self.later
            elif name == PENDING:
                self.assertEqual(params["arguments"], {"tx_hash": TX, "review_revision": REV})
                data = self.data
            else:
                self.assertEqual(name, "neo_review_council_transaction")
                self.assertEqual(params["arguments"], {"payload": RAW})
                data = self.data
            text = json.dumps(data if data is not None else {"message": TOKEN})
            result.update(isError=data is None, content=[{"type": "text", "text": text}])
        wire = json.dumps({"id": req["id"], "jsonrpc": "2.0", "result": result}).encode()
        return Mock(status=200, read=Mock(return_value=wire))

    def check(self, reason=None, *, argv=None, raw=RAW.encode()):
        self.calls.clear()
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            stream = io.BytesIO(raw) if raw is not None else Mock()
            code = council.main(self.argv if argv is None else argv, stream)
            if raw is None:
                stream.read.assert_not_called()
        self.assertNotIn(TOKEN, out.getvalue())
        self.assertNotIn("masked-input", out.getvalue())
        result = json.loads(out.getvalue())
        if reason:
            self.assertEqual((code, result), (1, dict(status="uncertain", reason=reason)))
        else:
            self.assertEqual((code, result["status"]), (0, "reviewed"), result)
        return result

    def pending(self):
        self.before["role"] = self.after["role"] = "exchange"
        self.data.update(source="mempool", review_revision=REV, signature_count=1)
        self.detail = dict(hash=TX, status="verified", verified=True, council_candidate=True,
                           review_revision=REV, height=0, nonce=123, sender=TOKEN, script=RAW)
        self.later = self.detail.copy()
        return self.argv + ["--pending", TX]

    def test_pending_matches_manual_projection_without_stdin_or_council_role(self):
        self.data.update(signature_count=1)
        self.role["scheduled_keys"] = ["03" + "a" * 64]
        manual = self.check()
        args = self.pending()
        for role in ("exchange", None, "council"):
            self.before["role"] = self.after["role"] = role
            result = self.check(argv=args, raw=None)
            self.assertEqual(result, dict(manual, source="mempool", review_revision=REV))
            self.assertEqual(self.calls, [None, monitor.NODE, INSPECT, PENDING, INSPECT, monitor.NODE])

    def test_pending_rejects_bad_inputs_before_sending_hash(self):
        args = self.pending()
        for invalid in (args[:-1], args[:-1] + ["0x1"], args + ["--pending", TIP],
                        args[:-1] + ["0x" + "q" * 64], self.argv[:-2] + ["--pending", TX]):
            self.check("invalid_arguments", argv=invalid, raw=None)
            self.assertEqual(self.calls, [])
        self.read_only = False
        self.check("read_token_required", argv=args, raw=None)
        self.assertEqual(self.calls, [None])
        self.read_only = True
        self.before["network_magic"] = 43
        self.check("network_mismatch", argv=args, raw=None)
        self.assertEqual(self.calls, [None, monitor.NODE])

    def test_pending_requires_same_eligible_revision_before_and_after(self):
        args = self.pending()
        for field, bad, reason in [
                ("hash", TIP, "invalid_response"), ("height", 1, "tip_changed"),
                ("status", "held", "not_reviewable"), ("verified", False, "not_reviewable"),
                ("council_candidate", 1, "not_reviewable"),
                ("review_revision", REV.upper(), "invalid_response"),
                ("review_revision", REV[:-1], "invalid_response")]:
            for stage, detail in enumerate((self.detail, self.later)):
                with self.subTest(stage=stage, field=field), patch.dict(detail, {field: bad}):
                    self.check(reason, argv=args, raw=None)
                    self.assertEqual(self.calls.count(PENDING), stage)
                    self.assertEqual(self.calls.count(INSPECT), stage + 1)
        self.later["review_revision"] = "a" * 64
        self.check("revision_changed", argv=args, raw=None)
        self.assertEqual(self.calls.count(PENDING), 1)
        self.later = None
        self.check("tool_error", argv=args, raw=None)
        self.assertEqual(self.calls.count(INSPECT), 2)

    def test_pending_rejects_unbound_report_or_tip_change_without_retry(self):
        args = self.pending()
        for field, bad in [("hash", TIP), ("source", "manual"), ("review_revision", "c" * 64),
                           ("signature_count", 0), ("signature_count", 2)]:
            with self.subTest(field=field), patch.dict(self.data, {field: bad}):
                self.check("invalid_response", argv=args, raw=None)
                self.assertEqual(self.calls.count(PENDING), 1)
                self.assertEqual(self.calls.count(INSPECT), 1)
        self.after["tip_hash"] = TX
        self.check("tip_changed", argv=args, raw=None)
        self.data = None
        self.check("tool_error", argv=args, raw=None)
        self.assertEqual(self.calls.count(PENDING), 1)

    def test_genesis_zero_peers_and_same_size_rotation(self):
        row = self.check()
        self.assertEqual(self.calls, [None, monitor.NODE, monitor.COUNCIL, monitor.NODE])
        self.assertTrue(row["read_only"])
        self.assertEqual(row["total_fees"], "9007199254741094")
        self.assertEqual(row["calls"][2], self.role)
        self.assertEqual(row["issuance"]["direction"], "unchanged")
        self.assertNotIn("description", row["issuance"])

    def test_different_equal_size_rotation_is_visible_and_validated(self):
        self.role["scheduled_keys"] = ["03" + "a" * 64]
        review = self.check()
        self.assertEqual(review["calls"][2], self.role)
        for invalid in [self.role["active_keys"], [TOKEN], ["03" + "a" * 64] * 2]:
            self.role["scheduled_keys"] = invalid
            self.check("invalid_response")

    def test_handover_counts_retained_keys_even_when_oracle_size_is_unchanged(self):
        keys = ["02" + f"{n:064x}" for n in range(6)]
        self.role.update(current=4, active_keys=keys[:4], arguments=["8", keys[2:]])
        self.assertNotIn("handover", self.check()["calls"][2])  # Older server.
        expected = dict(baseline="active", baseline_nodes=4, baseline_required=3,
                        proposed_nodes=4, proposed_required=3, retained=2,
                        minimum_new_signers=1, earliest_height=2)
        self.role["handover"] = expected
        self.assertEqual(self.check()["calls"][2]["handover"], expected)
        self.role["active_keys"] = keys[2:]
        self.check("invalid_response")
        expected.update(retained=4, minimum_new_signers=0)
        self.assertEqual(self.check()["calls"][2]["handover"], expected)

    def test_pending_handover_uses_scheduled_state_validators_before_active_keys(self):
        args = self.pending()
        for status in (self.before, self.after):
            status.update(current_height=40, block_count=41, header_height=40)
        self.data.update(block_height=40, valid_until_block=60)
        self.detail["height"] = self.later["height"] = 40
        keys = ["03" + f"{n:064x}" for n in range(10)]
        expected = dict(baseline="scheduled", baseline_nodes=7, baseline_required=5,
                        proposed_nodes=4, proposed_required=3, retained=1,
                        minimum_new_signers=2, earliest_height=42)
        self.role.update(role_name="StateValidator", current=4, active_keys=keys[:4],
                         arguments=["4", keys[:4]], scheduled_keys=keys[3:], handover=expected)
        self.assertEqual(self.check(argv=args, raw=None)["calls"][2]["handover"], expected)
        with patch.dict(expected, baseline="active", baseline_nodes=4, baseline_required=3,
                        retained=4, minimum_new_signers=0):
            self.check("invalid_response", argv=args, raw=None)
        self.role["scheduled_keys"] = []
        expected.update(baseline_nodes=0, baseline_required=0, retained=0, minimum_new_signers=3)
        self.assertEqual(self.check(argv=args, raw=None)["calls"][2]["handover"], expected)

    def test_handover_requires_public_evidence_and_exact_integers(self):
        valid = dict(baseline="active", baseline_nodes=1, baseline_required=1, proposed_nodes=1,
                     proposed_required=1, retained=0, minimum_new_signers=1, earliest_height=2)
        self.role["handover"] = valid
        for key, value in valid.items():
            bad = ("scheduled",) if key == "baseline" else (float(value), value + 1)
            for replacement in bad:
                candidate = dict(valid, **{key: replacement})
                with self.subTest(key=key, replacement=replacement), patch.dict(self.role, handover=candidate):
                    self.check("invalid_response")
        missing = valid.copy()
        del missing["baseline_required"]
        for invalid in (dict(valid, proposed_nodes=True), dict(valid, retained=False),
                        dict(valid, memo=TOKEN), missing, {}, [], "unavailable"):
            with self.subTest(invalid=invalid), patch.dict(self.role, handover=invalid):
                self.check("invalid_response")
        with patch.dict(self.role, current=None, active_keys=None):
            self.check("invalid_response")
            self.role["handover"] = None
            self.assertIsNone(self.check()["calls"][2]["handover"])
        for role, label in (("16", "NeoFSAlphabetNode"), ("32", "P2PNotary")):
            with patch.dict(self.role, role_name=label, arguments=[role, self.role["arguments"][1]]):
                self.check("invalid_response")
        with patch.dict(self.time, handover=valid):
            self.check("invalid_response")

    def test_handover_cannot_wrap_the_activation_height(self):
        maximum = 2**32 - 1
        for h in (maximum - 2, maximum - 1):
            for status in (self.before, self.after):
                status.update(current_height=h, block_count=h + 1, header_height=h)
            self.data.update(block_height=h, valid_until_block=maximum)
            self.role["handover"] = dict(baseline="active", baseline_nodes=1, baseline_required=1,
                                         proposed_nodes=1, proposed_required=1, retained=0,
                                         minimum_new_signers=1, earliest_height=h + 2)
            if h == maximum - 2:
                self.assertEqual(self.check()["calls"][2]["handover"]["earliest_height"], maximum)
            else:
                self.check("invalid_response")
                self.role["handover"]["earliest_height"] = 0
                self.check("invalid_response")
                self.role["handover"] = None
                self.assertIsNone(self.check()["calls"][2]["handover"])

    def test_native_setter_boundaries_preserve_exact_strings_and_unknown_baselines(self):
        # Check the Agent wire format only. The node simulates any state-dependent limits.
        for contract, method, prefix, low, high in SETTERS:
            for proposed, current in ((low, str(high)), (high, str(low)), (high, None)):
                with self.subTest(method=method, proposed=proposed, current=current):
                    row = dict(contract=contract, method=method, flags=3,
                               arguments=prefix + [str(proposed)], current=current)
                    self.data.update(calls=[dict(row, memo=TOKEN)], issuance=None)
                    result = self.check()
                    self.assertEqual(result["calls"], [row])
                    self.assertIsNone(result["issuance"])

    def test_attribute_fee_type_is_separate_from_current_fee_in_pending_review(self):
        args = self.pending()
        row = dict(contract=POLICY, method="setAttributeFee", flags=15, current="345000")
        self.data.update(calls=[row], issuance=None)
        for attribute in ("1", "17", "32", "33", "34"):
            row["arguments"] = [attribute, "500000"]
            self.assertEqual(self.check(argv=args, raw=None)["calls"], [row])
        for attribute in ("0", "2", "16", "18", "31", "35", "01", "0x11", 1, True, None):
            with self.subTest(attribute=attribute):
                row["arguments"] = [attribute, "500000"]
                self.check("invalid_response", argv=args, raw=None)

    def test_mixed_review_keeps_call_order_and_issuance_independent_of_other_settings(self):
        ttl = dict(contract=POLICY, method="setTemporaryStorageMaxTTL", flags=3,
                   arguments=["31536000000"], current=None)
        fee = dict(contract=MANAGEMENT, method="setMinimumDeploymentFee", flags=3,
                   arguments=["0"], current="1000000000")
        self.data["calls"] = [ttl, self.time, fee, self.rate]
        review = self.check()
        self.assertEqual([call["method"] for call in review["calls"]],
                         [call["method"] for call in self.data["calls"]])
        self.assertEqual(review["issuance"]["direction"], "unchanged")
        self.assertEqual(review["issuance"]["proposed_target_ms"], 3000)
        ttl["arguments"] = ["31536000001"]
        self.check("invalid_response")

    def test_native_setters_require_exact_contract_arity_and_decimal_ranges(self):
        for contract, method, prefix, low, high in SETTERS:
            args = prefix + [str(low)]
            row = dict(contract=contract, method=method, flags=3, arguments=args, current=str(high))
            self.data.update(calls=[row], issuance=None)
            for key, invalid in (("contract", NEO), ("flags", 1),
                                 ("arguments", prefix), ("arguments", args + ["1"])):
                with self.subTest(method=method, key=key, invalid=invalid), patch.dict(row, {key: invalid}):
                    self.check("invalid_response")
            for bad in (str(low - 1), str(high + 1), "01", "1e2", 1, True, None):
                with self.subTest(method=method, proposed=bad), patch.dict(row, arguments=prefix + [bad]):
                    self.check("invalid_response")
                if bad is not None:
                    with self.subTest(method=method, current=bad), patch.dict(row, current=bad):
                        self.check("invalid_response")

    def test_fully_signed_context_can_be_reviewed_only_up_to_threshold(self):
        self.data.update(member_count=3, threshold=2, signature_count=2)
        review = self.check()
        self.assertEqual(review["signature_count"], review["threshold"])
        self.assertIs(review["read_only"], True)
        self.data["signature_count"] = 3
        self.check("invalid_response")

    def test_timing_only_retains_scheduled_zero_and_unavailable_baselines(self):
        self.data["calls"] = [self.time]
        self.issue.update(scheduled_gas_per_block="0", proposed_gas_per_block="0",
                          proposed_daily_datoshi="0", direction="decrease")
        self.assertEqual(self.check()["issuance"]["scheduled_gas_per_block"], "0")
        self.role.update(current=None, active_keys=None)
        self.data.update(calls=[self.role, dict(contract=POLICY, method="blockAccount",
                                                arguments=["0x" + "a" * 40], flags=3, current=False)],
                         issuance=None)
        self.assertIsNone(self.check()["issuance"])

    def test_large_daily_integer_and_direction_before_rounding(self):
        huge = 2**63 - 1
        self.rate.update(arguments=[str(huge)], current="0")
        self.data.update(calls=[self.rate])
        self.issue.update(proposed_target_ms=15000, gas_per_block="0", daily_datoshi="0",
                          proposed_gas_per_block=str(huge), direction="increase",
                          proposed_daily_datoshi=str(huge * 5760))
        self.assertEqual(self.check()["issuance"]["proposed_daily_datoshi"], str(huge * 5760))
        self.rate["arguments"] = ["1"]
        self.issue.update(target_ms=100_000_000, proposed_target_ms=100_000_000,
                          proposed_gas_per_block="1", proposed_daily_datoshi="0")
        self.assertEqual(self.check()["issuance"]["direction"], "increase")

    def test_explicit_network_private_token_and_input_boundaries(self):
        self.assertEqual(council.magic("mainnet"), 860833102)
        self.assertEqual(council.magic("TestNet"), 894710606)
        self.assertEqual(council.options(self.argv[:-2] + ["--network-magic", "42"]).network, 42)
        for args in (self.argv[:-2], self.argv + ["--network-magic", "43"],
                     self.argv[:-1] + ["4294967296"], self.argv + ["--port", "0"],
                     self.argv + ["--payload", TOKEN]):
            self.check("invalid_arguments", argv=args)
        self.assertEqual(len(council.read_input(io.BytesIO(b"a" * 65487))), 65487)
        for raw in (b"a" * 65488, b'"' * 32744, b"a" * 65537, "界".encode() * 21830):
            self.check("input_too_large", raw=raw)
        for raw in (b"", b"  \n", b"\xff"):
            self.check("invalid_input", raw=raw)
        self.token.write_text("too-short")
        self.check("token_format")
        self.http.assert_not_called()

    def test_before_disclosure(self):
        self.read_only = False
        self.check("read_token_required")
        self.assertEqual(self.calls, [None])
        self.read_only = True
        for key, bad, reason in (("network_magic", 43, "network_mismatch"),
                                 ("role", "rpc", "role_mismatch"), ("fast_sync", True, "syncing"),
                                 ("header_lag", 1, "syncing"), ("header_height", 1, "syncing"),
                                 ("sample_status", "stale", "sample_unavailable")):
            with self.subTest(key=key), patch.dict(self.before, {key: bad}):
                self.check(reason)
                self.assertEqual(self.calls, [None, monitor.NODE])

    def test_changing_tip_and_tool_errors_are_inconclusive_without_retry(self):
        for obj, key, bad, reason in (
                (self.data, "network_magic", 44, "network_mismatch"),
                (self.data, "block_hash", TX, "tip_changed"),
                (self.after, "tip_hash", TX, "tip_changed"),
                (self.after, "sample_status", "height_changed", "tip_changed")):
            with self.subTest(key=key), patch.dict(obj, {key: bad}):
                self.check(reason)
                self.assertEqual(self.calls.count(monitor.COUNCIL), 1)
        self.data = None
        self.check("tool_error")
        self.conn.getresponse.side_effect = TimeoutError(TOKEN)
        self.check("transport_error")

    def test_incoherent_reviews_do_not_escape(self):
        for obj, key, value in (
                (self.data, "read_only", 1), (self.data, "valid_until_block", 0),
                (self.data, "signature_count", True), (self.data, "threshold", 2),
                (self.data, "total_fees", "9007199254741093"), (self.data, "min_network_fee", "102"),
                (self.data, "calls", [self.rate, self.rate]), (self.data, "calls", []),
                (self.sim, "vmstate", "FAULT"), (self.sim, "timed_out", True),
                (self.sim, "gasconsumed", "100000001"), (self.sim, "system_fee_sufficient", False),
                (self.time, "flags", 3), (self.rate, "contract", POLICY),
                (self.role, "role_name", "StateValidator"), (self.role, "current", True),
                (self.role, "active_keys", []), (self.role, "arguments", ["8", [TOKEN]]),
                (self.rate, "current", "0"), (self.rate, "arguments", ["1e8"]),
                (self.issue, "proposed_daily_datoshi", 2880000000000),
                (self.issue, "direction", "increase"), (self.issue, "proposed_target_ms", 3001)):
            with self.subTest(field=key), patch.dict(obj, {key: value}):
                self.check("invalid_response")


if __name__ == "__main__":
    unittest.main()
