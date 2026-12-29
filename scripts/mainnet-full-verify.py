#!/usr/bin/env python3
"""Fail-closed MainNet state-root verifier (neo-rs vs C# reference).

Compares ``getstateroot`` for EVERY height in ``[start, end]`` between the local
neo-rs node and one or more C# reference nodes (defaults to
``seed1.neo.org:10332`` .. ``seed5.neo.org:10332``).

Contract
--------
* Fail-closed: if ANY height is missing on either side, or any root differs, the
  process exits with a non-zero status (exactly ``1`` for verification failure,
  ``2`` for usage/config errors). A green run means every height in the range
  matched.
* Resumable: matched heights are recorded in a checkpoint file so an interrupted
  campaign restarts from where it stopped. Checkpointed heights are trusted and
  skipped on resume (they were proven equal); every non-checkpointed height is
  re-fetched fresh.
  The first new entry is saved immediately. Later matches are flushed on batch
  or time thresholds and on shutdown. A hard stop may recheck the last batch.
  One verifier at a time may use each checkpoint. Its sibling .lock file stays
  in place. The operating system releases the lock when the process exits.
  Choose --checkpoint for JSON or --checkpoint-db for incremental SQLite
  writes. An existing database must belong to the same RPC setup.
* Parallel + connection-reusing: heights are fetched with a bounded thread pool,
  and each worker holds ONE persistent HTTP (keep-alive) connection per endpoint.
  Opening a fresh TCP connection per request exhausts the Windows ephemeral-port
  range (WinError 10048 / TIME_WAIT), which both destroys throughput and, worse,
  surfaces as spurious "missing" roots that abort a fail-closed run. Reference
  calls are fanned out across all configured endpoints.
* Auditable: a JSON report is written to ``--report`` or, if omitted, under
  ``--report-dir`` even on verification failure.
* Sampling: ``--stride N`` checks only ``start, start+N, start+2N, ...``. A run
  with ``stride > 1`` is marked ``sampled`` in the report and NEVER emits a
  ``claimable_contiguous`` claim -- a sampled sweep proves those sampled heights
  only, not the unsampled gaps, so claiming a contiguous range would be an
  overclaim. ``claim_type`` is ``"contiguous"`` (stride 1) or ``"sampled"``.

A TEST-ONLY flag ``--force-mismatch-at`` deliberately corrupts the local root at
one height; it exists solely to prove the verifier actually fails on divergence
(guarding against an always-green false positive). It must never be used in a
claiming run.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import ipaddress
import json
import math
import os
import re
import sys
import tempfile
import threading
import time
import urllib.parse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime, timezone
from pathlib import Path
from queue import SimpleQueue

try:
    from ops_safety import _decompress_gzip_bounded, read_bounded
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from ops_safety import _decompress_gzip_bounded, read_bounded

# Synthetic marker for the negative control. The alternate handles an equal reference.
SENTINEL_ROOT = "0x" + "de" * 32

# Official N3 MainNet seeds; all serve getstateroot with identical roots.
DEFAULT_REFERENCE_SEEDS = [f"http://seed{i}.neo.org:10332" for i in range(1, 6)]


class DuplicateField(ValueError):
    """Ambiguous JSON object from an endpoint or a checkpoint."""


def unique_fields(pairs):
    """Never resolve duplicate JSON keys by trusting the last occurrence."""
    result = {}
    for key, value in pairs:
        if key in result:
            raise DuplicateField("duplicate JSON field")
        result[key] = value
    return result


def endpoint_label(url: str) -> str:
    # Keep query routing on the wire and bind resume data to it without
    # copying query values to diagnostics, checkpoints or reports.
    if "?" not in url:
        return url
    return url.partition("?")[0] + "?sha256=" + hashlib.sha256(url.encode()).hexdigest()


class PooledRpcClient:
    """JSON-RPC client with one persistent (keep-alive) connection per thread.

    A single instance is shared by all worker threads; each thread lazily opens
    its own socket. Connections are reused across calls and transparently
    re-established after any transport failure, so the client survives server
    ``Connection: close`` and transient resets without leaking sockets.
    """

    def __init__(self, url: str, timeout: float = 30.0) -> None:
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError("expected an HTTP(S) endpoint with a host")
        self.url = endpoint_label(url)
        self.scheme = parsed.scheme
        self.host = parsed.hostname
        self.port = parsed.port or (443 if self.scheme == "https" else 80)
        self.path = parsed.path or "/"
        if parsed.query:
            self.path += "?" + parsed.query
        self.timeout = timeout
        self._tls = threading.local()

    def _connection(self) -> http.client.HTTPConnection:
        conn = getattr(self._tls, "conn", None)
        if conn is None:
            if self.scheme == "https":
                conn = http.client.HTTPSConnection(
                    self.host, self.port, timeout=self.timeout
                )
            else:
                conn = http.client.HTTPConnection(
                    self.host, self.port, timeout=self.timeout
                )
            self._tls.conn = conn
        return conn

    def _drop(self) -> None:
        conn = getattr(self._tls, "conn", None)
        if conn is not None:
            try:
                conn.close()
            except Exception:  # noqa: BLE001 - best-effort close
                pass
            self._tls.conn = None

    def call(self, method: str, params: list, retries: int = 6) -> object:
        """POST a JSON-RPC request, reusing the thread's keep-alive connection."""
        body = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        ).encode("utf-8")
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json",
            "Accept-Encoding": "identity",
            "Connection": "keep-alive",
            "User-Agent": "neo-rs-mainnet-full-verify/1.1",
        }
        last_err: Exception | None = None
        for attempt in range(retries):
            try:
                conn = self._connection()
                conn.request("POST", self.path, body=body, headers=headers)
                resp = conn.getresponse()
                status = resp.status
                raw = read_bounded(resp)
                if status != 200:
                    # A connection-scoped failure: drop the socket and retry.
                    self._drop()
                    raise RuntimeError(
                        f"HTTP {status} from {self.url}: {raw[:200]!r}"
                    )
                if raw.startswith(b"\x1f\x8b"):
                    raw = _decompress_gzip_bounded(raw)
                try:
                    obj = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_fields)
                except DuplicateField as exc:
                    raise _JsonRpcError("duplicate JSON-RPC field") from exc
                if (
                    not isinstance(obj, dict)
                    or obj.get("jsonrpc") != "2.0"
                    or type(obj.get("id")) is not int
                    or obj["id"] != 1
                    or ("error" in obj) == ("result" in obj)
                ):
                    raise _JsonRpcError("unexpected JSON-RPC response envelope")
                if "error" in obj:
                    err = obj["error"]
                    code = err.get("code") if isinstance(err, dict) else None
                    if code in TRANSIENT_RPC_CODES:
                        # Server is healthy but throttling (e.g. -32001 "Too many
                        # requests"). This is NOT a missing root — retry with
                        # backoff so rate limiting never masquerades as fail-closed.
                        raise _RetryableJsonRpcError(
                            f"{method} throttled by {self.url}: {err}"
                        )
                    # The server answered; retrying a permanent error (e.g.
                    # -106 "Unknown state root") is pointless, so fail fast.
                    raise _JsonRpcError(
                        f"{method} error from {self.url}: {obj['error']}"
                    )
                return obj["result"]
            except _JsonRpcError:
                raise
            except _RetryableJsonRpcError as exc:
                last_err = exc
                time.sleep(0.5 * (attempt + 1))
            except Exception as exc:  # noqa: BLE001 - transport: fail closed, retry
                last_err = exc
                self._drop()
                time.sleep(0.4 * (attempt + 1))
        raise RuntimeError(f"{method} failed against {self.url}: {last_err}")

    def close(self) -> None:
        self._drop()


