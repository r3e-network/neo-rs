"""Shared input guards for the repository operations scripts.

The scripts in this directory take operator-supplied RPC endpoints and
output paths from the command line. ``validate_rpc_url`` requires an
http(s) endpoint with a non-empty host so fetch helpers cannot be pointed
at other schemes (``file:``, ``data:``, ...). ``safe_output_path``
normalizes output paths, rejects NUL bytes and ``..`` traversal, and
requires them to land inside an allowed root (the repository, the current
working directory, the user's home, or /data). Legitimate invocations are
unaffected.
"""

import hashlib
import json
import os
import re
import zlib
from pathlib import Path
from urllib.parse import urlparse, urlsplit, urlunsplit


def validate_rpc_url(url):
    """Validates an operator-supplied RPC endpoint URL.

    Requires an http(s) scheme and a non-empty host. Returns the URL
    unchanged when valid; raises ``ValueError`` otherwise.
    """
    parsed = urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError(f"RPC endpoint must be an http(s) URL: {url!r}")
    return url


def rpc_endpoint_label(url):
    """Identify different RPC routes without printing credentials or query values."""
    try:
        parsed = urlsplit(url)
        if parsed.scheme not in ("http", "https") or not parsed.hostname:
            return "<invalid RPC endpoint>"
    except ValueError:
        return "<invalid RPC endpoint>"
    host = parsed.netloc.rsplit("@", 1)[-1]
    query = "sha256=" + hashlib.sha256(url.encode()).hexdigest() if parsed.query else ""
    return urlunsplit((parsed.scheme, host, parsed.path, query, ""))


DEFAULT_MAX_RPC_BYTES = 256 * 1024 * 1024


def read_bounded(stream, max_bytes=DEFAULT_MAX_RPC_BYTES):
    """Read at most ``max_bytes`` from an HTTP response stream."""
    if max_bytes < 0:
        raise ValueError("max_bytes must be non-negative")
    raw = stream.read(max_bytes + 1)
    if len(raw) > max_bytes:
        raise ValueError("response exceeds limit")
    return raw


def _decompress_gzip_bounded(raw, max_bytes=DEFAULT_MAX_RPC_BYTES):
    if max_bytes < 0:
        raise ValueError("max_bytes must be non-negative")
    out = bytearray()
    data = raw
    while data:
        dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
        remaining = max_bytes + 1 - len(out)
        if remaining <= 0:
            raise ValueError("decompressed response exceeds limit")
        out.extend(dec.decompress(data, remaining))
        if len(out) > max_bytes or dec.unconsumed_tail:
            raise ValueError("decompressed response exceeds limit")
        out.extend(dec.flush())
        if len(out) > max_bytes or not dec.eof:
            raise ValueError("truncated or invalid gzip stream")
        data = dec.unused_data
    return bytes(out)


def read_rpc_bytes(stream, max_bytes=DEFAULT_MAX_RPC_BYTES):
    """Read an HTTP response and decompress gzip with bounded output size."""
    raw = read_bounded(stream, max_bytes)
    if raw.startswith(b"\x1f\x8b"):
        raw = _decompress_gzip_bounded(raw, max_bytes)
    return raw


def decode_rpc_reply(raw, max_bytes=DEFAULT_MAX_RPC_BYTES):
    """Read the unambiguous result of one JSON-RPC request with numeric id 1."""
    def unique_fields(pairs):
        item = dict(pairs)
        if len(item) != len(pairs):
            raise ValueError("duplicate JSON field")
        return item

    if max_bytes < 0 or len(raw) > max_bytes:
        return None, "invalid JSON-RPC response"
    try:
        if raw.startswith(b"\x1f\x8b"):
            raw = _decompress_gzip_bounded(raw, max_bytes)
        data = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_fields)
    except (ValueError, OSError, EOFError, zlib.error):
        return None, "invalid JSON-RPC response"
    if (not isinstance(data, dict) or data.get("jsonrpc") != "2.0"
            or type(data.get("id")) is not int or data["id"] != 1
            or "error" in data or data.get("result") is None):
        return None, "missing result or RPC error"
    return data["result"], None


def checked_state_root(index, result, error):
    """Require the requested height and a single normalized root across both aliases."""
    if error is not None:
        return None, "state root request failed"
    if not isinstance(result, dict) or type(result.get("index")) is not int or result["index"] != index:
        return None, f"expected getstateroot index {index}"
    roots = set()
    for name in ("roothash", "rootHash"):
        if name not in result:
            continue
        value = result[name]
        if not isinstance(value, str) or not re.fullmatch(r"(?:0[xX])?[0-9a-fA-F]{64}", value.strip()):
            return None, "invalid state root"
        roots.add("0x" + value.strip()[-64:].lower())
    if len(roots) != 1:
        return None, "missing or conflicting state root"
    return roots.pop(), None


def _allowed_roots():
    """Directories an operations script may write into."""
    repo_root = Path(__file__).resolve().parent.parent
    roots = [Path.cwd(), repo_root, Path.home(), Path("/data"), Path("/tmp")]
    return [root.expanduser().resolve() for root in roots]


def safe_output_path(path):
    """Validates and normalizes an operator-supplied output path.

    Rejects NUL bytes and ``..`` traversal, resolves the path, and requires
    it to land inside an allowed root. Returns the resolved absolute
    ``Path``; open it with ``Path.open``.
    """
    text = os.fspath(path)
    if "\x00" in text:
        raise ValueError("output path contains NUL")
    resolved = Path(text).expanduser().resolve()
    if ".." in resolved.parts:
        raise ValueError(f"output path must not contain '..': {path!r}")
    roots = _allowed_roots()
    if not any(resolved == root or root in resolved.parents for root in roots):
        roots_text = ", ".join(str(root) for root in roots)
        raise ValueError(
            f"output path {str(resolved)!r} is outside the allowed "
            f"directories: {roots_text}"
        )
    return resolved
