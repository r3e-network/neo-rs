#!/usr/bin/env python3
"""Review an N3 Council transaction through a local read-only Agent.
Supply UTF-8 transaction text on stdin, ending with EOF, or use --pending
to review a verified transaction in the local pool without reading stdin.
A reviewed result describes a local simulation only.
This client never signs, submits or broadcasts a transaction.
"""

import http.client
import json
import re
import sys
from pathlib import Path

if __package__:
    from . import agent_monitor as monitor
else:
    import agent_monitor as monitor

BODY_LIMIT = 64 * 1024
NETWORKS = {"mainnet": 0x334F454E, "testnet": 0x3554334E}
ROLES = {"4": "StateValidator", "8": "Oracle", "16": "NeoFSAlphabetNode", "32": "P2PNotary"}
GAS = "setGasPerBlock"
INTERVAL = "setMillisecondsPerBlock"
ATTRIBUTE_FEE = "setAttributeFee"
# Mirror the native calls exposed by context_signing/council/calls.rs.
METHODS = {
    "0xcc5e4edd9f5f8dba8bb65734541df7a1c081c67b": (
        "setFeePerByte", "setExecFeeFactor", "setStoragePrice", INTERVAL,
        "blockAccount", "unblockAccount", ATTRIBUTE_FEE, "setMaxValidUntilBlockIncrement",
        "setMaxTraceableBlocks", "setTemporaryStorageMaxTTL"),
    "0xfffdc93764dbaddd97c48f252a53ea4643faa3fd": ("setMinimumDeploymentFee",),
    "0xc1e14f19c3e60d0b9244d06dd7ba9b113135ec3b": ("setMaxNotValidBeforeDelta",),
    "0xef4073a0f2b305a38ec4050e4d3d28bc40ea63f5": (GAS, "setRegisterPrice"),
    "0xfe924b7cfe89ddd271abaf7210a80a7e11178758": ("setPrice",),
    "0x49cf4e5378ffcd4dec034fd98a174c5491e395e2": ("designateAsRole",),
}
# Static wire bounds only. Fork activation and relative limits belong to the node's simulation.
SETTER_BOUNDS = {
    "setMinimumDeploymentFee": (0, 2**63 - 1),
    ATTRIBUTE_FEE: (0, 1_000_000_000),
    "setMaxValidUntilBlockIncrement": (1, 86_400),
    "setMaxTraceableBlocks": (1, 2_102_400),
    "setMaxNotValidBeforeDelta": (1, 2**32 - 1),
    "setTemporaryStorageMaxTTL": (0, 31_536_000_000),
}


def magic(text):
    if text.lower() in NETWORKS:
        return NETWORKS[text.lower()]
    if not re.fullmatch(r"0[xX][a-fA-F0-9]{1,8}|[0-9]{1,10}", text):
        raise ValueError
    return monitor.unsigned(int(text, 16 if text.lower().startswith("0x") else 10), 32)


def options(argv):
    parser = monitor.Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--token-file", type=Path, required=True, help="Private read token file")
    parser.add_argument("--port", type=int, default=49342, help="127.0.0.1 port (default 49342)")
    parser.add_argument("--network", "--network-magic", type=magic, action="append", required=True,
                        help="Expected mainnet, testnet, decimal or 0x network ID")
    parser.add_argument("--pending", type=monitor.full_hash, action="append", default=[],
                        metavar="TX_HASH", help="Review one local mempool transaction by full hash")
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535 or len(args.network) != 1 or len(args.pending) > 1:
        raise monitor.MonitorError("invalid_arguments")
    args.network = args.network[0]
    args.pending = args.pending[0] if args.pending else None
    return args


def read_input(stream):
    raw = stream.read(BODY_LIMIT + 1)
    if len(raw) > BODY_LIMIT:
        raise monitor.MonitorError("input_too_large")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise monitor.MonitorError("invalid_input") from None
    if not text.strip():
        raise monitor.MonitorError("invalid_input")
    manual = {"kind": "council", "source": "manual", "payload": text}
    if len(json.dumps(manual, ensure_ascii=False, separators=(",", ":")).encode()) > BODY_LIMIT:
        raise monitor.MonitorError("input_too_large")
    return text


def tip(agent, expected, *, manual=True):
    state = agent.read(monitor.NODE)
    height = monitor.height(state, expected)
    if manual and state["role"] != "council":
        raise monitor.MonitorError("role_mismatch")
    if state["sample_status"] == "height_changed":
        raise monitor.MonitorError("tip_changed")
    if state["sample_status"] != "fresh":
        raise monitor.MonitorError("sample_unavailable")
    if (state["fast_sync"] is not False or monitor.unsigned(state["header_lag"], 32)
            or monitor.unsigned(state["header_height"], 32) > height):
        raise monitor.MonitorError("syncing")
    if monitor.unsigned(state["block_count"]) != height + 1:
        raise ValueError
    return height, monitor.full_hash(state["tip_hash"])


