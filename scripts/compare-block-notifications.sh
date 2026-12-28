#!/usr/bin/env bash
# Compare application logs served by two nodes, or inspect a saved legacy trace.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  cat <<'USAGE'
Usage: scripts/compare-block-notifications.sh HEIGHT[-HEIGHT] [--verbose]

Set LOCAL_RPC to a running neo-rs RPC and CSHARP_RPC to a C# reference on
the same network. Both must retain ApplicationLogs for the inclusive range.
The comparison checks each block and transaction and prints the JSON report
path. It never launches a node, imports blocks or removes a data directory.

  LOCAL_RPC=http://127.0.0.1:10332 CSHARP_RPC=http://127.0.0.1:30332 \
    scripts/compare-block-notifications.sh 125000-125100

To read an existing legacy transaction trace instead, set SKIP_IMPORT=1,
TRACE_LOG and CSHARP_RPC. Only that mode accepts --json for JSON on stdout.
Use live mode for verification. Legacy traces are diagnostic only.
Set PYTHON to override python3.
USAGE
}

fail() {
  echo "error: $*" >&2
  exit 2
}

case "${1:-}" in
  -h|--help) usage; exit 0 ;;
  '') usage >&2; exit 2 ;;
esac
[[ "$1" =~ ^([0-9]{1,10})(-([0-9]{1,10}))?$ ]] || fail "expected HEIGHT or HEIGHT-HEIGHT"
start=$((10#${BASH_REMATCH[1]}))
end=$((10#${BASH_REMATCH[3]:-$start}))
(( start <= end && end <= 4294967295 )) || fail "invalid block range: $1"
shift

PYTHON="${PYTHON:-python3}"
command -v "$PYTHON" >/dev/null || fail "Python interpreter not found: $PYTHON"
[[ -n "${CSHARP_RPC:-}" ]] || fail "set CSHARP_RPC to the C# reference RPC URL"
legacy="${SKIP_IMPORT:-0}"
for arg in "$@"; do
  case "$arg" in
    --verbose) ;;
    --json) [[ "$legacy" == 1 ]] || fail "live comparisons write a JSON report. Omit --json" ;;
    *) fail "unknown argument: $arg" ;;
  esac
done

if [[ "$legacy" == 1 ]]; then
  # Current NEO_TRACE_BLOCK diagnostics no longer emit these legacy records.
  compare="$SCRIPT_DIR/find-first-tx-divergence.py"
  [[ -f "$compare" && -r "$compare" ]] || fail "missing comparator: $compare"
  [[ -f "${TRACE_LOG:-}" && -r "$TRACE_LOG" ]] || fail "set TRACE_LOG to a readable legacy trace"
  grep -qF "TRACE: tx execution result" "$TRACE_LOG" || fail "no transaction records in TRACE_LOG"
  exec "$PYTHON" "$compare" --block "$start-$end" --rust-log "$TRACE_LOG" \
    --csharp-rpc "$CSHARP_RPC" "$@"
fi

[[ "$legacy" == 0 ]] || fail "SKIP_IMPORT must be 0 or 1"
[[ -n "${LOCAL_RPC:-}" ]] || fail "set LOCAL_RPC to the neo-rs RPC URL"
compare="$SCRIPT_DIR/verify-protocol-consistency.py"
[[ -f "$compare" && -r "$compare" ]] || fail "missing comparator: $compare"
# The comparator resumes by height. A new run may use different nodes or networks.
journal="$(mktemp "${TMPDIR:-/tmp}/neo-applogs-$start-$end.XXXXXXXX")"
exec "$PYTHON" "$compare" compare-applogs --local "$LOCAL_RPC" --reference "$CSHARP_RPC" \
  --start "$start" --end "$end" --journal "$journal" "$@"
