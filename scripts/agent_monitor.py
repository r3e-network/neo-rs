#!/usr/bin/env python3
"""Read one JSON observation per line from a local neo-node --agent endpoint."""

import argparse
import http.client
import json
import math
import os
import re
import stat
import time
from pathlib import Path

VERSION = "2026-07-28"
NODE = "neo_get_node_status"
SYNC = "neo_get_sync_status"
INTEGRATIONS = "neo_get_integrations"
CONSENSUS = "neo_get_consensus_status"
VALIDATORS = "neo_get_validator_set"
COUNCIL = "neo_review_council_transaction"
INSPECT = "neo_inspect_transaction"
PENDING_COUNCIL = "neo_review_pending_council_transaction"
TRANSFERS = "neo_get_block_transfers"
RANGE = "neo_get_block_transfers_range"
TRANSACTIONS = "neo_get_transaction_statuses"
TRANSACTION = "neo_get_transaction_status"
DEVNET = "neo_get_devnet_status"
NEOFS = "neo_get_neofs_status"
MAX_RESPONSE = 1024 * 1024
MAX_AGE_MS = 5000  # neo-node/src/ops/health.rs HEIGHT_SAMPLE_MAX_AGE
SLOW_BLOCK_VM_MS = 30_000
SNAPSHOT_STALE_AFTER_SECS = 10  # neo-rpc-server/src/admin/state.rs
REVIEW_EVIDENCE = {"conflict", "ambiguous_log", "invalid_ledger"}
EXECUTION_EVIDENCE = REVIEW_EVIDENCE | {"ledger_only", "log_only", "consistent", "unknown"}
UNCONFIRMED = {"mempool_verified", "mempool_unverified", "held", "quarantined",
               "recently_rejected", "not_found"}
ORACLE_COUNTERS = (
    "endpoints", "in_flight", "pending", "submissions_received", "peer_acks", "peer_failures",
    "relay_queued", "relay_errors", "admitted", "already_known", "not_admitted", "retries_queued",
    "unconfirmed",
)
VOTING_FLAGS = ("active", "synchronized", "signing_error")
INDEX_ROLES = ("exchange", "archive")
INDEXERS = ("application_logs", "tokens_tracker")
WORKER_POOLS = ("witness_workers", "trial_workers")
SYNC_PHASES = (
    "resolving", "checking_cache", "cached", "downloading", "verifying_download", "extracting",
    "verifying_signature", "verifying_policy", "verifying_proof", "checking_references",
    "restoring_ledger", "restoring_state", "restoring_logs", "restoring_tokens", "restoring_reads",
    "checking_ledger", "checking_indexes", "building_trie", "verifying_state", "scanning_prefix", "replaying", "flushing",
    "connecting", "catching_up", "following", "completed",
)


class MonitorError(Exception):
    """Only fixed, local error codes are suitable for the output stream."""

    def __init__(self, code):
        super().__init__(code)
        self.details = {}


class RpcError(MonitorError):
    """Retain a numeric JSON-RPC code without forwarding server text."""

    def __init__(self, error):
        super().__init__("rpc_error")
        code = error.get("code") if isinstance(error, dict) else None
        self.code = code if type(code) is int else None


# neo-node/src/ops/agent.rs::exchange_failure. Never forward an arbitrary
# message or treat an unknown code as an instruction to retry.
TOOL_REASONS = {
    -32602: "invalid_arguments", -32601: "unavailable", -600: "unavailable",
    -32050: "result_too_large", -32000: "busy", -32001: "busy",
    -105: "log_unavailable", -32603: "query_failed", -101: "query_failed",
}


def tool_error(result):
    error = MonitorError("tool_error")
    if result["isError"] is not True:
        return error
    try:
        entry = result["content"][0]
        if entry["type"] != "text":
            return error
        payload = json.loads(entry["text"])
        code = payload["rpc_code"]
        if type(code) is int and code in TOOL_REASONS and payload["reason"] == TOOL_REASONS[code]:
            error.details = {"tool_reason": TOOL_REASONS[code], "rpc_code": code}
    except (KeyError, IndexError, ValueError, TypeError, RecursionError):
        pass  # Older servers may only return a message.
    return error


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse's original message can contain the user's raw arguments.
        raise MonitorError("invalid_arguments")


def full_hash(value):
    if not isinstance(value, str) or not re.fullmatch(r"(?:0[xX])?[a-fA-F0-9]{64}", value):
        raise ValueError
    return "0x" + value[-64:].lower()


