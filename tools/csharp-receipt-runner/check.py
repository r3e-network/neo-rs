"""Offline checks for a prebuilt receipt runner and the first 502 MainNet blocks."""

import argparse
import hashlib
import json
import os
import struct
import subprocess
import tempfile
from pathlib import Path


# Neo C# v3.11.6 MainNet execution costs in the first two non-empty blocks.
GAS = {105: "9977780", 210: "1001075770"}


def prefix(path):
    blocks = []
    with path.open("rb") as source:
        start, count = struct.unpack("<II", source.read(8))
        assert start == 0 and count >= 502, "expected MainNet heights 0 through 501"
        for height in range(502):
            size, = struct.unpack("<i", source.read(4))
            assert 113 <= size <= 65536, height
            block = source.read(size)
            assert len(block) == size and struct.unpack_from("<I", block, 84)[0] == height
            blocks.append(block)
    return blocks


def package(blocks):
    return struct.pack("<II", 0, len(blocks)) + b"".join(
        struct.pack("<i", len(b)) + b for b in blocks
    )


def check_rows(raw, blocks):
    def receipt(trigger, gas="0"):
        return dict(trigger=trigger, vmstate="HALT", gasconsumed=gas, exception=None)

    lines = raw.decode("utf-8").splitlines()
    assert raw.endswith(b"\n") and b"\r" not in raw and len(lines) == len(blocks)
    for height, (line, block) in enumerate(zip(lines, blocks)):
        block_hash = "0x" + hashlib.sha256(block[:109]).digest()[::-1].hex()
        block_log = dict(
            blockhash=block_hash, executions=[receipt("OnPersist"), receipt("PostPersist")]
        )
        transactions = []
        if height in GAS:
            # Each of these two blocks has one transaction, so the Merkle root is its ID.
            transactions.append(dict(txid="0x" + block[36:68][::-1].hex(),
                                     executions=[receipt("Application", GAS[height])]))
        assert json.loads(line) == dict(height=height, block_log=block_log, transactions=transactions), height


def check(args, root):
    blocks = prefix(args.package)
    genesis, full = package(blocks[:1]), package(blocks)
    source, output = root / "input.acc", root / "output.jsonl"
    env = dict(
        os.environ, DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_CLI_HOME=str(root),
        DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE="1", TMP=str(root), TEMP=str(root), TMPDIR=str(root),
    )

    def run(label, data, through, code=1, store=None, config=args.config):
        source.write_bytes(data)
        before = output.read_bytes() if output.exists() else None
        cmd = ["dotnet", args.dll, config, source, str(through), output]
        if store is not None:
            cmd.append(store)
        result = subprocess.run(cmd, env=env, cwd=root, capture_output=True, timeout=90)
        assert result.returncode == code, (label, result.returncode, result.stderr[-500:])
        assert not list(root.glob("*.partial")), label
        if code:
            if code == 1:
                assert b"Receipt export failed" in result.stderr, label
            assert (output.read_bytes() if output.exists() else None) == before, label
            return
        raw = output.read_bytes()
        output.unlink()
        check_rows(raw, blocks[:through + 1])
        return raw

    first = run("genesis only", genesis, 0, 0)
    assert run("stop at genesis", full, 0, 0) == first
    reference = run("second import batch", full, 501, 0)
    assert reference.startswith(first)
    output.write_bytes(b"keep")
    run("no overwrite", genesis, 0)
    output.unlink()
    if args.rocksdb:
        assert run("RocksDB", full, 501, 0, root / "ledger") == reference
    # A populated store could fail later during replay even without a path guard.
    existing = root / "existing"
    existing.mkdir()
    run("refuse existing directory", genesis, 0, store=existing)
    assert not any(existing.iterdir())
    run("database equals output", genesis, 0, store=output)

    protocol = json.loads(args.config.read_text(encoding="utf-8-sig"))["ProtocolConfiguration"]
    protocol["Hardforks"]["HF_Huyao"] += 1
    changed = root / "changed.json"
    changed.write_text(json.dumps({"ProtocolConfiguration": protocol}), encoding="utf-8")
    run("different fork schedule", genesis, 0, config=changed)
    for height in (-1, 1 << 32):
        run("invalid height", genesis, height, 2)
    run("target outside package", genesis, (1 << 32) - 1)
    for label, offset, value in (
        ("start", 0, 1), ("empty", 4, 0), ("count", 4, 0xffffffff),
        ("negative size", 8, 0xffffffff), ("oversize", 8, (32 << 20) + 1),
    ):
        data = bytearray(genesis)
        struct.pack_into("<I", data, offset, value)
        run(label, data, 0)
    run("trailing byte", genesis + b"\0", 0)
    run("changed genesis witness, same header", genesis[:-2] + b"\x12\0", 0)
    short = bytearray(package(blocks[:2]))
    struct.pack_into("<I", short, 4, 3)
    run("missing declared suffix", short, 1)
    run("truncation after 500 commits", full[:-1], 501)
    for label, offset in (("parent", 4), ("height", 84), ("witness count", 109)):
        bad = bytearray(blocks[1])
        bad[offset] ^= 1
        run(label, package([blocks[0], bad]), 1)

    # In MainNet block 105 the sole transaction begins at byte 697. Encode its
    # signer count using a longer VarInt without changing the transaction ID.
    block = blocks[105]
    pos = 697 + 25
    assert block[696:698] == b"\x01\x00" and block[pos] == 1
    bad = block[:pos] + b"\xfd\x01\x00" + block[pos + 1:]
    run("non-minimal signer count", package(blocks[:105] + [bad]), 105)


def existing_file(value):
    path = Path(value).resolve()
    if not path.is_file():
        raise argparse.ArgumentTypeError(f"No such file: {value}")
    return path


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("dll", "config", "package"):
        parser.add_argument(name, type=existing_file)
    parser.add_argument("--rocksdb", action="store_true", help="compare RocksDB with MemoryStore")
    if not __debug__:
        parser.error("run without Python optimization so all assertions execute")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="neo-receipt-check-") as directory:
        check(options, Path(directory))
    print("PASS receipt archive, package boundaries and failed publication checks")
