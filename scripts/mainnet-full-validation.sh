#!/usr/bin/env bash
#
# mainnet-full-validation.sh — resumable orchestration for the MainNet [0, H]
# state-root validation campaign.
#
# Pipeline (each step is independently re-enterable):
#   1. verify-acc   Verify the downloaded `chain.0.acc.zip` MD5. Skipped when a
#                   matching checksum and local file identity are recorded.
#   2. unzip        Extract the inner `.acc` or verify an existing extraction.
#                   Refuse to replace a different file.
#   3. import       `neo-node --import-acc <acc> --import-only`. The importer is
#                   itself resumable (it skips blocks <= current height), and we
#                   also skip an unchanged complete import with a matching store.
#   4. height       Print the imported tip height (parsed from the import log).
#   5. node-start   Launch the validation node in the background and wait until
#                   its RPC answers `getblockcount`.
#   6. verify       Run `scripts/mainnet-full-verify.py` (fail-closed compare).
# The separate campaign command replays a fresh .acc prefix and compares
# the resulting state root with the reference at every height.
#
# A strict MainNet import from genesis has stopped at height 5,209. Both import
# and all use that node path. Only campaign reads REFERENCE_FILE.
#
# Two lanes (see docs/PROTOCOL_CONSISTENCY.md):
#   * DENSE = campaign uses mainnet-state-verifier with --reference-roots.
#     Each run has a new directory. Checks always start at genesis, even if
#     CAMPAIGN_START is later. This lane does not use the node's plugins or RPC.
#   * SAMPLED = `verify`. RPC getstateroot vs live C# seeds, stride >= 100,
#     --parallel <= 40 (the local RPC is capped at 100 rps and 40 connections).
#
# Usage:
#   scripts/mainnet-full-validation.sh [all|<step>] [--no-start-node]
#
# Environment overrides:
#   NEO_NODE_BIN           path to the neo-node binary (default: target/release/neo-node.exe)
#   NEO_STATE_VERIFIER_BIN  path to mainnet-state-verifier for the offline campaign
#   DATA_DIR               override node --storage and the ordinary marker directory
#   CONFIG                 node TOML (custom [storage].path used unless DATA_DIR is set)
#   NEO_IMPORT_STOP_HEIGHT optional early-stop height for a bounded smoke import
#   NODE_EXTRA_ARGS        extra flags appended to the node launch (e.g. pin a
#                          dead seed to keep an offline verify node off the network)
#   VERIFY_START / VERIFY_END  height range for the `verify` step
#   VERIFY_STRIDE          sample every N heights (default 100, minimum 100)
#   VERIFY_PARALLEL        verifier worker threads (default 32, range 1..40)
#   VERIFY_CHECKPOINT_DB   optional SQLite resume file, defaults to a JSON checkpoint
#   CAMPAIGN_START/END     reported range (default 0 .. 13141249, inclusive)
#   CAMPAIGN_STORE         dense-lane storage dir (default $DATA_DIR)
#   REFERENCE_FILE         C# reference jsonl (default data/reference_stateroots.jsonl)
#   CAMPAIGN_IMPORT_LOG  base path for fresh per-run UTC-stamped import logs
#   CAMPAIGN_GATE_LOG / CAMPAIGN_REPORT_DIR  dense-lane I/O
#   EXPECTED_STOPS         comma list of known expected-stop heights
#
# A campaign run that aborts (first divergence) exits NON-ZERO and writes
# `<store>/.campaign-aborted`; only a clean full pass writes `.campaign-complete`.
# A partial/sampled range is never reported as verified contiguous.
#
# Exit codes: 0 success, non-zero on the first failing step (fail-closed).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# ---- Paths -----------------------------------------------------------------
CONFIG="${CONFIG:-config/mainnet-full-validation.toml}"
DATA_DIR="${DATA_DIR:-}"
ACC_ZIP="${ACC_ZIP:-data/bootstrap/chain.0.acc.zip}"
ACC_FILE="${ACC_FILE:-data/bootstrap/chain.0.acc}"
ACC_MD5_EXPECTED="${ACC_MD5_EXPECTED:-998C67C307F16B2D3608C225B2E892AE}"
LOG_DIR="${LOG_DIR:-logs}"
IMPORT_LOG="${IMPORT_LOG:-${LOG_DIR}/mainnet-full-import.log}"
NODE_LOG="${NODE_LOG:-${LOG_DIR}/mainnet-full-node.log}"
RPC_URL="${RPC_URL:-http://127.0.0.1:10332}"
# Fan the C# reference getstateroot calls across all official seeds (the verifier
# splits on commas) for the sampled sweep.
REFERENCE_URL="${REFERENCE_URL-http://seed1.neo.org:10332,http://seed2.neo.org:10332,http://seed3.neo.org:10332,http://seed4.neo.org:10332,http://seed5.neo.org:10332}"

