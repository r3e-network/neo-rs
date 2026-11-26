#!/usr/bin/env python3
"""Summarises a metrics series written by collect_metrics.py.

All figures are computed from the recorded samples: the heights the node
reported, the peers it was connected to and the readiness answers it gave.
Nothing is estimated beyond the differences between consecutive samples.

Usage:
    python scripts/benchmark/analyze_results.py
    python scripts/benchmark/analyze_results.py logs/benchmark/metrics_history.json --json

Writes benchmark_summary.json next to the input file and prints a report
(or the same summary as JSON with --json).
"""

import argparse
import json
import statistics
import sys
from datetime import datetime
from pathlib import Path

DEFAULT_INPUT = Path("logs/benchmark/metrics_history.json")


def load(path):
    document = json.loads(path.read_text(encoding="utf-8"))
    if document.get("schema") != 2:
        raise ValueError(f"{path} is not a schema 2 series written by collect_metrics.py")
    return document


def parse_time(value):
    return datetime.fromisoformat(value)


def field_series(samples, field):
    """Returns [(sample, value)] for the samples that report the field."""
    return [(sample, sample[field]) for sample in samples if sample.get(field) is not None]


def summarize(document):
    samples = document.get("samples", [])
    heights = field_series(samples, "block_height")
    summary = {
        "metrics_url": document.get("metrics_url"),
        "started": document.get("started"),
        "finished": document.get("finished"),
        "interrupted": bool(document.get("interrupted")),
        "samples": len(samples),
        "samples_with_metrics": sum(1 for sample in samples if sample.get("metrics_ok")),
    }

    if len(heights) >= 2:
        (first_sample, first), (last_sample, last) = heights[0], heights[-1]
        seconds = (parse_time(last_sample["timestamp"]) - parse_time(first_sample["timestamp"])).total_seconds()
        summary["first_height"] = first
        summary["last_height"] = last
        summary["observed_seconds"] = round(seconds, 1)
        summary["average_blocks_per_second"] = round((last - first) / seconds, 4) if seconds > 0 else None

        # Speed of every interval between consecutive samples.
        speeds = []
        without_progress = 0
        for (previous_sample, previous), (sample, current) in zip(heights, heights[1:]):
            delta = (parse_time(sample["timestamp"]) - parse_time(previous_sample["timestamp"])).total_seconds()
            if delta <= 0:
                continue
            if current > previous:
                speeds.append((current - previous) / delta)
            elif current == previous:
                without_progress += 1
        summary["peak_blocks_per_second"] = round(max(speeds), 4) if speeds else 0.0
        summary["intervals_without_progress"] = without_progress
        summary["intervals_with_progress"] = len(speeds)

    for field, name in (("connections", "peers"), ("storage_free_bytes", "storage_free_bytes")):
        values = [value for _, value in field_series(samples, field)]
        if values:
            summary[name] = {"min": min(values), "max": max(values), "mean": round(statistics.mean(values))}

    mempool = [
        (sample["mempool_verified"] or 0) + (sample["mempool_unverified"] or 0)
        for sample in samples
        if sample.get("mempool_verified") is not None
    ]
    if mempool:
        summary["mempool"] = {"min": min(mempool), "max": max(mempool), "mean": round(statistics.mean(mempool), 1)}

    health = [bool(sample["healthy"]) for sample in samples if sample.get("healthy") is not None]
    if health:
        summary["ready_samples"] = sum(health)
        summary["not_ready_samples"] = len(health) - sum(health)

    timeouts = [value for _, value in field_series(samples, "timeouts_total")]
    if len(timeouts) >= 2:
        summary["peer_timeouts_added"] = int(timeouts[-1] - timeouts[0])
    return summary


def print_report(summary):
    def show(label, value):
        print(f"  {label:<36} {value}")

    print("=" * 70)
    print("neo-node metrics summary")
    print("=" * 70)
    show("Node", summary["metrics_url"] or "-")
    show("Started", summary["started"] or "-")
    show("Finished", summary["finished"] or "-")
    show("Samples", f"{summary['samples']} ({summary['samples_with_metrics']} with metrics)")
    if summary["interrupted"]:
        print("  (run interrupted early)")

    if "first_height" in summary:
        show("First height", f"{summary['first_height']:,}")
        show("Last height", f"{summary['last_height']:,}")
        show("Observed span", f"{summary['observed_seconds']}s")
        show("Average speed", f"{summary['average_blocks_per_second']} blocks/s")
        show("Peak interval speed", f"{summary['peak_blocks_per_second']} blocks/s")
        show(
            "Intervals with / without progress",
            f"{summary['intervals_with_progress']} / {summary['intervals_without_progress']}",
        )
        print()
        print("  A node at the chain tip stores one block every 15 seconds (about 0.067 blocks/s);")
        print("  higher speeds are only seen while catching up.")
    else:
        print("  Fewer than two samples report a block height; no speed can be computed.")

    print()
    gib = 1024 ** 3
    for name, label, scale in (
        ("peers", "peers (min / mean / max)", 1),
        ("mempool", "mempool (min / mean / max)", 1),
        ("storage_free_bytes", "storage free GiB (min / mean / max)", gib),
    ):
        if name in summary:
            values = summary[name]
            mean = values["mean"] / scale
            show(label, f"{values['min'] / scale:g} / {mean:g} / {values['max'] / scale:g}")
    if "ready_samples" in summary:
        show("Readiness (ready / not ready)", f"{summary['ready_samples']} / {summary['not_ready_samples']}")
    if "peer_timeouts_added" in summary:
        show("Peer timeouts added", summary["peer_timeouts_added"])
    print("=" * 70)


def main():
    parser = argparse.ArgumentParser(
        description="Summarise a metrics series written by collect_metrics.py",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Examples:\n"
        "  python scripts/benchmark/analyze_results.py\n"
        "  python scripts/benchmark/analyze_results.py logs/benchmark/metrics_history.json --json\n",
    )
    parser.add_argument("input", nargs="?", type=Path, default=DEFAULT_INPUT, help=f"Input file (default: {DEFAULT_INPUT})")
    parser.add_argument("--json", action="store_true", help="Print the summary as JSON instead of a report")
    parser.add_argument("--no-write", action="store_true", help="Do not write benchmark_summary.json")
    args = parser.parse_args()

    try:
        document = load(args.input)
    except (OSError, ValueError) as error:
        print(f"[ERROR] {error}", file=sys.stderr)
        return 1

    summary = summarize(document)
    output = args.input.parent / "benchmark_summary.json"
    if not args.no_write:
        try:
            output.write_text(json.dumps(summary, indent=2), encoding="utf-8")
        except OSError as error:
            print(f"[ERROR] cannot write {output}: {error}", file=sys.stderr)
            return 1
        summary["summary_file"] = str(output)

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print_report(summary)
        if not args.no_write:
            print(f"\n[INFO] summary written to {output.absolute()}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
