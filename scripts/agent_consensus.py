#!/usr/bin/env python3
"""Compare read-only local dBFT observations. Exit 0 for matching evidence,
2 for differences or uncertainty, 1 for an input, read or protocol failure.
Node numbers follow --node order. Observations are never atomic or pooled.
"""

import http.client
import json
import re
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

if __package__:
    from . import agent_monitor as monitor
else:
    import agent_monitor as monitor


MAX_VALIDATORS = 21  # neo-consensus/src/context/mod.rs


def options(argv):
    parser = monitor.Parser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--network-magic", type=lambda s: int(s, 0), required=True,
                        help="Expected decimal or 0x network ID")
    parser.add_argument("--node", nargs=2, action="append", required=True,
                        metavar=("PORT", "TOKEN_FILE"),
                        help="Supply at least two distinct 127.0.0.1 ports and their read token files")
    args = parser.parse_args(argv)
    nodes = [(int(port), Path(path)) for port, path in args.node]
    ports = {port for port, _ in nodes}
    if (not 0 <= args.network_magic < 2**32 or len(nodes) < 2 or len(ports) != len(nodes)
            or min(ports) < 1 or max(ports) > 65535):
        raise monitor.MonitorError("invalid_arguments")
    return args.network_magic, nodes


def read(port, path, magic):
    agent = monitor.Agent(port, monitor.read_token(path))
    agent.read()  # Require a read-only credential before asking for data.

    def query(tool):
        data = agent.read(tool)
        tip = monitor.height(data, magic), monitor.full_hash(data["tip_hash"])
        return tip, data

    first = query(monitor.CONSENSUS)
    try:
        seats = query(monitor.VALIDATORS)
    except monitor.RpcError as exc:
        # For this fixed, empty-argument call neo-node uses -32602 for an
        # unavailable tool. A failed ledger read is still a read failure.
        if exc.code != -32602:
            raise
        seats = None
    return first, seats, query(monitor.CONSENSUS)


def ordered_set(data, height, row):
    # Compare the exact H+1 order in memory. Never emit keys or reorder seats.
    vals = data["validators"]
    if not isinstance(vals, list) or not 1 <= len(vals) <= MAX_VALIDATORS:
        raise ValueError
    keys = []
    for index, seat in enumerate(vals):
        key = seat["public_key"]
        if (type(seat["index"]) is not int or seat["index"] != index
                or not re.fullmatch(r"0[23][0-9a-fA-F]{64}", key) or key.lower() in keys):
            raise ValueError
        keys.append(key.lower())
    counts = monitor.fields(data, "signing_height validator_count quorum view0_primary")
    count = len(keys)
    if counts["validator_count"] != count or not counts["quorum"]:
        raise ValueError
    if counts["signing_height"] != height + 1 or height == 2**32 - 1:
        row["issues"].append("signing_height_mismatch")
        return None
    if counts["quorum"] != count - (count - 1) // 3:
        row["issues"].append("quorum_mismatch")
    if counts["view0_primary"] != (height + 1) % count:
        row["issues"].append("primary_mismatch")
    row.update(counts)
    return tuple(keys)


def progress(state, tip, magic, now, keys):
    status = monitor.sample_status(state, now)
    if status != "fresh":
        return None, {"stale": "sample_stale", "height_changed": "height_changed"}.get(
            status, "sample_unavailable")
    if any(state.get(key) for key in ("draining", "shutting_down", "fatal_error")):
        return None, "node_transition"
    if type(state["fast_sync"]) is not bool or type(state["header_lag"]) is not int:
        raise ValueError
    if state["fast_sync"] or state["header_lag"]:
        return None, "sync_pending"
    view = monitor.consensus_sample(state, magic, tip, [])["round"]
    if not view or any(view.get(k) is None for k in ("primary", "view", "preparations", "commits")):
        return None, "round_unavailable"
    if monitor.round_stale(view, state["observed_at_unix_ms"], now):
        return None, "round_stale"
    if view["view"] > 255:
        raise ValueError
    if keys:
        seat = view.get("seat")
        counts = ("commits", "preparations", "observed_seats", "height_commits", "change_view_votes")
        if ((seat is not None and seat >= len(keys))
                or any(view.get(k) is not None and view[k] > len(keys) for k in counts)):
            return None, "round_out_of_range"
    return view, None


