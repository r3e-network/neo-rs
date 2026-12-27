#!/usr/bin/env python3
"""Offline receipt checks through the real monitor client and a stub HTTP transport."""

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import agent_receipt as receipt
else:
    import agent_receipt as receipt

monitor = receipt.monitor
TX, BLOCK, TIP = ("0x" + digit * 64 for digit in "abc")
ASSET, ACCOUNT, SENDER = ("0x" + digit * 40 for digit in "def")
TOKEN = "offline-only-receipt-" * 2


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        token = Path(folder.name) / "read.token"
        token.write_text(TOKEN)
        token.chmod(0o600)
        self.args = ["--token-file", str(token), "--network-magic", "42",
                     "--asset", ASSET, "--recipient", ACCOUNT, "--tx", TX]
        self.calls = []
        self.read_only = True
        self.failure = None
        self.node = dict(current_height=10, network_magic=42, tip_hash=TIP)
        self.after = self.node.copy()
        self.row = dict(self.node, status="confirmed", vmstate="HALT", txid=TX,
                        blockhash=BLOCK, blockindex=8, confirmations=3, exception=TOKEN)
        self.batch = dict(self.node, mempool_atomic=False, not_found_scope="local_only",
                          statuses=[self.row])
        self.event = dict(txid=TX, trigger="Application", asset=ASSET, asset_standard_verified=True,
                          execution_index=0, notification_index=4, from_hash=SENDER, to_hash=ACCOUNT,
                          amount="9007199254740993", from_address=TOKEN)
        self.scan = dict(network_magic=42, blockhash=BLOCK, index=8, confirmations=3,
                         verified_only=True, tx_count=2, faulted_tx_count=1,
                         nep17_transfers=[self.event], nep11_transfers=[])
        http = patch.object(monitor.http.client, "HTTPConnection")
        self.addCleanup(http.stop)
        self.conn = http.start().return_value
        self.conn.getresponse.side_effect = self.reply

    def reply(self):
        method, path, body, headers = self.conn.request.call_args.args
        self.assertEqual((method, path, headers["Authorization"]), ("POST", "/mcp", "Bearer " + TOKEN))
        request = json.loads(body)
        params = request["params"]
        name = params.get("name")
        self.calls.append(name)
        result = {"resultType": "complete"}
        if name is None:
            self.assertEqual(request["method"], "server/discover")
            result.update(supportedVersions=[monitor.VERSION], capabilities={"tools": {}},
                          _meta={"io.modelcontextprotocol/serverInfo": {"readOnly": self.read_only}})
        else:
            self.assertEqual(request["method"], "tools/call")
            if name == monitor.NODE:
                data = self.node if self.calls.count(name) == 1 else self.after
            elif name == monitor.TRANSACTIONS:
                self.assertEqual(params["arguments"], {"tx_hashes": [TX]})
                data = self.batch
            else:
                self.assertEqual(name, monitor.TRANSFERS)
                self.assertEqual(params["arguments"], dict(block=BLOCK, assets=[ASSET],
                                                          address=ACCOUNT, verified_only=True))
                data = self.scan
            text = json.dumps(self.failure if data is None else data)
            result.update(isError=data is None, content=[{"type": "text", "text": text}])
        wire = json.dumps({"id": request["id"], "jsonrpc": "2.0", "result": result}).encode()
        return Mock(status=200, read=Mock(return_value=wire))

    def check(self, outcome, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = receipt.main([*self.args, *args])
        self.assertNotIn(TOKEN, out.getvalue())
        self.assertLessEqual(len(out.getvalue()), 4096)
        data = json.loads(out.getvalue())
        self.assertEqual(data["result"], outcome, data)
        self.assertEqual(code, {"matched": 0, "uncertain": 1, "mismatch": 2}[outcome])
        self.calls.clear()
        return data

    def test_exact_sum_dedup_coordinates_and_local_filters(self):
        other = dict(self.event, txid=TIP)
        second = dict(self.event, amount="2", notification_index=5)
        self.scan["tx_count"] = 3  # Two successful transactions and one FAULT.
        self.scan["nep17_transfers"] += [other, dict(other, txid=None), second]
        out = self.check("matched", "--min-confirmations", "3", "--amount", "9007199254740995")
        self.assertEqual(out["amount"], "9007199254740995")
        self.assertEqual([e["notification_index"] for e in out["events"]], [4, 5])
        self.assertEqual((out["txid"], out["blockhash"], out["tip_hash"]), (TX, BLOCK, TIP))
        self.check("mismatch", "--amount", "9007199254740994")
        self.scan["nep17_transfers"].append(self.event)
        self.check("uncertain")

    def test_execution_and_confirmations_precede_events(self):
        self.check("uncertain", "--min-confirmations", "4")
        self.row["vmstate"] = "FAULT"
        self.assertEqual(self.check("mismatch")["reason"], "fault")
        self.assertEqual(self.check("mismatch", "--min-confirmations", "4")["reason"], "fault")
        self.row["vmstate"] = None
        self.check("uncertain")
        self.row["status"] = "not_found"
        self.check("uncertain")
        self.row.update(status="confirmed", vmstate="HALT")
        self.scan = None  # Missing log or disabled index.
        self.assertEqual(self.check("uncertain")["reason"], "tool_error")

    def test_missing_log_preserves_uncertainty_and_reports_the_fixed_code(self):
        self.scan = None
        # A missing block log fails the aggregate transfer read, not getapplicationlog.
        self.failure = dict(rpc_code=-32603, reason="query_failed", message=TOKEN)
        self.assertEqual(self.check("uncertain"), dict(
            result="uncertain", reason="tool_error", tool_reason="query_failed", rpc_code=-32603))

    def test_direction_self_mint_and_unrelated_transfers(self):
        self.scan["tx_count"] = 3  # Both TX and a different transaction can have succeeded.
        for changes in [dict(from_hash=ACCOUNT, to_hash=SENDER), dict(from_hash=ACCOUNT),
                        dict(from_hash=None), dict(txid=TIP), dict(txid=None), dict(amount="0"),
                        dict(asset=SENDER), dict(to_hash=ASSET)]:
            self.scan["nep17_transfers"] = [dict(self.event, **changes)]
            self.check("mismatch")
        self.scan["nep17_transfers"] = [self.event, dict(self.event, from_hash=ACCOUNT,
                                                       to_hash=SENDER, notification_index=1)]
        self.check("uncertain")

    def test_review_coordinates_require_a_stable_confirmed_receipt(self):
        outgoing = dict(self.event, from_hash=ACCOUNT, to_hash=SENDER, notification_index=5)
        too_many = [dict(self.event, notification_index=i) for i in range(receipt.MAX_EVENTS + 1)]
        self.scan["blockhash"] = BLOCK[2:].upper()
        for reason, rows in [
            ("mixed_direction", [self.event, outgoing]),
            ("amount_out_of_range", [self.event, dict(self.event, notification_index=5,
                                                       amount=str(receipt.MAX_AMOUNT))]),
            ("too_many_events", too_many),
        ]:
            with self.subTest(reason=reason):
                self.scan["nep17_transfers"] = rows
                self.assertEqual(self.check("uncertain"), dict(
                    result="uncertain", reason=reason,
                    review=dict(network_magic=42, blockindex=8, blockhash=BLOCK, txid=TX)))
        self.scan["nep17_transfers"] = too_many + [dict(self.event, notification_index=20, amount="01")]
        self.assertEqual(self.check("uncertain"), dict(result="uncertain", reason="invalid_response"))
        self.scan["nep17_transfers"] = [self.event, outgoing]
        self.after["tip_hash"] = BLOCK
        self.assertEqual(self.check("uncertain"), dict(result="uncertain", reason="tip_changed"))
        self.after = self.node.copy()
        self.row["execution_evidence"] = "conflict"
        self.assertEqual(self.check("uncertain"), dict(result="uncertain", reason="transaction_evidence"))

    def test_inclusion_hash_can_equal_the_tip_only_at_the_tip_height(self):
        for view in (self.node, self.after, self.batch, self.row):
            view["tip_hash"] = BLOCK
        self.row.update(blockindex=10, confirmations=1)
        self.scan.update(index=10, confirmations=1)
        self.check("matched")
        self.row.update(blockindex=8, confirmations=3)
        self.scan.update(index=8, confirmations=3)
        self.assertEqual(self.check("uncertain")["reason"], "block_mismatch")

    def test_distinct_event_transactions_must_fit_successful_count(self):
        # The same sending transaction can emit multiple events. A second
        # transaction cannot fit when one of the two transactions faulted.
        for kind in ("nep17_transfers", "nep11_transfers"):
            with self.subTest(kind=kind):
                self.scan.update(nep17_transfers=[self.event], nep11_transfers=[])
                extra = dict(self.event, txid=TIP)
                if kind == "nep11_transfers":
                    extra["token_id"] = "AA=="
                self.scan[kind].append(extra)
                self.assertEqual(self.check("uncertain")["reason"], "count_mismatch")

    def test_halt_consumes_a_slot_even_without_incoming_events(self):
        self.scan["nep17_transfers"] = [dict(self.event, txid=TIP)]
        self.assertEqual(self.check("uncertain")["reason"], "count_mismatch")
        self.scan["tx_count"] = 3
        self.assertEqual(self.check("mismatch")["reason"], "no_incoming_transfer")
        self.scan["tx_count"] = 65_536
        self.assertEqual(self.check("uncertain")["reason"], "count_mismatch")

    def test_execution_conflicts_never_return_positive_or_negative_deposit_evidence(self):
        for state, evidence in [("HALT", "conflict"), ("FAULT", "conflict"),
                                ("HALT", "ambiguous_log"), (None, "invalid_ledger")]:
            self.row.update(vmstate=state, execution_evidence=evidence)
            self.assertEqual(self.check("uncertain")["reason"], "transaction_evidence")
        self.row.update(vmstate="HALT", execution_evidence="consistent")
        self.check("matched")

    def test_consistency_and_event_boundaries(self):
        for obj, changes in [
            (self.node, dict(network_magic=43)), (self.after, dict(tip_hash=BLOCK)),
            (self.batch, dict(tip_hash=BLOCK)), (self.row, dict(txid=TIP, confirmations=True)),
            (self.scan, dict(verified_only=1, index=9, blockhash=TIP, confirmations=4, network_magic=43)),
            (self.event, dict(trigger="Verification", asset_standard_verified=1,
                              notification_index=True, execution_index=-1, from_hash="bad")),
        ]:
            for key, bad in changes.items():
                saved, obj[key] = obj[key], bad
                self.check("uncertain")
                obj[key] = saved
        for invalid in [True, 1, -1, 1.2, "-1", "01", "1e3", "１", str(2**255)]:
            self.event["amount"] = invalid
            self.check("uncertain")

    def test_bounded_evidence_and_aggregate(self):
        self.event["amount"] = str(2**255 - 1)
        self.check("matched", "--amount", self.event["amount"])
        self.scan["nep17_transfers"].append(dict(self.event, notification_index=1, amount="1"))
        self.assertEqual(self.check("uncertain")["reason"], "amount_out_of_range")
        self.event["amount"] = str((2**255 - 1) // receipt.MAX_EVENTS)
        rows = [dict(self.event, execution_index=2**32 - 1, notification_index=2**32 - n - 1)
                for n in range(receipt.MAX_EVENTS)]
        self.scan["nep17_transfers"] = rows
        self.check("matched")
        rows.append(dict(self.event, notification_index=receipt.MAX_EVENTS))
        self.assertEqual(self.check("uncertain")["reason"], "too_many_events")

    def test_explicit_inputs_and_read_only_discovery(self):
        for key, value in [("--min-confirmations", "0"), ("--amount", "0"),
                           ("--amount", "1.2"), ("--asset", "bad"), ("--recipient", TX),
                           ("--network-magic", "-1"), ("--port", "65536")]:
            self.assertEqual(self.check("uncertain", key, value)["reason"], "invalid_arguments")
        self.conn.request.assert_not_called()
        self.read_only = False
        self.assertEqual(self.check("uncertain")["reason"], "read_token_required")
        self.conn.request.assert_called_once()


if __name__ == "__main__":
    unittest.main()
