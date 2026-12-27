#!/usr/bin/env python3
"""Report a dense MainNet state-root verification campaign.

* ``--offline-run DIR`` validates a fresh canonical mainnet-state-verifier run.
  The verifier indexes the reference file by height and compares each executed
  root starting at genesis. This reporter checks the summary and audit stream,
  then limits a successful claim to the requested range.

* ``--gate-only``  parse the output of
  ``scripts/download_reference_roots.py --verify-only`` and decide PASS/FAIL.
  The gate is a *precondition*: if the reference file is not complete for the
  campaign range, the campaign must refuse to run.

* legacy report mode (default)  parse the importer log + exit code and emit a JSON
  report under ``outputs/`` with observations and a contiguous-range claim only
  when complete clean evidence is present.

Fail-closed rules (the whole point of this tool):
  * An aborted run exits non-zero and is reported as ``diverged``/``aborted``.
  * A partial (bounded) run is reported as ``partial``; it is NEVER labelled a
    verified contiguous full range.
  * Legacy imports need exit code 0, an explicit clean-completion marker, no
    parsed mismatch, ``final_height == range_end``, and an observed reference
    gate load covering the campaign range.
  * Every non-clean status has a null verified contiguous prefix. Divergence,
    final-height, and flush markers are observations, not proof of a contiguous
    prefix: a resumed importer may have skipped earlier blocks.

Exit codes: 0 = clean full pass (report mode) / gate effectively passed
(--gate-only); 1 = anything else; 2 = usage error.
"""

from __future__ import annotations

import argparse
import json
import re
import struct
import sys
from datetime import datetime, timezone
from pathlib import Path

# Known-bad / historically sensitive heights: an abort AT one of these is an
# expected stop, not a surprise. 5107 = CommitteeInfoContract.setInfo (first
# divergence); 21373 = GasToken fee-burn divergence; the rest are historical
# reproducers.
DEFAULT_EXPECTED_STOPS = [5107, 21373, 980196, 1465790]

MISMATCH_RE = re.compile(
    r"state root mismatch at height (\d+): computed "
    r"(0x[0-9a-fA-F]{64}), expected (0x[0-9a-fA-F]{64}), "
    r"put_count (\d+), del_count (\d+)"
)
PERSIST_FAIL_RE = re.compile(r"failed to persist imported block (\d+)")
FINAL_HEIGHT_RE = re.compile(r'"final_height":(\d+)')
FLUSH_HEIGHT_RE = re.compile(r'"persisted_height":(\d+)')
COMPLETED_RE = re.compile(r"completed \.acc import")
REFERENCE_GATE_LOADED_RE = re.compile(
    r"loaded (\d+) reference state roots for validation covering heights "
    r"\[(\d+), (\d+)\]"
)
OFFLINE_MISMATCH_RE = re.compile(
    r"offline state root mismatch at height (\d{1,10}): local=(0x[0-9a-fA-F]{64}) "
    r"reference=(0x[0-9a-fA-F]{64})\b"
)
AUDIT_HASH = re.compile(r"0x[0-9a-f]{64}")
MAX_AUDIT_LINE = 64 * 1024
MAX_BLOCK_BYTES = 32 * 1024 * 1024


def _norm_root(value: str) -> str:
    text = value.strip().lower()
    if not text.startswith("0x"):
        text = "0x" + text
    return text