if [[ -z "${NEO_NODE_BIN:-}" ]]; then
  NEO_NODE_BIN=target/release/neo-node
  [[ ! -x "$NEO_NODE_BIN.exe" ]] || NEO_NODE_BIN+=.exe
fi
if [[ -z "${NEO_STATE_VERIFIER_BIN:-}" ]]; then
  NEO_STATE_VERIFIER_BIN=target/release/mainnet-state-verifier
  [[ ! -x "$NEO_STATE_VERIFIER_BIN.exe" ]] || NEO_STATE_VERIFIER_BIN+=.exe
fi

VERIFY_START="${VERIFY_START-0}"
VERIFY_END="${VERIFY_END-13141249}"
VERIFY_STRIDE="${VERIFY_STRIDE-100}"
# Two LOCAL-leg caps constrain this (neo-rpc):
#   * per-IP GCRA rate limiter: getstateroot is Standard tier = 100 rps / burst
#     200, enforced for 127.0.0.1 too -> the local leg is capped ~100 hps no
#     matter how many workers, and extra workers only add -32001 throttling.
#   * max_connections = 40 in config/mainnet-full-validation.toml -> holding
#     more than 40 keep-alive sockets exceeds the node's connection cap.
# So keep <= 40 (we run keep-alive, one connection per worker). The verifier
# retries -32001 with backoff, but backoff only burns quota; <=40 is the lever.
VERIFY_PARALLEL="${VERIFY_PARALLEL-32}"

# ---- Dense (gate-based) campaign lane --------------------------------------
CAMPAIGN_START="${CAMPAIGN_START-0}"
CAMPAIGN_END="${CAMPAIGN_END-13141249}"
CAMPAIGN_STORE="${CAMPAIGN_STORE:-${DATA_DIR:-data/mainnet-full-validation}}"
# The offline verifier also checks reference coverage before execution.
REFERENCE_FILE="${REFERENCE_FILE:-data/reference_stateroots.jsonl}"
CAMPAIGN_IMPORT_LOG="${CAMPAIGN_IMPORT_LOG:-${LOG_DIR}/mainnet-campaign-import.log}"
CAMPAIGN_GATE_LOG="${CAMPAIGN_GATE_LOG:-${LOG_DIR}/mainnet-campaign-refgate.log}"
CAMPAIGN_REPORT_DIR="${CAMPAIGN_REPORT_DIR:-outputs}"
CAMPAIGN_COMPLETE_MARKER="${CAMPAIGN_STORE}/.campaign-complete"
CAMPAIGN_ABORTED_MARKER="${CAMPAIGN_STORE}/.campaign-aborted"
EXPECTED_STOPS="${EXPECTED_STOPS:-5107,21373,980196,1465790}"

START_NODE=1

log() { echo "[$(date '+%F %T')] $*"; }
die() { echo "[$(date '+%F %T')] ERROR: $*" >&2; exit 1; }

rpc_ready() {
  python3 - "$RPC_URL" <<'PY' 2>/dev/null
import gzip, json, sys, urllib.request
url = sys.argv[1]
body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "getblockcount", "params": []}).encode()
req = urllib.request.Request(
    url, data=body,
    headers={"Content-Type": "application/json", "Accept-Encoding": "identity"},
)
try:
    with urllib.request.urlopen(req, timeout=5) as resp:
        raw = resp.read()
    # neo-rpc may reply with gzip even when identity is requested.
    if raw.startswith(b"\x1f\x8b"):
        raw = gzip.decompress(raw)
    body = json.loads(raw.decode("utf-8"))
    count = body.get("result")
    if (body.get("jsonrpc") != "2.0" or type(body.get("id")) is not int or body["id"] != 1
            or "error" in body or type(count) is not int or not 1 <= count <= 2**32):
        sys.exit(1)
    print(count - 1)
except Exception:
    sys.exit(1)
PY
}

