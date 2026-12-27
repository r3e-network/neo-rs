#!/usr/bin/env python3
"""Check a transaction for incoming NEP-17 transfers using a local read-only Agent.
Amounts are raw integer units. Exit 0 for matched evidence, 1 for uncertainty,
2 for mismatch. This example excludes mints and self-transfers. It never posts
credits, checks a signed state root or records prior deposits.
"""

import http.client
import json
import re
from pathlib import Path

if __package__:
    from . import agent_monitor as monitor
else:
    import agent_monitor as monitor

MAX_EVENTS = 16
MAX_AMOUNT = 2**255 - 1  # Positive range of a signed 32-byte VM integer.
ZERO = "0x" + "0" * 64


def script_hash(text):
    if not isinstance(text, str) or not re.fullmatch(r"(?:0[xX])?[a-fA-F0-9]{40}", text):
        raise ValueError
    return "0x" + text[-40:].lower()


def units(text):
    if not isinstance(text, str) or not re.fullmatch(r"0|[1-9][0-9]{0,76}", text):
        raise ValueError
    value = int(text)
    if value > MAX_AMOUNT:
        raise ValueError
    return value


def options(argv):
    parser = monitor.Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--token-file", type=Path, required=True)
    parser.add_argument("--port", type=int, default=49342)
    parser.add_argument("--network-magic", type=lambda s: int(s, 0), required=True)
    parser.add_argument("--tx", type=monitor.full_hash, required=True)
    parser.add_argument("--asset", type=script_hash, required=True, help="NEP-17 contract hash")
    parser.add_argument("--recipient", type=script_hash, required=True, help="Receiving script hash")
    parser.add_argument("--min-confirmations", type=int, default=1)
    parser.add_argument("--amount", type=units, help="Expected total incoming raw units")
    args = parser.parse_args(argv)
    if (not 1 <= args.port <= 65535 or not 0 <= args.network_magic < 2**32
            or not 1 <= args.min_confirmations <= 2**32 or args.amount == 0):
        raise monitor.MonitorError("invalid_arguments")
    return args


def transfers_by_tx(block, counts, *, confirmed=None, filters=None):
    """Count successful transactions once across both standards, including a known HALT."""
    count, failed = counts["tx_count"], counts["faulted_tx_count"]
    if not failed <= count <= 65_535:  # N3 BLOCK_MAX_TX_WIRE_LIMIT
        raise monitor.MonitorError("count_mismatch")
    grouped = {} if confirmed is None else {confirmed: []}
    positions = set()
    for kind in ("nep17_transfers", "nep11_transfers"):
        rows = block[kind]
        if not isinstance(rows, list):
            raise ValueError
        for row in rows:
            if filters is not None:
                parties = [script_hash(row[k]) for k in ("from_hash", "to_hash")
                           if row[k] is not None]
                if (row["asset_standard_verified"] is not True
                        or script_hash(row["asset"]) != filters.asset or filters.recipient not in parties):
                    raise monitor.MonitorError("filter_mismatch")
            tx = monitor.full_hash(row["txid"]) if row["txid"] is not None else None
            pos = row["execution_index"], row["notification_index"]
            if any(type(n) is not int or not 0 <= n < 2**32 for n in pos):
                raise ValueError
            if (tx, pos) in positions:
                raise monitor.MonitorError("duplicate_event")
            positions.add((tx, pos))
            if tx is not None:  # Native block notifications do not consume a transaction.
                events = grouped.setdefault(tx, [])
                if kind == "nep17_transfers":
                    events.append(row)
    if len(grouped) > count - failed:
        raise monitor.MonitorError("count_mismatch")
    return grouped


