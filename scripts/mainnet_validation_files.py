#!/usr/bin/env python3
"""Local package and completed-import checks for mainnet-full-validation.sh.

A marker only avoids repeating work on unchanged local files. It is never
proof of state-root equality. Only the independent verifier makes that claim.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zipfile


CHUNK = 4 * 1024 * 1024
HEIGHT = re.compile(rb'(?:^|[ {\t,])(?:"final_height"\s*:\s*|final_height=)([0-9]{1,10})(?=[\s,}]|$)')


def distinct_paths(*paths: Path) -> None:
    """Do not allow a log or marker to alias a source or ledger file."""
    locations, files = set(), set()
    for path in paths:
        resolved = path.resolve()
        if resolved in locations:
            raise ValueError(f"conflicting paths for {path}")
        locations.add(resolved)
        if path.exists():
            info = path.stat()
            identity = (info.st_dev, info.st_ino)
            if identity in files:
                raise ValueError(f"multiple paths refer to {path}")
            files.add(identity)


def final_height(line: bytes, start: int, count: int) -> int | None:
    """Read the ACC events emitted by the importer and the node summary."""
    if b"final_height" not in line:
        return None
    messages = ("completed .acc import", "acc import summary")
    if line.lstrip().startswith(b"{"):
        try:
            event = json.loads(line)
        except (ValueError, RecursionError):
            return None
        fields = event.get("fields", event) if isinstance(event, dict) else None
        if not isinstance(fields, dict) or fields.get("message") not in messages:
            return None
        height = fields.get("final_height")
        if (type(height) is not int or fields.get("final_checkpoint_verified", True) is not True
                or fields.get("declared_start", start) != start or fields.get("declared_count", count) != count):
            raise ValueError("inconsistent ACC import event")
        return height
    plain = re.sub(rb"\x1b\[[0-9;]*m", b"", line)
    if any(msg.encode() in plain for msg in messages):
        match = HEIGHT.search(plain)
        if match:
            return int(match[1])
    return None


def stamp(path: Path) -> tuple:
    stat = path.stat()
    return (str(path.resolve()), stat.st_dev, stat.st_ino, stat.st_size,
            stat.st_mtime_ns, stat.st_ctime_ns)


def key(*values) -> str:
    return hashlib.sha256(json.dumps(values, separators=(",", ":")).encode()).hexdigest()


def read_marker(path: Path) -> str:
    if not path.is_file() or path.stat().st_size > 4096:
        return ""
    return path.read_text(encoding="utf-8", errors="replace").strip()


def publish(path: Path, text: str) -> None:
    # A reader must see the previous complete marker or the new one.
    with tempfile.TemporaryDirectory(dir=path.parent, prefix=".validation-") as directory:
        tmp = Path(directory) / "marker"
        tmp.write_text(text + "\n", encoding="utf-8")
        tmp.replace(path)


def verify_zip(path: Path, expected: str) -> None:
    expected = expected.upper()
    if not re.fullmatch("[0-9A-F]{32}", expected):
        raise ValueError("expected a 32-digit ACC_MD5_EXPECTED")
    marker = Path(str(path) + ".md5-ok")
    distinct_paths(path, marker)
    original = stamp(path)
    value = f"{expected}:{key(original)}"
    if read_marker(marker) == value:
        print("verify-acc: SKIP (same local ZIP and expected checksum)")
        return
    print(f"verify-acc: checking {path}", flush=True)
    # Compatibility with the published archive checksum. Not authentication.
    digest = hashlib.md5(usedforsecurity=False)
    with path.open("rb") as stream:
        while block := stream.read(CHUNK):
            digest.update(block)
    actual = digest.hexdigest().upper()
    if actual != expected or stamp(path) != original:
        raise ValueError(f"ZIP changed or checksum mismatch, expected {expected}, got {actual}")
    publish(marker, value)
    print(f"verify-acc: OK md5={actual}")


def extract(path: Path, dest: Path) -> None:
    original = stamp(path)
    marker = Path(str(dest) + ".zip-ok")
    distinct_paths(path, dest, marker)
    if dest.is_file() and read_marker(marker) == key(original, stamp(dest)):
        print(f"unzip: SKIP (verified extraction {dest})")
        return
    dest.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(path) as archive:
        entries = [i for i in archive.infolist() if i.filename.lower().endswith(".acc")]
        if len(entries) != 1:
            raise ValueError("expected exactly one .acc payload in the ZIP")
        entry = entries[0]
        with archive.open(entry) as source:
            if dest.exists():
                # Never overwrite an operator's existing extraction. A valid
                # older .acc can have exactly the same byte length.
                before = stamp(dest)
                mismatch = f"{dest} differs from {path}, select a separate ACC_FILE"
                if dest.stat().st_size != entry.file_size:
                    raise ValueError(mismatch)
                with dest.open("rb") as current:
                    while block := source.read(CHUNK):
                        if current.read(len(block)) != block:
                            raise ValueError(mismatch)
                if stamp(dest) != before:
                    raise ValueError("existing ACC changed during comparison")
            else:
                with tempfile.TemporaryDirectory(dir=dest.parent, prefix=".extract-") as directory:
                    payload = Path(directory) / "payload"
                    with payload.open("xb") as stream:
                        shutil.copyfileobj(source, stream, CHUNK)
                    if payload.stat().st_size != entry.file_size or stamp(path) != original:
                        raise ValueError("ZIP changed or extraction incomplete")
                    # Publish only if the destination still does not exist.
                    os.link(payload, dest)
    if stamp(path) != original:
        raise ValueError("ZIP changed during extraction")
    publish(marker, key(original, stamp(dest)))
    print(f"unzip: OK {dest} size={entry.file_size}")


def configured_store(config: Path) -> None:
    # A custom profile must not share the default profile's markers or
    # checkpoint. Explicit DATA_DIR takes precedence and skips this lookup.
    try:
        import tomllib
    except ImportError:
        sys.exit("Set DATA_DIR explicitly or use Python 3.11+ to read the node TOML")
    with config.open("rb") as stream:
        storage = tomllib.load(stream).get("storage")
    path = storage.get("path") if isinstance(storage, dict) else None
    if not isinstance(path, str) or not path.strip() or any(c in path for c in "\r\n\0"):
        raise ValueError("set DATA_DIR or provide [storage].path in the custom profile")
    print(path)


def import_acc(node: Path, config: Path, acc: Path, store: Path, log: Path) -> None:
    store.mkdir(parents=True, exist_ok=True)
    log.parent.mkdir(parents=True, exist_ok=True)
    done, partial = store / ".import-complete", store / ".import-partial"
    database = store / "mdbx.dat"
    distinct_paths(node, config, acc, log, database, done, partial)
    limit = os.environ.get("NEO_IMPORT_STOP_HEIGHT")
    if limit is not None and (not re.fullmatch("[0-9]{1,10}", limit) or int(limit) > 0xffffffff):
        raise ValueError("invalid NEO_IMPORT_STOP_HEIGHT")

    def inputs():
        return key(stamp(acc), stamp(config), stamp(node), str(store.resolve()))

    source = inputs()
    with acc.open("rb") as package:
        header = package.read(8)
    if len(header) != 8:
        raise ValueError(f"missing ACC header in {acc}")
    start, count = struct.unpack("<II", header)
    end = start + count - 1
    if not count or end > 0xffffffff:
        raise ValueError("invalid ACC height range")
    previous = read_marker(done)
    if database.is_file() and database.stat().st_size > 0:
        expected = key(source, stamp(database))
        hit = re.fullmatch(r"height=([0-9]{1,10}) .+ identity=" + expected, previous)
        if hit and end <= int(hit[1]) <= 0xffffffff:
            print(f"import: SKIP (matching completed import at {hit[1]})")
            return
    # Old success is no longer evidence for this invocation. Keep partial
    # diagnostics until the next successful checkpoint or full completion.
    done.unlink(missing_ok=True)
    started = time.monotonic()
    print(f"import: starting (log -> {log})", flush=True)
    command = [str(node.absolute()), "--config", str(config), "--storage", str(store),
               "--import-acc", str(acc), "--import-only"]
    env = os.environ.copy()
    env.pop("NEO_IMPORT_ACC", None)
    final = None
    with log.open("ab") as transcript, subprocess.Popen(
        command, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    ) as process:
        # Parse only this process's output. Reading the tail of an appended
        # log would allow a previous run to supply a missing final height.
        for line in process.stdout:
            transcript.write(line)
            transcript.flush()
            sys.stdout.buffer.write(line)
            sys.stdout.buffer.flush()
            height = final_height(line, start, count)
            if height is not None:
                if final is not None and height != final:
                    raise ValueError("inconsistent ACC final heights")
                final = height
        if process.wait():
            raise ValueError(f"import failed (see {log})")
    expected_end = end if limit is None else min(end, int(limit))
    if final is None or not expected_end <= final <= 0xffffffff:
        raise ValueError(f"no valid final_height for this import through {expected_end} (see {log})")
    if inputs() != source or not database.is_file() or not database.stat().st_size:
        raise ValueError("import inputs changed or the requested MDBX store was not persisted")
    elapsed = int(time.monotonic() - started)
    when = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    timing = f"elapsed_secs={elapsed} at={when}"
    if limit is not None:
        publish(partial, f"partial height={final} stop={limit} {timing}")
        print(f"import: PARTIAL (bounded) final_height={final} stop={limit} {timing}")
    else:
        publish(done, f"height={final} {timing} identity={key(source, stamp(database))}")
        partial.unlink(missing_ok=True)
        print(f"import: OK final_height={final} {timing}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(required=True)
    for name, function, files in (
        ("verify-acc", verify_zip, ("zip", "checksum")),
        ("unzip", extract, ("zip", "acc")),
        ("storage", configured_store, ("config",)),
        ("import", import_acc, ("node", "config", "acc", "store", "log")),
    ):
        command = actions.add_parser(name)
        for file in files:
            command.add_argument(file, type=str if file == "checksum" else Path)
        command.set_defaults(function=function, files=files)
    args = parser.parse_args()
    try:
        args.function(*(getattr(args, file) for file in args.files))
    except (ValueError, OSError, zipfile.BadZipFile) as exc:
        sys.exit(f"Validation failed: {exc}")


if __name__ == "__main__":
    main()