def parse_gate_output(text: str) -> dict:
    """Parse the human output of download_reference_roots.py --verify-only."""
    def grab(label: str) -> int | None:
        fields = re.findall(rf"^{re.escape(label)}[ \t]*:[ \t]*(.*)$", text, re.MULTILINE)
        if len(fields) != 1:
            return None
        suffix = r"(?: \(lines\) \+ 0 bad-root \+ 0 no-root)?" if label == "malformed" else ""
        match = re.fullmatch(r"([0-9]{1,20})" + suffix, fields[0].rstrip())
        return int(match[1]) if match else None

    present = grab("present")
    missing = grab("missing")
    duplicates = grab("duplicates")
    malformed = grab("malformed")
    out_of_range = grab("out-of-range")
    exists = re.findall(r"^file exists[ \t]*:[ \t]*(.*)$", text, re.MULTILINE) == ["True"]
    # Older transcripts omitted the sidecar line. A present line must be
    # unambiguous and agree with a successful check.
    sidecars = re.findall(r"^failure file[ \t]*:[ \t]*(.*)$", text, re.MULTILINE)
    failures = 0
    if sidecars:
        match = re.fullmatch(r".+ -> ([0-9]{1,20}) recorded failures", sidecars[0])
        failures = int(match[1]) if len(sidecars) == 1 and match else None
    marks = re.findall(r"^GATE: (.*)$", text, re.MULTILINE)
    gate_pass = len(marks) == 1 and marks[0].rstrip() in (
        "PASS", "PASS - exactly one well-formed root for every height in range",
    )
    fail_block = re.search(r"^GATE: FAIL\s*$((?:\n\s+- .*)*)", text, re.MULTILINE)
    fail_reasons = (
        [line.strip()[2:].strip() for line in fail_block.group(1).splitlines() if line.strip()]
        if fail_block and len(marks) == 1
        else []
    )
    return {
        "exists": exists,
        "present": present,
        "missing": missing,
        "duplicates": duplicates,
        "malformed": malformed,
        "out_of_range": out_of_range,
        "recorded_failures": failures,
        "gate_pass_exact": gate_pass,
        "gate_fail_reasons": fail_reasons,
    }


def gate_effectively_passed(rep: dict, span: int) -> bool:
    """Require explicit gate success and exact, clean campaign coverage.

    Out-of-range records (heights beyond ``range_end``) are tolerated: the node
    only compares the heights it actually executes, so extra roots are harmless.
    Every required counter must be present; missing counters never mean zero.
    """
    required_zero = ("missing", "duplicates", "malformed")
    extra = rep.get("out_of_range")
    if (span <= 0 or rep.get("exists") is not True or rep.get("present") != span
            or any(rep.get(key) != 0 for key in required_zero)
            or type(extra) is not int or extra < 0 or rep.get("recorded_failures") != 0):
        return False

    reasons = rep.get("gate_fail_reasons") or []
    if extra == 0:
        return rep.get("gate_pass_exact") is True and not reasons
    # A longer (otherwise complete) file produces exactly this one reason.
    return rep.get("gate_pass_exact") is False and reasons == [f"{extra} out-of-range heights"]


def _gate_matches(args: argparse.Namespace, text: str, rep: dict | None) -> bool:
    """Use the same evidence for preflight and for the final report."""
    offline = getattr(args, "offline_run", None) is not None
    first = 0 if offline else args.range_start
    span = args.range_end - first + 1
    if not rep or not gate_effectively_passed(rep, span):
        return False
    if not offline:
        return True
    # An offline replay always starts at genesis, even for a subrange claim.
    ranges = re.findall(r"^range[ \t]*:[ \t]*(.*)$", text, re.MULTILINE)
    if len(ranges) != 1 or not re.fullmatch(
            rf"\[0, {args.range_end}\]\s+\({span} heights\)", ranges[0]):
        return False
    paths = re.findall(r"^output[ \t]*:[ \t]*(.*)$", text, re.MULTILINE)
    try:
        return len(paths) == 1 and Path(paths[0]).samefile(args.reference_file)
    except (OSError, ValueError):
        return False


