#!/usr/bin/env python3
"""Persist verified NEP-17 deposit candidates and deliver them at least once.
One local SQLite file binds one scan. This connector never sends funds or credits accounts.
"""

from contextlib import closing
from copy import copy
import hashlib
import http.client
import json
from pathlib import Path
import re
import sqlite3
import sys
from types import SimpleNamespace
from urllib.parse import urlsplit

if __package__:
    from . import agent_scan as scan
else:
    import agent_scan as scan

monitor = scan.monitor
Error = monitor.MonitorError
MAX_BATCH = 100
MAX_REPLY = 16 * 1024


def options(argv):
    parser = monitor.Parser(description=__doc__, allow_abbrev=False)
    commands = parser.add_subparsers(dest="command", required=True)

    def command(name, description):
        sub = commands.add_parser(name, help=description, allow_abbrev=False)
        sub.add_argument("--db", type=Path, required=True, help="Dedicated local SQLite file")
        return sub

    sync = command("sync", "Read one confirmed page and commit it with its checkpoint")
    sync.add_argument("--token-file", type=Path, required=True)
    sync.add_argument("--port", type=int, default=49342)
    sync.add_argument("--network-magic", type=lambda s: int(s, 0), required=True)
    sync.add_argument("--asset", type=scan.receipt.script_hash, required=True)
    sync.add_argument("--recipient", type=scan.receipt.script_hash, required=True)
    sync.add_argument("--min-confirmations", type=int, required=True)
    sync.add_argument("--from-height", type=int, required=True, help="Fixed initial height on every call")
    sync.add_argument("--previous-hash", type=monitor.full_hash, default=scan.ZERO,
                      help="Fixed hash immediately before the initial height. Required after genesis.")
    sync.add_argument("--to-height", type=int, default=2**32 - 1, help="Optional inclusive ceiling")
    sync.add_argument("--page-size", type=int, default=64)
    command("status", "Show binding, checkpoint and event counts")
    export = command("export", "Print pending events as JSONL, oldest first")
    ack = command("ack", "Confirm durable downstream receipt by event ID")
    ack.add_argument("--event-id", action="append", required=True)
    deliver = command("deliver", "POST pending events once and require explicit acknowledgement")
    deliver.add_argument("--url", required=True, help="Loopback HTTP or HTTPS receiver")
    deliver.add_argument("--timeout", type=int, default=5, help="Socket timeout in seconds (1-30)")
    for sub in (export, deliver):
        sub.add_argument("--limit", type=int, default=MAX_BATCH, help="Events per batch (1-100)")
    args = parser.parse_args(argv)
    if args.command == "sync":
        if (not 1 <= args.port <= 65535 or not 0 <= args.network_magic < 2**32
                or not 0 <= args.from_height <= args.to_height < 2**32
                or not 1 <= args.min_confirmations <= 2**32 or not 1 <= args.page_size <= 64
                or (args.from_height == 0) != (args.previous_hash == scan.ZERO)):
            raise Error("invalid_arguments")
    if args.command in ("deliver", "export") and not 1 <= args.limit <= MAX_BATCH:
        raise Error("invalid_arguments")
    if args.command == "ack" and (len(args.event_id) > MAX_BATCH
                                  or len(set(args.event_id)) != len(args.event_id)
                                  or not all(re.fullmatch("[0-9a-f]{64}", i) for i in args.event_id)):
        raise Error("invalid_arguments")
    if args.command == "deliver":
        args.target = destination(args.url, args.timeout)
    return args


def destination(url, timeout):
    try:
        parsed = urlsplit(url)
        host, port = parsed.hostname, parsed.port
    except ValueError:
        raise Error("invalid_target") from None
    local = parsed.scheme == "http" and host in ("127.0.0.1", "::1")
    if (not host or port == 0 or not 1 <= timeout <= 30 or parsed.username is not None
            or "?" in url or "#" in url or any(c.isspace() for c in url)
            or (not local and parsed.scheme != "https")):
        raise Error("invalid_target")
    return (http.client.HTTPConnection if local else http.client.HTTPSConnection,
            host, port, parsed.path or "/")


