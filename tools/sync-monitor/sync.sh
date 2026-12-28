#!/usr/bin/env bash
# Runs neo-node in the background and prints its synchronisation progress until
# the node exits or the script is interrupted. Progress is read from the node
# itself: /healthz on the metrics listener when the profile enables
# [telemetry.metrics], otherwise getblockcount on the RPC port. Nothing is
# estimated or simulated.
#
# Usage:
#   bash tools/sync-monitor/sync.sh [--config <toml>] [--node <binary>] [--interval <seconds>]

set -euo pipefail

CONFIG_FILE=""
NODE_BIN=""
INTERVAL=5

usage() {
    cat <<'EOF'
Neo N3 node synchronisation runner

Usage: bash tools/sync-monitor/sync.sh [options]

Options:
  --config <toml>       Node profile (default: config/testnet-production.toml
                        if present, otherwise built-in TestNet)
  --node <binary>       neo-node executable (default: target/release/neo-node,
                        then neo-node on PATH)
  --interval <seconds>  Seconds between progress lines (default: 5)
  -h, --help            Show this help

The node resumes from whatever the configured storage already holds; there is
no separate "resume from height" switch. Press Ctrl+C to stop the node.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --config|--node|--interval)
            if [[ -z "${2:-}" ]]; then echo "$1 requires a value" >&2; exit 2; fi ;;
    esac
    case "$1" in
        --config) CONFIG_FILE="$2"; shift 2 ;;
        --node) NODE_BIN="$2"; shift 2 ;;
        --interval) INTERVAL="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done
if [[ ! "$INTERVAL" =~ ^[1-9][0-9]{0,3}$ ]] || (( INTERVAL > 3600 )); then
    echo "--interval must be between 1 and 3600 seconds" >&2
    exit 2
fi

# The paths above are relative to the repository root, not to the caller's
# working directory.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

LOG_DIR="logs"
REPORT_DIR="reports"

log_info() { echo "[INFO] $*"; }
log_warn() { echo "[WARN] $*" >&2; }
log_error() { echo "[ERROR] $*" >&2; }

