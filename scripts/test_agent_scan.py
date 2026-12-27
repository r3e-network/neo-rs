#!/usr/bin/env python3
"""Exercise the range scanner through the real Agent client with offline HTTP replies."""

import contextlib
import io
import json
import unittest
from unittest.mock import Mock, patch

if __package__:
    from . import agent_scan as scan
else:
    import agent_scan as scan

monitor = scan.monitor
# Independent UInt160/address vector from neo-primitives/src/uint160.rs.
ACCOUNT = "0xb8a020fce295c9e36ab7ec3502c9ebbabf2d8878"
ADDRESS = "NWuHQdxabXPdC6vVwJhxjYELDQPqc1d4TG"
ASSET, OTHER = ("0x" + c * 40 for c in "ab")
TX, TX2 = ("0x" + c * 64 for c in "cd")
PRIVATE = "do not export this backend text"
TOKEN = "offline-only-reader-" * 2


def block_hash(height):
    return f"0x{height + 1:064x}"


def event(**values):
    row = dict(txid=TX, trigger="Application", asset=ASSET, asset_standard_verified=True,
               execution_index=0, notification_index=2, from_hash=OTHER, to_hash=ACCOUNT,
               amount="9007199254740993", to_address=PRIVATE)
    row.update(values)
    return row