def encode(data):
    return json.dumps(data, separators=(",", ":"))


def event(row, args):
    # Confirmations grow between replays. Only immutable event coordinates form the ID.
    key = [args.network_magic, row["blockhash"], row["txid"],
           row["execution_index"], row["notification_index"]]
    event_id = hashlib.sha256(encode(key).encode("ascii")).hexdigest()
    fields = ("blockindex", "blockhash", "txid", "execution_index", "notification_index",
              "amount", "confirmations")
    return dict(event_id=event_id, network_magic=args.network_magic, asset=args.asset,
                recipient=args.recipient, **{k: row[k] for k in fields})


def state(db):
    return db.execute("SELECT binding, height, blockhash FROM state WHERE id=1").fetchone()


def check_page(db, before, txids):
    if state(db) != before:
        raise Error("checkpoint_changed")
    # Multiple notifications from one transaction are valid within a single page.
    for tx in txids:
        if db.execute("SELECT 1 FROM events WHERE txid=? LIMIT 1", (tx,)).fetchone():
            raise Error("duplicate_transaction")


def sync(db, args):
    keys = ("network_magic", "asset", "recipient", "min_confirmations", "from_height", "previous_hash")
    binding = encode({k: getattr(args, k) for k in keys})
    with db:
        db.execute("BEGIN IMMEDIATE")
        if not db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone():
            db.execute("CREATE TABLE state(id INTEGER PRIMARY KEY CHECK(id=1), binding TEXT NOT NULL,"
                       " height INTEGER NOT NULL, blockhash TEXT NOT NULL)")
            db.execute("CREATE TABLE events(seq INTEGER PRIMARY KEY, event_id TEXT UNIQUE NOT NULL,"
                       " txid TEXT NOT NULL, payload TEXT NOT NULL, acked INTEGER NOT NULL DEFAULT 0)")
            db.execute("CREATE INDEX pending ON events(seq) WHERE acked=0")
            db.execute("CREATE INDEX transactions ON events(txid)")
        before = state(db)
    if before and before[0] != binding:
        raise Error("binding_mismatch")
    _, height, previous = before or (binding, args.from_height - 1, args.previous_hash)
    # Keep all Agent calls outside the SQLite write transaction.
    agent = monitor.Agent(args.port, monitor.read_token(args.token_file))
    agent.read()
    node = agent.read(monitor.NODE)
    tip = monitor.height(node, args.network_magic)
    tip_hash = monitor.full_hash(node["tip_hash"])
    if tip_hash == scan.ZERO or tip < height or (tip == height) != (tip_hash == previous):
        raise Error("checkpoint_mismatch")
    end = min(tip - args.min_confirmations + 1, height + args.page_size, args.to_height)
    rows = []
    page_txids = set()
    result = "idle"
    if end > height:
        # Reuse the exact tip used to choose the page as scan.check's first observation.
        def read(tool, **params):
            return node if tool == monitor.NODE else agent.read(tool, **params)

        page_args = copy(args)
        page_args.from_height, page_args.to_height, page_args.previous_hash = height + 1, end, previous
        try:
            page = scan.check(SimpleNamespace(read=read), page_args, page_txids=page_txids)
        except Error as exc:
            if "review" in exc.details:
                # A conflicting position anywhere on the page takes precedence
                # over a review hint for an otherwise unrelated transaction.
                with db:
                    db.execute("BEGIN")
                    check_page(db, before, page_txids)
            raise
        rows = [event(item, args) for item in page["candidates"]]
        height, previous, tip = end, page["checkpoint"]["blockhash"], page["current_height"]
        result = "complete"

    with db:
        db.execute("BEGIN IMMEDIATE")
        check_page(db, before, page_txids)
        db.executemany("INSERT INTO events(event_id,txid,payload) VALUES(?,?,?)",
                       ((row["event_id"], row["txid"], encode(row)) for row in rows))
        if not before:
            db.execute("INSERT INTO state VALUES(1,?,?,?)", (binding, height, previous))
        elif result == "complete":
            db.execute("UPDATE state SET height=?, blockhash=? WHERE id=1", (height, previous))
        return status(db, result, current_height=tip, candidate_count=len(rows))