class _JsonRpcError(RuntimeError):
    """A well-formed, PERMANENT JSON-RPC error response (not a transport failure)."""


class _RetryableJsonRpcError(RuntimeError):
    """A well-formed but TRANSIENT JSON-RPC error (e.g. server-side throttling)."""


# JSON-RPC error codes that indicate a transient, server-side condition that a
# retry can clear (-32001 = "Too many requests"). These must never be recorded
# as a missing/mismatched root, or fail-closed reporting gives false negatives.
TRANSIENT_RPC_CODES = {-32001}


_ROOT_PATTERN = re.compile(r"(?:0[xX])?[0-9a-fA-F]{64}\Z")


def normalize_root(value: object) -> str:
    if not isinstance(value, str):
        raise ValueError(f"state root must be a string, got {type(value).__name__}")
    text = value.strip()
    if _ROOT_PATTERN.fullmatch(text) is None:
        raise ValueError(f"invalid state root {value!r}: expected exactly 64 hex digits")
    if text.startswith(("0x", "0X")):
        text = text[2:]
    return "0x" + text.lower()


def fetch_stateroot(client: PooledRpcClient, height: int, retries: int) -> dict:
    result = client.call("getstateroot", [height], retries=retries)
    if not isinstance(result, dict):
        raise RuntimeError(f"getstateroot({height}) returned non-object: {result!r}")
    root_value = result.get("roothash", result.get("rootHash"))
    try:
        root = normalize_root(root_value)
        if "rootHash" in result and normalize_root(result["rootHash"]) != root:
            raise ValueError("conflicting roothash and rootHash")
    except ValueError as exc:
        raise RuntimeError(f"getstateroot({height}) returned invalid root: {exc}") from exc
    index = result.get("index")
    if isinstance(index, bool) or not isinstance(index, int):
        raise RuntimeError(
            f"getstateroot({height}) returned invalid index {index!r}: expected integer"
        )
    if index != height:
        raise RuntimeError(
            f"getstateroot({height}) returned mismatched index {index}"
        )
    return {
        "height": index,
        "version": int(result.get("version", 0)),
        "roothash": root,
        "source": client.url,
    }


