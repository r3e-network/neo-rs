#!/usr/bin/env python3
"""Download the full C# reference state-root set for a height range into a
resumable, crash-safe JSONL file, then prove the file is COMPLETE.

This is the production downloader used to pre-fetch every reference state root in
``[--start, --end]`` so the importer can validate each height in-import against a
complete file.  It is a NEW script and deliberately does not touch
``scripts/download_stateroots.py`` (which may be running concurrently).

Design highlights
-----------------
* **Keep-alive client.**  One persistent ``http.client.HTTPConnection`` per worker
  thread (not one connection per request).  This avoids the Windows
  ephemeral-port / TIME_WAIT exhaustion that turns the old urllib client into a
  throughput collapse and a fail-closed abort source.
* **Multi-endpoint fan-out.**  Heights are served by a pool of workers spread over
  several endpoints (default seed1..seed5.neo.org:10332), with a hard per-endpoint
  worker cap, so no single endpoint is over-driven.
* **Resumable + crash-safe.**  Append-only JSONL, one record per line, written
  with a single ``os.write`` behind a lock (no interleaved partial lines).  On
  startup the existing file is scanned and already-present heights are skipped.
* **Never silently drop a height.**  A height that still fails after all retries is
  recorded in a sidecar failure file (``<output>.failed.jsonl``) *and* is simply
  absent from the main file, so the completeness gate fails — it is never masked.
* **Completeness gate.**  ``--verify-only`` asserts the file contains exactly one
  well-formed record for every height in the range (contiguous, no duplicates,
  ``roothash`` == ``0x`` + 64 hex).  It can be re-run at any time.

Output format (exactly what ``neo::state_service`` reads):
    {"height": <int>, "roothash": "0x<64 hex>"}

Exit codes: 0 = success / gate passed; 1 = gate failed or fetch incomplete;
2 = usage error.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import closing
from pathlib import Path
from typing import NamedTuple
from urllib.parse import urlsplit

DEFAULT_SEEDS = [
    "seed1.neo.org",
    "seed2.neo.org",
    "seed3.neo.org",
    "seed4.neo.org",
    "seed5.neo.org",
]
DEFAULT_PORT = 10332
DEFAULT_OUTPUT = "data/reference_stateroots.jsonl"
DEFAULT_START = 0
DEFAULT_END = 13141250  # inclusive -> 13,141,251 heights
DEFAULT_WORKERS_PER_SEED = 16

ROOT_RE = re.compile(r"0[xX][0-9a-fA-F]{64}")
MAX_LINE_BYTES = 64 * 1024  # tools/state-root-diff/sweep/reference.rs


def _unique_fields(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON field")
    return result


def _invalid_constant(value):
    raise ValueError(f"invalid JSON constant {value}")


_JSON = json.JSONDecoder(
    object_pairs_hook=_unique_fields,
    parse_constant=_invalid_constant,
    # serde_json reads -0 as a float, not a valid u32 genesis height.
    parse_int=lambda value: -0.0 if value == "-0" else int(value),
)


def _rpc_root(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    text = value.strip().lower()
    if not text.startswith("0x"):
        text = "0x" + text
    return text if ROOT_RE.fullmatch(text) else None


class Endpoint(NamedTuple):
    scheme: str
    host: str
    port: int
    target: str


# --------------------------------------------------------------------------- #
# Endpoint client
# --------------------------------------------------------------------------- #
class SeedClient:
    """A single persistent keep-alive JSON-RPC connection to one endpoint.

    The connection is created lazily and reused across calls.  A caller that
    catches a transport error should call :meth:`close` before the next call so a
    possibly-poisoned keep-alive connection is replaced.
    """

    def __init__(self, host: str, port: int, timeout: float, *,
                 scheme: str = "http", target: str = "/") -> None:
        self.host = host
        self.port = port
        self.scheme = scheme
        self.target = target
        self.timeout = timeout
        self._conn: http.client.HTTPConnection | None = None

    def _connect(self) -> None:
        self.close()
        connection = http.client.HTTPSConnection if self.scheme == "https" else http.client.HTTPConnection
        self._conn = connection(self.host, self.port, timeout=self.timeout)

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except Exception:  # noqa: BLE001 - best-effort cleanup
                pass
            self._conn = None

    def get_stateroot(self, height: int) -> str:
        """Fetch ``getstateroot(height)``; return a normalised ``0x``-root string.

        Raises on any transport error, JSON-RPC error, or malformed root so the
        caller can retry.
        """
        if self._conn is None:
            self._connect()
        payload = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "method": "getstateroot", "params": [height]}
        ).encode("utf-8")
        assert self._conn is not None
        self._conn.request(
            "POST",
            self.target,
            body=payload,
            headers={
                "Content-Type": "application/json",
                "Accept": "application/json",
                "Accept-Encoding": "identity",
                "User-Agent": "neo-rs-download-reference-roots/1.0",
            },
        )
        resp = self._conn.getresponse()
        raw = resp.read()  # read fully so the connection can be reused
        if resp.status != 200:
            raise RuntimeError(f"http_{resp.status}")
        data = _JSON.decode(raw.decode("utf-8"))
        if (not isinstance(data, dict) or data.get("jsonrpc") != "2.0"
                or type(data.get("id")) is not int or data["id"] != 1
                or ("error" in data) == ("result" in data)):
            raise RuntimeError("unexpected JSON-RPC response envelope")
        if "error" in data:
            error = data["error"]
            code = error.get("code") if isinstance(error, dict) else None
            raise RuntimeError(f"RPC error {code}" if type(code) is int else "RPC error")
        result = data.get("result")
        if (not isinstance(result, dict) or type(result.get("index")) is not int
                or result["index"] != height):
            raise RuntimeError(f"expected getstateroot index {height}")
        root = _rpc_root(result.get("roothash", result.get("rootHash")))
        if root is None:
            raise RuntimeError("malformed or missing state root")
        if "rootHash" in result and _rpc_root(result["rootHash"]) != root:
            raise RuntimeError("conflicting roothash and rootHash")
        return root


# --------------------------------------------------------------------------- #
# Append-only writers (crash-safe, single-write per line)
# --------------------------------------------------------------------------- #
class JsonlAppender:
    """Append JSONL records with atomic single-write lines and periodic fsync."""

    def __init__(self, path: str, fsync_every: int = 2000) -> None:
        self.path = path
        self.fsync_every = max(1, fsync_every)
        self._lock = threading.Lock()
        self._since_fsync = 0
        self._failed = False
        parent = os.path.dirname(os.path.abspath(path))
        if parent:
            os.makedirs(parent, exist_ok=True)
        # A complete final record may not have a newline. Separate it only
        # when actually appending, and count bytes the same way on Windows.
        self._prefix = b""
        try:
            with open(path, "rb") as existing:
                size = existing.seek(0, os.SEEK_END)
                existing.seek(max(0, size - MAX_LINE_BYTES))
                tail = existing.read()
                if tail and not tail.endswith(b"\n"):
                    if len(tail) == MAX_LINE_BYTES and b"\n" not in tail:
                        raise ValueError("no room for a newline after the last JSONL record")
                    self._prefix = b"\n"
        except FileNotFoundError:
            pass
        flags = os.O_APPEND | os.O_CREAT | os.O_WRONLY | getattr(os, "O_BINARY", 0)
        self._fd = os.open(path, flags, 0o644)

    def write(self, height: int, roothash: str) -> None:
        self.write_raw({"height": height, "roothash": roothash})

    def write_raw(self, obj: dict) -> None:
        line = (json.dumps(obj) + "\n").encode("utf-8")
        with self._lock:
            if self._failed:
                raise OSError(f"previous write failed for {self.path}")
            try:
                blob = self._prefix + line
                if os.write(self._fd, blob) != len(blob):
                    raise OSError(f"short write to {self.path}")
                self._prefix = b""
                self._since_fsync += 1
                if self._since_fsync >= self.fsync_every:
                    self._flush_locked()
            except OSError:
                self._failed = True
                raise

    def _flush_locked(self) -> None:
        os.fsync(self._fd)
        self._since_fsync = 0

    def flush(self) -> None:
        with self._lock:
            self._flush_locked()

    def close(self) -> None:
        with self._lock:
            try:
                self._flush_locked()
            finally:
                os.close(self._fd)


# --------------------------------------------------------------------------- #
# Counters / progress
# --------------------------------------------------------------------------- #
class Counters:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.ok = 0
        self.failed = 0

    def inc_ok(self) -> None:
        with self._lock:
            self.ok += 1

    def inc_failed(self) -> None:
        with self._lock:
            self.failed += 1

    def snapshot(self) -> tuple[int, int]:
        with self._lock:
            return self.ok, self.failed


# --------------------------------------------------------------------------- #
# File scanning helpers
# --------------------------------------------------------------------------- #
def _iter_valid_lines(path: str):
    """Follow the offline reader's byte limit and LF / CRLF line boundaries."""
    with open(path, "rb") as f:
        for lineno, raw in enumerate(iter(lambda: f.readline(MAX_LINE_BYTES + 1), b""), 1):
            if len(raw) > MAX_LINE_BYTES:
                raise ValueError(f"reference line {lineno} exceeds {MAX_LINE_BYTES} bytes")
            try:
                text = raw.decode("utf-8").strip()
                if not text:
                    continue
                obj = _JSON.decode(text)
            except (ValueError, RecursionError):
                obj = None
            yield lineno, obj


