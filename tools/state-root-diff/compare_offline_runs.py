#!/usr/bin/env python3
"""Stream-compare complete genesis audits with a Neo N3 .acc file and reference roots.

Checks the package framing, unsigned headers and declared transaction counts.
This does not execute transactions, verify witnesses, or attest to receipt data.
"""

import argparse
import hashlib
import json
import re
import struct
from contextlib import ExitStack
from pathlib import Path


HEADER_BYTES = 109  # neo-protocol/src/header_wire.rs
MAX_BLOCK_BYTES = 32 * 1024 * 1024  # OfflineBlockSource::read_one
MAX_LINE_BYTES = 64 * 1024
HASH = re.compile(r"0x[0-9a-f]{64}")


def _integer(record, field, expected):
    if type(record.get(field)) is not int or record[field] != expected:
        raise ValueError(f"{field}: expected {expected}, got {record.get(field)!r}")


def _unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate JSON field")
    return fields


def _invalid_number(token):
    raise ValueError(f"invalid JSON number: {token}")


DECODER = json.JSONDecoder(object_pairs_hook=_unique_fields, parse_constant=_invalid_number)


def _object(data):
    value = DECODER.decode(data.decode("utf-8"))
    if not isinstance(value, dict):
        raise ValueError("expected a JSON object")
    return value


def _summary(directory, package_end, network=None, target=None):
    record = _object((directory / "last-run.json").read_bytes())
    if (record.get("complete_for_target") is not True
            or record.get("initial_height", -1) is not None
            or record.get("receipts_verified") is not False
            or record.get("local_replay_only") is not False):
        raise ValueError(f"{directory}: expected a complete offline run from genesis with reference roots")
    name = record.get("network")
    if not isinstance(name, str) or not name or (network is not None and name != network):
        raise ValueError(f"{directory}: missing or inconsistent network")
    if record.get("execution_mode") not in ("canonical", "auto", "verify"):
        raise ValueError(f"{directory}: unknown execution mode")
    if target is None:
        target = record.get("target_height")
    if type(target) is not int or not 0 <= target <= package_end:
        raise ValueError(f"{directory}: invalid target")
    _integer(record, "package_start", 0)
    _integer(record, "package_end", package_end)
    _integer(record, "target_height", target)
    _integer(record, "verified_through", target)
    _integer(record, "blocks_executed_this_run", target + 1)
    _integer(record, "reference_roots_compared", target + 1)
    return record


def _varint(data, pos):
    if pos >= len(data):
        raise ValueError("truncated VarInt")
    tag = data[pos]
    if tag < 253:
        return tag, pos + 1
    width = (2, 4, 8)[tag - 253]
    end = pos + 1 + width
    if end > len(data):
        raise ValueError("truncated VarInt payload")
    value = int.from_bytes(data[pos + 1:end], "little")
    if value < (253, 65536, 1 << 32)[tag - 253]:
        raise ValueError("non-canonical VarInt")
    return value, end


def _block(stream, height, parent, previous_version):
    size_bytes = stream.read(4)
    if len(size_bytes) != 4:
        raise ValueError("missing block length")
    size, = struct.unpack("<i", size_bytes)
    if not HEADER_BYTES < size <= MAX_BLOCK_BYTES:
        raise ValueError(f"invalid block length {size}")
    raw = stream.read(size)
    if len(raw) != size:
        raise ValueError("truncated block")
    version, = struct.unpack_from("<I", raw)
    if not previous_version <= version <= 1 or struct.unpack_from("<I", raw, 84)[0] != height:
        raise ValueError("header version or height mismatch")
    if raw[4:36] != parent:
        raise ValueError("previous block hash mismatch")
    # The single header witness has two VarBytes fields. No transaction
    # bodies are interpreted by this independent check.
    witnesses, pos = _varint(raw, HEADER_BYTES)
    if witnesses != 1:
        raise ValueError("expected one header witness")
    for _ in range(2):
        length, pos = _varint(raw, pos)
        if length > 1024:
            raise ValueError("oversized header witness script")
        pos += length
    count, pos = _varint(raw, pos)
    if (count == 0 and pos != size) or count > min(65535, size - pos):
        raise ValueError("transaction count inconsistent with block length")
    return hashlib.sha256(raw[:HEADER_BYTES]).digest(), count, size + 4, version