def _checkpoint_lock_path(path: Path) -> Path:
    return path.parent / (path.name + ".lock")


@contextmanager
def _checkpoint_writer(path: Path | None):
    if path is None:
        yield
        return
    # Lock a stable sibling from before the first read through the final flush.
    # Replacing the checkpoint or unlinking the lock file would split ownership.
    path.parent.mkdir(parents=True, exist_ok=True)
    with _checkpoint_lock_path(path).open("a+b") as guard:
        try:
            if os.name == "nt":
                import msvcrt

                guard.seek(0)
                msvcrt.locking(guard.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as exc:
            raise OSError(f"cannot lock checkpoint {path}: {exc}") from exc
        yield


def _reference_key(labels: str) -> list[str]:
    # Old labels retained the original case, default ports and empty root path.
    return sorted(canonical_rpc_url(label) for label in labels.split(","))


class Checkpoint:
    """Record of proven heights for one RPC setup. Only the coordinator writes."""

    BATCH_SIZE = 1024
    FLUSH_SECONDS = 15.0

    def __init__(
        self, path: Path, local: str, reference: str, *,
        legacy_local: str = "", legacy_reference: str = "",
    ) -> None:
        self.path = path
        self.local = local
        self.reference = reference
        self._pending = 0
        self._last_save = None
        self.heights: dict[int, str] = {}
        try:
            # An accidental flag change must not load a large database as
            # malformed JSON and overwrite it on the first successful RPC.
            with path.open("rb") as source:
                if source.read(16) == b"SQLite format 3\0":
                    raise OSError("SQLite checkpoint requires --checkpoint-db")
            data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_fields)
            if not isinstance(data, dict):
                raise ValueError("checkpoint must be a JSON object")
            previous = data.get("local")
            if not isinstance(previous, str) or (
                (not legacy_local or previous != legacy_local)
                and canonical_rpc_url(previous) != canonical_rpc_url(local)
            ):
                raise ValueError("checkpoint local endpoint differs")
            previous = data.get("reference")
            if not isinstance(previous, str):
                raise ValueError("checkpoint reference endpoints missing")
            saved = _reference_key(previous)
            if saved != _reference_key(reference) and (
                not legacy_reference or saved != _reference_key(legacy_reference)
            ):
                raise ValueError("checkpoint reference endpoints differ")
            raw_heights = data.get("heights")
            if not isinstance(raw_heights, dict):
                raise ValueError("checkpoint heights must be an object")
            count = data.get("count", len(raw_heights))  # Legacy files omit the count.
            if type(count) is not int or count != len(raw_heights):
                raise ValueError("checkpoint count disagrees with its heights")
            heights: dict[int, str] = {}
            for raw_height, raw_root in raw_heights.items():
                if not isinstance(raw_height, str) or not raw_height.isdecimal():
                    raise ValueError(f"invalid checkpoint height {raw_height!r}")
                height = int(raw_height)
                if str(height) != raw_height or height > 0xFFFF_FFFF:
                    raise ValueError(f"invalid checkpoint height {raw_height!r}")
                heights[height] = normalize_root(raw_root)
            self.heights = heights
        except FileNotFoundError:
            return
        except (ValueError, TypeError) as exc:
            print(f"ignoring invalid checkpoint {path}: {exc}", file=sys.stderr)

    def add(self, height: int, root: str, *, batch: bool = False) -> None:
        self.heights[height] = root
        self._pending += 1
        if (
            not batch
            or self._last_save is None
            or self._pending >= self.BATCH_SIZE
            or time.monotonic() - self._last_save >= self.FLUSH_SECONDS
        ):
            self.flush()

    def flush(self) -> None:
        if not self._pending:
            return
        self.path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "updated_at": datetime.now(timezone.utc).isoformat(),
            "local": self.local,
            "reference": self.reference,
            "count": len(self.heights),
            "heights": {str(k): v for k, v in sorted(self.heights.items())},
        }
        out = tempfile.NamedTemporaryFile(
            dir=self.path.parent, mode="w", encoding="utf-8", delete=False
        )
        tmp = Path(out.name)
        try:
            with out:
                json.dump(payload, out)
            tmp.replace(self.path)
        finally:
            tmp.unlink(missing_ok=True)
        self._pending = 0
        self._last_save = time.monotonic()