# Prints the value of a key of a TOML table: config_value <file> <table> <key>.
# Comments and quotes are stripped; an absent key prints nothing.
config_value() {
    awk -v table="$2" -v key="$3" '
        $0 ~ "^[[:space:]]*\\[" table "\\][[:space:]]*$" { inside = 1; next }
        inside && /^[[:space:]]*\[/ { exit }
        inside && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
            sub(/^[^=]*=[[:space:]]*/, "")
            sub(/[[:space:]]*(#.*)?$/, "")
            gsub(/"/, "")
            print
            exit
        }
    ' "$1"
}

if [[ -z "$CONFIG_FILE" && -e config/testnet-production.toml ]]; then
    CONFIG_FILE="config/testnet-production.toml"
fi
if [[ -n "$CONFIG_FILE" && ! -f "$CONFIG_FILE" ]]; then
    log_error "config not found: $CONFIG_FILE"
    exit 1
fi

if [[ -z "$NODE_BIN" ]]; then
    if [[ -x "target/release/neo-node" ]]; then
        NODE_BIN="target/release/neo-node"
    elif command -v neo-node >/dev/null 2>&1; then
        NODE_BIN="neo-node"
    else
        log_error "neo-node not found; build it with: cargo build --release -p neo-node"
        exit 1
    fi
fi

if ! command -v curl >/dev/null 2>&1; then
    log_error "curl is required to read the node's progress"
    exit 1
fi

METRICS_URL=""
RPC_URL=""
if [[ -z "$CONFIG_FILE" ]]; then
    NODE_ARGS=(--network testnet)
    PROFILE="built-in TestNet"
    RPC_URL="http://127.0.0.1:20332"
else
    NODE_ARGS=(--config "$CONFIG_FILE")
    PROFILE="$CONFIG_FILE"
    if [[ "$(config_value "$CONFIG_FILE" telemetry.metrics enabled)" == "true" ]]; then
        METRICS_URL="http://127.0.0.1:$(config_value "$CONFIG_FILE" telemetry.metrics port)"
    fi
    if [[ "$(config_value "$CONFIG_FILE" rpc enabled)" == "true" ]]; then
        RPC_URL="http://127.0.0.1:$(config_value "$CONFIG_FILE" rpc port)"
    fi
fi
if [[ -z "$METRICS_URL" && -z "$RPC_URL" ]]; then
    log_error "the profile enables neither [telemetry.metrics] nor [rpc]; progress cannot be read"
    exit 1
fi

# Prints "<current height> <header height>" for the running node, or nothing
# while the node is still starting. /healthz answers 503 while the node lags,
# so its body is read rather than its status.
query_height() {
    local body
    if [[ -n "$METRICS_URL" ]]; then
        body="$(curl -q --noproxy '*' -s -m 3 "$METRICS_URL/healthz" 2>/dev/null || true)"
        local height header
        height="$(sed -n 's/.*"current_height":[[:space:]]*\([0-9]*\).*/\1/p' <<<"$body")"
        header="$(sed -n 's/.*"header_height":[[:space:]]*\([0-9]*\).*/\1/p' <<<"$body")"
        if [[ "$height" =~ ^[0-9]+$ ]]; then
            echo "$height ${header:-unknown}"
            return
        fi
    fi
    if [[ -n "$RPC_URL" ]]; then
        body="$(curl -q --noproxy '*' -s -m 3 -X POST -H "Content-Type: application/json" \
            -d '{"jsonrpc":"2.0","id":1,"method":"getblockcount","params":[]}' \
            "$RPC_URL" 2>/dev/null || true)"
        # getblockcount is the number of blocks, i.e. height + 1.
        if [[ "$body" =~ \"result\":[[:space:]]*([0-9]+) ]] && (( BASH_REMATCH[1] > 0 )); then
            local height=$(( BASH_REMATCH[1] - 1 ))
            echo "$height unknown"
        fi
    fi
}

format_uptime() {
    local total=$1
    printf '%dh%02dm' $(( total / 3600 )) $(( (total % 3600) / 60 ))
}

generate_report() {
    local log_file="$1" final_height="$2" started="$3" finished="$4" \
        first_height="$5" first_time="$6" last_time="$7" exit_code="$8"
    local report_file="$REPORT_DIR/final-sync-report-$(date +%Y%m%d-%H%M%S).md"
    local average="--"
    if [[ "$first_height" =~ ^[0-9]+$ && $last_time -gt $first_time ]]; then
        average="$(awk -v d=$(( final_height - first_height )) -v t=$(( last_time - first_time )) \
            'BEGIN { printf "%.1f", d / t }')"
    fi

    cat >"$report_file" <<EOF
# Neo N3 Node Sync Report

- Profile: \`$PROFILE\`
- Started: $started
- Stopped: $finished (node exit code $exit_code)
- First observed height: ${first_height:-unknown}
- Final height: ${final_height:-unknown}
- Average speed between first and last observation: $average blocks/s
- Node log: \`$log_file\`

The figures above are the heights the node reported while this script ran. No
validation was performed by the script; use \`docs/PROTOCOL_CONSISTENCY.md\`
to verify the stored chain.
EOF
    log_info "report written to $report_file"
}

mkdir -p "$LOG_DIR" "$REPORT_DIR"
LOG_FILE="$LOG_DIR/neo-sync-$(date +%Y%m%d-%H%M%S).log"
STARTED="$(date '+%Y-%m-%dT%H:%M:%S%z')"
START_TIME="$(date +%s)"

log_info "node:       $NODE_BIN"
log_info "profile:    $PROFILE"
log_info "log:        $LOG_FILE"
log_info "progress:   ${METRICS_URL:+$METRICS_URL/healthz }${RPC_URL:+$RPC_URL }"
log_info "press Ctrl+C to stop the node"

"$NODE_BIN" "${NODE_ARGS[@]}" >"$LOG_FILE" 2>&1 &
NODE_PID=$!

INTERRUPTED=0
on_signal() { INTERRUPTED=1; }
trap on_signal INT TERM

LAST_HEIGHT=""
LAST_TIME=$START_TIME
FIRST_HEIGHT=""
FIRST_TIME=""
HEIGHT=""

while kill -0 "$NODE_PID" 2>/dev/null; do
    # A sleep that is waited for keeps Ctrl+C responsive.
    sleep "$INTERVAL" &
    SLEEP_PID=$!
    wait "$SLEEP_PID" || true
    [[ "$INTERRUPTED" -eq 1 ]] && break
    kill -0 "$NODE_PID" 2>/dev/null || break

    read -r height header _ <<<"$(query_height)" || true
    now="$(date +%s)"
    if [[ -z "$height" ]]; then
        echo "[$(date '+%H:%M:%S')] node listener not answering yet"
        continue
    fi
    if [[ -z "$FIRST_HEIGHT" ]]; then
        FIRST_HEIGHT="$height"
        FIRST_TIME="$now"
    fi

    speed=""
    if [[ -n "$LAST_HEIGHT" && "$now" -gt "$LAST_TIME" && "$height" -gt "$LAST_HEIGHT" ]]; then
        speed="$(( (height - LAST_HEIGHT) / (now - LAST_TIME) )) blk/s"
    fi
    echo "[$(date '+%H:%M:%S')] block $height  header $header  ${speed:- --}  up $(format_uptime $(( now - START_TIME )))"
    if [[ $(( height % 100000 )) -eq 0 && "$height" -gt 0 && "$height" -ne "${LAST_HEIGHT:-0}" ]]; then
        log_info "milestone: block $height"
    fi

    HEIGHT="$height"
    LAST_HEIGHT="$height"
    LAST_TIME="$now"
done

if [[ "$INTERRUPTED" -eq 1 ]]; then
    log_warn "interrupted; stopping the node"
    kill -INT "$NODE_PID" 2>/dev/null || true
fi
EXIT_CODE=0
wait "$NODE_PID" || EXIT_CODE=$?
FINISHED="$(date '+%Y-%m-%dT%H:%M:%S%z')"

echo
if [[ "$EXIT_CODE" -eq 0 ]]; then
    log_info "node stopped cleanly at height ${HEIGHT:-unknown}"
else
    log_error "node exited with code $EXIT_CODE; see $LOG_FILE"
fi
generate_report "$LOG_FILE" "${HEIGHT:-}" "$STARTED" "$FINISHED" \
    "${FIRST_HEIGHT:-}" "${FIRST_TIME:-$START_TIME}" "$LAST_TIME" "$EXIT_CODE"
exit "$EXIT_CODE"