def load_present_bitset(path: str, start: int, end: int):
    """Scan an existing output file.

    Returns ``(bits, present, duplicates, malformed, out_of_range)`` where ``bits``
    is a bytearray bitset indexed by ``height - start``.
    """
    bits = bytearray((end - start + 8) // 8)
    rep = scan_full(path, start, end, bits=bits)
    malformed = rep["malformed_lines"] + rep["bad_roots"] + rep["missing_roots"]
    return bits, rep["present"], rep["duplicates"], malformed, rep["out_of_range"]


# Serde treats these as aliases for the two required JSONL fields. A second
# spelling in the same object makes even an otherwise valid row unusable.
_ROW_ALIASES = {"index", "blockHeight", "block_height", "root", "hash", "state_root", "stateRoot"}


def scan_full(path: str, start: int, end: int, *, bits=None):
    """Full validation scan used by the completeness gate.

    Returns a dict with counts plus up to 50 example missing/malformed/duplicate
    heights and any out-of-range heights seen.
    """
    span = end - start + 1
    present = 0
    duplicates = 0
    malformed_lines = 0
    bad_roots = 0
    missing_roots = 0
    out_of_range = 0
    dup_examples: list[int] = []
    bad_examples: list[str] = []
    oor_examples: list[int] = []

    try:
        os.stat(path)
    except FileNotFoundError:
        return {
            "exists": False,
            "present": 0,
            "duplicates": 0,
            "malformed_lines": 0,
            "bad_roots": 0,
            "missing_roots": 0,
            "out_of_range": 0,
            "missing_count": span,
            "missing_examples": list(range(start, min(start + 50, end + 1))),
            "dup_examples": [],
            "bad_examples": [],
            "oor_examples": [],
        }

    if bits is None:
        bits = bytearray((span + 7) // 8)
    for lineno, obj in _iter_valid_lines(path):
        if not isinstance(obj, dict) or not _ROW_ALIASES.isdisjoint(obj):
            malformed_lines += 1
            if len(bad_examples) < 50:
                bad_examples.append(f"line {lineno}: invalid or ambiguous JSON row")
            continue
        h = obj.get("height")
        if type(h) is not int or not 0 <= h <= 0xFFFF_FFFF:
            malformed_lines += 1
            if len(bad_examples) < 50:
                bad_examples.append(f"line {lineno}: bad height")
            continue
        root = obj.get("roothash")
        if root is None:
            missing_roots += 1
            if len(bad_examples) < 50:
                bad_examples.append(f"line {lineno}: missing roothash (h={h})")
            continue
        if (not isinstance(root, str) or not ROOT_RE.fullmatch(root)
                or "rootHash" in obj and _rpc_root(obj["rootHash"]) != root.lower()):
            bad_roots += 1
            if len(bad_examples) < 50:
                bad_examples.append(f"line {lineno}: malformed roothash (h={h})")
            continue
        if h < start or h > end:
            out_of_range += 1
            if len(oor_examples) < 50:
                oor_examples.append(h)
            continue
        i = h - start
        byte, mask = i >> 3, 1 << (i & 7)
        if bits[byte] & mask:
            duplicates += 1
            if len(dup_examples) < 50:
                dup_examples.append(h)
        else:
            bits[byte] |= mask
            present += 1

    missing_examples: list[int] = []
    missing_count = span - present
    if missing_count:
        for i in range(span):
            if not bits[i >> 3] & (1 << (i & 7)):
                missing_examples.append(start + i)
                if len(missing_examples) == min(missing_count, 50):
                    break

    return {
        "exists": True,
        "present": present,
        "duplicates": duplicates,
        "malformed_lines": malformed_lines,
        "bad_roots": bad_roots,
        "missing_roots": missing_roots,
        "out_of_range": out_of_range,
        "missing_count": missing_count,
        "missing_examples": missing_examples,
        "dup_examples": dup_examples,
        "bad_examples": bad_examples,
        "oor_examples": oor_examples,
    }


def count_failure_file(path: str) -> int:
    try:
        with open(path, "rb") as f:
            return sum(1 for raw in f if raw.strip())
    except FileNotFoundError:
        return 0


# --------------------------------------------------------------------------- #
# Completeness gate
# --------------------------------------------------------------------------- #
def run_gate(output: str, start: int, end: int, failed_path: str) -> bool:
    span = end - start + 1
    rep = scan_full(output, start, end)
    failures = count_failure_file(failed_path)

    print("\n=== COMPLETENESS GATE ===")
    print(f"output      : {output}")
    print(f"range       : [{start}, {end}]  ({span} heights)")
    print(f"file exists : {rep['exists']}")
    print(f"present     : {rep['present']}")
    print(f"missing     : {rep['missing_count']}")
    print(f"duplicates  : {rep['duplicates']}")
    print(f"malformed   : {rep['malformed_lines']} (lines) + "
          f"{rep['bad_roots']} bad-root + {rep['missing_roots']} no-root")
    print(f"out-of-range: {rep['out_of_range']}")
    print(f"failure file: {failed_path} -> {failures} recorded failures")

    if rep["missing_examples"]:
        print(f"  first missing heights: {rep['missing_examples']}")
    if rep["dup_examples"]:
        print(f"  first duplicate heights: {rep['dup_examples']}")
    if rep["bad_examples"]:
        print(f"  first malformed entries: {rep['bad_examples']}")
    if rep["oor_examples"]:
        print(f"  first out-of-range heights: {rep['oor_examples']}")

    problems = []
    if not rep["exists"]:
        problems.append("output file does not exist")
    if rep["missing_count"] != 0:
        problems.append(f"{rep['missing_count']} heights missing")
    if rep["duplicates"] != 0:
        problems.append(f"{rep['duplicates']} duplicate heights")
    if rep["malformed_lines"] or rep["bad_roots"] or rep["missing_roots"]:
        problems.append("malformed records present")
    if rep["out_of_range"] != 0:
        problems.append(f"{rep['out_of_range']} out-of-range heights")
    if rep["present"] != span:
        problems.append(f"present {rep['present']} != expected {span}")
    if failures != 0:
        problems.append(f"{failures} heights recorded as failed")

    if problems:
        print("\nGATE: FAIL")
        for p in problems:
            print(f"  - {p}")
        return False
    print("\nGATE: PASS - exactly one well-formed root for every height in range")
    return True


# --------------------------------------------------------------------------- #
# Thread-safe iterator
# --------------------------------------------------------------------------- #
class AtomicMissing:
    """Thread-safe ``next()`` over a generator of missing heights."""

    def __init__(self, start: int, end: int, bits: bytearray) -> None:
        self._lock = threading.Lock()
        self._start = start
        self._end = end
        self._bits = bits
        self._next = start

    def next(self) -> int | None:
        with self._lock:
            h = self._next
            while h <= self._end:
                i = h - self._start
                h += 1
                if not (self._bits[i >> 3] & (1 << (i & 7))):
                    self._next = h
                    return i + self._start
            self._next = h
            return None

    @property
    def remaining(self) -> int:
        with self._lock:
            h = self._next
        n = 0
        while h <= self._end:
            i = h - self._start
            if not (self._bits[i >> 3] & (1 << (i & 7))):
                n += 1
            h += 1
        return n


# --------------------------------------------------------------------------- #
# Worker
# --------------------------------------------------------------------------- #
def worker(
    endpoint: Endpoint,
    timeout: float,
    retries: int,
    backoff_base: float,
    backoff_max: float,
    source: AtomicMissing,
    counters: Counters,
    appender: JsonlAppender,
    fail_appender: JsonlAppender,
    stop_event: threading.Event,
) -> None:
    client = SeedClient(endpoint.host, endpoint.port, timeout,
                        scheme=endpoint.scheme, target=endpoint.target)
    try:
        while not stop_event.is_set():
            height = source.next()
            if height is None:
                break
            root = None
            last_err = None
            for attempt in range(retries):
                try:
                    root = client.get_stateroot(height)
                    break
                except Exception as exc:  # noqa: BLE001 - fail closed
                    last_err = exc
                    client.close()  # drop possibly-poisoned keep-alive conn
                    if attempt < retries - 1:
                        delay = min(backoff_max, backoff_base * (attempt + 1))
                        if stop_event.wait(delay):
                            return
            if root is not None:
                appender.write(height, root)
                counters.inc_ok()
            else:
                # NEVER silently drop: record the failure so the gate fails.
                fail_appender.write_raw(
                    {"height": height, "error": f"{type(last_err).__name__}: {last_err}"}
                )
                counters.inc_failed()
                print(f"  [FAIL] height {height}: {last_err}")
    finally:
        client.close()


def progress_loop(
    counters: Counters,
    already: int,
    to_do: int,
    interval: float,
    stop_event: threading.Event,
    t_start: float,
) -> None:
    while not stop_event.wait(interval):
        ok, failed = counters.snapshot()
        done = ok + failed
        elapsed = max(0.001, time.perf_counter() - t_start)
        hps = done / elapsed
        remaining = max(0, to_do - done)
        eta = remaining / hps if hps > 0 else float("inf")
        print(
            f"[progress] done={done}/{to_do} (+{already} pre-existing) "
            f"ok={ok} failed={failed} hps={hps:.1f} "
            f"ETA={_fmt_eta(eta)} elapsed={_fmt_eta(elapsed)}",
            flush=True,
        )


def _fmt_eta(seconds: float) -> str:
    if seconds == float("inf"):
        return "inf"
    seconds = int(seconds)
    h, rem = divmod(seconds, 3600)
    m, s = divmod(rem, 60)
    if h:
        return f"{h}h{m:02d}m"
    if m:
        return f"{m}m{s:02d}s"
    return f"{s}s"


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #
def parse_seeds(values: list[str], port: int) -> list[Endpoint]:
    seeds = []
    for raw in values:
        for item in raw.split(","):
            item = item.strip()
            if not item:
                continue
            explicit = "://" in item
            parsed = urlsplit(item if explicit else "//" + item)
            scheme = parsed.scheme if explicit else "http"
            if (scheme not in ("http", "https") or not parsed.hostname
                    or parsed.username is not None or "#" in item or parsed.port == 0
                    or parsed.netloc.endswith(":") or any(c.isspace() for c in item)):
                raise ValueError("expected an HTTP(S) RPC URL or host[:port]")
            default = (443 if scheme == "https" else 80) if explicit else port
            target = parsed.path or "/"
            if parsed.query:
                target += "?" + parsed.query
            seeds.append(Endpoint(scheme, parsed.hostname, parsed.port or default, target))
    if not seeds:
        raise ValueError("no seeds configured")
    return list(dict.fromkeys(seeds))


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Download + gate the C# reference state roots for a height range.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    p.add_argument("--start", type=int, default=DEFAULT_START, help="first height (inclusive)")
    p.add_argument("--end", type=int, default=DEFAULT_END, help="last height (inclusive)")
    p.add_argument("--output", default=DEFAULT_OUTPUT, help="JSONL output path")
    p.add_argument("--failed-output", default=None, help=(
        "failure log (default: <output>.failed.jsonl). Recorded failures block the gate. "
        "Keep the old log and specify a fresh path for both retry and read-only --verify-only."
    ))
    p.add_argument("--workers-per-seed", type=int, default=DEFAULT_WORKERS_PER_SEED,
                   help="worker threads per endpoint")
    p.add_argument("--seeds", action="append", default=None, help=(
        "host[:port] or HTTP(S) URL (default ports 80/443), comma list or repeated "
        "(default: seed1..seed5.neo.org)"
    ))
    p.add_argument("--port", type=int, default=DEFAULT_PORT, help="default RPC port for bare hosts")
    p.add_argument("--timeout", type=float, default=30.0, help="per-request timeout (s)")
    p.add_argument("--retries", type=int, default=6, help="attempts per height")
    p.add_argument("--backoff-base", type=float, default=0.4, help="backoff base seconds")
    p.add_argument("--backoff-max", type=float, default=3.0, help="backoff cap seconds")
    p.add_argument("--progress-interval", type=float, default=30.0, help="progress log period (s)")
    p.add_argument("--fsync-every", type=int, default=2000, help="fsync every N records")
    p.add_argument("--verify-only", action="store_true",
                   help="do not fetch; only run the completeness gate")
    return p


def _validate(args, failed_path: str) -> list[Endpoint]:
    if not 0 <= args.start <= args.end <= 0xFFFF_FFFF:
        raise ValueError("expected 0 <= start <= end <= 4294967295")
    if not 1 <= args.port <= 65535:
        raise ValueError("port must be in 1..65535")
    if min(args.workers_per_seed, args.retries, args.fsync_every) < 1:
        raise ValueError("worker, attempt and fsync counts must be positive")
    for value in (args.timeout, args.progress_interval):
        if not 0 < value <= threading.TIMEOUT_MAX:
            raise ValueError("timeout and progress interval must be positive finite durations")
    for value in (args.backoff_base, args.backoff_max):
        if not 0 <= value <= threading.TIMEOUT_MAX:
            raise ValueError("retry delay must be a nonnegative finite duration")
    output, failure = Path(args.output), Path(failed_path)
    if (not args.output or not failed_path or output.is_dir() or failure.is_dir()
            or output.resolve() == failure.resolve()
            or output.exists() and failure.exists() and output.samefile(failure)):
        raise ValueError("output and failure log must be distinct file paths")
    return parse_seeds(args.seeds or DEFAULT_SEEDS, args.port)


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    failed_path = args.output + ".failed.jsonl" if args.failed_output is None else args.failed_output
    try:
        seeds = _validate(args, failed_path)
    except (ValueError, OSError, RuntimeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    try:
        return _run(args, failed_path, seeds)
    except KeyboardInterrupt:
        print("Interrupted. Resume from the saved file.", file=sys.stderr)
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
    return 1


def _run(args, failed_path: str, seeds: list[Endpoint]) -> int:
    if args.verify_only:
        ok = run_gate(args.output, args.start, args.end, failed_path)
        return 0 if ok else 1

    span = args.end - args.start + 1
    print(f"Range      : [{args.start}, {args.end}] ({span} heights)")
    print(f"Output     : {args.output}")
    print(f"Failures   : {failed_path}")
    print(f"Seeds      : {[f'{s.scheme} {s.host} port {s.port}' for s in seeds]}")
    print(f"Workers    : {args.workers_per_seed}/seed x {len(seeds)} = "
          f"{args.workers_per_seed * len(seeds)} total")

    # Resume: scan present heights.
    bits, present, dups, malformed, oor = load_present_bitset(args.output, args.start, args.end)
    print(f"Pre-existing: {present} heights already present "
          f"(duplicates={dups}, malformed={malformed}, out-of-range={oor})")
    if dups or malformed or oor:
        print("ERROR: cannot append to an invalid checkpoint. Inspect it with --verify-only.",
              file=sys.stderr)
        return 1

    to_do = span - present
    if to_do == 0:
        print("Nothing to fetch (range already complete). Running gate.")
        ok = run_gate(args.output, args.start, args.end, failed_path)
        return 0 if ok else 1

    counters = Counters()
    stop_event = threading.Event()
    source = AtomicMissing(args.start, args.end, bits)

    t_start = time.perf_counter()
    prog = threading.Thread(
        target=progress_loop,
        args=(counters, present, to_do, args.progress_interval, stop_event, t_start),
        daemon=True,
    )
    # Collect worker exceptions before declaring completion. Stop and join
    # every worker before syncing and closing either descriptor.
    limit = min(to_do, args.workers_per_seed * len(seeds))
    with closing(JsonlAppender(args.output, args.fsync_every)) as appender, \
            closing(JsonlAppender(failed_path, args.fsync_every)) as fail_appender, \
            ThreadPoolExecutor(max_workers=limit) as pool:
        prog.start()
        try:
            tasks = [
                pool.submit(worker, seeds[i % len(seeds)], args.timeout, args.retries,
                            args.backoff_base, args.backoff_max, source, counters,
                            appender, fail_appender, stop_event)
                for i in range(limit)
            ]
            for task in as_completed(tasks):
                task.result()
        finally:
            stop_event.set()
            prog.join()

    ok_ct, fail_ct = counters.snapshot()
    elapsed = time.perf_counter() - t_start
    hps = ok_ct / elapsed if elapsed > 0 else 0.0
    print(f"\nFetch done: ok={ok_ct} failed={fail_ct} in {_fmt_eta(elapsed)} "
          f"({hps:.1f} heights/s), pre-existing={present}")

    gate_ok = run_gate(args.output, args.start, args.end, failed_path)
    return 0 if gate_ok else 1


if __name__ == "__main__":
    sys.exit(main())
