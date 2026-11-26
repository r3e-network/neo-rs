#!/usr/bin/env bash
# Sanity check of the node's metrics listener and of the monitoring stack
# (Prometheus, Alertmanager, Grafana). Works for the compose stacks and for the
# native install of scripts/setup-monitoring.sh; see docs/MONITORING.md.
#
#   scripts/verify-monitoring.sh
#   NODE_URL=http://10.0.0.5:9090 PROMETHEUS_URL=http://127.0.0.1:9091 scripts/verify-monitoring.sh

set -u

NODE_URL="${NODE_URL:-http://127.0.0.1:9090}"
PROMETHEUS_URL="${PROMETHEUS_URL:-http://127.0.0.1:9091}"
ALERTMANAGER_URL="${ALERTMANAGER_URL:-http://127.0.0.1:9093}"
GRAFANA_URL="${GRAFANA_URL:-http://127.0.0.1:3000}"
# "user:password" for the Grafana checks that need a session (optional).
GRAFANA_AUTH="${GRAFANA_AUTH:-}"

GREEN='\033[0;32m'; YELLOW='\033[1;33m'; RED='\033[0;31m'; NC='\033[0m'
check_count=0; pass_count=0; warn_count=0; fail_count=0

check_step() { check_count=$((check_count + 1)); printf '[%d] %s... ' "$check_count" "$1"; }
success() { echo -e "${GREEN}ok${NC}${1:+  ($1)}"; pass_count=$((pass_count + 1)); }
warning() { echo -e "${YELLOW}warning${NC}  ($1)"; warn_count=$((warn_count + 1)); }
error() { echo -e "${RED}failed${NC}  ($1)"; fail_count=$((fail_count + 1)); }