# ---- Steps 1–3: verify, extract and import local files -----------------------
validation_files() {
  python3 -I -B scripts/mainnet_validation_files.py "$@"
}

step_verify_acc() {
  validation_files verify-acc -- "$ACC_ZIP" "$ACC_MD5_EXPECTED"
}

step_unzip() {
  validation_files unzip -- "$ACC_ZIP" "$ACC_FILE"
}

step_import() {
  validation_files import -- "$NEO_NODE_BIN" "$CONFIG" "$ACC_FILE" "$DATA_DIR" "$IMPORT_LOG"
}

# ---- Step 4: report height --------------------------------------------------
step_height() {
  if [[ -f "$IMPORT_MARKER" ]]; then
    log "height: $(cat "$IMPORT_MARKER")"
  elif [[ -f "$PARTIAL_MARKER" ]]; then
    log "height: $(cat "$PARTIAL_MARKER")"
  else
    log "height: no marker yet (import incomplete)"
  fi
  local tip
  if tip="$(rpc_ready)"; then
    log "height: RPC tip = $tip"
  fi
}

# ---- Step 5: start node -----------------------------------------------------
step_node_start() {
  local tip
  if tip="$(rpc_ready)"; then
    log "node-start: SKIP (RPC already answering, tip=$tip)"
    return 0
  fi
  [[ -x "$NEO_NODE_BIN" ]] || die "neo-node binary not found/executable: $NEO_NODE_BIN"
  mkdir -p "$LOG_DIR" "$DATA_DIR"

  log "node-start: launching (pid -> ${NODE_PID_FILE}, log -> ${NODE_LOG})"
  # NODE_EXTRA_ARGS lets an offline verification run pin a dead seed and stay at
  # the imported height (e.g. NODE_EXTRA_ARGS="--seed 127.0.0.1:9 --min-connections 0 --max-connections 1").
  local -a extra=()
  if [[ -n "${NODE_EXTRA_ARGS:-}" ]]; then
    read -r -a extra <<<"$NODE_EXTRA_ARGS"
  fi
  nohup env -u NEO_IMPORT_ACC "$NEO_NODE_BIN" --config "$CONFIG" --storage "$DATA_DIR" "${extra[@]}" >>"$NODE_LOG" 2>&1 &
  local node_pid=$!
  echo "$node_pid" >"$NODE_PID_FILE"

  local waited=0
  while (( waited < 120 )); do
    if ! kill -0 "$node_pid" 2>/dev/null; then
      rm -f -- "$NODE_PID_FILE"
      die "node exited before RPC startup (see $NODE_LOG)"
    fi
    if tip="$(rpc_ready)"; then
      log "node-start: RPC ready after ${waited}s (tip=$tip)"
      return 0
    fi
    sleep 2
    waited=$(( waited + 2 ))
  done
  die "node RPC did not become ready within 120s (see ${NODE_LOG})"
}