def amount(text, bits=63):
    if not isinstance(text, str) or not re.fullmatch(r"0|[1-9][0-9]{0,76}", text):
        raise ValueError
    return monitor.unsigned(int(text), bits)


def public_keys(keys, minimum):
    if (not isinstance(keys, list) or not minimum <= len(keys) <= 32
            or not all(re.fullmatch(r"0[23][0-9a-f]{64}", k) for k in keys)
            or len(set(keys)) != len(keys)):
        raise ValueError
    return keys


def required_signatures(count):
    # Matches neo-primitives::consensus, including an empty assignment.
    return count - (count - 1) // 3 if count else 0


def handover(report, call, height):
    if call["method"] != "designateAsRole" or call["arguments"][0] not in ("4", "8"):
        raise ValueError
    if report is None:
        return None  # Do not infer a baseline when the node lacks evidence.
    baseline = "scheduled" if "scheduled_keys" in call else "active"
    previous = call[baseline + "_keys"]
    if previous is None:
        raise ValueError
    targets = call["arguments"][1]
    retained = len(set(previous).intersection(targets))
    needed = required_signatures(len(targets))
    expected = dict(baseline=baseline, baseline_nodes=len(previous),
                    baseline_required=required_signatures(len(previous)),
                    proposed_nodes=len(targets), proposed_required=needed, retained=retained,
                    minimum_new_signers=max(0, needed - retained),
                    earliest_height=monitor.unsigned(height + 2, 32))
    # Dict equality alone accepts True == 1 and 1.0 == 1.
    if report != expected or any(type(report[k]) is not type(v) for k, v in expected.items()):
        raise ValueError
    return expected


def project_call(call, height):
    contract, method = call["contract"], call["method"]
    flags = monitor.unsigned(call["flags"], 4)
    args, current = call["arguments"], call["current"]
    if (method not in METHODS[contract] or flags & 3 != 3 or not isinstance(args, list)
            or (method in (INTERVAL, "designateAsRole") and not flags & 8)):
        raise ValueError
    row = dict(contract=contract, method=method, flags=flags, arguments=args, current=current)
    if method == "designateAsRole":
        role, targets = args
        public_keys(targets, 1)
        active = call["active_keys"]
        if (call["role_name"] != ROLES[role] or (current is None) != (active is None)
                or (active is not None and monitor.unsigned(current) != len(public_keys(active, 0)))):
            raise ValueError
        row.update(role_name=ROLES[role], active_keys=active)
        scheduled = call.get("scheduled_keys")
        if scheduled is not None:
            if active is None or public_keys(scheduled, 0) == active:
                raise ValueError
            row["scheduled_keys"] = scheduled
    elif method in SETTER_BOUNDS:
        if method == ATTRIBUTE_FEE:
            attribute, value = args
            if attribute not in ("1", "17", "32", "33", "34"):
                raise ValueError
        else:
            value, = args
        low, high = SETTER_BOUNDS[method]
        if not low <= amount(value) <= high or (current is not None and not low <= amount(current) <= high):
            raise ValueError
    else:
        value, = args
        if method in ("blockAccount", "unblockAccount"):
            if (not re.fullmatch(r"0x[0-9a-f]{40}", value)
                    or (current is not None and type(current) is not bool)):
                raise ValueError
        else:
            bits = {INTERVAL: 32, GAS: 64}.get(method, 255)
            if amount(value, bits) == 0 and method == INTERVAL:
                raise ValueError
            if current is not None:
                amount(current, bits)
    if "handover" in call:
        row["handover"] = handover(call["handover"], row, height)
    return row