class DatabaseCheckpoint:
    """Versioned SQLite checkpoint with one row per successful comparison."""

    # Validate the schema before relying on quick_check to verify every row's
    # constraints, including heights outside the current sample. A 32-byte
    # BLOB is the lossless binary form of a normalized state root.
    SCHEMA = (
        "CREATE TABLE matches (height INTEGER PRIMARY KEY CHECK(height BETWEEN 0 AND 4294967295), "
        "root BLOB NOT NULL CHECK(typeof(root)='blob' AND length(root)=32))",
        "CREATE TABLE metadata (id INTEGER PRIMARY KEY CHECK(id=1), version INTEGER NOT NULL, "
        "local TEXT NOT NULL, reference TEXT NOT NULL, count INTEGER NOT NULL)",
    )

    @classmethod
    @contextmanager
    def open(cls, path, local, reference):
        try:
            import sqlite3
        except ImportError as exc:
            raise OSError("--checkpoint-db requires Python sqlite3") from exc
        create = not path.exists()
        try:
            with closing(sqlite3.connect(path)) as db:
                yield cls(db, local, reference, create)
        except sqlite3.Error as exc:
            raise OSError(f"checkpoint database error: {exc}") from exc

    def __init__(self, db, local, reference, create):
        self.db = db
        self.pending = []
        self.last_save = None
        if create:
            with db:
                db.execute("BEGIN IMMEDIATE")
                for statement in self.SCHEMA:
                    db.execute(statement)
                db.execute("INSERT INTO metadata VALUES (1, 1, ?, ?, 0)", (local, reference))
            return

        schema = db.execute("SELECT sql FROM sqlite_master ORDER BY name LIMIT 3")
        if tuple(row[0] for row in schema) != self.SCHEMA:
            raise OSError("invalid checkpoint database schema")
        metadata = db.execute("SELECT id, version, local, reference, count FROM metadata LIMIT 2")
        row = metadata.fetchone()
        if not row or metadata.fetchone() or row[:4] != (1, 1, local, reference):
            raise OSError("checkpoint database version or RPC endpoints differ")
        if (db.execute("PRAGMA quick_check(1)").fetchone() != ("ok",)
                or row[4] != db.execute("SELECT count(*) FROM matches").fetchone()[0]):
            raise OSError("checkpoint database integrity or count check failed")

    def plan(self, heights: range, forced: int | None):
        # Only one height can fit a stride larger than the u32 domain. Clamp
        # the SQL operand to avoid overflowing SQLite's signed integer binding.
        def saved(selection, part):
            return self.db.execute(
                f"SELECT {selection} FROM matches WHERE height BETWEEN ? AND ? "
                "AND (height - ?) % ? = 0 AND height != ?",
                (part[0], part[-1], part[0], min(part.step, 2**32), -1 if forced is None else forced),
            )

        resumed, = saved("count(*)", heights).fetchone()
        if not resumed:
            return 0, heights
        if resumed == len(heights):
            return resumed, ()

        def missing():
            # Finish each bounded SELECT before yielding to the writer. Batches
            # committed during the run cannot change any later window.
            for offset in range(0, len(heights), 4096):
                part = heights[offset:offset + 4096]
                known = {row[0] for row in saved("height", part)}
                yield from (h for h in part if h not in known)

        return resumed, missing()

    def add(self, height: int, root: str, *, batch: bool = False) -> None:
        self.pending.append((height, bytes.fromhex(normalize_root(root)[2:])))
        if (not batch or self.last_save is None or len(self.pending) >= Checkpoint.BATCH_SIZE
                or time.monotonic() - self.last_save >= Checkpoint.FLUSH_SECONDS):
            self.flush()

    def flush(self) -> None:
        if not self.pending:
            return
        with self.db:
            self.db.executemany("INSERT INTO matches VALUES (?, ?)", self.pending)
            self.db.execute("UPDATE metadata SET count=count+?", (len(self.pending),))
        self.pending.clear()
        self.last_save = time.monotonic()


