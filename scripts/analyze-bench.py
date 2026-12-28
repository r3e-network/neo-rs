#!/usr/bin/env python3
"""Analyze Criterion results. Exit 0 for a pass, 1 for regressions, 2 for incomplete input."""

import json
import math
import sys
import argparse
from pathlib import Path
from typing import Dict, List, Optional
from dataclasses import dataclass
from enum import Enum


class ChangeType(Enum):
    """Type of performance change detected."""
    IMPROVEMENT = "improvement"
    REGRESSION = "regression"
    NO_CHANGE = "no_change"


@dataclass
class BenchmarkResult:
    """Result of a single benchmark comparison."""
    name: str
    baseline_mean: float
    current_mean: float
    change_percent: float
    change_type: ChangeType
    confidence: float = 0.95
    absolute_delta_ns: float = 0.0


def read_mean(path: Path) -> tuple[float, float]:
    """Read a required Criterion estimate, preserving the optional confidence level."""
    try:
        mean = json.loads(path.read_text(encoding="utf-8"))["mean"]
        value = mean["point_estimate"]
        confidence = mean.get("confidence_interval", {}).get("confidence_level", 0.95)
        for number in (value, confidence):
            if type(number) not in (float, int) or not math.isfinite(number):
                raise ValueError("expected a finite number")
        if not 0 <= confidence <= 1:
            raise ValueError("invalid confidence level")
        return value, confidence
    except (AttributeError, KeyError, TypeError, ValueError, OverflowError) as error:
        raise ValueError(f"Invalid Criterion estimate in {path}: {error}") from error


class BenchmarkAnalyzer:
    """Analyzes Criterion benchmark results for performance regressions."""

    def __init__(
        self,
        baseline_dir: Path,
        current_dir: Path,
        threshold: float,
        changed_since: Optional[float] = None,
        min_abs_ns: float = 0.0,
    ):
        self.baseline_dir = baseline_dir
        self.current_dir = current_dir
        self.threshold = threshold
        # Only consider comparisons written by the run that just finished.
        # Criterion leaves `change/` directories behind, so without this filter
        # a gate run would also report comparisons from earlier runs.
        self.changed_since = changed_since
        # A 15% change on a 1.4 us benchmark is 0.2 us: below the run-to-run
        # noise of the host and irrelevant to block throughput. Requiring a
        # minimum absolute effect keeps microbenchmarks from blocking merges.
        self.min_abs_ns = min_abs_ns
        self.results: List[BenchmarkResult] = []

    def analyze(self) -> List[BenchmarkResult]:
        """Only a complete, nonempty set of selected comparisons can pass."""
        def selected(kind: str) -> set[Path]:
            return {
                path.parent.parent for path in self.current_dir.rglob(f"{kind}/estimates.json")
                if self.changed_since is None or path.stat().st_mtime >= self.changed_since
            }

        self.results = []
        cases = selected("change")
        if not cases:
            raise ValueError(f"No benchmark comparison results found in {self.current_dir}")
        missing = selected("new") - cases
        if missing:
            raise ValueError(f"Missing benchmark comparison for {min(missing)}")
        self.results = [
            self.analyze_benchmark(case / "change" / "estimates.json") for case in sorted(cases)
        ]
        return self.results

    def analyze_benchmark(self, change_file: Path) -> BenchmarkResult:
        case = change_file.parent.parent
        ratio, confidence = read_mean(change_file)
        change_percent = ratio * 100.0
        if ratio < -1 or not math.isfinite(change_percent):
            raise ValueError(f"Invalid mean change in {change_file}")

        # A standalone change-only export still supports percentage comparisons.
        # Never use a stale or unreadable sibling for the absolute noise floor.
        current = case / "new" / "estimates.json"
        current_ns = baseline_ns = absolute_delta_ns = 0.0
        if current.exists():
            if self.changed_since is not None and current.stat().st_mtime < self.changed_since:
                raise ValueError(f"Stale current estimate in {current}")
            current_ns, _ = read_mean(current)
            if current_ns <= 0 or ratio == -1:
                raise ValueError(f"Invalid current mean or change for {case}")
            baseline_ns = current_ns / (1.0 + ratio)
            if not math.isfinite(baseline_ns):
                raise ValueError(f"Invalid inferred baseline for {case}")
            absolute_delta_ns = current_ns - baseline_ns

        if change_percent == 0 or abs(change_percent) < self.threshold:
            change_type = ChangeType.NO_CHANGE
        elif current_ns and abs(absolute_delta_ns) < self.min_abs_ns:
            change_type = ChangeType.NO_CHANGE
        elif change_percent > 0:
            change_type = ChangeType.REGRESSION
        else:
            change_type = ChangeType.IMPROVEMENT

        return BenchmarkResult(
            name=case.relative_to(self.current_dir).as_posix(),
            baseline_mean=baseline_ns,
            current_mean=current_ns,
            change_percent=change_percent,
            change_type=change_type,
            confidence=confidence,
            absolute_delta_ns=absolute_delta_ns,
        )

    def generate_report(self, output_file: Path) -> int:
        """Generate JSON report of analysis. Returns exit code."""
        if not self.results:
            raise ValueError("A report requires at least one benchmark comparison")
        report = {
            "threshold_percent": self.threshold,
            "total_benchmarks": len(self.results),
            "regressions": [],
            "improvements": [],
            "no_change": []
        }

        for result in self.results:
            entry = {
                "name": result.name,
                "change_percent": round(result.change_percent, 2),
                "absolute_delta_us": round(result.absolute_delta_ns / 1000.0, 2),
                "confidence": result.confidence
            }

            if result.change_type == ChangeType.REGRESSION:
                report["regressions"].append(entry)
            elif result.change_type == ChangeType.IMPROVEMENT:
                report["improvements"].append(entry)
            else:
                report["no_change"].append(entry)

        # Sort by absolute change
        report["regressions"].sort(key=lambda x: x["change_percent"], reverse=True)
        report["improvements"].sort(key=lambda x: x["change_percent"])

        # Write report
        output_file.parent.mkdir(parents=True, exist_ok=True)
        with open(output_file, 'w') as f:
            json.dump(report, f, indent=2)

        print(f"\nReport written to: {output_file}")

        # Print summary
        self.print_summary(report)

        # Exit with error if regressions found
        if report["regressions"]:
            return 1
        return 0

    def print_summary(self, report: Dict):
        """Print human-readable summary."""
        print("\n" + "="*70)
        print("BENCHMARK REGRESSION ANALYSIS")
        print("="*70)
        print(f"Threshold: {report['threshold_percent']}%")
        print(f"Total benchmarks: {report['total_benchmarks']}")
        print()

        if report["regressions"]:
            print(f"⚠️  REGRESSIONS DETECTED: {len(report['regressions'])}")
            print("-" * 70)
            for reg in report["regressions"]:
                print(f"  {reg['name']}")
                print(f"    Change: +{reg['change_percent']:.2f}% (slower)")
                print(f"    Effect: +{reg['absolute_delta_us']:.2f} us")
                print()

        if report["improvements"]:
            print(f"✅ IMPROVEMENTS: {len(report['improvements'])}")
            print("-" * 70)
            for imp in report["improvements"][:10]:  # Show top 10
                print(f"  {imp['name']}")
                print(f"    Change: {imp['change_percent']:.2f}% (faster)")
                print()
            if len(report["improvements"]) > 10:
                print(f"  ...and {len(report['improvements']) - 10} more improvements\n")

        if report["no_change"]:
            print(f"→ NO SIGNIFICANT CHANGE: {len(report['no_change'])}")

        print("="*70)