def issuance(data, calls):
    if data is None:
        return None
    old_ms = monitor.unsigned(data["target_ms"], 32)
    old_gas = amount(data["gas_per_block"], 64)
    scheduled = data["scheduled_gas_per_block"]
    next_gas = old_gas if scheduled is None else amount(scheduled, 64)
    if not old_ms or (scheduled is not None and next_gas == old_gas):
        raise ValueError
    # Compare unrounded rates. A timing-only proposal must retain H+1's scheduled rate.
    changes = {}
    for call in calls:
        method = call["method"]
        if method in (INTERVAL, GAS):
            baseline = old_ms if method == INTERVAL else old_gas
            if method in changes or call["current"] not in (None, str(baseline)):
                raise ValueError
            changes[method] = int(call["arguments"][0])
    new_ms = changes.get(INTERVAL, old_ms)
    new_gas = changes.get(GAS, next_gas)
    diff = new_gas * old_ms - old_gas * new_ms
    expected = dict(
        target_ms=old_ms, proposed_target_ms=new_ms, gas_per_block=str(old_gas),
        scheduled_gas_per_block=scheduled, proposed_gas_per_block=str(new_gas),
        daily_datoshi=str(old_gas * 86_400_000 // old_ms),
        proposed_daily_datoshi=str(new_gas * 86_400_000 // new_ms),
        direction="increase" if diff > 0 else "decrease" if diff < 0 else "unchanged")
    if (not changes or type(data["proposed_target_ms"]) is not int
            or any(data[k] != value for k, value in expected.items())):
        raise ValueError
    return expected


def project(data, network, anchor):
    monitor.network_magic(data, network)
    if (monitor.unsigned(data["block_height"], 32), monitor.full_hash(data["block_hash"])) != anchor:
        raise monitor.MonitorError("tip_changed")
    expiry = monitor.unsigned(data["valid_until_block"], 32)
    members = monitor.unsigned(data["member_count"])
    threshold = monitor.unsigned(data["threshold"])
    signatures = monitor.unsigned(data["signature_count"])
    if (data["read_only"] is not True or data["scope"] != "CalledByEntry" or expiry <= anchor[0]
            or not 1 <= members <= 1024 or threshold != members // 2 + 1 or signatures > threshold
            or not re.fullmatch(r"0x[0-9a-f]{40}", data["committee_hash"])
            or not re.fullmatch(r"[1-9A-HJ-NP-Za-km-z]{25,35}", data["committee_address"])):
        raise ValueError
    system, net = amount(data["system_fee"]), amount(data["network_fee"])
    work = amount(data["work_limit"])
    sim = data["simulation"]
    if (not system or not net or amount(data["min_network_fee"]) > net
            or amount(data["total_fees"]) != system + net or not 0 < work <= 100_000_000
            or not monitor.unsigned(data["timeout_ms"], 32)
            or sim["vmstate"] != "HALT" or sim["timed_out"] is not False
            or sim["system_fee_sufficient"] is not True or type(sim["rpc_gas_capped"]) is not bool
            or amount(sim["gasconsumed"]) > min(system, work)):
        raise ValueError
    if not isinstance(data["calls"], list) or not 1 <= len(data["calls"]) <= 16:
        raise ValueError
    calls = [project_call(c, anchor[0]) for c in data["calls"]]
    return dict(
        status="reviewed", read_only=True, network_magic=network, block_height=anchor[0],
        block_hash=anchor[1], hash=monitor.full_hash(data["hash"]), valid_until_block=expiry,
        scope=data["scope"], member_count=members, threshold=threshold, signature_count=signatures,
        committee_hash=data["committee_hash"], committee_address=data["committee_address"],
        system_fee=data["system_fee"], network_fee=data["network_fee"], total_fees=data["total_fees"],
        min_network_fee=data["min_network_fee"], work_limit=data["work_limit"],
        timeout_ms=data["timeout_ms"], calls=calls, issuance=issuance(data["issuance"], calls),
        simulation={key: sim[key] for key in ("vmstate", "timed_out", "gasconsumed",
                                              "rpc_gas_capped", "system_fee_sufficient")})


def pending_revision(agent, tx_hash, height):
    detail = agent.read(monitor.INSPECT, tx_hash=tx_hash)
    if monitor.full_hash(detail["hash"]) != tx_hash:
        raise ValueError
    if "height" in detail and monitor.unsigned(detail["height"], 32) != height:
        raise monitor.MonitorError("tip_changed")
    if (detail["status"] != "verified" or detail.get("verified", True) is not True
            or detail["council_candidate"] is not True):
        raise monitor.MonitorError("not_reviewable")
    revision = detail["review_revision"]
    if not re.fullmatch(r"[0-9a-f]{64}", revision):
        raise ValueError
    return revision


def review(agent, network, text, pending=None):
    agent.read()  # Require read-only discovery before passing any input to the node.
    manual = pending is None
    anchor = tip(agent, network, manual=manual)
    if manual:
        result = project(agent.read(monitor.COUNCIL, payload=text), network, anchor)
    else:
        revision = pending_revision(agent, pending, anchor[0])
        data = agent.read(monitor.PENDING_COUNCIL, tx_hash=pending, review_revision=revision)
        result = project(data, network, anchor)
        if (data["source"] != "mempool" or data["review_revision"] != revision
                or result["hash"] != pending or result["signature_count"] != result["threshold"]):
            raise ValueError
        # A transaction hash alone does not identify the observed witnesses.
        if pending_revision(agent, pending, anchor[0]) != revision:
            raise monitor.MonitorError("revision_changed")
        result.update(source="mempool", review_revision=revision)
    if tip(agent, network, manual=manual) != anchor:
        raise monitor.MonitorError("tip_changed")
    return result


def main(argv=None, stream=None):
    try:
        args = options(argv)
        text = None
        if args.pending is None:
            text = read_input(sys.stdin.buffer if stream is None else stream)
        agent = monitor.Agent(args.port, monitor.read_token(args.token_file))
        result = review(agent, args.network, text, args.pending)
    except monitor.MonitorError as exc:
        result = dict(status="uncertain", reason=str(exc))
    except (OSError, http.client.HTTPException):
        result = dict(status="uncertain", reason="transport_error")
    except (KeyError, IndexError, ValueError, TypeError, AttributeError, OverflowError, RecursionError):
        result = dict(status="uncertain", reason="invalid_response")
    print(json.dumps(result, separators=(",", ":")))
    return 0 if result["status"] == "reviewed" else 1


if __name__ == "__main__":
    sys.exit(main())
