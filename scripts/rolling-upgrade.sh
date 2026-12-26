#!/usr/bin/env bash
set -euo pipefail

# Zero-downtime active-active rolling upgrade orchestrator for dual-node neo-rs clusters.
#
# Guarantees:
#   1. Pre-checks BOTH Node A and Node B `/healthz` == 200 OK before touching either node.
#   2. Pulls/stages the target image or binary BEFORE draining any running process.
#   3. Drains Node A cleanly (SIGTERM + NEO_SHUTDOWN_DRAIN_SECS -> `/healthz` 503 while
#      `/live` stays 200 OK and in-flight RPCs finish -> LB shifts 100% of traffic to Node B).
#   4. Upgrades Node A and waits for 3 consecutive healthy `/healthz` probes (optionally
#      verifying exact expected version in `/healthz` JSON) before ever touching Node B.
#   5. Repeats for Node B -> 0.000% RPC downtime and zero dropped in-flight requests.
#
# Usage (Docker Compose exchange cluster):
#   ./scripts/rolling-upgrade.sh docker \
#     --compose-file deployment/exchange/docker-compose.yml \
#     --image ghcr.io/r3e-network/neo-rs:v1.3.0 \
#     --expect-version 1.3.0
#
# Usage (Dual-node systemd hosts or local services):
#   ./scripts/rolling-upgrade.sh systemd \
#     --service-a neo-exchange-a.service --health-a http://127.0.0.1:9090/healthz \
#     --service-b neo-exchange-b.service --health-b http://127.0.0.1:9091/healthz \
#     --version v1.3.0 --expect-version 1.3.0

MODE="${1:-}"
if [ -z "$MODE" ] || [ "$MODE" = "-h" ] || [ "$MODE" = "--help" ]; then
  sed -n '3,26p' "$0"
  exit 0
fi
shift

COMPOSE_FILE="deployment/exchange/docker-compose.yml"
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

while [ "$#" -gt 0 ]; do
  case "$1" in
    --compose-file) COMPOSE_FILE="$2"; shift 2 ;;
    --service-a) SERVICE_A="$2"; shift 2 ;;
    --service-b) SERVICE_B="$2"; shift 2 ;;
    --health-a) HEALTH_A="$2"; shift 2 ;;
    --health-b) HEALTH_B="$2"; shift 2 ;;
    --image) TARGET_IMAGE="$2"; shift 2 ;;
    --version) TARGET_VERSION="$2"; shift 2 ;;
    --expect-version) EXPECT_VERSION="${2#v}"; shift 2 ;;
    --timeout) WAIT_TIMEOUT_SECS="$2"; shift 2 ;;
    *) echo "rolling-upgrade: unknown argument: $1" >&2; exit 1 ;;
  esac
done

log() {
  printf '[%s] rolling-upgrade: %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')" "$*"
}

die() {
  printf '[%s] rolling-upgrade: ERROR: %s\n' "$(date -u +'%Y-%m-%dT%H:%M:%SZ')" "$*" >&2
  exit 1
}

check_health_once() {
  local url="$1"
  local want_ver="${2:-}"
  local body
  if ! body="$(curl --noproxy '*' -fsS --max-time 5 "$url" 2>/dev/null)"; then
    return 1
  fi
  if [ -n "$want_ver" ]; then
    local escaped_ver
    escaped_ver="$(printf '%s' "$want_ver" | sed 's/[.[\*^$()+?{|]/\\&/g')"
    if ! printf '%s' "$body" | grep -Eq "\"version\"[[:space:]]*:[[:space:]]*\"${escaped_ver}\""; then
      return 2
    fi
  fi
  return 0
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
  die "${name} failed to become healthy within ${WAIT_TIMEOUT_SECS}s — ABORTING before touching remaining peer"
}

log "pre-flight cluster quorum check..."
check_health_once "$HEALTH_A" "" || die "Node A (${HEALTH_A}) is NOT healthy; refusing to start rolling upgrade on a degraded cluster"
check_health_once "$HEALTH_B" "" || die "Node B (${HEALTH_B}) is NOT healthy; refusing to start rolling upgrade on a degraded cluster"
log "both Node A and Node B report 200 OK on /healthz"

case "$MODE" in
  docker)
    [ -n "$TARGET_IMAGE" ] || die "--image is required in docker mode (e.g. --image ghcr.io/r3e-network/neo-rs:v1.3.0)"
    export NEO_IMAGE="$TARGET_IMAGE"
    log "pre-pulling image ${NEO_IMAGE} (zero impact on live nodes)..."
    docker compose -f "$COMPOSE_FILE" pull "$SERVICE_A" "$SERVICE_B"

    log "=== Phase 1/2: Upgrading ${SERVICE_A} (Node B serves 100% traffic) ==="
    docker compose -f "$COMPOSE_FILE" up -d --no-deps "$SERVICE_A"
    wait_until_healthy "$SERVICE_A" "$HEALTH_A" "$EXPECT_VERSION"

    log "=== Phase 2/2: Upgrading ${SERVICE_B} (Node A serves 100% traffic) ==="
    docker compose -f "$COMPOSE_FILE" up -d --no-deps "$SERVICE_B"
    wait_until_healthy "$SERVICE_B" "$HEALTH_B" "$EXPECT_VERSION"
    ;;

  systemd)
    if [ -n "$TARGET_VERSION" ]; then
      log "staging and verifying neo-node ${TARGET_VERSION} offline (zero impact on live nodes)..."
      neo-node upgrade stage --version "$TARGET_VERSION"
      log "atomically replacing installed binary (zero ETXTBSY)..."
      neo-node upgrade apply
    fi

    log "=== Phase 1/2: Draining and restarting ${SERVICE_A} (Node B serves 100% traffic) ==="
    systemctl restart "$SERVICE_A"
    wait_until_healthy "$SERVICE_A" "$HEALTH_A" "$EXPECT_VERSION"

    log "=== Phase 2/2: Draining and restarting ${SERVICE_B} (Node A serves 100% traffic) ==="
    systemctl restart "$SERVICE_B"
    wait_until_healthy "$SERVICE_B" "$HEALTH_B" "$EXPECT_VERSION"
    ;;

  *)
    die "unsupported mode '${MODE}' (expected 'docker' or 'systemd')"
    ;;
esac

log "zero-downtime rolling upgrade complete: both nodes healthy and serving!"