def observation(number, readings, magic, now):
    (start, before), seats, (tip, after) = readings
    h, block = tip
    issues = []
    row = dict(node=number, current_height=h, tip_hash=block, round=None, issues=issues)
    # A slow peer may have consumed the useful lifetime of a faster sample.
    times = [before["observed_at_unix_ms"], after["observed_at_unix_ms"]]
    if any(type(t) is not int or t < 0 for t in times):
        raise ValueError
    row["observed_at_unix_ms"] = times[1]
    if start != tip or (seats and seats[0] != tip):
        issues.append("tip_changed")
    if not times[0] <= times[1] <= now:
        issues.append("clock_changed")
    elif now - times[0] > monitor.MAX_AGE_MS:
        issues.append("expired")
    if issues:
        return row, None
    # A healthy standby or elected observer has no signing round. Pausing a
    # load balancer's readiness probe has no effect on dBFT participation.
    row.update(monitor.fields(after, "sample_age_ms", "readiness_paused"))
    row.update(role=monitor.label(after["role"]), sample_status=monitor.sample_status(after, now))
    if row["sample_status"] == "fresh":
        row.update(dbft_state=monitor.label(after["dbft_state"]), role_status=monitor.role_sample(after))
    if not seats:
        issues.append("validators_unavailable")
    keys = ordered_set(seats[1], h, row) if seats else None
    first, initial_issue = progress(before, tip, magic, now, keys)
    last, final_issue = progress(after, tip, magic, now, keys)
    if initial_issue or final_issue:
        issues.extend(dict.fromkeys(x for x in (initial_issue, final_issue) if x))
        # Only explain the latest wait. A stale first read or a later recovery
        # cannot supply evidence of a current peer shortage.
        if (final_issue == "round_unavailable" and after.get("reason") == "initial_sync_peers"
                and row.get("dbft_state") == "waiting_for_round"
                and "initial_sync_peers" in (row.get("role_status") or {})):
            issues.append("initial_sync_peers")
    elif first["view"] != last["view"]:
        issues.append("view_changed")
    elif any(first.get(k) != last.get(k) for k in ("primary", "seat", "quorum")):
        issues.append("round_changed")
    elif keys and last["quorum"] != row["quorum"]:
        issues.append("round_quorum_mismatch")
    elif keys and last["primary"] != (h + 1 - last["view"]) % len(keys):
        issues.append("round_primary_mismatch")
    else:
        # Counts are local observations at this view, never a count of votes
        # across processes. Even identical seats need not be independent.
        row["round"] = last
    return row, keys


def compare(rows, sets):
    changed = {"tip_changed", "expired", "clock_changed"}
    stable = [r for r in rows if "error" not in r and not changed.intersection(r["issues"])]
    heads = {(r["current_height"], r["tip_hash"]) for r in stable}
    checks = dict(tip="unavailable", validators="not_comparable", view="not_comparable")
    if len({h for h, _ in heads}) < len(heads):
        checks["tip"] = "hash_mismatch"
    elif len(heads) > 1:
        checks["tip"] = "different_heights"
    elif len(stable) == len(rows):
        checks["tip"] = "match"
    if checks["tip"] != "match":
        return checks
    if len(set(sets) - {None}) > 1:
        checks["validators"] = "different_sets"
    elif any(set(r["issues"]) & {"quorum_mismatch", "primary_mismatch", "signing_height_mismatch"}
             for r in rows):
        checks["validators"] = "inconsistent"
    elif None in sets:
        checks["validators"] = "unavailable"
    else:
        checks["validators"] = "match"
        views = {r["round"]["view"] for r in rows if r["round"]}
        checks["view"] = ("different_views" if len(views) > 1 else
                          "match" if all(r["round"] for r in rows) else "unavailable")
    return checks


def run(magic, nodes):
    with ThreadPoolExecutor(max_workers=8) as pool:
        work = [pool.submit(read, port, path, magic) for port, path in nodes]
    now = time.time_ns() // 1_000_000
    rows, sets = [], []
    for number, task in enumerate(work, 1):
        details = {}
        try:
            row, keys = observation(number, task.result(), magic, now)
        except monitor.MonitorError as exc:
            error = str(exc)
            details = exc.details
            if error not in {"network_mismatch", "read_token_required", "token_file",
                             "token_format", "token_permissions", "round_mismatch",
                             "rpc_error", "tool_error", "http_401", "http_403", "http_429"}:
                error = "agent_error"
        except (OSError, http.client.HTTPException):
            error = "transport_error"
        except (ValueError, TypeError, AttributeError, KeyError, IndexError, OverflowError, RecursionError):
            error = "invalid_response"
        else:
            rows.append(row)
            sets.append(keys)
            continue
        rows.append(dict(node=number, error=error, **details))
        sets.append(None)
    checks = compare(rows, sets)
    ok = all(x == "match" for x in checks.values()) and not any(r.get("issues") for r in rows)
    result = dict(ok=ok, atomic=False, network_magic=magic, observed_at_unix_ms=now,
                  comparison=checks, nodes=rows)
    if any("error" in r for r in rows):
        return result, 1
    return result, 0 if ok else 2


def main(argv=None):
    try:
        args = options(argv)
    except (ValueError, monitor.MonitorError):
        print(json.dumps({"ok": False, "error": "invalid_arguments"}))
        return 1
    try:
        result, code = run(*args)
    except (OSError, RuntimeError):
        result, code = {"ok": False, "error": "read_failed"}, 1
    except KeyboardInterrupt:
        return 130
    print(json.dumps(result, separators=(",", ":")))
    return code


if __name__ == "__main__":
    raise SystemExit(main())
