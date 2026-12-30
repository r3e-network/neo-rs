#!/usr/bin/env bash
set -euo pipefail

# Rolling upgrade for two exchange gateways. Requires curl and Python 3.
# Check each gateway directly. A load balancer must honor /healthz and allow
# enough time to drain connections. Monitor the peer throughout each restart.
# Check withdrawal relay separately. Health only identifies the configured
# role and whether RPC is enabled when those fields are available.
#
# Docker Compose. Repeat --compose-file in deployment order for all overrides.
# Use --project-name NAME if the existing deployment has a custom project name.
#   bash scripts/rolling-upgrade.sh docker \
#     --compose-file deployment/exchange/docker-compose.yml \
#     --image ghcr.io/r3e-network/neo-rs:v1.3.2 --expect-version 1.3.2
# After success, persist the same NEO_IMAGE in your deployment configuration.
#
# Two local systemd units sharing the installed neo-node executable:
#   NEO_UPGRADE_DIR=/var/lib/neo-node/upgrades bash scripts/rolling-upgrade.sh systemd \
#     --service-a neo-exchange-a.service --health-a http://127.0.0.1:9090/healthz \
#     --service-b neo-exchange-b.service --health-b http://127.0.0.1:9091/healthz \
#     --version v1.3.2 --expect-version 1.3.2
# A fresh rolling.* directory is retained for each installation. Omit
# --version to restart units with the existing installation.

MODE="${1:-}"
if [ -z "$MODE" ] || [ "$MODE" = "-h" ] || [ "$MODE" = "--help" ]; then
  sed -n '4,/^$/p' "$0"
  exit 0
fi
shift

COMPOSE_ARGS=()
PROJECT_NAME=""
SERVICE_A="neo-exchange-a"
SERVICE_B="neo-exchange-b"
HEALTH_A="http://127.0.0.1:9090/healthz"
HEALTH_B="http://127.0.0.1:9091/healthz"
TARGET_IMAGE=""
TARGET_VERSION=""
EXPECT_VERSION=""
WAIT_TIMEOUT_SECS=300
CONSECUTIVE_OK=3
POLL_INTERVAL_SECS=3

die() {
  printf '[%s] rolling-upgrade: ERROR: %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')" "$*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --compose-file)
      [[ "$MODE" == docker ]] || die "--compose-file requires docker mode"
      [[ -n ${2:-} && "$2" != - && "$2" != --* ]] || die "--compose-file requires a file path"
      COMPOSE_ARGS+=(-f "$2")
      shift 2 ;;
    --project-name)
      [[ "$MODE" == docker ]] || die "--project-name requires docker mode"
      [[ -z "$PROJECT_NAME" ]] || die "specify --project-name only once"
      [[ ${2:-} =~ ^[a-z0-9][a-z0-9_-]*$ ]] || die "invalid Compose project name"
      PROJECT_NAME="$2"
      shift 2 ;;
    --service-a) SERVICE_A="$2"; shift 2 ;;
    --service-b) SERVICE_B="$2"; shift 2 ;;
    --health-a) HEALTH_A="$2"; shift 2 ;;
    --health-b) HEALTH_B="$2"; shift 2 ;;
    --image) TARGET_IMAGE="$2"; shift 2 ;;
    --version) TARGET_VERSION="$2"; shift 2 ;;
    --expect-version) EXPECT_VERSION="${2#[vV]}"; shift 2 ;;
    --timeout) WAIT_TIMEOUT_SECS="$2"; shift 2 ;;
    *) echo "rolling-upgrade: unknown argument: $1" >&2; exit 1 ;;
  esac
done

log() {
  printf '[%s] rolling-upgrade: %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')" "$*"
}

check_health_once() {
  local url="$1" want_ver="$2" response
  if ! response="$(curl -q --noproxy '*' -sS --max-time 5 --max-filesize 1048576 \
          --write-out '\n%{http_code}' -- "$url" 2>/dev/null)"; then
    return 1
  fi
  # curl -f accepts a redirect. A /live body or a nested "version" is
  # insufficient evidence to remove the other replica from rotation.
  [[ "${response##*$'\n'}" == 200 ]] || return 1
  python3 -c '
import json, sys
try:
    body = json.load(sys.stdin)
except (ValueError, RecursionError):
    sys.exit(1)
if not isinstance(body, dict) or body.get("healthy") is not True:
    sys.exit(1)
# Older probes can omit these fields. Match --rpc-exchange compatibility
# in startup/cli.rs. A healthy read-only rpc role cannot relay withdrawals.
if "rpc_enabled" in body and body["rpc_enabled"] is not True:
    sys.exit("Gateway RPC is disabled or invalid in /healthz")
if "role" in body and body["role"] not in ("exchange", "full", "archive"):
    sys.exit("Gateway role in /healthz is incompatible with --rpc-exchange")
if sys.argv[1] and body.get("version") != sys.argv[1]:
    sys.exit(2)
' "$want_ver" <<< "${response%$'\n'*}"
}