# ---- Step 6: verify ---------------------------------------------------------
height_value() {
  [[ "$2" =~ ^0*([0-9]{1,10})$ ]] && (( 10#${BASH_REMATCH[1]} <= 4294967295 )) ||
    die "$1 must be an unsigned 32-bit decimal height"
  printf '%s\n' "$(( 10#${BASH_REMATCH[1]} ))"
}

validate_verify_options() {
  [[ "$REFERENCE_URL" =~ [^,[:space:]] ]] || die "REFERENCE_URL is empty"
  if [[ -n "${VERIFY_CHECKPOINT_DB+x}" && ! "$VERIFY_CHECKPOINT_DB" =~ [^[:space:]] ]]; then
    die "VERIFY_CHECKPOINT_DB is empty"
  fi
  VERIFY_START="$(height_value VERIFY_START "$VERIFY_START")"
  VERIFY_END="$(height_value VERIFY_END "$VERIFY_END")"
  (( VERIFY_START <= VERIFY_END )) || die "VERIFY_START exceeds VERIFY_END"
  # Match decimal integers without Bash arithmetic (octal, expressions, overflow).
  [[ "$VERIFY_STRIDE" =~ ^0*[1-9][0-9]{2,}$ ]] ||
    die "VERIFY_STRIDE must be a decimal integer >= 100"
  [[ "$VERIFY_PARALLEL" =~ ^0*([1-9]|[1-3][0-9]|40)$ ]] ||
    die "VERIFY_PARALLEL must be a decimal integer from 1 to 40"
}

step_verify() {
  local -a checkpoint=(--checkpoint "${DATA_DIR}/verify-checkpoint.json")
  if [[ -n "${VERIFY_CHECKPOINT_DB:-}" ]]; then
    checkpoint=(--checkpoint-db "$VERIFY_CHECKPOINT_DB")
  fi
  log "verify: sampling over [${VERIFY_START}, ${VERIFY_END}] stride=${VERIFY_STRIDE} parallel=${VERIFY_PARALLEL}"
  python3 scripts/mainnet-full-verify.py \
    --local "$RPC_URL" \
    --reference "$REFERENCE_URL" \
    --start "$VERIFY_START" \
    --end "$VERIFY_END" \
    --stride "$VERIFY_STRIDE" \
    --parallel "$VERIFY_PARALLEL" \
    "${checkpoint[@]}" \
    --report-dir outputs
}

# ---- Separate dense offline campaign ----------------------------------------
step_campaign() {
  CAMPAIGN_START="$(height_value CAMPAIGN_START "$CAMPAIGN_START")"
  CAMPAIGN_END="$(height_value CAMPAIGN_END "$CAMPAIGN_END")"
  (( CAMPAIGN_START <= CAMPAIGN_END )) || die "CAMPAIGN_START exceeds CAMPAIGN_END"
  local end="$CAMPAIGN_END"
  if [[ -n "${NEO_IMPORT_STOP_HEIGHT:-}" ]] && (( NEO_IMPORT_STOP_HEIGHT < end )); then
    end="$NEO_IMPORT_STOP_HEIGHT"
  fi

  mkdir -p "$CAMPAIGN_STORE"
  # This marker describes only the last campaign. Ordinary imports are independent.
  rm -f -- "$CAMPAIGN_COMPLETE_MARKER"
  [[ -f "$ACC_FILE" ]] || die "campaign: missing extracted acc file: $ACC_FILE"
  [[ -f "$REFERENCE_FILE" ]] || die "campaign: missing reference file: $REFERENCE_FILE"
  [[ -x "$NEO_STATE_VERIFIER_BIN" ]] ||
    die "campaign: mainnet-state-verifier not found/executable: $NEO_STATE_VERIFIER_BIN"
  mkdir -p "$CAMPAIGN_REPORT_DIR" "$(dirname "$CAMPAIGN_IMPORT_LOG")" "$(dirname "$CAMPAIGN_GATE_LOG")"
  local run stamp gate_log import_log out
  run="$(mktemp -d "$CAMPAIGN_STORE/run-XXXXXXXX")"
  stamp="$(date -u '+%Y%m%dT%H%M%SZ')-${run##*/}"
  gate_log="$run/gate.log"
  import_log="$CAMPAIGN_IMPORT_LOG.$stamp"
  out="$CAMPAIGN_REPORT_DIR/mainnet-campaign-$CAMPAIGN_START-$CAMPAIGN_END-$stamp.json"
  log "campaign: checking [0,$CAMPAIGN_END] for requested range [$CAMPAIGN_START,$CAMPAIGN_END] in $run"

  # The downloader returns 1 even for an otherwise complete longer export.
  # Only the reporter can accept that case. Never reuse a previous gate log.
  local gate_rc=0 gate_ok=false import_rc=127 report_rc=0
  python3 scripts/download_reference_roots.py --verify-only \
    --start 0 --end "$CAMPAIGN_END" --output "$REFERENCE_FILE" >"$gate_log" 2>&1 || gate_rc=$?
  cp -- "$gate_log" "$CAMPAIGN_GATE_LOG"
  if (( gate_rc <= 1 )) && python3 scripts/mainnet_gate_report.py --gate-only \
      --offline-run "$run" --reference-file "$REFERENCE_FILE" \
      --gate-output "$gate_log" --range-start 0 --range-end "$CAMPAIGN_END" >/dev/null; then
    gate_ok=true
  fi
  log "campaign: gate verify-only exit=$gate_rc effective_pass=$gate_ok"

  : >"$import_log"
  if [[ "$gate_ok" == true ]]; then
    # ReferenceGate requires a fresh store and checks every executed height in order.
    # Canonical single-block execution stops at the first mismatched root.
    log "campaign: replay through $end (log -> $import_log)"
    import_rc=0
    "$NEO_STATE_VERIFIER_BIN" --offline-package "$ACC_FILE" --reference-roots "$REFERENCE_FILE" \
      --end "$end" --execution-mode canonical --disable-empty-block-batch \
      --batch-size 256 --batch-durable --data-path "$run/store" --audit-path "$run/verified.jsonl" \
      >"$import_log" 2>&1 || import_rc=$?
    log "campaign: verifier exit=$import_rc"
  else
    log "campaign: reference rejected (see $gate_log)"
  fi

  # Always report the original requested range, even after an explicit early stop.
  python3 scripts/mainnet_gate_report.py --offline-run "$run" \
    --gate-output "$gate_log" --range-start "$CAMPAIGN_START" --range-end "$CAMPAIGN_END" \
    --import-log "$import_log" --import-exit-code "$import_rc" --gate-ok "$gate_ok" \
    --reference-file "$REFERENCE_FILE" --store "$run/store" --acc-file "$ACC_FILE" \
    --expected-stops "$EXPECTED_STOPS" --out "$out" || report_rc=$?

  if [[ "$gate_ok" == true ]] && (( import_rc == 0 && report_rc == 0 && end == CAMPAIGN_END )); then
    printf 'clean range=[%s,%s] report=%s at=%s\n' \
      "$CAMPAIGN_START" "$CAMPAIGN_END" "$out" "$(date -u '+%FT%TZ')" >"$run/.complete"
    rm -f -- "$CAMPAIGN_ABORTED_MARKER"
    mv -- "$run/.complete" "$CAMPAIGN_COMPLETE_MARKER"
    log "campaign: CLEAN full pass -> $CAMPAIGN_COMPLETE_MARKER"
  else
    printf 'status=not-clean verifier_exit=%s range=[%s,%s] report=%s at=%s\n' \
      "$import_rc" "$CAMPAIGN_START" "$CAMPAIGN_END" "$out" "$(date -u '+%FT%TZ')" >"$run/.aborted"
    mv -- "$run/.aborted" "$CAMPAIGN_ABORTED_MARKER"
    log "campaign: NOT CLEAN -> $CAMPAIGN_ABORTED_MARKER"
    return 1
  fi
}

# ---- Driver -----------------------------------------------------------------
run_step() {
  if [[ "$1" == import || "$1" == all || "$1" == campaign ]] && [[ -n "${NEO_IMPORT_STOP_HEIGHT+x}" ]]; then
    NEO_IMPORT_STOP_HEIGHT="$(height_value NEO_IMPORT_STOP_HEIGHT "$NEO_IMPORT_STOP_HEIGHT")"
    export NEO_IMPORT_STOP_HEIGHT
  fi
  # Reject invalid sampling options before all starts a potentially long import.
  if [[ "$1" == verify || "$1" == all ]]; then
    validate_verify_options
  fi
  case "$1" in
    import|height|node-start|verify|all)
      if [[ -z "$DATA_DIR" ]]; then
        DATA_DIR="$(validation_files storage -- "$CONFIG")"
      fi
      IMPORT_MARKER="${DATA_DIR}/.import-complete"
      PARTIAL_MARKER="${DATA_DIR}/.import-partial"
      NODE_PID_FILE="${NODE_PID_FILE:-${DATA_DIR}/.node.pid}"
      ;;
  esac
  case "$1" in
    verify-acc) step_verify_acc ;;
    unzip)      step_unzip ;;
    import)     step_import ;;
    height)     step_height ;;
    node-start) step_node_start ;;
    verify)     step_verify ;;
    campaign)   step_campaign ;;
    all)
      step_verify_acc
      step_unzip
      step_import
      step_height
      if (( START_NODE )); then
        step_node_start
      fi
      local tip
      tip="$(rpc_ready)" || die "local RPC is unavailable after import"
      (( tip >= VERIFY_END )) || die "RPC tip $tip does not cover VERIFY_END=$VERIFY_END"
      step_verify
      ;;
    *) die "unknown step: $1" ;;
  esac
}

main() {
  local target="all"
  local arg
  for arg in "$@"; do
    case "$arg" in
      --no-start-node) START_NODE=0 ;;
      -h|--help) sed -n '2,/^# Exit codes:/p' "$0"; return 0 ;;
      *) target="$arg" ;;
    esac
  done
  log "=== mainnet-full-validation: step=${target} ==="
  # An if-condition on a function disables errexit throughout the function body.
  run_step "$target"
  log "=== mainnet-full-validation: step=${target} DONE ==="
}

main "$@"