class ScanTests(unittest.TestCase):
    def setUp(self):
        http = patch.object(monitor.http.client, "HTTPConnection")
        token = patch.object(monitor, "read_token", return_value=TOKEN)
        self.addCleanup(http.stop)
        self.addCleanup(token.stop)
        self.http = http.start()
        token.start()
        self.http.return_value.getresponse.side_effect = self.reply
        self.calls = []
        self.read_only = True
        self.failure = PRIVATE
        self.prepare()

    def prepare(self, start=8, end=9, tip=11):
        self.args = ["--token-file", "private-path", "--network-magic", "0x2a", "--port", "49234",
                     "--asset", ASSET[2:].upper(), "--recipient", ACCOUNT,
                     "--from-height", str(start), "--to-height", str(end)]
        if start:
            self.args += ["--previous-hash", block_hash(start - 1)]
        self.node = dict(network_magic=42, current_height=tip, tip_hash=block_hash(tip))
        self.blocks = [
            dict(index=i, blockhash=block_hash(i), previousblockhash=block_hash(i - 1),
                 confirmations=tip - i + 1, tx_count=0, faulted_tx_count=0,
                 nep17_transfers=[], nep11_transfers=[]) for i in range(start, end + 1)
        ]
        self.page = dict(self.node, address_version=53, verified_only=True,
                         asset_filter=[ASSET], address_filter=ADDRESS, blocks=self.blocks,
                         tx_count=0, faulted_tx_count=0, block_count=len(self.blocks),
                         **{"from": start, "to": end})

    def reply(self):
        self.http.assert_called_with("127.0.0.1", 49234, timeout=15)
        method, path, body, headers = self.http.return_value.request.call_args.args
        self.assertEqual((method, path, headers["Authorization"]), ("POST", "/mcp", "Bearer " + TOKEN))
        request = json.loads(body)
        params = request["params"]
        name = params.get("name")
        self.calls.append((name, params.get("arguments")))
        result = {"resultType": "complete"}
        if name is None:
            self.assertEqual(request["method"], "server/discover")
            result.update(supportedVersions=[monitor.VERSION], capabilities={"tools": {}},
                          _meta={"io.modelcontextprotocol/serverInfo": {"readOnly": self.read_only}})
        else:
            self.assertEqual(request["method"], "tools/call")
            self.assertIn(name, (monitor.NODE, monitor.RANGE))
            data = self.node if name == monitor.NODE else self.page
            text = json.dumps(self.failure if data is None else data)
            result.update(isError=data is None, content=[{"type": "text", "text": text}])
        raw = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
        return Mock(status=200, read=Mock(return_value=raw))

    def invoke(self, success, *options, details=()):
        self.calls.clear()
        output, errors = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
            code = scan.main([*self.args, *options])
        self.assertEqual(errors.getvalue(), "")
        text = output.getvalue()
        for detail in (PRIVATE, TOKEN, "private-path"):
            self.assertNotIn(detail, text)
        self.assertEqual(len(text.splitlines()), 1)
        data = json.loads(text)
        self.assertEqual(code, 0 if success else 1, data)
        self.assertEqual(data["result"], "complete" if success else "uncertain")
        if not success:
            self.assertEqual(set(data), {"result", "reason", *details})
        self.assertLessEqual(sum(name == monitor.RANGE for name, _ in self.calls), 1)
        return data

    def test_large_page_and_busy_are_distinct_without_retry_or_checkpoint(self):
        self.page = None
        for code, reason in [(-32050, "result_too_large"), (-32000, "busy")]:
            with self.subTest(code=code):
                self.failure = dict(rpc_code=code, reason=reason, message=PRIVATE)
                result = self.invoke(False, details=("tool_reason", "rpc_code"))
                self.assertEqual(result, dict(result="uncertain", reason="tool_error",
                                               tool_reason=reason, rpc_code=code))

    def test_one_range_exact_units_and_only_ordinary_incoming_events(self):
        self.page.update(tx_count=3, faulted_tx_count=1)
        self.blocks[0].update(tx_count=2, nep17_transfers=[
            event(txid=None, trigger="PostPersist"), event(), event(notification_index=4, amount="2"),
            event(notification_index=5, from_hash=None), event(notification_index=6, from_hash=ACCOUNT),
            event(notification_index=7, amount="0"), event(txid=TX2, from_hash=ACCOUNT, to_hash=OTHER),
            event(txid=TX2, notification_index=3, from_hash=ACCOUNT, to_hash=None),
        ], nep11_transfers=[event(notification_index=8, token_id="AA==")])
        self.blocks[1].update(tx_count=1, faulted_tx_count=1)
        out = self.invoke(True, "--min-confirmations", "3")
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {}), (monitor.RANGE, {
            "from": 8, "to": 9, "assets": [ASSET], "address": ACCOUNT, "verified_only": True})])
        self.assertEqual(out["checkpoint"], dict(height=9, blockhash=block_hash(9)))
        self.assertEqual(out["candidate_count"], 2)
        self.assertNotIn(TX2, json.dumps(out))  # Outgoing-only IDs stay internal.
        self.assertEqual([c["amount"] for c in out["candidates"]], ["9007199254740993", "2"])
        self.assertEqual(out["candidates"][0], dict(blockindex=8, blockhash=block_hash(8),
                         confirmations=4, txid=TX, from_hash=OTHER, execution_index=0,
                         notification_index=2, amount="9007199254740993"))
        self.assertEqual(self.invoke(False, "--min-confirmations", "4")["reason"],
                         "insufficient_confirmations")

    def test_genesis_full_page_then_resume_at_a_new_tip(self):
        self.prepare(0, 63, 63)
        first = self.invoke(True)
        self.assertEqual(first["candidate_count"], 0)
        self.assertEqual(first["block_count"], 64)
        self.invoke(False, "--previous-hash", TX)
        self.blocks[0]["previousblockhash"] = TX
        self.invoke(False)
        self.prepare(64, 64, 65)
        self.node.update(current_height=64, tip_hash=block_hash(64))
        page = self.invoke(True, "--previous-hash", first["checkpoint"]["blockhash"])
        self.assertEqual(page["checkpoint"], dict(height=64, blockhash=block_hash(64)))
        self.invoke(False, "--previous-hash", TX)
        self.prepare(0, 0, 2**32 - 1)
        self.invoke(True, "--min-confirmations", str(2**32))

    def test_receipt_limit_is_per_transaction_and_never_truncates_a_page(self):
        limit = scan.receipt.MAX_EVENTS
        events = [event(notification_index=i) for i in range(limit)]
        self.page["tx_count"] = 2
        self.blocks[0].update(tx_count=1, nep17_transfers=events)
        self.blocks[1].update(tx_count=1, nep17_transfers=[event(txid=TX2)])
        self.assertEqual(self.invoke(True)["candidate_count"], limit + 1)
        events.append(event(notification_index=limit))
        self.assertEqual(self.invoke(False, details=("review",)), dict(
            result="uncertain", reason="too_many_events",
            review=dict(network_magic=42, blockindex=8, blockhash=block_hash(8), txid=TX)))

    def test_amount_limit_is_per_transaction_and_blocks_the_entire_page_on_overflow(self):
        maximum = 2**255 - 1
        self.page["tx_count"] = 2
        self.blocks[0].update(tx_count=1, nep17_transfers=[event(amount=str(maximum))])
        last = event(txid=TX2, notification_index=3, amount="1")
        self.blocks[1].update(tx_count=1, nep17_transfers=[
            event(txid=TX2, amount=str(maximum - 1)), last,
        ])
        self.assertEqual(self.invoke(True)["candidate_count"], 3)
        last["amount"] = "2"
        self.assertEqual(self.invoke(False, details=("review",)), dict(
            result="uncertain", reason="amount_out_of_range",
            review=dict(network_magic=42, blockindex=9, blockhash=block_hash(9), txid=TX2)))

    def test_review_coordinates_require_a_consistent_whole_page(self):
        self.page["tx_count"] = 1
        self.blocks[0].update(tx_count=1, nep17_transfers=[
            event(txid=TX2[2:].upper()), event(txid=TX2, notification_index=3,
                                               from_hash=ACCOUNT, to_hash=OTHER)])
        self.assertEqual(self.invoke(False, details=("review",)), dict(
            result="uncertain", reason="mixed_direction",
            review=dict(network_magic=42, blockindex=8, blockhash=block_hash(8), txid=TX2)))
        # A later inconsistent block or total invalidates the page as a source
        # of transaction coordinates, including for its earlier transactions.
        self.blocks[1]["previousblockhash"] = TX
        self.assertEqual(self.invoke(False)["reason"], "block_mismatch")
        self.blocks[1]["previousblockhash"] = block_hash(8)
        self.page["tx_count"] = 2
        self.assertEqual(self.invoke(False)["reason"], "count_mismatch")
        self.blocks[1].update(tx_count=1, nep17_transfers=[event(txid=TX2)])
        self.assertEqual(self.invoke(False)["reason"], "duplicate_transaction")
        self.blocks[1]["nep17_transfers"] = [event(amount="01")]
        self.assertEqual(self.invoke(False)["reason"], "invalid_response")

    def test_mixed_directions_duplicates_and_invalid_credits_block_the_whole_page(self):
        self.page["tx_count"] = 2
        self.blocks[0].update(tx_count=1, nep17_transfers=[event()])
        self.blocks[1].update(tx_count=1)
        for other, reason in [
            (event(txid=TX2[2:].upper()), "duplicate_event"),
            (event(txid=TX2, from_hash=ACCOUNT, to_hash=None, notification_index=3), "mixed_direction"),
            (event(txid=TX2, from_hash=ACCOUNT, to_hash=OTHER, notification_index=3), "mixed_direction"),
        ]:
            self.blocks[1]["nep17_transfers"] = [event(txid=TX2), other]
            details = ("review",) if reason == "mixed_direction" else ()
            self.assertEqual(self.invoke(False, details=details)["reason"], reason)
        self.blocks[1]["nep17_transfers"] = [event()]
        self.assertEqual(self.invoke(False)["reason"], "duplicate_transaction")
        for changes in [dict(asset=OTHER), dict(to_hash=OTHER), dict(asset_standard_verified=1),
                        dict(trigger="Verification"), dict(notification_index=True),
                        dict(execution_index=2**32), dict(amount=1), dict(amount="01"),
                        dict(amount=str(2**255))]:
            self.blocks[1]["nep17_transfers"] = [event(txid=TX2, **changes)]
            self.invoke(False)

    def test_empty_page_still_requires_exact_filters_tip_chain_and_counts(self):
        for obj, changes in [
            (self.page, {"network_magic": 7, "from": 7, "to": 10, "block_count": 1, "tx_count": 1,
                         "faulted_tx_count": False, "blocks": self.blocks[:-1], "verified_only": 1,
                         "address_filter": ADDRESS[:-1] + "H", "address_version": 23,
                         "asset_filter": [ASSET, OTHER], "tip_hash": TX}),
            (self.blocks[0], dict(confirmations=True, tx_count=-1, faulted_tx_count=1, index=9)),
            (self.blocks[1], dict(previousblockhash=TX, blockhash=block_hash(8),
                                  confirmations=4, index=8, nep17_transfers=None)),
        ]:
            for key, value in changes.items():
                with self.subTest(field=key):
                    old, obj[key] = obj[key], value
                    self.invoke(False)
                    obj[key] = old
        self.blocks[0]["nep17_transfers"] = [event()]
        self.invoke(False)
        self.blocks[0]["nep17_transfers"] = []
        self.page["tx_count"] = self.blocks[0]["tx_count"] = 65_535
        self.invoke(True)
        self.page["tx_count"] = self.blocks[0]["tx_count"] = 65_536
        self.invoke(False)

    def test_tip_anchors_before_during_and_after_the_page(self):
        for tip in (7, 8, 9, 11):
            self.node.update(current_height=tip, tip_hash=TX)
            self.invoke(False)
        self.node.update(current_height=12, tip_hash=block_hash(12))
        self.invoke(False)
        self.prepare(8, 9, 9)
        self.blocks[-1]["blockhash"] = TX
        self.invoke(False)

    def test_arguments_and_read_only_discovery_fail_before_sending_filters(self):
        for option, bad in [("--port", "0"), ("--network-magic", "-1"), ("--from-height", "-1"),
                            ("--to-height", "7"), ("--to-height", "72"), ("--recipient", ADDRESS),
                            ("--asset", TX), ("--min-confirmations", "0"), ("--previous-hash", scan.ZERO)]:
            self.invoke(False, option, bad)
        self.args = self.args[:-2]
        self.invoke(False)
        self.http.assert_not_called()
        self.prepare()
        self.read_only = False
        self.assertEqual(self.invoke(False)["reason"], "read_token_required")
        self.assertEqual(self.calls, [(None, None)])
        self.read_only = True
        self.node["network_magic"] = 43
        self.assertEqual(self.invoke(False)["reason"], "network_mismatch")
        self.assertEqual(self.calls, [(None, None), (monitor.NODE, {})])
        self.node["network_magic"] = 42
        self.page = None
        self.assertEqual(self.invoke(False)["reason"], "tool_error")
        self.http.return_value.getresponse.side_effect = OSError(PRIVATE)
        self.assertEqual(self.invoke(False)["reason"], "transport_error")


if __name__ == "__main__":
    unittest.main()
