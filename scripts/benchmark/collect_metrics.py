#!/usr/bin/env python3
"""Samples the metrics listener of a running neo-node and stores the series.

Every number is read from the node itself: the gauges of its Prometheus
exposition (`/metrics`) and the readiness endpoint (`/healthz`). Nothing is
estimated or simulated. Standard library only, no third-party packages.

Usage:
    python scripts/benchmark/collect_metrics.py --duration 3600 --interval 10
    python scripts/benchmark/collect_metrics.py --url http://127.0.0.1:9090 --duration 60

Output: logs/benchmark/metrics_history.json (schema 2), summarised by
analyze_results.py. Ctrl+C ends the run early and keeps the samples taken so far.
"""

import argparse
import json
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import urlopen

DEFAULT_URL = "http://127.0.0.1:9090"
DEFAULT_OUTPUT = Path("logs/benchmark/metrics_history.json")

# Sample field <- metric family. A family with several label combinations
# (only the `*_total` counters qualify) is summed.
GAUGES = {
    "block_height": "neo_block_height",
    "header_height": "neo_header_height",
    "connections": "neo_connections",
    "mempool_verified": "neo_mempool_verified",
    "mempool_unverified": "neo_mempool_unverified",
    "storage_free_bytes": "neo_storage_free_bytes",
    "timeouts_total": "neo_timeouts_total",
}


def fetch(url, timeout):
    """Returns the body of a GET request, or None when it fails.

    An error status still returns its body: /healthz answers 503 with the
    readiness state in it.
    """
    try:
        with urlopen(url, timeout=timeout) as response:
            return response.read().decode("utf-8")
    except HTTPError as error:
        return error.read().decode("utf-8")
    except (URLError, OSError, ValueError):
        return None


def parse_exposition(text):
    """Returns {family: summed value} of a Prometheus text exposition."""
    families = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        name = line.split("{", 1)[0].split()[0]
        try:
            value = float(line[line.rfind(" ") + 1:])
        except ValueError:
            continue
        families[name] = families.get(name, 0.0) + value
    return families


def collect_sample(base_url):
    """Returns one sample; fields the node did not report are None."""
    sample = {
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "metrics_ok": False,
        "healthy": None,
        "lag": None,
    }
    sample.update({field: None for field in GAUGES})

    exposition = fetch(f"{base_url}/metrics", timeout=5)
    if exposition is not None:
        families = parse_exposition(exposition)
        sample["metrics_ok"] = bool(families)
        for field, family in GAUGES.items():
            if family in families:
                value = families[family]
                sample[field] = int(value)

    # /healthz answers 503 while the node is not ready; the body is what counts.
    readiness = fetch(f"{base_url}/healthz", timeout=5)
    if readiness is not None:
        try:
            state = json.loads(readiness)
            sample["healthy"] = bool(state.get("healthy"))
            sample["lag"] = state.get("lag")
        except ValueError:
            pass
    return sample


def save(document, output):
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary = output.with_suffix(output.suffix + ".tmp")
    temporary.write_text(json.dumps(document, indent=2), encoding="utf-8")
    temporary.replace(output)


def run(url, duration, interval, output):
    started = time.time()
    end_time = started + duration
    samples = []

    print("=" * 70)
    print("neo-node metrics collector")
    print("=" * 70)
    print(f"Node:            {url}")
    print(f"Duration:        {duration}s ({duration / 3600:.1f}h)")
    print(f"Sample interval: {interval}s")
    print(f"Output:          {output.absolute()}")
    print("=" * 70)

    interrupted = False
    try:
        while time.time() < end_time:
            sample = collect_sample(url)
            samples.append(sample)
            remaining = max(0.0, end_time - time.time())
            print(
                f"[{sample['timestamp'][11:19]}] "
                f"block {sample['block_height']!s:>8}  "
                f"header {sample['header_height']!s:>8}  "
                f"peers {sample['connections']!s:>3}  "
                f"mempool {(sample['mempool_verified'] or 0) + (sample['mempool_unverified'] or 0):>5}"
                f"{'' if sample['metrics_ok'] else '   (metrics unavailable)'}"
                f"   remaining {int(remaining):>6}s"
            )
            time.sleep(min(interval, max(0.0, end_time - time.time())))
    except KeyboardInterrupt:
        interrupted = True
        print("\n[INFO] interrupted; keeping the samples taken so far", file=sys.stderr)

    save(
        {
            "schema": 2,
            "metrics_url": url,
            "interval_seconds": interval,
            "started": datetime.fromtimestamp(started, timezone.utc).isoformat(),
            "finished": datetime.now(timezone.utc).isoformat(),
            "interrupted": interrupted,
            "samples": samples,
        },
        output,
    )
    print(f"\n[INFO] {len(samples)} samples written to {output.absolute()}")

    if not any(sample["metrics_ok"] for sample in samples):
        print(
            f"[ERROR] no sample read metrics from {url}; is the node running with an "
            "enabled [telemetry.metrics] section or --health-port?",
            file=sys.stderr,
        )
        return 1
    return 0


def main():
    parser = argparse.ArgumentParser(
        description="Sample the metrics listener of a running neo-node",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Examples:\n"
        "  python scripts/benchmark/collect_metrics.py --duration 86400\n"
        "  python scripts/benchmark/collect_metrics.py --duration 60 --interval 5\n"
        "  python scripts/benchmark/collect_metrics.py --url http://127.0.0.1:8080 --duration 300\n",
    )
    parser.add_argument("--url", default=DEFAULT_URL, help=f"Base URL of the listener (default: {DEFAULT_URL})")
    parser.add_argument("--duration", "-d", type=int, default=86400, help="Seconds to collect (default: 86400)")
    parser.add_argument("--interval", "-i", type=int, default=10, help="Seconds between samples (default: 10)")
    parser.add_argument("--output", "-o", type=Path, default=DEFAULT_OUTPUT, help=f"Output file (default: {DEFAULT_OUTPUT})")
    args = parser.parse_args()

    if args.duration < 1 or args.interval < 1:
        parser.error("--duration and --interval must be at least 1 second")

    sys.exit(run(args.url.rstrip("/"), args.duration, args.interval, args.output))


if __name__ == "__main__":
    main()