http_code() { curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$1" 2>/dev/null || echo "000"; }
json() { command -v jq >/dev/null && jq -r "$@" 2>/dev/null; }

echo "======================================"
echo "Neo N3 monitoring verification"
echo "  node:        ${NODE_URL}"
echo "  prometheus:  ${PROMETHEUS_URL}"
echo "  alertmanager:${ALERTMANAGER_URL}"
echo "  grafana:     ${GRAFANA_URL}"
echo "======================================"
echo ""

# --- Node --------------------------------------------------------------------

check_step "Node liveness (${NODE_URL}/live)"
if [[ "$(http_code "${NODE_URL}/live")" == "200" ]]; then
    success
else
    error "nothing is listening; start the node with [telemetry.metrics] enabled or --health-port"
fi

check_step "Node readiness (/healthz, aliases /ready and /readyz)"
readiness="$(http_code "${NODE_URL}/healthz")"
for alias in ready readyz; do
    [[ "$(http_code "${NODE_URL}/${alias}")" == "$readiness" ]] \
        || error "/${alias} does not answer like /healthz"
done
health="$(curl -s --max-time 5 "${NODE_URL}/healthz" 2>/dev/null || true)"
if [[ "$readiness" == "200" ]]; then
    success "block $(json '.current_height' <<<"$health"), lag $(json '.lag' <<<"$health")"
elif [[ "$readiness" == "503" ]]; then
    warning "not ready: header lag $(json '.lag' <<<"$health") is over the limit (expected while syncing)"
else
    error "HTTP ${readiness}"
fi

check_step "Node metrics exposition"
metrics="$(curl -s --max-time 10 "${NODE_URL}/metrics" 2>/dev/null || true)"
required=(
    neo_node_info neo_block_height neo_header_height neo_verified_height
    neo_mempool_verified neo_mempool_unverified neo_connections neo_timeouts_total
    neo_storage_free_bytes neo_storage_total_bytes neo_fast_path_mode
    neo_storage_read_cache_hits_total neo_mpt_stage_seconds_total
)
missing=()
for family in "${required[@]}"; do
    grep -q "^# TYPE ${family} " <<<"$metrics" || missing+=("$family")
done
if [[ ${#missing[@]} -eq 0 ]]; then
    success "$(grep -c '^# TYPE ' <<<"$metrics") families"
else
    error "missing ${missing[*]}"
fi

if grep -q '^# TYPE neo_block_height ' <<<"$metrics"; then
    check_step "Chain progress"
    block="$(awk '/^neo_block_height /{print $2}' <<<"$metrics")"
    header="$(awk '/^neo_header_height /{print $2}' <<<"$metrics")"
    peers="$(awk '/^neo_connections /{print $2}' <<<"$metrics")"
    echo ""
    echo "      block ${block}, header ${header}, peers ${peers}"
    if [[ "${block:-0}" -gt 0 ]]; then success; else warning "block height is 0 (fresh node)"; fi
fi

# --- Prometheus --------------------------------------------------------------

check_step "Prometheus is healthy (${PROMETHEUS_URL})"
if [[ "$(http_code "${PROMETHEUS_URL}/-/healthy")" == "200" ]]; then success; else error "not answering"; fi

if command -v jq >/dev/null; then
    check_step "Prometheus scrapes the node (job neo-node)"
    targets="$(curl -s --max-time 5 "${PROMETHEUS_URL}/api/v1/targets?state=active" 2>/dev/null || true)"
    node_health="$(json '.data.activeTargets[] | select(.job=="neo-node") | .health' <<<"$targets" | head -1)"
    node_target="$(json '.data.activeTargets[] | select(.job=="neo-node") | .labels.instance' <<<"$targets" | head -1)"
    case "$node_health" in
        up) success "$node_target" ;;
        down) error "${node_target}: $(json '.data.activeTargets[] | select(.job=="neo-node") | .lastError' <<<"$targets" | head -1)" ;;
        *) error "no neo-node target; is this the stack from monitoring/?" ;;
    esac

    check_step "Alert rules are loaded"
    rules="$(curl -s --max-time 5 "${PROMETHEUS_URL}/api/v1/rules?type=alert" 2>/dev/null || true)"
    alert_count="$(json '[.data.groups[].rules[]] | length' <<<"$rules")"
    if [[ "${alert_count:-0}" -ge 15 ]]; then
        success "${alert_count} rules in $(json '.data.groups | length' <<<"$rules") groups"
    else
        error "expected 15 rules, found ${alert_count:-0}"
    fi

    check_step "Alertmanager is linked and healthy"
    linked="$(curl -s --max-time 5 "${PROMETHEUS_URL}/api/v1/alertmanagers" 2>/dev/null || true)"
    if json -e '.data.activeAlertmanagers | length > 0' <<<"$linked" >/dev/null 2>&1; then
        if [[ "$(http_code "${ALERTMANAGER_URL}/-/healthy")" == "200" ]]; then
            success
        else
            error "Alertmanager is not answering on ${ALERTMANAGER_URL}"
        fi
    else
        error "Prometheus has no active Alertmanager"
    fi
else
    check_step "Prometheus scrape target, rules and Alertmanager link"
    warning "jq is not installed; check ${PROMETHEUS_URL}/targets by hand"
fi

check_step "Alertmanager configuration (${ALERTMANAGER_URL})"
if command -v jq >/dev/null && [[ "$(http_code "${ALERTMANAGER_URL}/-/healthy")" == "200" ]]; then
    receivers="$(curl -s --max-time 5 "${ALERTMANAGER_URL}/api/v2/status" 2>/dev/null || true)"
    count="$(json '.config.originalReceivers | length' <<<"$receivers")"
    if [[ "${count:-0}" -ge 3 ]]; then success "${count} receivers"; else error "expected 3 receivers, found ${count:-0}"; fi
else
    warning "skipped (needs jq and a reachable Alertmanager)"
fi

# --- Grafana -----------------------------------------------------------------

check_step "Grafana is healthy (${GRAFANA_URL})"
grafana_code="$(http_code "${GRAFANA_URL}/api/health")"
if [[ "$grafana_code" == "200" ]]; then success; else error "HTTP ${grafana_code}"; fi

if [[ -n "$GRAFANA_AUTH" ]] && command -v jq >/dev/null; then
    check_step "Grafana datasource and dashboards"
    dashboards="$(curl -s --max-time 5 -u "$GRAFANA_AUTH" "${GRAFANA_URL}/api/search?type=dash-db" 2>/dev/null || true)"
    count="$(json 'length' <<<"$dashboards")"
    if [[ "${count:-0}" -ge 5 ]]; then success "${count} dashboards"; else error "expected 5 dashboards, found ${count:-0}"; fi
else
    check_step "Grafana datasource and dashboards"
    warning "skipped (set GRAFANA_AUTH=user:password)"
fi

# --- Summary -----------------------------------------------------------------

echo ""
echo "======================================"
echo "Verification summary"
echo "======================================"
echo -e "checks: ${check_count}  ${GREEN}passed: ${pass_count}${NC}  ${YELLOW}warnings: ${warn_count}${NC}  ${RED}failed: ${fail_count}${NC}"
echo ""
if [[ $fail_count -eq 0 ]]; then
    echo "Next steps:"
    echo "1. Open Grafana at ${GRAFANA_URL} (folder \"Neo N3\")"
    echo "2. Point the Alertmanager webhooks at your relay"
    echo "3. See docs/MONITORING.md for thresholds and troubleshooting"
    exit 0
fi
echo "See the troubleshooting table in docs/MONITORING.md"
exit 1