def main():
    """Main entry point."""
    parser = argparse.ArgumentParser(
        description="Analyze Criterion benchmark results for regressions",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""
Examples:
  # Analyze with default 20%% threshold
  %(prog)s --baseline target/criterion --current target/criterion --output report.json

  # Use 5%% threshold for strict checking
  %(prog)s --baseline baseline/ --current target/criterion --threshold 5 --output report.json
        """
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        required=True,
        help="Path to baseline benchmark results directory"
    )
    parser.add_argument(
        "--current",
        type=Path,
        required=True,
        help="Path to current benchmark results directory"
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=20.0,
        help="Regression threshold in percent (default: 20.0)"
    )
    parser.add_argument(
        "--output",
        type=Path,
        required=True,
        help="Output file for JSON report"
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        help="Show verbose output"
    )
    parser.add_argument(
        "--changed-since",
        type=float,
        default=None,
        metavar="EPOCH",
        help=(
            "Only analyse comparisons at or after this Unix timestamp. "
            "Criterion keeps old change/ directories, so a gate must ignore "
            "results left by previous runs."
        )
    )
    parser.add_argument(
        "--min-abs-ns",
        type=float,
        default=0.0,
        metavar="NS",
        help=(
            "Ignore changes smaller than this absolute amount. A percentage "
            "threshold alone lets microbenchmark noise block a gate."
        )
    )

    args = parser.parse_args()

    for path in (args.baseline, args.current):
        if not path.is_dir():
            parser.error(f"Results directory not found: {path}")
    for value in (args.threshold, args.min_abs_ns):
        if not math.isfinite(value) or value < 0:
            parser.error("Thresholds must be finite and nonnegative")
    if args.changed_since is not None and not math.isfinite(args.changed_since):
        parser.error("Comparison cutoff must be finite")

    if args.verbose:
        print(f"Baseline: {args.baseline}")
        print(f"Current: {args.current}")
        print(f"Threshold: {args.threshold}%")
        print(f"Output: {args.output}")
        print()

    # Analyze
    analyzer = BenchmarkAnalyzer(
        args.baseline,
        args.current,
        args.threshold,
        args.changed_since,
        args.min_abs_ns,
    )
    results = analyzer.analyze()

    if args.verbose:
        print(f"Found {len(results)} benchmark results")

    # Generate report
    return analyzer.generate_report(args.output)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("\nInterrupted", file=sys.stderr)
        sys.exit(130)
    except (OSError, ValueError, OverflowError) as error:
        print(f"Benchmark analysis failed: {error}", file=sys.stderr)
        sys.exit(2)
