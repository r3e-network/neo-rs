#!/usr/bin/env python3
"""Exercise SQLite restarts and receiver acknowledgements using synthetic replies only."""

import contextlib
import io
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import Mock, patch

if __package__:
    from . import agent_outbox as outbox, test_agent_scan as fixture
else:
    import agent_outbox as outbox
    import test_agent_scan as fixture


def response(status, body, extra=0):
    # Exercise the standard HTTP parser without opening a socket.
    header = f"HTTP/1.1 {status} Reply\r\nContent-Length: {len(body) + extra}\r\n\r\n"
    connection = Mock()
    connection.makefile.return_value = io.BytesIO(header.encode() + body)
    reply = outbox.http.client.HTTPResponse(connection)
    reply.begin()
    return reply


class OutboxTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "events #1.db"
        self.source = fixture.ScanTests()
        self.source.prepare()
        self.args = self.source.args + ["--min-confirmations", "3"]
        self.events(fixture.event(), fixture.event(notification_index=3, amount="5"))
        for attr, value in (("read_token", fixture.TOKEN), ("Agent", Mock(read=self.read))):
            mock = patch.object(outbox.monitor, attr, return_value=value)
            self.addCleanup(mock.stop)
            mock.start()
        http = patch.object(outbox.http.client, "HTTPConnection")
        https = patch.object(outbox.http.client, "HTTPSConnection")
        self.addCleanup(http.stop)
        self.addCleanup(https.stop)
        self.http, self.https = http.start(), https.start()

    def events(self, *rows):
        self.source.blocks[0].update(nep17_transfers=list(rows), tx_count=1)
        self.source.page.update(tx_count=1)

    def read(self, tool=None, **args):
        if tool == outbox.monitor.NODE:
            return self.source.node
        if tool == outbox.monitor.RANGE:
            self.assertEqual(args["from"], self.source.page["from"])
            self.assertEqual(args["to"], self.source.page["to"])
            return self.source.page
        self.assertIsNone(tool)

    def call(self, command, *args, fail=None):
        stream = io.StringIO()
        with contextlib.redirect_stdout(stream), contextlib.redirect_stderr(stream):
            code = outbox.main([command, "--db", str(self.path), *args])
        raw = stream.getvalue()
        self.assertEqual(code, int(fail is not None), raw)
        for private in (fixture.PRIVATE, fixture.TOKEN, "private-path", str(self.path.name)):
            self.assertNotIn(private, raw)
        if command == "export" and not fail:
            return [json.loads(row) for row in raw.splitlines()]
        result = json.loads(raw)
        if fail:
            self.assertEqual((result["result"], result["reason"]), ("uncertain", fail))
        return result

    def test_reopen_export_ack_and_idempotent_replay(self):
        self.call("status", fail="database_error")
        self.assertFalse(self.path.exists())
        result = self.call("sync", *self.args)
        self.assertEqual((result["result"], result["pending"], result["candidate_count"]),
                         ("complete", 2, 2))
        self.assertEqual(result["checkpoint"], dict(height=9, blockhash=fixture.block_hash(9)))
        self.assertEqual(self.call("sync", *self.args)["result"], "idle")
        rows = self.call("export")
        self.assertEqual(self.call("export", "--limit", "1"), rows[:1])
        self.assertEqual([row["amount"] for row in rows], ["9007199254740993", "5"])
        self.assertNotIn("from_hash", rows[0])
        ids = [row["event_id"] for row in rows]
        self.assertNotEqual(ids[0], ids[1])
        self.assertRegex(ids[0], "^[0-9a-f]{64}$")
        self.call("ack", "--event-id", ids[0], "--event-id", "f" * 64, fail="unknown_event")
        self.assertEqual(self.call("export"), rows)
        for _ in range(2):
            self.assertEqual(self.call("ack", "--event-id", ids[0])["acked"], 1)
        self.assertEqual(self.call("export"), rows[1:])
        self.assertEqual(self.call("status")["pending"], 1)
        self.path = self.path.with_name("other.db")
        self.source.prepare(tip=15)
        self.events(fixture.event())
        self.call("sync", *self.args)
        self.assertEqual(self.call("export")[0]["event_id"], ids[0])

    def test_binding_checkpoint_and_cross_page_duplicate(self):
        self.call("sync", *self.args)
        for option, new in (("--network-magic", "43"), ("--asset", fixture.ACCOUNT),
                            ("--recipient", fixture.ASSET), ("--min-confirmations", "1"),
                            ("--previous-hash", fixture.TX2), ("--from-height", "7")):
            args = self.args.copy()
            args[args.index(option) + 1] = new
            self.call("sync", *args, fail="binding_mismatch")
        args = self.args + ["--to-height", "11"]
        self.source.prepare(10, 11, 13)
        self.source.blocks[0]["previousblockhash"] = fixture.TX
        self.call("sync", *args, fail="block_mismatch")
        self.source.prepare(10, 11, 13)
        self.events(fixture.event())
        self.call("sync", *args, fail="duplicate_transaction")
        self.assertEqual(self.call("status")["checkpoint"]["height"], 9)
        self.events(fixture.event(txid=fixture.TX2))
        self.assertEqual(self.call("sync", *args)["pending"], 3)

    def test_review_coordinates_leave_checkpoint_and_pending_unchanged(self):
        self.call("sync", *self.args)
        saved, pending = self.call("status"), self.call("export")
        self.source.prepare(10, 11, 13)
        args = self.args + ["--to-height", "11"]
        self.events(fixture.event(txid="0x" + "e" * 64))
        self.source.page["tx_count"] = 2
        self.source.blocks[1].update(tx_count=1, nep17_transfers=[
            fixture.event(txid=fixture.TX2),
            fixture.event(txid=fixture.TX2, notification_index=3,
                          from_hash=fixture.ACCOUNT, to_hash=fixture.OTHER)])
        for _ in range(2):
            self.assertEqual(self.call("sync", *args, fail="mixed_direction"), dict(
                result="uncertain", reason="mixed_direction",
                review=dict(network_magic=42, blockindex=11, blockhash=fixture.block_hash(11),
                            txid=fixture.TX2)))
            self.assertEqual(self.call("status"), saved)
            self.assertEqual(self.call("export"), pending)

    def test_review_coordinates_cannot_relocate_an_already_saved_transaction(self):
        self.call("sync", *self.args)
        self.source.prepare(10, 11, 13)
        self.events(fixture.event(), fixture.event(notification_index=3,
                                                    from_hash=fixture.ACCOUNT, to_hash=fixture.OTHER))
        result = self.call("sync", *self.args, "--to-height", "11", fail="duplicate_transaction")
        self.assertEqual(result, dict(result="uncertain", reason="duplicate_transaction"))
        self.assertEqual(self.call("status")["checkpoint"]["height"], 9)

    def check_position_conflict(self, layout, blocks):
        # A saved H8 transfer remains evidence after delivery. Reopen SQLite
        # for each command, and verify both the cursor and the original rows.
        for acked in (False, True):
            with self.subTest(layout=layout, acked=acked):
                self.path = self.path.with_name(f"{layout}-{int(acked)}.db")
                self.source.prepare()
                self.events(fixture.event())
                self.call("sync", *self.args)
                if acked:
                    self.call("ack", "--event-id", self.call("export")[0]["event_id"])
                saved, pending = self.call("status"), self.call("export")
                self.assertEqual(saved["checkpoint"]["height"], 9)
                self.assertEqual((saved["acked"], saved["pending"]), (int(acked), int(not acked)))
                self.source.prepare(10, 11, 13)
                for block, rows in zip(self.source.blocks, blocks):
                    count = len({outbox.monitor.full_hash(row["txid"]) for row in rows})
                    block.update(tx_count=count, nep17_transfers=rows)
                    self.source.page["tx_count"] += count
                result = self.call("sync", *self.args, "--to-height", "11", fail="duplicate_transaction")
                self.assertEqual(result, dict(result="uncertain", reason="duplicate_transaction"))
                self.assertEqual(self.call("status"), saved)
                self.assertEqual(self.call("export"), pending)

    def test_sync_rejects_stored_transfer_reappearing_as_outgoing_only(self):
        outgoing = fixture.event(txid=fixture.TX[2:].upper(), from_hash=fixture.ACCOUNT,
                                 to_hash=fixture.OTHER)
        self.check_position_conflict("outgoing", [[outgoing], [fixture.event(txid=fixture.TX2)]])

    def test_page_conflict_takes_precedence_over_another_transaction_review(self):
        old = fixture.event()
        review = [fixture.event(txid=fixture.TX2),
                  fixture.event(txid=fixture.TX2, from_hash=fixture.ACCOUNT,
                                to_hash=fixture.OTHER, notification_index=3)]
        self.check_position_conflict("before", [[old], review])
        self.check_position_conflict("after", [review, [old]])
        self.check_position_conflict("same-block", [review + [old], []])
        outgoing = fixture.event(from_hash=fixture.ACCOUNT, to_hash=fixture.OTHER, notification_index=3)
        self.check_position_conflict("second-review", [review, [old, outgoing]])
        self.check_position_conflict("no-credit", [[outgoing], review])

    def test_review_coordinates_are_discarded_after_a_concurrent_scan(self):
        check = outbox.scan.check
        self.events(fixture.event(), fixture.event(notification_index=3,
                                                    from_hash=fixture.ACCOUNT, to_hash=fixture.OTHER))

        def competing_scan(agent, args, **kwargs):
            try:
                return check(agent, args, **kwargs)
            finally:
                self.events(fixture.event())
                with patch.object(outbox.scan, "check", check):
                    self.call("sync", *self.args)

        with patch.object(outbox.scan, "check", competing_scan):
            result = self.call("sync", *self.args, fail="checkpoint_changed")
        self.assertEqual(result, dict(result="uncertain", reason="checkpoint_changed"))
        self.assertEqual(self.call("status")["pending"], 1)

    def test_genesis_confirmations_empty_page_and_sql_rollback(self):
        self.source.prepare(0, 0, 0)
        args = self.source.args + ["--min-confirmations", "2", "--page-size", "1"]
        self.source.node["tip_hash"] = outbox.scan.ZERO
        self.call("sync", *args, fail="checkpoint_mismatch")
        self.call("status", fail="not_initialized")
        self.source.node["tip_hash"] = fixture.block_hash(0)
        start = self.call("sync", *args)
        self.assertEqual((start["result"], start["scanned"]), ("idle", False))
        self.source.prepare(0, 0, 2)
        result = self.call("sync", *args)
        self.assertTrue(result["scanned"])
        self.assertEqual((result["candidate_count"], result["checkpoint"]["height"]), (0, 0))
        self.source.prepare(1, 1, 2)
        self.events(fixture.event())
        args += ["--to-height", "10"]
        with contextlib.closing(sqlite3.connect(self.path)) as db:
            db.execute("CREATE TRIGGER fail BEFORE UPDATE ON state BEGIN SELECT RAISE(ABORT,'fail'); END")
            self.call("sync", *args, fail="database_error")
            self.assertEqual(self.call("export"), [])
            self.assertEqual(self.call("status")["checkpoint"]["height"], 0)
            db.execute("DROP TRIGGER fail")
        self.assertEqual(self.call("sync", *args)["pending"], 1)

    def test_competing_writer_and_idle_tip_conflict(self):
        check = outbox.scan.check

        def other_writer(agent, args, **kwargs):
            page = check(agent, args, **kwargs)
            with patch.object(outbox.scan, "check", check):
                self.call("sync", *self.args)
            return page

        with patch.object(outbox.scan, "check", other_writer):
            self.call("sync", *self.args, fail="checkpoint_changed")
        self.source.node.update(current_height=9, tip_hash=fixture.TX)
        self.call("sync", *self.args, fail="checkpoint_mismatch")
        self.assertEqual(self.call("status")["pending"], 2)

    def test_interrupted_ack_leaves_exact_batch_for_retry(self):
        self.call("sync", *self.args)
        rows = self.call("export")
        raw = json.dumps({"ack": [row["event_id"] for row in rows]}).encode()
        receiver = self.http.return_value
        receiver.getresponse.side_effect = [response(200, raw, extra=1), response(200, raw), response(200, raw)]
        target = ["--url", "http://[::1]/events"]
        self.call("deliver", *target, fail="invalid_ack")
        with contextlib.closing(sqlite3.connect(self.path)) as db:
            db.execute("CREATE TRIGGER fail BEFORE UPDATE ON events WHEN NEW.seq=2 "
                       "BEGIN SELECT RAISE(ABORT,'fail'); END")
            self.call("deliver", *target, fail="database_error")
            self.assertEqual(self.call("export"), rows)
            db.execute("DROP TRIGGER fail")
        self.assertEqual(self.call("deliver", *target)["pending"], 0)
        self.assertEqual(len({call.args[2] for call in receiver.request.call_args_list}), 1)

    def test_duplicate_ack_members_leave_the_batch_pending(self):
        receiver = self.http.return_value
        target = ["--url", "http://127.0.0.1/inbox"]
        for index, template in enumerate((
                '{"ack":[],"ack":%s}', '{"ack":%s,"ack":[]}', r'{"ack":%s,"a\u0063k":%s}')):
            with self.subTest(reply=template):
                self.path = self.path.with_name(f"duplicate-{index}.db")
                self.call("sync", *self.args)
                rows = self.call("export")
                ids = [row["event_id"] for row in rows]
                raw = template.replace("%s", json.dumps(ids)).encode()
                receiver.getresponse.return_value = response(200, raw)
                receiver.request.reset_mock()
                self.call("deliver", *target, fail="invalid_ack")
                receiver.request.assert_called_once()
                self.assertEqual(self.call("export"), rows)
                self.assertEqual(self.call("status")["pending"], 2)
                accepted = json.dumps({"ack": ids, "receipt": {"version": 1}})
                receiver.getresponse.return_value = response(200, accepted.encode())
                self.assertEqual(self.call("deliver", *target)["acked"], 2)

    def test_delivery_requires_exact_ack_even_on_success_and_never_redirects(self):
        self.call("sync", *self.args)
        events = self.call("export")
        ids = [row["event_id"] for row in events]
        receiver = self.http.return_value
        url = "http://127.0.0.1:8080/inbox"
        for status, raw, why in (
                (302, b"", "delivery_rejected"), (503, b"", "delivery_rejected"),
                (204, b"", "invalid_ack"), (200, b"x" * 16385, "invalid_ack"),
                (200, json.dumps({"ack": ids[:1]}).encode(), "invalid_ack"),
                (200, json.dumps({"ack": ids + ids[:1]}).encode(), "invalid_ack"),
                (200, json.dumps({"ack": [ids[0], "e" * 64]}).encode(), "invalid_ack")):
            receiver.getresponse.return_value = response(status, raw)
            receiver.request.reset_mock()
            self.call("deliver", "--url", url, fail=why)
            receiver.request.assert_called_once()
            self.assertEqual(self.call("export"), events)
        receiver.getresponse.side_effect = TimeoutError(fixture.PRIVATE)
        self.call("deliver", "--url", url, fail="transport_error")
        self.assertEqual(self.call("export"), events)
        receiver.getresponse.side_effect = None
        receiver.getresponse.return_value = response(200, json.dumps({"ack": ids[::-1]}).encode())
        result = self.call("deliver", "--url", url, "--timeout", "3")
        self.assertEqual((result["acked"], result["pending"]), (2, 0))
        self.http.assert_called_with("127.0.0.1", 8080, timeout=3)
        method, path, body, headers = receiver.request.call_args.args
        self.assertEqual((method, path, json.loads(body)), ("POST", "/inbox", {"events": events}))
        self.assertNotIn("Authorization", headers)
        self.assertNotIn(fixture.TOKEN, str(receiver.request.call_args))
        receiver.request.reset_mock()
        self.assertEqual(self.call("deliver", "--url", url)["result"], "idle")
        receiver.request.assert_not_called()

    def test_target_and_batch_limits(self):
        self.call("sync", *self.args)
        for url in ("http://example.invalid", "ftp://127.0.0.1", "https://private-path@host",
                    "http://127.0.0.1/?private-path", "http://[::1]:0"):
            self.call("deliver", "--url", url, fail="invalid_target")
        self.call("export", "--limit", "101", fail="invalid_arguments")
        self.call("sync", *self.args, "--page-size", "65", fail="invalid_arguments")
        self.http.assert_not_called()
        self.https.assert_not_called()
        first = self.call("export")[0]["event_id"]
        self.https.return_value.getresponse.return_value = response(202, json.dumps({"ack": [first]}).encode())
        result = self.call("deliver", "--url", "https://example.invalid/events", "--limit", "1")
        self.assertEqual(result["pending"], 1)
        self.https.assert_called_once()


if __name__ == "__main__":
    unittest.main()