def parse_import_log(text: str) -> dict:
    """Extract divergence, progress, and active reference-gate markers."""
    mismatches = [
        {
            "height": int(m.group(1)),
            "computed": _norm_root(m.group(2)),
            "expected": _norm_root(m.group(3)),
            "put_count": int(m.group(4)),
            "del_count": int(m.group(5)),
        }
        for m in MISMATCH_RE.finditer(text)
    ]
    mismatches.sort(key=lambda r: r["height"])

    persist_fails = [int(m.group(1)) for m in PERSIST_FAIL_RE.finditer(text)]
    final_heights = [int(m.group(1)) for m in FINAL_HEIGHT_RE.finditer(text)]
    flush_heights = [int(m.group(1)) for m in FLUSH_HEIGHT_RE.finditer(text)]
    reference_gate_loads = list(REFERENCE_GATE_LOADED_RE.finditer(text))
    reference_gate_load = reference_gate_loads[-1] if reference_gate_loads else None
    return {
        "mismatches": mismatches,
        "first_mismatch": mismatches[0] if mismatches else None,
        "persist_fail_height": max(persist_fails) if persist_fails else None,
        "final_height": max(final_heights) if final_heights else None,
        "last_flush_height": max(flush_heights) if flush_heights else None,
        "clean_completion": bool(COMPLETED_RE.search(text)),
        "reference_gate_active": reference_gate_load is not None,
        "reference_gate_count": (
            int(reference_gate_load.group(1)) if reference_gate_load else None
        ),
        "reference_gate_range": (
            [int(reference_gate_load.group(2)), int(reference_gate_load.group(3))]
            if reference_gate_load
            else None
        ),
    }


def _unique_fields(pairs: list) -> dict:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON field")
    return result


def _invalid_number(token: str):
    raise ValueError(f"invalid JSON number {token}")


_DECODER = json.JSONDecoder(object_pairs_hook=_unique_fields, parse_constant=_invalid_number)


def _object(raw: bytes) -> dict:
    obj = _DECODER.decode(raw.decode("utf-8"))
    if not isinstance(obj, dict):
        raise ValueError("expected a JSON object")
    return obj


def _unsigned(obj: dict, name: str, limit: int) -> int:
    n = obj.get(name)
    if type(n) is not int or not 0 <= n <= limit:
        raise ValueError(f"invalid {name}")
    return n


def _require_int(obj: dict, name: str, expected: int) -> None:
    if type(obj.get(name)) is not int or obj[name] != expected:
        raise ValueError(f"expected {name}={expected}")


def _check_audit(path: Path, package, through: int, package_end: int) -> None:
    """Check one bounded line per height. Root comparison is done by ReferenceGate."""
    size = package.seek(0, 2)
    offset = 8
    with path.open("rb") as stream:
        for height in range(through + 1):
            try:
                line = stream.readline(MAX_AUDIT_LINE + 1)
                if len(line) > MAX_AUDIT_LINE or not line.endswith(b"\n"):
                    raise ValueError("missing, oversized or unterminated audit record")
                row = _object(line)
                _require_int(row, "height", height)
                for key in ("state_root", "block_hash"):
                    if not isinstance(row.get(key), str) or not AUDIT_HASH.fullmatch(row[key]):
                        raise ValueError(f"invalid {key}")
                _unsigned(row, "transaction_count", 65535)
                if row.get("receipts_verified") is not False:
                    raise ValueError("unexpected receipt claim")
                _require_int(row, "receipt_count", 0)
                _require_int(row, "offline_block_offset", offset)
                end = _unsigned(row, "offline_next_offset", size)
                length = end - offset - 4
                if not 0 < length <= MAX_BLOCK_BYTES:
                    raise ValueError("invalid block length")
                # Validate the two frame boundaries without rereading the
                # entire package. A bounded campaign can end inside the file.
                if height == 0 or height == through:
                    package.seek(offset)
                    if package.read(4) != struct.pack("<I", length):
                        raise ValueError("audit boundary differs from .acc length")
                offset = end
            except ValueError as exc:
                raise ValueError(f"audit height {height} rejected ({exc})") from exc
        if stream.read(1):
            raise ValueError("audit continues beyond the last executed height")
    if (through == package_end) != (offset == size):
        raise ValueError("audit end is inconsistent with the package end")


