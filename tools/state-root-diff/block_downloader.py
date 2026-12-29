#!/usr/bin/env python3
"""Download a small, contiguous Neo N3 MainNet block fixture for Rust replay."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import sys
import tempfile
import time
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

from diff_state_roots import hash256

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from ops_safety import decode_rpc_reply, rpc_endpoint_label, validate_rpc_url

MAX_FIXTURE_BYTES = 256 * 1024 * 1024  # rust_state_processor.rs
MAINNET_MAGIC = 860833102


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise ValueError(f"unexpected HTTP redirect ({code})")


_OPENER = build_opener(ProxyHandler({}), _NoRedirect())


class BlockDownloader:
    def __init__(self, rpc_url):
        self.rpc_url = validate_rpc_url(rpc_url)

    def _rpc_call(self, method, params):
        payload = {"jsonrpc": "2.0", "method": method, "params": params, "id": 1}
        request = Request(self.rpc_url, json.dumps(payload).encode(), {"Content-Type": "application/json"})
        with _OPENER.open(request, timeout=30) as response:
            raw = response.read(MAX_FIXTURE_BYTES + 1)
            if len(raw) > MAX_FIXTURE_BYTES:
                raise ValueError(f"{method}: response exceeds {MAX_FIXTURE_BYTES} bytes")
            result, error = decode_rpc_reply(raw, max_bytes=MAX_FIXTURE_BYTES)
        if error:
            raise ValueError(f"{method}: {error}")
        return result

    def download_blocks(self, start, end, output_file):
        if not 0 <= start <= end <= 0xFFFFFFFF:
            raise ValueError("expected 0 <= start <= end <= 4294967295")
        version = self._rpc_call("getversion", [])
        protocol = version.get("protocol") if isinstance(version, dict) else None
        magic = protocol.get("network") if isinstance(protocol, dict) else None
        if type(magic) is not int or magic != MAINNET_MAGIC:
            raise ValueError("expected a Neo N3 MainNet RPC endpoint")
        count = self._rpc_call("getblockcount", [])
        if type(count) is not int or not end < count <= 2**32:
            raise ValueError("RPC block count does not cover the requested end height")

        metadata = {
            "network": "mainnet",
            "rpc_url": rpc_endpoint_label(self.rpc_url),
            "downloaded_at": datetime.now(timezone.utc).isoformat(),
            "start_height": start,
            "end_height": end,
            "block_count": end - start + 1,
        }
        output_file.parent.mkdir(parents=True, exist_ok=True)
        # Keep a partial range away from both the destination and the replay tool.
        with tempfile.TemporaryDirectory(dir=output_file.parent) as stage:
            temp = Path(stage) / "blocks.json"
            with temp.open("wb") as stream:
                stream.write(json.dumps(metadata).encode()[:-1] + b',"blocks":[')
                previous = None
                for index in range(start, end + 1):
                    if index != start:
                        time.sleep(0.1)
                        stream.write(b",")
                    block = self._rpc_call("getblock", [index, True])
                    if (not isinstance(block, dict) or type(block.get("index")) is not int
                            or block["index"] != index or not isinstance(block.get("tx"), list)
                            or type(block.get("size")) is not int or block["size"] <= 0
                            or type(block.get("time")) is not int or not 0 <= block["time"] < 2**64):
                        raise ValueError(f"invalid verbose block at height {index}")
                    if previous is not None and hash256(block.get("previousblockhash")) != previous:
                        raise ValueError(f"block sequence changed at height {index}")
                    previous = hash256(block.get("hash"))
                    entry = {
                        "height": index, "hash": previous, "size": block["size"],
                        "time": block["time"], "tx_count": len(block["tx"]), "block_data": block,
                    }
                    stream.write(json.dumps(entry, allow_nan=False, separators=(",", ":")).encode())
                    if stream.tell() + 2 > MAX_FIXTURE_BYTES:
                        raise ValueError("fixture exceeds the 256 MiB Rust replay limit")
                stream.write(b"]}")
            temp.replace(output_file)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc", required=True, help="MainNet RPC URL")
    parser.add_argument("--start", type=int, default=0, help="First height (Rust replay requires 0)")
    parser.add_argument("--end", type=int, required=True, help="Last height, inclusive")
    parser.add_argument("--output", type=Path, required=True, help="Destination JSON file")
    args = parser.parse_args()
    try:
        BlockDownloader(args.rpc).download_blocks(args.start, args.end, args.output)
    except (OSError, ValueError) as error:
        print(f"Download failed: {error}", file=sys.stderr)
        return 1
    print(f"Downloaded heights {args.start}–{args.end} to {args.output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