def options(argv):
    parser = Parser(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--devnet", action="store_true", help="Observe the local devnet supervisor")
    mode.add_argument("--neofs", action="store_true", help="Observe a NeoFS storage process")
    parser.add_argument("--token-file", type=Path, required=True, help="Private read token file")
    parser.add_argument("--port", type=int, default=49342, help="127.0.0.1 port (default 49342)")
    parser.add_argument("--network-magic", type=lambda s: int(s, 0),
                        help="Expected decimal or 0x network ID")
    parser.add_argument("--tx", type=full_hash, action="append", default=[],
                        help="Transaction hash, up to 64 for an N3 node or one for a devnet")
    parser.add_argument("--consensus", action="store_true", help="Include local dBFT observations")
    parser.add_argument("--integrations", action="store_true",
                        help="Include the N3 service manager, listeners, readiness and upgrade status")
    parser.add_argument("--watch", type=float, metavar="SECONDS", help="Wait between reads")
    parser.add_argument("--count", type=int, help="Stop after N observations in watch mode")
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535 or (
        args.network_magic is not None and not 0 <= args.network_magic < 2**32
    ):
        raise MonitorError("invalid_arguments")
    if args.integrations and (args.neofs or args.devnet):
        raise MonitorError("invalid_arguments")
    if args.neofs and (args.consensus or args.tx or args.network_magic is not None):
        raise MonitorError("invalid_arguments")
    if len(args.tx) > (1 if args.devnet else 64) or len(set(args.tx)) != len(args.tx):
        raise MonitorError("invalid_transaction_list")
    if args.watch is not None and (not math.isfinite(args.watch) or args.watch <= 0):
        raise MonitorError("invalid_interval")
    if args.count is not None and (args.count < 1 or (args.count > 1 and args.watch is None)):
        raise MonitorError("invalid_count")
    return args


def read_token(path):
    try:
        if not path.is_file():
            raise MonitorError("token_file")
        with path.open("rb") as stream:
            mode = os.fstat(stream.fileno()).st_mode
            if not stat.S_ISREG(mode) or (os.name == "posix" and mode & 0o077):
                raise MonitorError("token_permissions")
            data = stream.read(131)
    except OSError:
        raise MonitorError("token_file") from None
    match = re.fullmatch(rb"([!-~]{32,128})(?:\r?\n)?", data)
    if not match:
        raise MonitorError("token_format")
    return match[1].decode("ascii")


class Agent:
    def __init__(self, port, token):
        self.port = port
        self.token = token
        self.seq = 0

    def read(self, tool=None, **args):
        if tool not in (None, NODE, SYNC, INTEGRATIONS, CONSENSUS, VALIDATORS, COUNCIL, INSPECT,
                        PENDING_COUNCIL, TRANSFERS, RANGE, TRANSACTIONS, DEVNET, TRANSACTION, NEOFS):
            raise MonitorError("unsupported_tool")
        method = "tools/call" if tool else "server/discover"
        params = {"_meta": {
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientInfo": {"name": "neo-agent-monitor", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {},
        }}
        headers = {
            "Host": f"127.0.0.1:{self.port}", "Authorization": "Bearer " + self.token,
            "Content-Type": "application/json", "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": VERSION, "MCP-Method": method,
        }
        if tool:
            params.update(name=tool, arguments=args)
            headers["MCP-Name"] = tool
        self.seq += 1
        body = {"jsonrpc": "2.0", "id": str(self.seq), "method": method, "params": params}
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            conn.request("POST", "/mcp", json.dumps(body), headers)
            response = conn.getresponse()
            if response.status != 200:
                raise MonitorError(f"http_{response.status}")
            raw = response.read(MAX_RESPONSE + 1)
        finally:
            conn.close()
        if len(raw) > MAX_RESPONSE:
            raise MonitorError("response_too_large")
        reply = json.loads(raw)
        if reply["jsonrpc"] != "2.0" or reply["id"] != body["id"]:
            raise MonitorError("mismatched_reply")
        if "error" in reply:
            raise RpcError(reply["error"])
        result = reply["result"]
        if result["resultType"] != "complete":
            raise MonitorError("incomplete_reply")
        if not tool:
            versions = result["supportedVersions"]
            if (not isinstance(versions, list) or VERSION not in versions
                    or not isinstance(result["capabilities"].get("tools"), dict)):
                raise MonitorError("incompatible_agent")
            if result["_meta"]["io.modelcontextprotocol/serverInfo"]["readOnly"] is not True:
                raise MonitorError("read_token_required")
            return
        if result["isError"] is not False:
            raise tool_error(result)
        entry = result["content"][0]
        if entry["type"] != "text":
            raise MonitorError("invalid_response")
        return json.loads(entry["text"])


def fields(data, counts, flags=""):
    # Never export raw replies, contract exceptions, operator notes or credentials.
    selected = {}
    for keys, kind in ((counts, int), (flags, bool)):
        for key in keys.split():
            if key in data:
                value = data[key]
                if value is not None and (type(value) is not kind or value < 0):
                    raise ValueError
                selected[key] = value
    return selected


def label(value):
    if value is not None and not re.fullmatch("[a-z][a-z0-9_-]{0,30}", value):
        raise ValueError
    return value


def network_magic(data, expected):
    magic = data["network_magic"]
    if type(magic) is not int or not 0 <= magic < 2**32:
        raise ValueError
    if expected is not None and magic != expected:
        raise MonitorError("network_mismatch")
    return magic


def height(data, expected):
    network_magic(data, expected)
    tip = data["current_height"]
    if type(tip) is not int or not 0 <= tip < 2**32:
        raise ValueError
    return tip


def unsigned(value, bits=64):
    if type(value) is not int or not 0 <= value < 2**bits:
        raise ValueError
    return value


def flag(value):
    if type(value) is not bool:
        raise ValueError
    return value


def choice(value, allowed):
    if value not in allowed:
        raise ValueError
    return value


def version_label(value):
    if (not isinstance(value, str) or len(value) > 64
            or not re.fullmatch(r"[vV]?[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?", value)):
        raise ValueError
    return value


def upgrade_sample(data):
    # A historical automatic check does not establish whether this process
    # is checking for releases. The live switches are in runtime.
    out = {"version": version_label(data["version"]), "autoupgrade": None,
           "manual_plan": flag(data["manual_plan"]), "rollback_available": flag(data["rollback_available"])}
    target = data["apply_at_height"]
    if target is not None and not out["manual_plan"]:
        raise ValueError
    out["apply_at_height"] = unsigned(target, 32) if target is not None else None
    for key in ("last_upgraded_at_ms", "last_rollback_at_ms"):
        out[key] = unsigned(data[key]) if data[key] is not None else None
    check = data["autoupgrade"]
    if check is not None:
        latest = check["latest_version"]
        result = choice(check["result"], ("current", "manual_plan", "manual_upgrade_required",
                                          "rolled_back", "staged", "failed", "rate_limited"))
        out["autoupgrade"] = {"current_version": version_label(check["current_version"]),
                              "latest_version": version_label(latest) if latest is not None else None,
                              "result": result, "checked_at_ms": unsigned(check["checked_at_ms"])}
        if "next_check_at_ms" in check:
            out["autoupgrade"]["next_check_at_ms"] = unsigned(check["next_check_at_ms"])
    return out


def service_sample(rows):
    # Listener scope and port are sufficient. Never echo addresses or URLs.
    if not isinstance(rows, list):
        raise ValueError
    services = {}
    for row in rows:
        key = row["id"]
        if key not in ("web", "explorer", "agent", "rpc", "p2p", "health", "metrics", "sidecar", "webhook"):
            continue
        if key in services:
            raise ValueError
        port = row["port"]
        if port is not None and unsigned(port, 16) == 0:
            raise ValueError
        services[key] = {"state": choice(row["state"], ("started", "disabled", "unavailable")),
                         "scope": choice(row["scope"], (None, "loopback", "external", "all")),
                         "port": port}
        if key == "rpc" and "tls" in row:
            services[key]["tls"] = flag(row["tls"]) if row["tls"] is not None else None
    return services


def integration_sample(data, magic, started, uncertain):
    probe = data["readiness"]
    h = height(probe, magic)
    health = flag(probe["healthy"])
    status = unsigned(probe["http_status"], 16)
    if status != (200 if health else 503):
        raise ValueError
    age = probe.get("sample_age_ms")
    readiness = {
        "current_height": h, "healthy": health, "http_status": status,
        "listener_configured": flag(probe["listener_configured"]),
        "readiness_paused": flag(probe["readiness_paused"]),
        "sample_status": choice(probe["sample_status"], ("fresh", "stale", "unavailable")),
        "sample_age_ms": unsigned(age) if age is not None else None,
        "request_started_at_unix_ms": started,
    }
    host = data["runtime"]
    name = host["service_name"]
    if name is not None and not re.fullmatch("[a-z][a-z0-9_-]{0,47}", name):
        raise ValueError
    runtime = {k: flag(host[k]) for k in ("supervised", "systemd_notify", "watchdog",
                                          "autoupgrade", "autoupgrade_active")}
    runtime.update(manager=choice(host["manager"], ("systemd", "windows_service", "launchd", "kubernetes",
                                                    "docker", "unknown")),
                   os=label(host["os"]), scope=choice(host["scope"], (None, "user", "system")),
                   service_name=name)
    upgrade = data.get("upgrade")
    if upgrade is None:
        uncertain.append("upgrade_unavailable")
    return {"runtime": runtime, "services": service_sample(data["services"]), "readiness": readiness,
            "upgrade": upgrade_sample(upgrade) if upgrade is not None else None}


def expire_readiness(out, now, clock_changed):
    # This endpoint gives a sample age but no server timestamp or block hash.
    # Charge the full request duration, including any later consensus/tx calls.
    probe = out["integrations"]["readiness"]
    node = out["node"]
    start = probe.pop("request_started_at_unix_ms")
    status = sample_status(dict(probe, observed_at_unix_ms=start), now)
    if clock_changed or (node.get("observed_at_unix_ms") or 0) > start:
        status = "clock_changed"
        probe["sample_age_ms"] = None
    elif probe["sample_age_ms"] is not None:
        probe["sample_age_ms"] += now - start
    probe.update(sample_status=status, same_height=None)
    if status != "fresh":
        probe.update(healthy=None, http_status=None, readiness_paused=None)
        out["uncertain"].append("readiness_sample")
    elif node["sample_status"] == "fresh":
        probe["same_height"] = probe["current_height"] == node["current_height"]
        if not probe["same_height"]:
            out["uncertain"].append("readiness_height_changed")


def sync_progress(data, magic, height):
    """Project only the counters and enums in neo-rs.sync.progress.v1."""
    if data is None:
        return None
    if data["schema"] != "neo-rs.sync.progress.v1" or unsigned(data["network"], 32) != magic:
        raise ValueError

    def counts(sample):
        done, total = unsigned(sample["done"]), sample["total"]
        if total is not None and unsigned(total) < max(1, done):
            raise ValueError
        return {"done": done, "total": total}

    row = counts(data)
    done, total = row["done"], row["total"]
    kind = choice(data["kind"], ("fast_sync", "ncsp_v2", "ncsp_v3", "ncsp_v4", "acc", "neofs",
                                  "state_bundle", "neofs_snapshot", "state_sidecar", "p2p"))
    phase = choice(data["phase"], SYNC_PHASES)
    state = choice(data["state"], ("running", "completed", "failed"))
    unit = choice(data["unit"], (None, "bytes", "blocks", "rows"))
    target = data["target_height"]
    if target is not None:
        unsigned(target, 32)
    if (unit is None and (done or total is not None)) or (state == "completed") != (phase == "completed"):
        raise ValueError
    if kind == "p2p":
        # The peer target is an estimate. It is absent when following or still connecting.
        choice(phase, ("connecting", "catching_up", "following"))
        if (unit != "blocks" or total != target or (target is not None) != (phase == "catching_up")
                or (target is not None and target <= done)):
            raise ValueError
        row["same_height"] = unsigned(done, 32) == height

    percent, rate, eta = data["percent"], data["rate_per_second"], data["eta_seconds"]
    expected_percent = None if total is None else done * 10_000 // total / 100
    if percent != expected_percent or (percent is not None and type(percent) not in (int, float)):
        raise ValueError
    if rate is not None and (type(rate) not in (int, float) or not math.isfinite(rate) or rate <= 0
                             or not done or state != "running" or phase in ("connecting", "following")):
        raise ValueError
    if eta is not None and (not unsigned(eta) or rate is None or total is None or total == done):
        raise ValueError
    download = None if data["download"] is None else counts(data["download"])
    if phase == "downloading" and unit == "bytes" and download != row:
        raise ValueError
    if "unchanged_seconds" in data:
        quiet = unsigned(data["unchanged_seconds"])
        if quiet > unsigned(data["elapsed_seconds"]) or rate is not None or eta is not None:
            raise ValueError
        row["unchanged_seconds"] = quiet
    return dict(row, schema=data["schema"], network=magic, kind=kind, phase=phase, state=state,
                unit=unit, target_height=target, percent=percent, rate_per_second=rate,
                eta_seconds=eta, elapsed_seconds=unsigned(data["elapsed_seconds"]),
                updated_at_unix=unsigned(data["updated_at_unix"]), download=download)


def worker_load(data):
    """Process-wide activity, independent of any role or transaction."""
    row = {key: unsigned(data[key]) for key in (
        "capacity", "in_flight", "overdue", "oldest_overdue_ms", "deferred_total",
    )}
    if not row["overdue"] <= row["in_flight"] <= row["capacity"]:
        raise ValueError
    # Sub-millisecond delays round down, so overdue work may still show 0 ms.
    if not row["overdue"] and row["oldest_overdue_ms"]:
        raise ValueError
    return row


def block_vm_activity(data):
    """A local execution may be speculative or replayed at a different height."""
    row = {key: unsigned(data[key]) for key in ("tracked", "oldest_ms", "untracked_total", "slow_total")}
    if not row["tracked"] and row["oldest_ms"]:
        raise ValueError
    block, txid = data["oldest_block"], data["oldest_txid"]
    if row["oldest_ms"] >= SLOW_BLOCK_VM_MS:
        block = unsigned(block, 32)
        if full_hash(txid) != txid:
            raise ValueError
    elif block is not None or txid is not None:
        raise ValueError
    return dict(row, oldest_block=block, oldest_txid=txid)


def local_rebroadcast(data):
    """Only report local tracking and queuing. Neither implies delivery."""
    interval = unsigned(data["interval_secs"])
    tracked, capacity = unsigned(data["tracked"]), unsigned(data["capacity"])
    worker, cycle = data["worker"], data["last_cycle"]
    if tracked > capacity or (interval == 0 and (worker is not None or cycle is not None)):
        raise ValueError
    if worker is not None:
        state = worker["state"]
        if state not in ("starting", "running", "backing_off", "stopped", "circuit_broken"):
            raise ValueError
        worker = dict(state=state, restarts=unsigned(worker["restarts"]),
                      last_heartbeat_ms=unsigned(worker["last_heartbeat_ms"]))
    if cycle is not None:
        result, peers, queued = cycle["result"], cycle["peers"], unsigned(cycle["queued"])
        if peers is not None:
            unsigned(peers)
        if result in ("empty", "peers_unavailable"):
            valid_peers = peers is None
        elif result == "no_peers":
            valid_peers = peers == 0
        elif result in ("no_eligible", "queued", "queue_failed"):
            valid_peers = peers is not None and peers > 0
        else:
            raise ValueError
        if not valid_peers or queued > 256 or (result == "queued") != (queued > 0):
            raise ValueError
        cycle = dict(result=result, at_unix_ms=unsigned(cycle["at_unix_ms"]), peers=peers, queued=queued)
    return dict(interval_secs=interval, tracked=tracked, capacity=capacity, worker=worker, last_cycle=cycle)


def transaction_row(data, tx_hash, magic, h, pending):
    if full_hash(data["txid"]) != tx_hash or height(data, magic) != h:
        raise MonitorError("transaction_mismatch")
    status, vm = data["status"], data.get("vmstate")
    if status == "confirmed":
        index = data["blockindex"]
        if (type(index) is not int or not 0 <= index <= h
                or data["confirmations"] != h - index + 1 or vm not in (None, "HALT", "FAULT")):
            raise ValueError
    elif status not in pending or vm is not None:
        raise ValueError
    row = fields(data, "blockindex confirmations valid_until_block blocks_until_expiry",
                 "state_root_validated transaction_available tracked_for_rebroadcast")
    if status == "confirmed":
        row.update(fields(data, "", "compact_history witnesses_may_be_incomplete"))
    until, remaining = row.get("valid_until_block"), row.get("blocks_until_expiry")
    if until is not None:
        unsigned(until, 32)
    if remaining is not None:
        unsigned(remaining, 32)
        if until is not None and remaining != max(until - h, 0):
            raise ValueError
    row.update(txid=tx_hash, status=status, vmstate=vm, execution_unknown=vm is None)
    if "execution_evidence" in data:
        evidence = data["execution_evidence"]
        if (status != "confirmed" or evidence not in EXECUTION_EVIDENCE
                or (evidence in {"unknown", "invalid_ledger"} and vm is not None)
                or (evidence not in {"unknown", "invalid_ledger", "ambiguous_log"} and vm is None)):
            raise ValueError
        row["execution_evidence"] = evidence
    if data.get("blockhash") is not None:
        row["blockhash"] = full_hash(data["blockhash"])
    elif status == "confirmed" and "blockhash" in data:
        row["blockhash"] = None
    if status == "confirmed" and "blocktime" in data:
        when = data["blocktime"]
        row["blocktime"] = unsigned(when) if when is not None else None
    if "local_policy" in data:
        row["local_policy"] = fields(
            data["local_policy"], "hold_expires_at_ms hold_expires_at_block",
            "held quarantined mempool_verified",
        )
    return row


def transactions(batch, magic, requested):
    h = height(batch, magic)
    if batch["mempool_atomic"] is not False or batch["not_found_scope"] != "local_only":
        raise ValueError
    if len(batch["statuses"]) != len(requested):
        raise MonitorError("transaction_mismatch")
    rows = []
    for tx_hash, data in zip(requested, batch["statuses"]):
        rows.append(transaction_row(data, tx_hash, magic, h, UNCONFIRMED))
    return {"current_height": h, "tip_hash": full_hash(batch["tip_hash"]), "statuses": rows,
            "mempool_atomic": False, "not_found_scope": "local_only"}


def service_fields(data, counts, flags=()):
    """Allow older servers to omit fields, but never interpret missing data as zero."""
    if not isinstance(data, dict):
        raise ValueError
    result = {key: unsigned(data[key]) for key in counts if key in data}
    for key in flags:
        if key in data:
            if type(data[key]) is not bool:
                raise ValueError
            result[key] = data[key]
    return result


def read_set_coverage(data, end):
    """Earlier disjoint runs each require at least one block and one gap."""
    if not isinstance(data, dict):
        raise ValueError
    start = unsigned(data["continuous_from"], 32)
    blocks = unsigned(data["covered_blocks"])
    runs = unsigned(data["ranges"])
    tail = end - start + 1
    earlier = runs - 1
    if (tail < 1 or earlier < 0 or not tail + earlier <= blocks <= end + 1 - earlier
            or (not earlier and blocks != tail)):
        raise ValueError
    return {"continuous_from": start, "covered_blocks": blocks, "ranges": runs}


SNAPSHOT_INDEXES = ("application_logs", "tokens_tracker", "state_reads")


def snapshot_source_indexes(data):
    """Sections in the signed package, even if the recipient did not restore them."""
    if data is None:
        return None
    if not isinstance(data, dict):
        raise ValueError
    result = {}
    for name in SNAPSHOT_INDEXES:
        if name not in data:
            continue
        section = data[name]
        if section is not None:
            rows = unsigned(section["rows"])
            digest = section["sha256"]
            if rows == 0 or not re.fullmatch("[0-9a-f]{64}", digest):
                raise ValueError
            section = {"rows": rows, "sha256": digest}
        result[name] = section
    return result


def snapshot_proof(data, rows):
    """At import the verifier may have checked all contract rows, never receipts."""
    if data is None:
        return None
    if not isinstance(data, dict) or data.keys() - {
        "scope", "mode", "vkey", "verifier_sha256", "proven_rows", "verified_shards", "rows_per_shard"
    }:
        raise ValueError
    mode = choice(data["mode"], ("single", "shards"))
    if (data["scope"] != "contract_state_only" or not rows or unsigned(data["proven_rows"]) != rows
            or not re.fullmatch("0x[0-9a-f]{64}", data["vkey"])
            or not re.fullmatch("[0-9a-f]{64}", data["verifier_sha256"])):
        raise ValueError
    if mode == "single":
        if rows > 8192 or data.get("verified_shards") is not None or data.get("rows_per_shard") is not None:
            raise ValueError
    else:
        count = unsigned(data["verified_shards"])
        limit = unsigned(data["rows_per_shard"])
        if not 1 <= count <= min(rows, 131072) or not 1 <= limit <= 8192 or rows > count * limit:
            raise ValueError
    return data.copy()


def snapshot_assurance(data, source):
    """Report only the receiver's checks for this checkpoint, independent of the live tip."""
    if data is None:
        return None
    if not isinstance(data, dict) or data.keys() - {
        "root_authority", "state_validator_witness", "rpc_origins", "matched_indexes", "proof"
    }:
        raise ValueError
    authority = choice(data["root_authority"], ("state_validator", "pinned_checkpoint"))
    witness = flag(data["state_validator_witness"])
    origins = unsigned(data["rpc_origins"], 32)
    if ((authority == "state_validator" and (not witness or origins < 1))
            or (authority == "pinned_checkpoint" and origins < 2)):
        raise ValueError
    matched = data["matched_indexes"]
    indexes = source.get("indexes") or {}
    if (not isinstance(matched, list)
            or matched != [name for name in SNAPSHOT_INDEXES if name in matched and indexes.get(name)]):
        raise ValueError
    result = {"root_authority": authority, "state_validator_witness": witness,
              "rpc_origins": origins, "matched_indexes": matched}
    if "proof" in data:
        result["proof"] = snapshot_proof(data["proof"], source.get("contract_state_rows"))
    return result


def snapshot_history(data, magic, tip, tip_hash):
    """Project durable facts at import. They do not establish today's index coverage."""
    if data is None:
        return None
    out = service_fields(data, ("version", "network", "height", "ledger_from"), ("full_state",))
    version = choice(out["version"], (2, 3, 4))
    end, start = out["height"], out["ledger_from"]
    out.update(block_hash=full_hash(data["block_hash"]), state_root=full_hash(data["state_root"]))
    if (out["network"] != magic or not 1 <= start <= end <= tip
            or (end == tip and out["block_hash"] != tip_hash)):
        raise ValueError
    out.update(fields(data, "compact_through"))
    cutoff = out.get("compact_through")
    if cutoff is None:
        if version < 4 or start != 1:
            raise ValueError
    elif not start <= cutoff <= end or (version == 4 and out.get("full_state")):
        raise ValueError

    if "source" in data:
        source = data["source"]
        out["source"] = None
        if source is not None:
            if version != 4:
                raise ValueError
            record = service_fields(source, ("contract_state_rows",))
            for key in ("snapshot_id", "package_sha256", "operator_key_sha256", "contract_state_sha256"):
                if key in source:
                    if not re.fullmatch("[0-9a-fA-F]{64}", source[key]):
                        raise ValueError
                    record[key] = source[key].lower()
            if "indexes" in source:
                record["indexes"] = snapshot_source_indexes(source["indexes"])
            if "assurance" in source:
                record["assurance"] = snapshot_assurance(source["assurance"], record)
            out["source"] = record

    for name, flags in (("application_logs", ()), ("tokens_tracker", ("nep17", "nep11", "transfers")),
                        ("state_reads", ("persistent",))):
        if name not in data:
            continue
        section = data[name]
        if section is None:
            out[name] = None
            continue
        record = service_fields(section, (), flags)
        limits = ("retention_blocks", "max_transfers_per_account") if name == "tokens_tracker" else ("retention_blocks",)
        for key in limits:
            if key in section:
                value = section[key]
                if value is not None and unsigned(value, 32) == 0:
                    raise ValueError
                record[key] = value
        if name == "application_logs":
            record.update(fields(section, "verified_from block_logs transaction_logs"))
            first = record.get("verified_from")
            # Only a reported range gives an inclusive lower bound. Retention
            # alone cannot establish even one available receipt.
            floor = max((cutoff or 0) + 1, end - (record.get("retention_blocks") or end) + 1)
            if first is not None and not floor <= first <= end:
                raise ValueError
            for key in ("block_logs", "transaction_logs"):
                if record.get(key) is not None:
                    unsigned(record[key])
        elif name == "tokens_tracker" and "seed" in section:
            seed = section["seed"]
            record["seed"] = None
            if seed is not None:
                seed = service_fields(seed, ("height", "holder_hints", "nep17_verified", "nep11_verified"))
                if seed["height"] != cutoff:
                    raise ValueError
                record["seed"] = seed
        elif name == "state_reads" and "coverage" in section:
            coverage = section["coverage"]
            record["coverage"] = None
            if coverage is not None:
                if version != 4 or not record.get("persistent"):
                    raise ValueError
                record["coverage"] = read_set_coverage(coverage, end)
        out[name] = record
    return out


def designation_sample(name, role):
    result = service_fields(role, ("designated_count", "required_signatures"),
                            ("worker_running", "service_active"))
    result.update(fields(role, "", "designated"))  # Null if there is no bound key.
    if "designation_height" in role:
        target = unsigned(role["designation_height"], 32)
        # The Oracle worker serves H+1. State votes attest a root at H.
        if target != role["observed_height"] + (1 if name == "oracle" else 0):
            raise ValueError
        result["designation_height"] = target
    count, required = result.get("designated_count"), result.get("required_signatures")
    if count is not None and required is not None and (required > count or (count > 0 and required == 0)):
        raise ValueError
    if name == "oracle" and role.get("oracle") is not None:
        result["oracle"] = service_fields(role["oracle"], ORACLE_COUNTERS)
    if name == "state-validator" and role.get("voting") is not None:
        progress = role["voting"]
        voting = service_fields(progress, ("pending",), VOTING_FLAGS)
        for key in ("local_root", "last_vote", "last_announcement", "last_validated"):
            if key in progress:
                value = progress[key]
                voting[key] = None if value is None else unsigned(value, 32)
        result["voting"] = voting
    return result


def indexer_sample(indexes, role):
    """Cross-check the two views published together by the node's health sampler."""
    if not isinstance(indexes, dict):
        raise ValueError
    result = {}
    height = role["observed_height"]
    required = role.get("indexes_caught_up") or role.get("ready")
    for name in INDEXERS:
        if name not in indexes:  # Older replies may omit a service.
            continue
        raw = indexes[name]
        key = name + "_height"
        if raw is None:
            if required or role.get(key) is not None:
                raise ValueError
            result[name] = None
            continue
        row = service_fields(raw, ("error_count",), ("disabled", "current"))
        row.update(fields(raw, "indexed_height lag"))
        cursor = row.get("indexed_height")
        if cursor is not None:
            unsigned(cursor, 32)
        # An absent cursor or a cursor ahead of the ledger has no defined lag.
        lag = height - cursor if cursor is not None and cursor <= height else None
        if "indexed_height" in row and (role.get(key, cursor) != cursor or row.get("lag", lag) != lag):
            raise ValueError
        if required or row.get("current"):
            if (cursor != height or row.get("disabled") is not False
                    or row.get("error_count") != 0 or row.get("current") is False):
                raise ValueError
        result[name] = row
    if role.get("indexes_caught_up") is False and all((result.get(k) or {}).get("current") for k in INDEXERS):
        raise ValueError
    return result


def initial_peers(data, *, timed=False):
    keys = ("initial_sync_peers", "min_sync_peers")
    if timed:
        keys += ("sample_age_ms",)
    gate = service_fields(data, keys)
    # The configured peer threshold is a u16, independent of the count in /healthz.
    if len(gate) != len(keys) or gate["initial_sync_peers"] >= unsigned(gate["min_sync_peers"], 16):
        raise ValueError
    return gate


def role_sample(state):
    role = state.get("role_status")
    if not role or state["sample_status"] != "fresh":
        return None
    sample = fields(role, "observed_height", "ready")
    if sample.get("observed_height") != state["current_height"]:
        return None
    if role.get("role", state["role"]) != state["role"]:
        raise ValueError
    if state["role"] in INDEX_ROLES:
        sample.update(service_fields(role, (), ("indexes_caught_up",)))
        if sample.get("ready") and sample.get("indexes_caught_up") is False:
            raise ValueError
        required = sample.get("ready") or sample.get("indexes_caught_up")
        for name in INDEXERS:
            key = name + "_height"
            if key in role:
                value = role[key]
                sample[key] = None if value is None else unsigned(value, 32)
                if required and value != state["current_height"]:
                    raise ValueError
        return dict(sample, state=label(role["state"]))
    if state["role"] in ("oracle", "state-validator"):
        sample.update(designation_sample(state["role"], role))
        return dict(sample, state=label(role["state"]))
    sample.update(fields(role, "signing_height committee_count validator_count",
                         "dbft_running registered committee validator_for_next_block"))
    if state["role"] in ("candidate", "consensus"):
        if "initial_sync_peers" in role or "min_sync_peers" in role:
            if (role["state"] != "waiting_for_round" or sample.get("ready") is not False
                    or sample.get("dbft_running") is not True or sample["signing_height"] is not None):
                raise ValueError
            sample.update(initial_peers(role))
    if "votes" in role:
        votes = role["votes"]
        if votes is not None and not re.fullmatch("[0-9]+", votes):
            raise ValueError
        sample["votes"] = votes
    return dict(sample, state=label(role["state"]))


def project_recovery(sample, source):
    # Process diagnostics are independent of the signing seat and vote totals.
    data = source.get("consensus_recovery")
    if data is None or sample["sample_status"] != "fresh":
        return
    state = choice(data["state"], ("starting", "healthy", "disconnected", "stalled", "unresponsive",
                                   "backoff", "restarting", "exhausted", "stopped"))
    action = choice(data.get("last_action"), (None, "retry_peers", "request_recovery",
                                             "restart_actor", "stop_unresponsive"))
    row = dict(enabled=flag(data["enabled"]), state=state, last_action=action)
    for name in ("restarts", "recovery_requests", "peer_retries"):
        row[name] = unsigned(data[name])
    for name in ("height", "heartbeat_age_ms", "height_age_ms", "retry_in_ms"):
        value = data.get(name)
        row[name] = None if value is None else unsigned(value, 32 if name == "height" else 64)
    if state == "healthy" and None in (row["heartbeat_age_ms"], row["height"], row["height_age_ms"]):
        raise ValueError
    sample["consensus_recovery"] = row


def sample_status(state, now):
    # Agent calls sample independently. Include time spent waiting for other
    # calls after this health observation, even if the chain did not advance.
    status = label(state["sample_status"])
    if status != "fresh":
        return status
    observed, age = state.get("observed_at_unix_ms"), state.get("sample_age_ms")
    if observed is None or age is None:
        return "unavailable"
    if any(type(n) is not int or n < 0 for n in (observed, age)):
        raise ValueError
    if now < observed:
        return "clock_changed"
    return "stale" if age + now - observed > MAX_AGE_MS else "fresh"


def round_stale(progress, observed, now):
    # The actor and health sampler publish independently. Older nodes only
    # report the health age, so keep their original server-side round check.
    age = progress.get("sample_age_ms") if progress else None
    return age is not None and age + now - observed > MAX_AGE_MS


def role_identity(sample):
    # Peer samples, in-flight work and vote counters can change at a fixed tip.
    if sample is None:
        return None
    status = {key: value for key, value in sample.items()
              if key not in ("oracle", "voting", "initial_sync_peers", "min_sync_peers")}
    voting = sample.get("voting", {})
    return status, tuple(voting.get(key) for key in VOTING_FLAGS)


def expire_samples(out, now, clock_changed):
    previous = None
    for name in ("node", "consensus"):
        sample = out.get(name)
        if not sample or sample["sample_status"] != "fresh":
            continue
        sample["sample_status"] = sample_status(sample, now)
        observed = sample.get("observed_at_unix_ms")
        if clock_changed or (observed is not None and
                             not (previous or 0) <= observed <= out["observed_at_unix_ms"]):
            sample["sample_status"] = "clock_changed"
        previous = observed
        if sample["sample_status"] != "fresh":
            sample["role_status"] = None
            sample.pop("indexers", None)
            sample.pop("consensus_recovery", None)
            sample.pop("block_vm_activity", None)
            for pool in WORKER_POOLS:
                sample.pop(pool, None)
            if name == "consensus":
                sample.update(round=None, dbft_state="unavailable")
            issue = name + "_sample"
            if issue not in out["uncertain"]:
                out["uncertain"].append(issue)
        elif name == "consensus" and round_stale(sample["round"], observed, now):
            sample["round"] = None
            out["uncertain"].append("round_stale")
        recovery = sample.get("consensus_recovery")
        # A late reply can no longer establish a healthy heartbeat. Preserve
        # the overdue heartbeat reported by a worker already marked unresponsive.
        if (recovery and recovery["state"] == "healthy"
                and recovery["heartbeat_age_ms"] + now - observed > MAX_AGE_MS):
            sample.pop("consensus_recovery")
            if "recovery_sample" not in out["uncertain"]:
                out["uncertain"].append("recovery_sample")
    if "integrations" in out:
        expire_readiness(out, now, clock_changed)
    node, second = out.get("node"), out.get("consensus")
    progress = (node or {}).get("sync_progress")
    if progress is not None:
        # Preserve the last counters even when the live rate can no longer be used.
        stamp = progress["updated_at_unix"]
        stale = stamp > out["observed_at_unix_ms"] // 1000 or now // 1000 - stamp > MAX_AGE_MS // 1000
        progress["stale"] = stale or node["sample_status"] != "fresh"
        if progress["stale"]:
            progress.update(rate_per_second=None, eta_seconds=None)
            if node["sample_status"] == "fresh":
                out["uncertain"].append("sync_progress_sample")
    # A delayed response can expire the observation that explained this wait.
    for sample in (node, second):
        if (sample and sample.get("reason") == "initial_sync_peers"
                and "initial_sync_peers" not in (sample.get("role_status") or {})):
            sample["reason"] = None
    # The actor can start signing between two reads of the same committed H.
    if (node and second and second["same_tip"]
            and node["sample_status"] == second["sample_status"] == "fresh"
            and (node["role"] != second["role"]
                 or role_identity(node["role_status"]) != role_identity(second["role_status"]))):
        out["uncertain"].append("role_changed")


def round_observation(progress, h):
    if not isinstance(progress, dict):
        raise ValueError
    sample = fields(
        progress, "height view primary seat observed_seats quorum preparations commits sample_age_ms "
        "height_commits change_view_votes requested_view missing_transactions",
        "waiting_for_view proposal_received proposal_rejected block_assembled",
    )
    if (not sample["quorum"] or type(h) is not int or not 0 <= h < 2**32 - 1
            or sample["height"] != h + 1):
        raise MonitorError("round_mismatch")
    return sample


def consensus_sample(state, magic, tip, uncertain):
    h = height(state, magic)
    block = full_hash(state["tip_hash"])
    same_tip = (h, block) == tip
    role = role_sample(state) if same_tip else None
    progress = state["consensus"]
    if (not same_tip or state["sample_status"] != "fresh" or state["fast_sync"]
            or state["header_lag"] or state["dbft_state"] == "unavailable"):
        uncertain.append("consensus_sample")
        progress = None
    elif progress is not None:
        progress = round_observation(progress, h)
        if state["dbft_state"] != "validating":
            raise MonitorError("round_mismatch")
        if state["role"] in ("candidate", "consensus"):
            if (not role or role.get("state") != "validating" or role.get("ready") is not True
                    or role.get("signing_height") != h + 1):
                raise MonitorError("round_mismatch")
    elif state["dbft_state"] == "validating":
        uncertain.append("round_unavailable")
    sample = {**fields(state, "observed_at_unix_ms sample_age_ms"),
              "current_height": h, "tip_hash": block, "same_tip": same_tip,
              "role": label(state["role"]), "role_status": role,
              "sample_status": label(state["sample_status"]), "reason": label(state["reason"]),
              "dbft_state": label(state["dbft_state"]), "round": progress}
    if same_tip:
        project_recovery(sample, state)
    return sample


def supervisor_fresh(report, started_ms, received_ms, now_ms, *, allow_legacy=False):
    """Apply the shared devnet and NeoFS supervisor lifetime at output time."""
    ordered = started_ms <= received_ms <= now_ms
    now = now_ms // 1000
    # Before publishing a lifetime, NeoFS only reported its server-side stale flag.
    if (allow_legacy and "updated_at_unix" not in report and "fresh_for_secs" not in report
            and report["stale"] is False and ordered):
        return True
    # The supervisor includes the entire threshold second. Its remaining life
    # must correspond to a sample evaluated within the first request.
    updated = report.get("updated_at_unix") or 0
    expires = updated + SNAPSHOT_STALE_AFTER_SECS + 1
    reported = expires - (report.get("fresh_for_secs") or 0)
    if (report["stale"] is False and updated and expires > now and ordered
            and max(updated, started_ms // 1000) <= reported <= received_ms // 1000):
        report["fresh_for_secs"] = expires - now
        return True
    report.update(stale=True, ready=False, fresh_for_secs=0)
    return False


def devnet_snapshot(agent, args, expected):
    started = time.time_ns() // 1_000_000
    data = agent.read(DEVNET)
    received = time.time_ns() // 1_000_000
    magic = network_magic(data, expected)
    report = fields(
        data, "revision height running validating quorum quorum_eligible common_height "
        "block_time_ms observed_block_time_ms updated_at_unix fresh_for_secs",
        "ready busy stale consistent",
    )
    nodes = data["nodes"]
    if not isinstance(nodes, list) or len(nodes) not in (1, 4, 7):
        raise ValueError
    if report["quorum"] != len(nodes) - (len(nodes) - 1) // 3:
        raise ValueError
    uncertain = []
    if report["stale"] is not False or report.get("busy") is True:
        uncertain.append("network_sample")
    if data.get("common_hash") is not None:
        report["common_hash"] = full_hash(data["common_hash"])
    report["nodes"] = []
    for index, member in enumerate(nodes, start=1):
        node = fields(member, "id height headers header_lag peers",
                      "running failed healthy validating quorum_eligible dbft_running")
        if node["id"] != index:
            raise ValueError
        node["sample_status"] = label(member["sample_status"])
        if member.get("mempool") is not None:
            node["mempool"] = fields(member["mempool"], "verified unverified capacity")
        if args.consensus:
            node["round"] = None
            # The supervisor can report a fresh round on an unready node.
            # Fall back to validating only if the dBFT flag is absent.
            dbft_running = node.get("dbft_running", node.get("validating"))
            if (not uncertain and node["sample_status"] == "fresh" and node["running"]
                    and dbft_running is True):
                if member.get("consensus") is not None:
                    node["round"] = round_observation(member["consensus"], node["height"])
                if member.get("initial_sync") is not None:
                    # A member waiting for peers has no active H+1 round. Its
                    # peer_count and the network quorum are different samples.
                    if (node["round"] is not None or node["dbft_running"] is not True
                            or node["validating"] is not False or node["healthy"] is not False
                            or node["quorum_eligible"] is not False or node["header_lag"] != 0
                            or node["headers"] != node["height"]
                            or unsigned(node["height"], 32) == 2**32 - 1):
                        raise ValueError
                    node["initial_sync"] = initial_peers(member["initial_sync"], timed=True)
        report["nodes"].append(node)
    out = {"ok": True, "network_magic": magic, "devnet": report, "uncertain": uncertain}
    if args.tx:
        tx_hash = args.tx[0]
        data = agent.read(TRANSACTION, tx_hash=tx_hash)
        tip = height(data, magic)
        if data["not_found_scope"] != "selected_member":
            raise ValueError
        row = transaction_row(data, tx_hash, magic, tip, {"mempool", "not_found"})
        out["transaction"] = dict(row, current_height=tip, tip_hash=full_hash(data["tip_hash"]),
                                  not_found_scope="selected_member")
    now = time.time_ns() // 1_000_000
    out["observed_at_unix_ms"] = now
    if not supervisor_fresh(report, started, received, now):
        if not uncertain:
            uncertain.append("network_sample")
        if args.consensus:
            for node in report["nodes"]:
                node["round"] = None
                node.pop("initial_sync", None)
    elif args.consensus:
        # The supervisor has already accounted for collection and caching.
        # Add only our local wait, including any subsequent transaction read.
        waited = now - received
        for node in report["nodes"]:
            gate = node.get("initial_sync")
            if gate is not None:
                # Include the status request as well as the transaction lookup.
                gate["sample_age_ms"] += now - started
                if gate["sample_age_ms"] > MAX_AGE_MS:
                    del node["initial_sync"]
                    if "initial_sync_stale" not in uncertain:
                        uncertain.append("initial_sync_stale")
            progress = node["round"]
            if progress is None:
                continue
            age = progress.get("sample_age_ms")
            if waited > MAX_AGE_MS or round_stale(progress, received, now):
                node["round"] = None
                if "round_stale" not in uncertain:
                    uncertain.append("round_stale")
            elif age is not None:
                progress["sample_age_ms"] = age + waited
    if out.get("transaction", {}).get("execution_evidence") in REVIEW_EVIDENCE:
        uncertain.append("transaction_evidence")
    return out


def neofs_snapshot(agent):
    started = time.time_ns() // 1_000_000
    data = agent.read(NEOFS)
    received = time.time_ns() // 1_000_000
    report = fields(
        data, "updated_at_unix fresh_for_secs epoch network_epoch netmap_epoch netmap_version "
        "health_code shards read_only_shards capacity_bytes payload_bytes physical_objects "
        "root_objects put_requests put_successes get_requests get_successes",
        "ready stale process_running service_ready metrics_available netmap_online",
    )
    membership = data["netmap_status"]
    if membership not in ("online", "offline", "not_listed", "maintenance", "unknown"):
        raise ValueError
    if report["ready"] and (report.get("service_ready") is not True
                            or report.get("netmap_online") is not True or membership != "online"):
        raise ValueError
    report["netmap_status"] = membership
    uncertain = []
    now = time.time_ns() // 1_000_000
    if not supervisor_fresh(report, started, received, now, allow_legacy=True):
        uncertain.append("storage_sample")
    if membership == "unknown":
        uncertain.append("netmap_membership")
    return {"ok": True, "network_magic": None, "neofs": report, "uncertain": uncertain,
            "observed_at_unix_ms": now}


def snapshot(agent, args, expected):
    if args.devnet:
        return devnet_snapshot(agent, args, expected)
    if args.neofs:
        return neofs_snapshot(agent)
    data = agent.read(NODE)
    # Track the clock at each read boundary. A later backwards step must
    # not make an earlier observation current again.
    ticks = [time.time_ns() // 1_000_000]
    start_ns = time.monotonic_ns()
    h = height(data, expected)  # Check before sending any transaction hashes.
    magic = data["network_magic"]
    tip = full_hash(data["tip_hash"])
    if data["block_count"] != h + 1:
        raise ValueError
    uncertain = []
    node = fields(
        data, "current_height block_count header_height header_lag peer_count observed_at_unix_ms sample_age_ms "
        "block_age_secs mempool_verified mempool_unverified mempool_capacity state_validated_root_index",
        "fast_sync draining shutting_down fatal_error readiness_paused",
    )
    node.update(tip_hash=tip, sample_status=label(data["sample_status"]), role=label(data["role"]),
                reason=label(data["reason"]), role_status=role_sample(data))
    if "snapshot_history" in data:
        node["snapshot_history"] = snapshot_history(data["snapshot_history"], magic, h, tip)
    if "sync_progress" in data:
        node["sync_progress"] = sync_progress(data["sync_progress"], magic, h)
    project_recovery(node, data)
    if node["role"] in INDEX_ROLES and node["role_status"] and data.get("indexers") is not None:
        node["indexers"] = indexer_sample(data["indexers"], node["role_status"])
    if "local_rebroadcast" in data:
        node["local_rebroadcast"] = local_rebroadcast(data["local_rebroadcast"])
    if data["sample_status"] != "fresh":
        uncertain.append("node_sample")
    else:
        if "block_vm_activity" in data:
            node["block_vm_activity"] = block_vm_activity(data["block_vm_activity"])
        for pool in WORKER_POOLS:
            if pool in data:
                node[pool] = worker_load(data[pool])
    out = {"ok": True, "network_magic": magic, "node": node, "uncertain": uncertain}
    if args.integrations:
        out["integrations"] = integration_sample(agent.read(INTEGRATIONS), magic, ticks[0], uncertain)
        ticks.append(time.time_ns() // 1_000_000)
    if args.consensus:
        out["consensus"] = consensus_sample(agent.read(CONSENSUS), magic, (h, tip), uncertain)
        ticks.append(time.time_ns() // 1_000_000)
    if args.tx:
        batch = transactions(agent.read(TRANSACTIONS, tx_hashes=args.tx), magic, args.tx)
        batch["same_tip"] = (batch["current_height"], batch["tip_hash"]) == (h, tip)
        if not batch["same_tip"]:
            uncertain.append("transaction_tip_changed")
        if any(row.get("execution_evidence") in REVIEW_EVIDENCE for row in batch["statuses"]):
            uncertain.append("transaction_evidence")
        out["transactions"] = batch
    elapsed_ms = (time.monotonic_ns() - start_ns) // 1_000_000
    out["observed_at_unix_ms"] = now = time.time_ns() // 1_000_000
    ticks.append(now)
    # Bound age even if wall time stood still. Keep the actual wall time in
    # the output and reject server times that lie in its future.
    changed = any(b < a for a, b in zip(ticks, ticks[1:]))
    expire_samples(out, max(now, ticks[0] + elapsed_ms), changed)
    return out


def main(argv=None):
    magic = None
    details = {}
    try:
        args = options(argv)
        client = Agent(args.port, read_token(args.token_file))
        client.read()  # Discover the protocol and require a read-only credential.
        count = 0
        while True:
            out = snapshot(client, args, magic if magic is not None else args.network_magic)
            magic = out["network_magic"]
            print(json.dumps(out, separators=(",", ":")), flush=True)
            count += 1
            if args.watch is None or count == args.count:
                return 0
            time.sleep(args.watch)
    except KeyboardInterrupt:
        return 130
    except MonitorError as exc:
        code = str(exc)
        details = exc.details
    except (OSError, http.client.HTTPException):
        code = "transport_error"
    except (AttributeError, KeyError, ValueError, TypeError, IndexError,
            OverflowError, RecursionError):
        code = "invalid_response"
    report = {"ok": False, "error": code, "observed_at_unix_ms": time.time_ns() // 1_000_000,
              "network_magic": magic, **details}
    print(json.dumps(report, separators=(",", ":")), flush=True)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
