#!/usr/bin/env python3
"""Scan one inclusive page of up to 64 local blocks for NEP-17 deposit candidates.
Exit 0 returns a complete page. Save its checkpoint only after independently
reviewing and storing the evidence. Exit 1 leaves the previous checkpoint intact.
This read-only example never posts credits, writes files or verifies state roots.
"""

import hashlib
import http.client
import json
from pathlib import Path

if __package__:
    from . import agent_receipt as receipt
else:
    import agent_receipt as receipt

monitor = receipt.monitor
ZERO = receipt.ZERO


def options(argv):
    parser = monitor.Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--token-file", type=Path, required=True)
    parser.add_argument("--port", type=int, default=49342)
    parser.add_argument("--network-magic", type=lambda s: int(s, 0), required=True)
    parser.add_argument("--asset", type=receipt.script_hash, required=True, help="NEP-17 contract hash")
    parser.add_argument("--recipient", type=receipt.script_hash, required=True, help="Receiving script hash")
    parser.add_argument("--from-height", type=int, required=True)
    parser.add_argument("--to-height", type=int, required=True)
    parser.add_argument("--previous-hash", type=monitor.full_hash,
                        help="Hash at from-height minus one. Required after genesis.")
    parser.add_argument("--min-confirmations", type=int, default=1)
    args = parser.parse_args(argv)
    if (not 1 <= args.port <= 65535 or not 0 <= args.network_magic < 2**32
            or not 0 <= args.from_height <= args.to_height < 2**32
            or args.to_height - args.from_height >= 64
            or not 1 <= args.min_confirmations <= 2**32):
        raise monitor.MonitorError("invalid_arguments")
    args.previous_hash = args.previous_hash or ZERO
    if (args.from_height == 0) != (args.previous_hash == ZERO):
        raise monitor.MonitorError("invalid_previous_hash")
    return args


def address(script_hash, version):
    # The range API echoes address_filter in Base58Check even for script-hash
    # requests. Check this binding even on a page without matching events.
    if type(version) is not int or not 0 <= version <= 255:
        raise ValueError
    data = bytes([version]) + bytes.fromhex(script_hash[2:])[::-1]
    payload = data + hashlib.sha256(hashlib.sha256(data).digest()).digest()[:4]
    number, encoded = int.from_bytes(payload, "big"), ""
    while number:
        number, digit = divmod(number, 58)
        encoded = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"[digit] + encoded
    return "1" * (len(payload) - len(payload.lstrip(b"\0"))) + encoded


def check(agent, args, *, page_txids=None):
    start, end = args.from_height, args.to_height
    node = agent.read(monitor.NODE)  # Check the network before sending payment filters.
    anchor = monitor.height(node, args.network_magic)
    anchor_hash = monitor.full_hash(node["tip_hash"])
    page = agent.read(monitor.RANGE, **{"from": start, "to": end, "assets": [args.asset],
                                       "address": args.recipient, "verified_only": True})
    height = monitor.height(page, args.network_magic)
    tip = monitor.full_hash(page["tip_hash"])
    if height < anchor or (height == anchor and tip != anchor_hash):
        raise monitor.MonitorError("tip_changed")
    if height - end + 1 < args.min_confirmations:
        raise monitor.MonitorError("insufficient_confirmations")
    assets = page["asset_filter"]
    if (page["verified_only"] is not True or not isinstance(assets, list) or len(assets) != 1
            or receipt.script_hash(assets[0]) != args.asset
            or page["address_filter"] != address(args.recipient, page["address_version"])):
        raise monitor.MonitorError("filter_mismatch")
    blocks = page["blocks"]
    counts = monitor.fields(page, "from to block_count tx_count faulted_tx_count")
    if (not isinstance(blocks, list) or counts["from"] != start or counts["to"] != end
            or counts["block_count"] != len(blocks) or len(blocks) != end - start + 1):
        raise monitor.MonitorError("range_mismatch")

    # A tip can advance between reads. Every overlapping height still has
    # to agree, including when the first read was at the previous checkpoint.
    by_height, by_hash = {-1: ZERO}, {ZERO: -1}

    def bind(index, digest):
        if by_height.setdefault(index, digest) != digest or by_hash.setdefault(digest, index) != index:
            raise monitor.MonitorError("block_mismatch")

    previous = args.previous_hash
    bind(start - 1, previous)
    bind(anchor, anchor_hash)
    bind(height, tip)
    seen_txs, candidates = set(), []
    review = None
    total = faults = 0
    for index, block in enumerate(blocks, start):
        row = monitor.fields(block, "index confirmations tx_count faulted_tx_count")
        block_hash = monitor.full_hash(block["blockhash"])
        bind(index, block_hash)
        if (row["index"] != index or row["confirmations"] != height - index + 1
                or monitor.full_hash(block["previousblockhash"]) != previous):
            raise monitor.MonitorError("block_mismatch")
        tx_count, failed = row["tx_count"], row["faulted_tx_count"]
        total += tx_count
        faults += failed
        grouped = receipt.transfers_by_tx(block, row, filters=args)
        if not seen_txs.isdisjoint(grouped):
            raise monitor.MonitorError("duplicate_transaction")
        seen_txs.update(grouped)
        for tx, rows in grouped.items():
            try:
                events, _ = receipt.incoming(rows, args, blockindex=row["index"],
                                             blockhash=block_hash, txid=tx)
            except monitor.MonitorError as exc:
                if "review" not in exc.details:
                    raise
                # A broken link, conflicting transaction or bad count later
                # in the page must suppress even an earlier review location.
                review = review or exc
                continue
            if review is None:
                candidates.extend(dict(event, txid=tx, blockindex=index, blockhash=block_hash,
                                       confirmations=row["confirmations"]) for event in events)
        previous = block_hash
    if counts["tx_count"] != total or counts["faulted_tx_count"] != faults:
        raise monitor.MonitorError("count_mismatch")
    # Give the outbox every visible position only after validating the entire
    # page. Outgoing and other non-credit IDs stay out of the JSON response.
    if page_txids is not None:
        page_txids.update(seen_txs)
    if review is not None:
        raise review
    return dict(counts, result="complete", network_magic=args.network_magic, current_height=height,
                tip_hash=tip, asset=args.asset, recipient=args.recipient, candidates=candidates,
                candidate_count=len(candidates), checkpoint=dict(height=end, blockhash=previous))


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
    return 0 if result["result"] == "complete" else 1


if __name__ == "__main__":
    raise SystemExit(main())