def compare(package, roots, run_dirs, checkpoints=()):
    paths = [directory / "verified.jsonl" for directory in run_dirs]
    if len(paths) < 2 or any(path.samefile(p) for i, path in enumerate(paths) for p in paths[:i]):
        raise ValueError("supply at least two distinct audit files")
    with ExitStack() as stack:
        blocks = stack.enter_context(package.open("rb"))
        header = blocks.read(8)
        if len(header) != 8:
            raise ValueError("truncated package header")
        start, count = struct.unpack("<II", header)
        if start or not count:
            raise ValueError("expected a non-empty package starting at genesis")
        first = _summary(run_dirs[0], count - 1)
        target, network = first["target_height"], first["network"]
        runs = [first] + [_summary(d, count - 1, network, target) for d in run_dirs[1:]]
        audits = [stack.enter_context(path.open("rb")) for path in paths]
        reference = stack.enter_context(roots.open("rb"))
        selected = {0, target}
        for h in checkpoints:
            if type(h) is not int or not 0 <= h <= target:
                raise ValueError(f"checkpoint {h} outside the common range")
            selected.update((h - 1, h, h + 1))
        anchors = {}
        parent = bytes(32)
        version = 0
        transactions = nonempty = 0
        offset = 8
        digest = hashlib.sha256()
        for height in range(target + 1):
            try:
                line = audits[0].readline(MAX_LINE_BYTES + 1)
                if len(line) > MAX_LINE_BYTES or not line.endswith(b"\n"):
                    raise ValueError("missing, oversized or unterminated audit line")
                for i, audit in enumerate(audits[1:], 1):
                    if audit.readline(MAX_LINE_BYTES + 1) != line:
                        raise ValueError(f"audit differs in {paths[i]}")
                digest.update(line)
                row = _object(line)
                root_line = reference.readline(MAX_LINE_BYTES + 1)
                if len(root_line) > MAX_LINE_BYTES:
                    raise ValueError("oversized reference line")
                ref = _object(root_line)
                _integer(ref, "height", height)
                _integer(row, "height", height)
                root = row.get("state_root")
                if not isinstance(root, str) or not HASH.fullmatch(root) or ref.get("roothash") != root:
                    raise ValueError("invalid or mismatched state root")
                parent, txs, length, version = _block(blocks, height, parent, version)
                if row.get("block_hash") != "0x" + parent[::-1].hex():
                    raise ValueError("package header hash differs from audit")
                _integer(row, "transaction_count", txs)
                _integer(row, "offline_block_offset", offset)
                offset += length
                _integer(row, "offline_next_offset", offset)
                if row.get("receipts_verified") is not False:
                    raise ValueError("unexpected receipt claim in offline audit")
                _integer(row, "receipt_count", 0)
                transactions += txs
                nonempty += int(txs != 0)
                if height in selected:
                    anchors[str(height)] = root
            except ValueError as exc:
                raise ValueError(f"height {height}: {exc}") from exc
        if any(audit.read(1) for audit in audits):
            raise ValueError("audit extends beyond the declared target")
        if target == count - 1 and blocks.read(1):
            raise ValueError("trailing package bytes")
        return {
            "network": network, "modes": [run["execution_mode"] for run in runs],
            "rows": target + 1, "through": target, "transactions": transactions,
            "nonempty": nonempty, "next_offset": offset, "byte_equal": True,
            "reference_checked": target + 1, "receipts_verified": False,
            "audit_sha256": digest.hexdigest(), "checkpoints": anchors,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--roots", type=Path, required=True)
    parser.add_argument("--checkpoint", type=int, action="append", default=[],
                        help="also report the roots at this height and its two neighbors")
    parser.add_argument("run_dirs", type=Path, nargs="+", help="directories containing verified.jsonl and last-run.json")
    args = parser.parse_args()
    try:
        result = compare(args.package, args.roots, args.run_dirs, args.checkpoint)
    except (ValueError, OSError) as exc:
        parser.error(str(exc))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