def _offline_summary(args: argparse.Namespace) -> dict:
    directory = Path(args.offline_run)
    with (directory / "last-run.json").open("rb") as stream:
        raw = stream.read(1024 * 1024 + 1)
    if len(raw) > 1024 * 1024:
        raise ValueError("oversized offline summary")
    record = _object(raw)
    if (record.get("network") != "mainnet" or record.get("execution_mode") != "canonical"
            or record.get("initial_height", -1) is not None
            or record.get("receipts_verified") is not False
            or record.get("local_replay_only") is not False):
        raise ValueError("expected a fresh canonical MainNet replay with reference roots")
    for name, expected in (("source", args.acc_file), ("reference_roots", args.reference_file)):
        path = record.get(name)
        if (not isinstance(path, str) or not expected or not Path(path).is_file()
                or not Path(path).samefile(expected) or not Path(path).stat().st_size):
            raise ValueError(f"missing or inconsistent {name}")
    with Path(args.acc_file).open("rb") as package:
        header = package.read(8)
        if len(header) != 8:
            raise ValueError("incomplete .acc header")
        start, count = struct.unpack("<II", header)
        if start or not count:
            raise ValueError("expected a non-empty .acc package starting at genesis")
        _require_int(record, "package_start", 0)
        _require_int(record, "package_end", count - 1)
        target = _unsigned(record, "target_height", count - 1)
        through = _unsigned(record, "verified_through", target)
        if record.get("complete_for_target") is not (through == target):
            raise ValueError("completion flag disagrees with last executed height")
        _require_int(record, "blocks_executed_this_run", through + 1)
        _require_int(record, "reference_roots_compared", through + 1)
        _check_audit(directory / "verified.jsonl", package, through, count - 1)
    return record


def _offline_observations(args: argparse.Namespace, text: str, gate_ok: bool, notes: list) -> dict:
    parsed = parse_import_log("")
    mismatch = OFFLINE_MISMATCH_RE.search(text)
    if mismatch:
        height = int(mismatch[1])
        parsed["first_mismatch"] = {
            "height": height, "computed": _norm_root(mismatch[2]),
            "expected": _norm_root(mismatch[3]), "put_count": None, "del_count": None,
        }
        parsed["persist_fail_height"] = height
    elif gate_ok and args.import_exit_code == 0:
        try:
            if "offline state root mismatch" in text:
                raise ValueError("unreadable offline mismatch record")
            record = _offline_summary(args)
        except (OSError, ValueError, RecursionError) as exc:
            notes.append(f"Offline evidence rejected ({exc}).")
        else:
            through = record["verified_through"]
            parsed.update(
                final_height=through, clean_completion=record["complete_for_target"],
                reference_gate_active=True, reference_gate_range=[0, through],
                reference_gate_count=record["reference_roots_compared"],
            )
    return parsed