def _verify_height(
    height: int,
    local_client: PooledRpcClient,
    ref_clients: list[PooledRpcClient],
    retries: int,
    force_mismatch_at: int | None,
) -> dict:
    """Return a per-height result. Never raises; encodes failures explicitly."""
    row: dict = {"height": height}
    # Deterministic primary endpoint (fan-out), then fall back to the other
    # reference endpoints so one flaky seed cannot produce a false "missing
    # reference" that needlessly fails a fail-closed run.
    n = len(ref_clients)
    start_idx = height % n
    ref_err: Exception | None = None
    for off in range(n):
        ref_client = ref_clients[(start_idx + off) % n]
        try:
            ref = fetch_stateroot(ref_client, height, retries)
            row["reference"] = ref["roothash"]
            row["reference_source"] = ref_client.url
            ref_err = None
            break
        except Exception as exc:  # noqa: BLE001
            ref_err = exc
    if ref_err is not None:
        row["status"] = "missing_reference"
        row["error"] = str(ref_err)
        return row
    try:
        loc = fetch_stateroot(local_client, height, retries)
        row["local"] = loc["roothash"]
    except Exception as exc:  # noqa: BLE001
        row["status"] = "missing_local"
        row["error"] = str(exc)
        return row

    if force_mismatch_at is not None and height == force_mismatch_at:
        row["local"] = SENTINEL_ROOT if row["reference"] != SENTINEL_ROOT else "0x" + "00" * 32
        row["injected"] = True

    row["status"] = "match" if row["local"] == row["reference"] else "mismatch"
    return row


def _parse_reference_urls(raw: list[str] | None) -> list[str]:
    """Accept repeated flags and/or comma-separated lists; default to all seeds."""
    if raw is None:
        return list(DEFAULT_REFERENCE_SEEDS)
    urls: list[str] = []
    for item in raw:
        urls.extend(part.strip() for part in item.split(",") if part.strip())
    if not urls:
        raise ValueError("explicit --reference list is empty")
    return urls


def canonical_rpc_url(url: str, *, normalize_ipv6: bool = True) -> str:
    parsed = urllib.parse.urlsplit(url.strip())
    if parsed.scheme.lower() not in ("http", "https") or not parsed.hostname:
        raise ValueError("expected an HTTP(S) endpoint with a host")
    if parsed.username is not None or parsed.fragment or parsed.port == 0:
        raise ValueError("RPC URL cannot contain user info, a fragment, or port zero")
    host = parsed.hostname.lower()
    if ":" in host:
        address = ipaddress.IPv6Address(host)
        # Python versions differ in how they format IPv4-mapped IPv6 addresses.
        if normalize_ipv6:
            if address.ipv4_mapped and "%" not in host:
                host = f"::ffff:{address.ipv4_mapped}"
            else:
                host = str(address)
        host = f"[{host}]"
    default = 443 if parsed.scheme == "https" else 80
    port = f":{parsed.port}" if parsed.port not in (None, default) else ""
    return urllib.parse.urlunsplit(
        (parsed.scheme.lower(), f"{host}{port}", parsed.path or "/", parsed.query, "")
    )


def _comparison_key(url: str) -> tuple:
    # Reject ambiguous loopback comparisons without DNS. Do not merge these
    # hosts for checkpoints or change the actual destination of any request.
    parsed = urllib.parse.urlsplit(url)
    host = parsed.hostname
    if host in {"localhost", "localhost.", "127.0.0.1", "::1", "::ffff:127.0.0.1"}:
        host = "localhost"
    return parsed.scheme, host, parsed.port, parsed.path, parsed.query


