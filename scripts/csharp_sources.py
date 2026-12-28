"""Download pinned C# files for the four protocol surface comparisons."""

import sys
import tempfile
import time
import urllib.error
import urllib.request
from http.client import IncompleteRead
from pathlib import Path

CACHE_DIR = Path(__file__).resolve().parents[1] / ".cache" / "csharp-parity"
RETRY_DELAYS = (1, 2)
TRANSIENT_STATUS = (500, 502, 503, 504)


def _download(url: str) -> str:
    for delay in (*RETRY_DELAYS, None):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                text = response.read().decode("utf-8")
            if not text.strip():
                raise RuntimeError(f"empty source from {url}")
            return text
        except UnicodeDecodeError as exc:
            raise RuntimeError(f"invalid UTF-8 from {url}") from exc
        except (OSError, IncompleteRead) as exc:
            reason = exc.reason if isinstance(exc, urllib.error.URLError) else exc
            retry = isinstance(reason, (TimeoutError, ConnectionError, IncompleteRead))
            if isinstance(exc, urllib.error.HTTPError):
                exc.close()
                reason = f"HTTP {exc.code}"
                retry = exc.code in TRANSIENT_STATUS
            if not retry or delay is None:
                raise RuntimeError(f"failed to fetch {url}: {reason}") from exc
            print(f"{url}: {reason}, retrying in {delay}s", file=sys.stderr)
            time.sleep(delay)


def fetch_text(url: str, offline: bool = False) -> str:
    """Reuse the URL-specific cache and publish only complete downloads."""
    path = CACHE_DIR / url.replace("://", "_").replace("/", "_")
    if path.exists():
        text = path.read_text(encoding="utf-8")
        if text.strip():
            return text
        if offline:
            raise RuntimeError(f"empty cached source for {url}")
    if offline:
        raise FileNotFoundError(f"offline mode and no cache for {url}")
    text = _download(url)
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=CACHE_DIR) as tmp:
        temp = Path(tmp) / "source"
        temp.write_text(text, encoding="utf-8")
        temp.replace(path)
    return text