def status(db, result, **details):
    saved = state(db)
    if not saved:
        raise Error("not_initialized")
    binding, height, blockhash = saved
    pending = db.execute("SELECT COUNT(*) FROM events WHERE acked=0").fetchone()[0]
    # Rows are append-only. Acknowledgements retain the identity and the original evidence.
    total = db.execute("SELECT COALESCE(MAX(seq),0) FROM events").fetchone()[0]
    config = json.loads(binding)
    return dict(result=result, **config, checkpoint=dict(height=height, blockhash=blockhash),
                scanned=height >= config["from_height"], pending=pending, acked=total - pending, **details)


def _unique_fields(pairs):
    # A later ACK must never replace a different decision in the same reply.
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError
    return fields


def post(args, events):
    factory, host, port, path = args.target
    with closing(factory(host, port, timeout=args.timeout)) as conn:
        conn.request("POST", path, encode({"events": events}).encode("ascii"),
                     {"Content-Type": "application/json", "Accept": "application/json"})
        response = conn.getresponse()
        if not 200 <= response.status < 300:
            raise Error("delivery_rejected")
        length = response.length  # HTTPResponse.read(n) can return a truncated body without raising.
        raw = response.read(MAX_REPLY + 1)
    if len(raw) > MAX_REPLY or (length is not None and length != len(raw)):
        raise Error("invalid_ack")
    try:
        ack = json.loads(raw, object_pairs_hook=_unique_fields)["ack"]
    except (ValueError, TypeError, KeyError, RecursionError):
        raise Error("invalid_ack") from None
    if (not isinstance(ack, list) or len(ack) != len(events) or not all(isinstance(i, str) for i in ack)
            or set(ack) != {e["event_id"] for e in events}):
        raise Error("invalid_ack")
    return ack


def run(db, args):
    if args.command == "sync":
        return sync(db, args)
    if args.command == "ack":
        ids = args.event_id
    else:
        with db:
            db.execute("BEGIN")
            summary = status(db, "status")
            if args.command == "status":
                return summary
            events = [json.loads(row[0]) for row in db.execute(
                "SELECT payload FROM events WHERE acked=0 ORDER BY seq LIMIT ?", (args.limit,))]
        if args.command == "export":
            for item in events:
                print(encode(item))
            return None
        if not events:
            return dict(summary, result="idle")
        ids = post(args, events)
    with db:
        db.execute("BEGIN IMMEDIATE")
        for identifier in ids:
            if db.execute("UPDATE events SET acked=1 WHERE event_id=?", (identifier,)).rowcount != 1:
                raise Error("unknown_event")
        return status(db, "acked")


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    try:
        args = options(argv)
        if args.command == "sync":
            try:
                args.db.touch(mode=0o600, exist_ok=False)
            except FileExistsError:
                pass
            except OSError:
                raise Error("database_error") from None
        mode = "ro" if args.command in ("export", "status") else "rw"
        with closing(sqlite3.connect(args.db.absolute().as_uri() + "?mode=" + mode, uri=True)) as db:
            result = run(db, args)
    except Error as exc:
        result = dict(result="uncertain", reason=str(exc), **exc.details)
    except sqlite3.Error:
        result = dict(result="uncertain", reason="database_error")
    except (OSError, http.client.HTTPException):
        result = dict(result="uncertain", reason="transport_error")
    except (AttributeError, KeyError, ValueError, TypeError, IndexError, OverflowError, RecursionError):
        result = dict(result="uncertain", reason="invalid_response")
    if result is None:
        return 0
    print(encode(result), file=sys.stderr if argv and argv[0] == "export" else sys.stdout)
    return int(result["result"] == "uncertain")


if __name__ == "__main__":
    raise SystemExit(main())