def build_report(args: argparse.Namespace) -> tuple[dict, int]:
    range_start, range_end = args.range_start, args.range_end
    offline = getattr(args, "offline_run", None) is not None
    if not 0 <= range_start <= range_end <= 0xffffffff or (offline and not args.offline_run):
        print("expected ordered unsigned 32-bit heights and a non-empty offline directory if set",
              file=sys.stderr)
        return {}, 2
    span = range_end - range_start + 1
    notes: list[str] = []

    gate_text = ""
    if args.gate_output:
        try:
            gate_text = Path(args.gate_output).read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            notes.append(f"Unable to read reference gate output ({exc}).")
    gate_rep = parse_gate_output(gate_text) if gate_text else None
    gate_ok = args.gate_ok and _gate_matches(args, gate_text, gate_rep)
    record_count = args.reference_count
    if gate_ok and offline:
        # Count records, not line separators. The last line can lack a newline.
        record_count = gate_rep["present"] + gate_rep["out_of_range"]

    import_text = ""
    log_ok = True
    if args.import_log:
        try:
            import_text = Path(args.import_log).read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            notes.append(f"Unable to read run log ({exc}).")
            log_ok = False
    parsed = (_offline_observations(args, import_text, gate_ok and log_ok, notes)
              if offline else parse_import_log(import_text))
    reference_gate_range = parsed["reference_gate_range"]
    reference_gate_covers = bool(
        parsed["reference_gate_active"]
        and reference_gate_range is not None
        and reference_gate_range[0] <= range_start
        and reference_gate_range[1] >= range_end
    )

    expected_stops = set(args.expected_stops)

    # ---- Fail-closed classification --------------------------------------
    if not gate_ok:
        status = "gate_failed"
        notes.append(
            "Precondition gate did not pass: reference file is not complete for the "
            "campaign range; the import must not be treated as evidence."
        )
        prefix = None
    elif args.import_exit_code != 0 or (offline and parsed["first_mismatch"] is not None):
        first = parsed["first_mismatch"]
        if first is not None:
            status = "diverged"
            prefix = None
            if first["height"] in expected_stops:
                notes.append(
                    f"Divergence at height {first['height']} is a KNOWN expected stop."
                )
            if offline:
                notes.append(f"mainnet-state-verifier reported a divergence at height {first['height']}.")
            else:
                notes.append(
                    f"Import aborted at the first parsed state-root divergence (height "
                    f"{first['height']}). This is an observation only: a resumed "
                    f"importer may have skipped earlier blocks, so no contiguous "
                    f"prefix is claimed."
                )
        else:
            status = "aborted"
            # A flush checkpoint proves persistence, not contiguous root equality.
            prefix = None
            notes.append(
                "Abort without a parsed state-root divergence; no contiguous "
                "prefix can be claimed from progress markers alone (fail-closed)."
            )
            if parsed["persist_fail_height"] is not None:
                notes.append(
                    f"Importer failed to persist block "
                    f"{parsed['persist_fail_height']} (see raw log tail)."
                )
    else:
        final_height = parsed["final_height"]
        if (
            parsed["clean_completion"]
            and final_height == range_end
            and parsed["first_mismatch"] is None
            and reference_gate_covers
        ):
            status = "clean"
            prefix = {"start": range_start, "end": range_end}
            if offline:
                notes.append(
                    f"mainnet-state-verifier compared {range_end + 1} state roots from genesis. "
                    "The reporter checked the summary and audit sequence. Receipts were not verified."
                )
            else:
                notes.append(
                    "Clean completion marker, exact final_height==range_end, zero "
                    "parsed divergences, and an active reference-gate load covering "
                    "the campaign range."
                )
        else:
            status = "partial"
            prefix = None
            if offline:
                notes.append("The offline run did not prove the full requested range.")
            else:
                notes.append(
                    "Import exited 0 without complete clean evidence (explicit "
                    "completion marker, final_height==range_end, no parsed "
                    "divergence, and an observed reference-gate load covering the "
                    "campaign range are all required); no prefix is claimed."
                )

    if status == "clean" and offline:
        claim = (
            f"mainnet-state-verifier verified contiguous MainNet state roots "
            f"[{range_start}, {range_end}] against the supplied reference roots "
            "by canonical offline replay from genesis."
        )
    elif status == "clean":
        claim = (
            f"neo-rs state roots verified contiguous [{range_start}, {range_end}] "
            f"against C# reference via the in-import gate (fail-closed)."
        )
    else:
        claim = f"no verified contiguous range (status={status})."

    report = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "campaign": {
            "range_start": range_start,
            "range_end": range_end,
            "span": span,
            "config": args.config,
            "store": args.store,
            "acc_file": args.acc_file,
        },
        "reference": {
            "path": args.reference_file,
            "record_count": record_count,
            "verified_range": [range_start, range_end] if prefix else None,
            "gate": {
                "passed": bool(gate_ok),
                "raw": gate_rep,
                "active": parsed["reference_gate_active"],
                "count": parsed["reference_gate_count"],
                "range": parsed["reference_gate_range"],
            },
        },
        "import": {
            "log": args.import_log,
            "exit_code": args.import_exit_code,
            "clean_completion": parsed["clean_completion"],
            "final_height": parsed["final_height"],
            "last_flush_height": parsed["last_flush_height"],
        },
        "first_divergence": (
            {
                **parsed["first_mismatch"],
                "is_known_expected_stop": (
                    parsed["first_mismatch"]["height"] in expected_stops
                    if parsed["first_mismatch"]
                    else False
                ),
            }
            if parsed["first_mismatch"]
            else None
        ),
        "abort_height": parsed["persist_fail_height"],
        "expected_stops": sorted(expected_stops),
        "verified_contiguous_prefix": prefix,
        "status": status,
        "claim": claim,
        "notes": notes,
    }

    if offline:
        report["import"].update(evidence="mainnet-state-verifier", offline_run=str(args.offline_run))
    if args.log_tail_n > 0 and import_text:
        report["raw_log_tail"] = import_text.splitlines()[-args.log_tail_n :]

    return report, (0 if status == "clean" else 1)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--gate-only", action="store_true",
                   help="only evaluate the reference gate; exit 0 if effectively passed")
    p.add_argument("--gate-output", default=None, help="captured --verify-only output")
    p.add_argument("--range-start", type=int, required=True)
    p.add_argument("--range-end", type=int, required=True)
    p.add_argument("--offline-run", metavar="DIR",
                   help="check a fresh canonical mainnet-state-verifier last-run.json and verified.jsonl")
    p.add_argument("--import-log", default=None)
    p.add_argument("--import-exit-code", type=int, default=-1)
    p.add_argument("--gate-ok", type=lambda v: str(v).lower() in ("1", "true", "yes"),
                   default=True, help="whether the precondition gate passed")
    p.add_argument("--reference-file", default="data/reference_stateroots.jsonl")
    p.add_argument("--reference-count", type=int, default=None)
    p.add_argument("--config", default=None)
    p.add_argument("--store", default=None)
    p.add_argument("--acc-file", default=None)
    p.add_argument("--expected-stops", default=",".join(str(h) for h in DEFAULT_EXPECTED_STOPS))
    p.add_argument("--log-tail-n", type=int, default=40)
    p.add_argument("--out", default=None, help="report path (default: outputs/mainnet-campaign-<ts>.json)")
    args = p.parse_args(argv)

    if args.expected_stops.strip():
        args.expected_stops = [int(x) for x in args.expected_stops.split(",") if x.strip()]
    else:
        args.expected_stops = []

    if not 0 <= args.range_start <= args.range_end <= 0xffffffff or args.offline_run == "":
        p.error("expected ordered unsigned 32-bit heights and a non-empty --offline-run if set")
    span = args.range_end - (0 if args.offline_run is not None else args.range_start) + 1
    if args.gate_only:
        text = ""
        if args.gate_output and Path(args.gate_output).exists():
            text = Path(args.gate_output).read_text(encoding="utf-8", errors="replace")
        rep = parse_gate_output(text) if text else {"present": None}
        ok = _gate_matches(args, text, rep)
        print(json.dumps({"gate_effective_pass": ok, "span": span, "parsed": rep}))
        return 0 if ok else 1

    report, rc = build_report(args)
    if not report:
        return rc

    out = args.out
    if not out:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        out = f"outputs/mainnet-campaign-{args.range_start}-{args.range_end}-{stamp}.json"
    out_path = Path(out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    report["report_path"] = str(out_path)
    out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Report -> {out_path}")
    print(f"status={report['status']} prefix={report['verified_contiguous_prefix']}")
    return rc


if __name__ == "__main__":
    sys.exit(main())
