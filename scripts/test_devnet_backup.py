#!/usr/bin/env python3
"""Exercise offline, in-place MDBX restore on a disposable one-validator devnet."""

import argparse
import filecmp
import http.client
import json
import os
import re
import socket
import subprocess
import tempfile
import time
from pathlib import Path


HOST = "127.0.0.1"
RPC_PORT = 24111


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def rpc(method, *params):
    conn = http.client.HTTPConnection(HOST, RPC_PORT, timeout=2)
    try:
        body = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        conn.request("POST", "/", json.dumps(body), {"Content-Type": "application/json"})
        response = conn.getresponse()
        packet = json.loads(response.read(65536))
        require(response.status == 200 and packet.get("id") == 1 and "result" in packet,
                f"private RPC failed: {method}")
        return packet["result"]
    finally:
        conn.close()


def produce(node, root, env, after=0, previous=None):
    directory = root / "devnet"
    args = [node, "devnet", "--nodes", "1", "--directory", directory,
            "--stop-on-eof", "--block-time-ms", "1000"]
    process = subprocess.Popen(args, cwd=root, env=env, stdin=subprocess.PIPE,
                               stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    try:
        manifest = directory / "chain/network.json"
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            require(process.poll() is None, f"devnet exited early ({process.returncode})")
            try:
                # The supervisor publishes its generated chain before starting RPC.
                magic = json.loads(manifest.read_bytes())["magic"]
                require(magic not in (0, 0x334F454E, 0x3554334E)
                        and rpc("getversion")["protocol"]["network"] == magic,
                        "unexpected network on devnet RPC port")
                height = rpc("getblockcount") - 1
                if height > after:
                    block = rpc("getblockhash", height)
                    require(re.fullmatch(r"0x[0-9a-fA-F]{64}", block), "invalid block hash")
                    if previous:
                        network, old_height, old_hash = previous
                        require(magic == network and rpc("getblockhash", old_height) == old_hash,
                                "restored ledger lost the original block")
                        require(rpc("getapplicationlog", old_hash)["blockhash"] == old_hash,
                                "restored ApplicationLogs lost the original block")
                    return magic, height, block
            except (OSError, http.client.HTTPException):
                pass  # The chain or its member listener is still starting.
            time.sleep(0.25)
        raise TimeoutError(f"devnet did not advance beyond H{after}")
    finally:
        process.stdin.close()
        try:
            status = process.wait(timeout=125)
        except subprocess.TimeoutExpired:
            process.kill()  # Only the supervisor started by this call.
            process.wait(timeout=10)
            raise TimeoutError("devnet did not stop on EOF") from None
        require(status == 0, f"unclean devnet shutdown ({status})")


def drill(root, node, restore_script):
    # Never inherit a deployment's profile, plugin paths or credential settings.
    env = {key: os.environ[key] for key in ("PATH", "SystemRoot", "WINDIR", "LD_LIBRARY_PATH")
           if key in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), TMPDIR=str(root),
               TEMP=str(root), TMP=str(root), RAYON_NUM_THREADS="2")
    for port in (24101, RPC_PORT, 24121):
        with socket.socket() as probe:
            probe.bind((HOST, port))

    original = produce(node, root, env)
    magic, height, _ = original
    member = root / "devnet/chain/node-1"
    backup = root / "backup"

    def run(stage, *args):
        print(stage, flush=True)
        result = subprocess.run(args, cwd=member, env=env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=90)
        # Do not print node logs or process listings from the shell's live-writer check.
        if result.returncode:
            for reason in ("store destinations overlap", "store targets overlap",
                           "a neo-node process is running"):
                if reason.encode() in result.stdout:
                    raise AssertionError(f"{stage}: {reason}")
            raise AssertionError(f"{stage} exited with {result.returncode}")

    run("Offline backup", node, "--config", "node.toml", "--role", "consensus",
        "--wallet-password-file", "wallet.password", "--no-fast-sync", "--backup-dir", backup)
    lines = (backup / "BACKUP_MANIFEST").read_text(encoding="utf-8").splitlines()
    fields = dict(line.split("=", 1) for line in lines if line and not line.startswith("#"))
    tip = int(fields["block_height_at_end"])
    require(tip >= height and tip == int(fields["block_height_at_start"])
            and int(fields["network_magic"]) == magic and fields["primary_store"] == "data",
            "offline manifest does not describe the stopped ledger")
    logs = f"ApplicationLogs_{magic:08X}"
    stores = {"data": Path("."), logs: Path("Plugins/ApplicationLogs") / logs,
              "ConsensusState": Path("ConsensusState")}
    data = member / "data"
    require(set(fields["stores"].split(",")) == stores.keys(), "unexpected backup stores")
    for name, relative in stores.items():
        require(Path(fields[f"store.{name}"]).resolve() == data / relative
                and (backup / name / "mdbx.dat").is_file(), f"wrong checkpoint for {name}")

    run("Verify backup", node, "db", "verify-backup", backup)
    if restore_script:
        run("Shell restore preview", "bash", restore_script, backup, "--dry-run")
    run("Native restore preview", node, "db", "restore", backup, "--dry-run")
    require(not list(member.glob("data.pre-restore-*")), "preview moved the ledger")
    run("In-place restore", node, "db", "restore", backup)
    saved, = member.glob("data.pre-restore-*")
    for name, relative in stores.items():
        require((saved / relative / "mdbx.dat").is_file(), f"missing original {name}")
        require(filecmp.cmp(backup / name / "mdbx.dat", data / relative / "mdbx.dat",
                            shallow=False), f"wrong restored contents for {name}")
    _, new_height, _ = produce(node, root, env, tip, original)
    print(f"PASS devnet restore H{tip} -> H{new_height}, retained block and log at H{height}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", type=Path, required=True, help="path to the built neo-node")
    parser.add_argument("--restore-script", type=Path, help="also preview with restore-backup.sh")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="neo-devnet-backup-") as directory:
        drill(Path(directory).resolve(), args.node.resolve(strict=True),
              args.restore_script.resolve(strict=True) if args.restore_script else None)


if __name__ == "__main__":
    main()