check_pair() {
  check_health_once "$HEALTH_A" "$1" || die "Node A failed readiness or version check"
  check_health_once "$HEALTH_B" "$2" || die "Node B failed readiness or version check"
}

wait_until_healthy() {
  local name="$1"
  local url="$2"
  local want_ver="$3"
  local deadline=$(( $(date +%s) + WAIT_TIMEOUT_SECS ))
  local streak=0

  log "waiting for ${name} (${url}) to pass ${CONSECUTIVE_OK} consecutive /healthz checks (expect_version=${want_ver:-any})..."
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if check_health_once "$url" "$want_ver"; then
      streak=$((streak + 1))
      log "${name} healthy (${streak}/${CONSECUTIVE_OK})"
      if [ "$streak" -ge "$CONSECUTIVE_OK" ]; then
        return 0
      fi
    else
      streak=0
    fi
    sleep "$POLL_INTERVAL_SECS"
  done
  die "${name} failed to become healthy within ${WAIT_TIMEOUT_SECS}s"
}

restart_node() {
  local service="$1" url="$2"
  log "restarting ${service}"
  if [[ "$MODE" == docker ]]; then
    docker compose "${COMPOSE_ARGS[@]}" up -d --no-deps "$service"
  else
    systemctl restart "$service"
  fi
  wait_until_healthy "$service" "$url" "$EXPECT_VERSION"
}

[[ "$MODE" == docker || "$MODE" == systemd ]] || die "expected docker or systemd"
[[ -n "$SERVICE_A" && -n "$SERVICE_B" && "$SERVICE_A" != "$SERVICE_B" ]] ||
  die "two distinct services are required"
[[ -n "$HEALTH_A" && -n "$HEALTH_B" && "$HEALTH_A" != "$HEALTH_B" ]] ||
  die "two distinct node readiness URLs are required"
[[ "$WAIT_TIMEOUT_SECS" =~ ^[1-9][0-9]{0,8}$ ]] || die "invalid readiness timeout"
command -v python3 >/dev/null || die "python3 is required to verify readiness"
log "checking both nodes before staging"
check_pair "" ""

if [[ "$MODE" == docker ]]; then
  [[ -n "$TARGET_IMAGE" ]] || die "--image is required in docker mode"
  # Share the exact project and ordered file list between pull and both recreations.
  if (( ${#COMPOSE_ARGS[@]} == 0 )); then
    COMPOSE_ARGS=(-f deployment/exchange/docker-compose.yml)
  fi
  if [[ -n "$PROJECT_NAME" ]]; then
    COMPOSE_ARGS=(--project-name "$PROJECT_NAME" "${COMPOSE_ARGS[@]}")
  fi
  export NEO_IMAGE="$TARGET_IMAGE"
  log "pulling ${NEO_IMAGE}"
  docker compose "${COMPOSE_ARGS[@]}" pull "$SERVICE_A" "$SERVICE_B"
  check_pair "" ""
elif [[ -n "$TARGET_VERSION" ]]; then
  if [[ "$TARGET_VERSION" != latest ]]; then
    EXPECT_VERSION="${EXPECT_VERSION:-${TARGET_VERSION#[vV]}}"
    [[ "$EXPECT_VERSION" == "${TARGET_VERSION#[vV]}" ]] ||
      die "--expect-version disagrees with --version"
  fi
  # An immediate plan published directly into a supervised directory can
  # restart a process before this script is ready. Retain each run for rollback.
  upgrade_root="${NEO_UPGRADE_DIR:-.neo-upgrade}"
  mkdir -p -- "$upgrade_root"
  plan_dir="$(mktemp -d -- "$upgrade_root/rolling.XXXXXXXX")"
  log "staging ${TARGET_VERSION} in ${plan_dir} (retain for rollback)"
  neo-node upgrade stage --upgrade-dir "$plan_dir" --version "$TARGET_VERSION"
  if [[ "$TARGET_VERSION" == latest ]]; then
    version="$(python3 -c '
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    print(json.load(f)["target_version"].lstrip("vV"))
' "$plan_dir/upgrade-plan.json")"
    [[ -n "$version" && "${EXPECT_VERSION:-$version}" == "$version" ]] ||
      die "staged version differs from expected version"
    EXPECT_VERSION="$version"
  fi
  check_pair "" ""
  neo-node upgrade apply --upgrade-dir "$plan_dir"
  check_pair "" ""
fi

restart_node "$SERVICE_A" "$HEALTH_A"
check_pair "$EXPECT_VERSION" ""
restart_node "$SERVICE_B" "$HEALTH_B"
check_pair "$EXPECT_VERSION" "$EXPECT_VERSION"
log "both nodes passed the final readiness checks"