def _verification_rows(pool, heights, local, references, args):
    """At most a small window of calls wait for workers or the coordinator."""
    # Queue completions once instead of re-scanning every outstanding future.
    ready = SimpleQueue()
    window = max(128, 2 * args.parallel)
    heights = iter(heights)
    pending = set()
    try:
        while True:
            while len(pending) < window:
                height = next(heights, None)
                if height is None:
                    break
                future = pool.submit(
                    _verify_height, height, local, references, args.retries, args.force_mismatch_at
                )
                pending.add(future)
                future.add_done_callback(ready.put)
            if not pending:
                return
            completed = ready.get()
            pending.remove(completed)
            yield completed.result()
    finally:
        for future in pending:
            future.cancel()


def run(args: argparse.Namespace) -> int:
    start, end = args.start, args.end
    if not 0 <= start <= end <= 0xFFFF_FFFF:
        print("expected 0 <= start <= end <= 4294967295", file=sys.stderr)
        return 2
    if args.parallel < 1 or args.retries < 1 or args.progress_every < 0:
        print("parallel and retries must be positive, progress-every nonnegative", file=sys.stderr)
        return 2
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        print("timeout must be positive and finite", file=sys.stderr)
        return 2
    if args.stride < 1:
        print("--stride must be >= 1", file=sys.stderr)
        return 2

    stride = args.stride

    # A forced mismatch must land on a sampled height; otherwise the negative
    # control would silently no-op and we could ship an always-green verifier.
    if args.force_mismatch_at is not None:
        fm = args.force_mismatch_at
        if fm < start or fm > end or (fm - start) % stride != 0:
            print(
                f"--force-mismatch-at {fm} is not a sampled height for "
                f"[{start}, {end}] (stride {stride}); refusing to run",
                file=sys.stderr,
            )
            return 2

    try:
        local_url = canonical_rpc_url(args.local)
        supplied = _parse_reference_urls(args.reference)
        reference_urls = [canonical_rpc_url(url) for url in supplied]
        if _comparison_key(local_url) in {_comparison_key(url) for url in reference_urls}:
            raise ValueError("the local node cannot be its own reference")
    except ValueError as exc:
        print(f"invalid RPC url: {exc}", file=sys.stderr)
        return 2

    database = getattr(args, "checkpoint_db", None)
    if database is not None and (not database or args.checkpoint is not None):
        print("expected a single nonempty --checkpoint-db path", file=sys.stderr)
        return 2
    resume = Path(args.checkpoint) if args.checkpoint else None
    try:
        if database is not None:
            resume = Path(database).resolve()
        if resume is not None and (args.report or database is not None):
            report = Path(args.report or args.report_dir)
            target = report.resolve()
            reserved_paths = [resume, _checkpoint_lock_path(resume)]
            if database is not None:
                reserved_paths.extend(Path(str(resume) + s) for s in ("-journal", "-wal", "-shm"))
            for reserved in reserved_paths:
                if target == reserved.resolve() or (
                    report.exists() and reserved.exists() and report.samefile(reserved)
                ):
                    if database is not None:
                        print("report destination conflicts with checkpoint database files", file=sys.stderr)
                    else:
                        print("--report conflicts with the checkpoint or its lock", file=sys.stderr)
                    return 2
        with _checkpoint_writer(resume), ExitStack() as resources:
            # Earlier query digests used the caller's original URL spelling.
            legacy = ",".join(sorted(endpoint_label(url) for url in supplied))
            return _compare(args, local_url, reference_urls, resume, legacy, resources)
    except OSError as exc:
        print(f"verification I/O error: {exc}", file=sys.stderr)
        return 1


