"""Optional interop check with mcp==2.4.1 or mcp==1.30.0 in an isolated environment.

Use python -B scripts/check_agent_sdk.py --binary target/release/neo-node.
This launches a fresh in-memory dev node without an RPC or Web listener.
"""
import argparse
import asyncio
import importlib.metadata
import json
import tempfile
from contextlib import AsyncExitStack
from pathlib import Path

if __name__ == "__main__" and not __debug__:
    raise SystemExit("Run without -O to enable assertions")

import mcp
from mcp.client.streamable_http import streamable_http_client

from test_agent import CONTROL, MAGIC, READ, TX_HASH, Fixture

VERSION = importlib.metadata.version("mcp")
V2 = VERSION.startswith("2.")
if V2:
    import httpx2 as httpx
else:
    import httpx


async def check(fixture, stdio):
    transport = "stdio" if stdio else "http"
    async with AsyncExitStack() as contexts:
        if stdio:
            params = mcp.StdioServerParameters(
                command=str(fixture.binary),
                args=["mcp", "--agent-url", fixture.url, "--token-file",
                      str(fixture.work / "read.token")],
            )
            wire = mcp.stdio_client(params)
        else:
            http = await contexts.enter_async_context(httpx.AsyncClient(
                headers={"Authorization": "Bearer " + fixture.reader},
                timeout=15, trust_env=False,
            ))
            wire = streamable_http_client(fixture.url, http_client=http)
        if V2:
            client = await contexts.enter_async_context(mcp.Client(wire, read_timeout_seconds=12))
            protocol = client.protocol_version
        else:
            channels = await contexts.enter_async_context(wire)
            client = await contexts.enter_async_context(mcp.ClientSession(*channels[:2]))
            protocol = (await client.initialize()).protocolVersion
        assert protocol == ("2026-07-28" if V2 else "2025-11-25")
        names = {item.name for item in (await client.list_tools()).tools}
        assert READ <= names and names.isdisjoint(CONTROL)
        for name, args in [
            ("neo_get_node_status", {}),
            ("neo_get_consensus_status", {}),
            ("neo_get_transaction_statuses", {"tx_hashes": [TX_HASH]}),
        ]:
            result = await client.call_tool(name, args)
            assert not (result.is_error if V2 else result.isError)
            data = json.loads(result.content[0].text)
            assert data["network_magic"] == MAGIC
            if name.endswith("statuses"):
                assert data["statuses"][0]["status"] == "not_found"
    print("PASS", VERSION, transport, protocol, len(names), "tools", flush=True)


async def main(binary):
    with tempfile.TemporaryDirectory(prefix="neo-official-sdk-") as tmp:
        fixture = Fixture(binary, Path(tmp))
        with fixture.node(agent=True):
            for stdio in (True, False):
                await asyncio.wait_for(check(fixture, stdio), 60)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    asyncio.run(main(parser.parse_args().binary.resolve(strict=True)))