def incoming(rows, args, *, blockindex, blockhash, txid):
    """Collect one transaction's receipts after checking its block and identity."""
    events, total = [], 0
    outgoing = too_many = False
    for row in rows:
        if row["trigger"] != "Application" or row["asset_standard_verified"] is not True:
            raise ValueError
        if script_hash(row["asset"]) != args.asset:
            continue
        sender = None if row["from_hash"] is None else script_hash(row["from_hash"])
        recipient = None if row["to_hash"] is None else script_hash(row["to_hash"])
        amount = units(row["amount"])
        if not amount or sender is None or sender == recipient:
            continue
        if sender == args.recipient:
            outgoing = True
        if recipient == args.recipient:
            if len(events) >= MAX_EVENTS:
                # Validate the remaining rows before surfacing review coordinates.
                too_many = True
                continue
            total += amount
            events.append(dict(execution_index=row["execution_index"],
                               notification_index=row["notification_index"],
                               from_hash=sender, amount=row["amount"]))
    if too_many:
        reason = "too_many_events"
    elif events and outgoing:
        reason = "mixed_direction"
    elif total > MAX_AMOUNT:
        reason = "amount_out_of_range"
    else:
        return events, total

    error = monitor.MonitorError(reason)
    if blockhash != ZERO and txid != ZERO:
        error.details["review"] = dict(network_magic=args.network_magic, blockindex=blockindex,
                                       blockhash=blockhash, txid=txid)
    raise error


def check(agent, args):
    def tip():
        node = agent.read(monitor.NODE)
        return monitor.height(node, args.network_magic), monitor.full_hash(node["tip_hash"])

    anchor = tip()  # Check the network before sending the hash.
    batch = monitor.transactions(agent.read(monitor.TRANSACTIONS, tx_hashes=[args.tx]),
                                 args.network_magic, [args.tx])
    if anchor != (batch["current_height"], batch["tip_hash"]):
        raise monitor.MonitorError("tip_changed")
    row = batch["statuses"][0]
    if row["status"] != "confirmed":
        raise monitor.MonitorError("unconfirmed")
    if row.get("execution_evidence") in monitor.REVIEW_EVIDENCE:
        raise monitor.MonitorError("transaction_evidence")
    if row["vmstate"] not in ("HALT", "FAULT"):
        raise monitor.MonitorError("execution_unknown")
    at_tip = row["blockindex"] == anchor[0]
    if not row.get("blockhash") or (row["blockhash"] == anchor[1]) != at_tip:
        raise monitor.MonitorError("block_mismatch")
    if row["vmstate"] == "FAULT":
        return dict(result="mismatch", reason="fault", txid=args.tx)
    if row["confirmations"] < args.min_confirmations:
        raise monitor.MonitorError("insufficient_confirmations")

    block = agent.read(monitor.TRANSFERS, block=row["blockhash"], assets=[args.asset],
                       address=args.recipient, verified_only=True)
    monitor.network_magic(block, args.network_magic)
    if tip() != anchor:
        raise monitor.MonitorError("tip_changed")
    counts = monitor.fields(block, "index confirmations tx_count faulted_tx_count")
    if (monitor.full_hash(block["blockhash"]) != row["blockhash"]
            or counts["index"] != row["blockindex"] or block["verified_only"] is not True
            or counts["confirmations"] != row["confirmations"]):
        raise monitor.MonitorError("block_mismatch")

    grouped = transfers_by_tx(block, counts, confirmed=args.tx)
    events, total = incoming(grouped[args.tx], args, blockindex=row["blockindex"],
                             blockhash=row["blockhash"], txid=row["txid"])
    if not events:
        return dict(result="mismatch", reason="no_incoming_transfer", txid=args.tx)
    if args.amount is not None and total != args.amount:
        return dict(result="mismatch", reason="amount_mismatch", txid=args.tx)
    return dict(result="matched", network_magic=args.network_magic, txid=args.tx,
                current_height=anchor[0], tip_hash=anchor[1], blockhash=row["blockhash"],
                blockindex=row["blockindex"], confirmations=row["confirmations"], vmstate="HALT",
                asset=args.asset, recipient=args.recipient, amount=str(total), events=events)


def main(argv=None):
    try:
        args = options(argv)
        agent = monitor.Agent(args.port, monitor.read_token(args.token_file))
        agent.read()  # Require read-only discovery.
        result = check(agent, args)
    except monitor.MonitorError as exc:
        result = dict(result="uncertain", reason=str(exc), **exc.details)
    except (OSError, http.client.HTTPException):
        result = dict(result="uncertain", reason="transport_error")
    except (AttributeError, KeyError, ValueError, TypeError, IndexError, OverflowError, RecursionError):
        result = dict(result="uncertain", reason="invalid_response")
    print(json.dumps(result, separators=(",", ":")))
    return {"matched": 0, "uncertain": 1, "mismatch": 2}[result["result"]]


if __name__ == "__main__":
    raise SystemExit(main())