def _compare(args, local_url, reference_urls, resume, legacy_reference, resources):
    start, end, stride = args.start, args.end, args.stride
    sampled = stride > 1
    span = end - start + 1
    sample_heights = range(start, end + 1, stride)
    sample_count = len(sample_heights)
    local_label = endpoint_label(local_url)
    reference_labels = [endpoint_label(url) for url in reference_urls]
    reference_label = ",".join(sorted(reference_labels))
    checkpoint = None
    if getattr(args, "checkpoint_db", None) is not None:
        checkpoint = resources.enter_context(DatabaseCheckpoint.open(resume, local_label, reference_label))
    elif resume is not None:
        checkpoint = Checkpoint(
            resume, local_label, reference_label,
            legacy_local=endpoint_label(canonical_rpc_url(args.local, normalize_ipv6=False)),
            legacy_reference=legacy_reference,
        )
    local_client = PooledRpcClient(local_url, timeout=args.timeout)
    ref_clients = [PooledRpcClient(url, timeout=args.timeout) for url in reference_urls]

    # The range may contain millions of heights. Do not allocate a list or
    # a future per height. Previously matched heights can only be skipped if
    # they belong to this run's sample and are not the negative control.
    if isinstance(checkpoint, DatabaseCheckpoint):
        resumed, todo = checkpoint.plan(sample_heights, args.force_mismatch_at)
    else:
        known = checkpoint.heights if checkpoint else {}
        resumed = sum(h in sample_heights and h != args.force_mismatch_at for h in known)
        todo = (h for h in sample_heights if h not in known or h == args.force_mismatch_at)
    todo_count = sample_count - resumed

    print(
        f"verify plan: [{start}, {end}] stride={stride} "
        f"{'SAMPLED' if sampled else 'FULL'} span={span} sample={sample_count} "
        f"resumed={resumed} todo={todo_count} parallel={args.parallel} "
        f"references={len(ref_clients)}",
        file=sys.stderr,
    )

    matched = resumed
    mismatches: list[dict] = []
    missing_local: list[dict] = []
    missing_reference: list[dict] = []
    processed = 0
    started = time.monotonic()

    try:
        with ThreadPoolExecutor(max_workers=args.parallel) as pool:
            for row in _verification_rows(pool, todo, local_client, ref_clients, args):
                processed += 1
                status = row["status"]
                if status == "match":
                    matched += 1
                    if checkpoint is not None:
                        checkpoint.add(row["height"], row["local"], batch=True)
                elif status == "mismatch":
                    mismatches.append(
                        {
                            "height": row["height"],
                            "local": row["local"],
                            "reference": row["reference"],
                            "reference_source": row.get("reference_source"),
                            "injected": bool(row.get("injected")),
                        }
                    )
                    print(
                        f"MISMATCH {row['height']}\tlocal={row['local']}\t"
                        f"reference={row['reference']}\t"
                        f"reference_source={row.get('reference_source')}",
                        file=sys.stderr,
                    )
                elif status == "missing_local":
                    missing_local.append({"height": row["height"], "error": row["error"]})
                    print(f"LOCAL-MISS {row['height']}\t{row['error']}", file=sys.stderr)
                elif status == "missing_reference":
                    missing_reference.append(
                        {"height": row["height"], "error": row["error"]}
                    )
                    print(f"REF-MISS {row['height']}\t{row['error']}", file=sys.stderr)

                if args.progress_every and processed % args.progress_every == 0:
                    rate = processed / max(time.monotonic() - started, 1e-9)
                    print(
                        f"progress {processed}/{todo_count} "
                        f"({rate:.1f} heights/s, matched={matched})",
                        file=sys.stderr,
                    )
    finally:
        local_client.close()
        for client in ref_clients:
            client.close()
        if checkpoint is not None:
            checkpoint.flush()

    bad = (
        {m["height"] for m in mismatches}
        | {m["height"] for m in missing_local}
        | {m["height"] for m in missing_reference}
    )

    # A contiguous claim is ONLY valid for a full (stride == 1) sweep. Under a
    # stride the gaps between sampled heights were never checked, so emitting a
    # contiguous claim would be an overclaim; we refuse to do so.
    if not sampled:
        claim_end = min(bad, default=end + 1) - 1
        claimable = (
            {"start": start, "end": claim_end} if claim_end >= start else None
        )
        passed = not bad and matched == sample_count and claim_end == end
        claim_type = "contiguous"
    else:
        claimable = None  # sampled runs make no contiguous claim
        passed = not bad and matched == sample_count
        claim_type = "sampled"

    elapsed = time.monotonic() - started
    elapsed_secs = round(elapsed, 3)
    hps = round(processed / elapsed, 2) if elapsed > 0 else 0.0
    report = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "local": local_label,
        "reference": reference_label,
        "reference_urls": reference_labels,
        "start": start,
        "end": end,
        "stride": stride,
        "sampled": sampled,
        "claim_type": claim_type,
        "span": span,
        "sample_count": sample_count,
        "total": sample_count,
        "matched": matched,
        "processed_this_run": processed,
        "resumed_from_checkpoint": resumed,
        "mismatches": mismatches,
        "missing_local": missing_local,
        "missing_reference": missing_reference,
        "claimable_contiguous": claimable,
        "forced_mismatch_at": args.force_mismatch_at,
        "passed": passed,
        "elapsed_secs": elapsed_secs,
        "heights_per_sec": hps,
    }

    if args.report:
        report_path = Path(args.report)
        report_path.parent.mkdir(parents=True, exist_ok=True)
        output = report_path.open("w", encoding="utf-8")
    else:
        directory = Path(args.report_dir)
        directory.mkdir(parents=True, exist_ok=True)
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        # A quick retry must preserve the previous result, including failures.
        output = tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=directory, delete=False,
            prefix=f"mainnet-full-verify-{start}-{end}-{stamp}-", suffix=".json",
        )
        report_path = directory / Path(output.name).name
    with output:
        report["report_path"] = str(report_path)
        json.dump(report, output, indent=2)
        output.write("\n")
    print(f"Report -> {report_path}")

    if not passed:
        scope = "sampled set" if sampled else "full range"
        print(
            f"FAIL: state-root verification not proven for the {scope} "
            f"(matched={matched}, mismatches={len(mismatches)}, "
            f"missing_local={len(missing_local)}, "
            f"missing_reference={len(missing_reference)})",
            file=sys.stderr,
        )
        if report["claimable_contiguous"]:
            c = report["claimable_contiguous"]
            print(
                f"Partial claimable contiguous only: [{c['start']}, {c['end']}]",
                file=sys.stderr,
            )
        return 1

    if sampled:
        print(
            f"PASS (SAMPLED stride={stride}): {matched}/{sample_count} sampled "
            f"heights in [{start}, {end}] matched C# state roots "
            f"({hps} heights/s, {elapsed_secs}s). NOT a contiguous proof: the "
            f"{span - sample_count} unsampled heights were not checked."
        )
    else:
        print(
            f"PASS: contiguous [{start}, {end}] matched C# state roots "
            f"({matched} heights, {hps} heights/s, {elapsed_secs}s)"
        )
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local", required=True, help="local neo-rs RPC URL")
    parser.add_argument(
        "--reference",
        action="append",
        default=None,
        help=(
            "C# reference RPC URL(s). Repeatable and/or comma-separated. "
            "Defaults to seed1..seed5.neo.org:10332 (kept-alive fan-out)."
        ),
    )
    parser.add_argument("--start", type=int, default=0)
    parser.add_argument("--end", type=int, required=True)
    parser.add_argument(
        "--stride",
        type=int,
        default=1,
        help=(
            "sample every Nth height (start, start+N, start+2N, ...). Default 1 "
            "= every height. stride>1 marks the run SAMPLED and disables any "
            "contiguous claim in the report."
        ),
    )
    parser.add_argument(
        "--parallel",
        type=int,
        default=64,
        help="worker threads sharing a bounded work queue, with keep-alive per thread",
    )
    parser.add_argument("--timeout", type=float, default=30.0, help="per-call timeout (s)")
    parser.add_argument(
        "--retries", type=int, default=6, help="maximum attempts per RPC call, including the first"
    )
    checkpoints = parser.add_mutually_exclusive_group()
    checkpoints.add_argument(
        "--checkpoint",
        default=None,
        help="path to resumable checkpoint JSON",
    )
    checkpoints.add_argument(
        "--checkpoint-db",
        metavar="FILE",
        help="incremental SQLite checkpoint for large runs (new file or matching database)",
    )
    parser.add_argument("--report-dir", default="outputs", help="where to write the report")
    parser.add_argument("--report", default=None, help="explicit report file, overrides --report-dir")
    parser.add_argument(
        "--progress-every", type=int, default=500, help="progress log interval (heights)"
    )
    parser.add_argument(
        "--force-mismatch-at",
        type=int,
        default=None,
        help=(
            "TEST ONLY: corrupt the local root at this height to prove "
            "fail-closed. Under --stride it must be a sampled height, else the "
            "run exits 2 (so the negative control can never silently no-op)."
        ),
    )
    return parser


def main() -> int:
    return run(build_parser().parse_args())


if __name__ == "__main__":
    sys.exit(main())
