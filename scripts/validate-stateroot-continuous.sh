#!/usr/bin/env bash
# Thin wrapper around the Python state-root validator.
# Usage:
#   ./scripts/validate-stateroot-continuous.sh [batch_size] [poll_interval_seconds]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VALIDATOR="$ROOT_DIR/scripts/continuous-stateroot-validation.py"

if [[ "${1:-}" == -h || "${1:-}" == --help ]]; then
    cat <<'USAGE'
Usage: scripts/validate-stateroot-continuous.sh [batch_size] [poll_interval_seconds]
The Python checker defaults to local MainNet RPC at http://127.0.0.1:10332
and MainNet references. Set LOCAL_RPC or LOCAL_CONFIG (TOML) and set
REFERENCE_RPCS for a different network. LOCAL_RPC takes precedence.
Set STATUS_FILE and RESUME_FILE separately for each network.
USAGE
    exit 0
fi
if (( $# > 2 )); then
    echo "error: expected [batch_size] [poll_interval_seconds]" >&2
    exit 2
fi
if [[ ! -f "$VALIDATOR" || ! -r "$VALIDATOR" ]]; then
    echo "error: missing checker: $VALIDATOR" >&2
    exit 2
fi

BATCH="${1:-500}"
POLL_INTERVAL="${2:-5}"

LOCAL_CONFIG="${LOCAL_CONFIG:-}"
LOCAL_RPC="${LOCAL_RPC:-}"
# The checker reads both local and reference credentials from the environment.
if [[ -n "${LOCAL_RPC_USER:-}" ]]; then export NEO_RPC_USER="$LOCAL_RPC_USER"; fi
if [[ -n "${LOCAL_RPC_PASS:-}" ]]; then export NEO_RPC_PASS="$LOCAL_RPC_PASS"; fi

REFERENCE_RPCS="${REFERENCE_RPCS:-}"

STATUS_FILE="${STATUS_FILE:-/tmp/stateroot-validation.json}"
RESUME_FILE="${RESUME_FILE:-/tmp/stateroot-last-validated}"

ARGS=(
    "--batch" "$BATCH"
    "--poll-interval" "$POLL_INTERVAL"
    "--status-file" "$STATUS_FILE"
    "--resume-file" "$RESUME_FILE"
)

if [[ -n "$LOCAL_RPC" ]]; then
    ARGS+=("--local" "$LOCAL_RPC")
elif [[ -n "$LOCAL_CONFIG" ]]; then
    if [[ ! -f "$LOCAL_CONFIG" || ! -r "$LOCAL_CONFIG" ]]; then
        echo "error: LOCAL_CONFIG is not a readable file: $LOCAL_CONFIG" >&2
        exit 2
    fi
    ARGS+=("--local-config" "$LOCAL_CONFIG")
fi

if [[ -n "$REFERENCE_RPCS" ]]; then
    ARGS+=("--reference" "$REFERENCE_RPCS")
fi

exec python3 "$VALIDATOR" "${ARGS[@]}"
