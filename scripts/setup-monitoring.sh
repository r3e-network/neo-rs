#!/usr/bin/env bash
# Native (systemd) installation of the monitoring stack that monitoring/ contains.
#
# Renders the repository's Prometheus, Alertmanager and Grafana configuration
# for a node running on this host, installs the three services and starts them.
# For a node in Docker prefer `monitoring/docker-compose.yml`, which needs no
# rendering. See docs/MONITORING.md.
#
#   sudo scripts/setup-monitoring.sh [--force] [--skip-grafana]
#
# --force        replace an existing /etc/prometheus or /etc/alertmanager
# --skip-grafana install Prometheus and Alertmanager only

set -euo pipefail

PROMETHEUS_VERSION="3.5.0"
ALERTMANAGER_VERSION="0.28.1"

BASE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MONITORING_DIR="${BASE_DIR}/monitoring"
PROM_PORT="${PROMETHEUS_PORT:-9091}"      # 9090 belongs to the node
ALERTMANAGER_PORT="${ALERTMANAGER_PORT:-9093}"
NODE_METRICS="${NODE_METRICS_TARGET:-127.0.0.1:9090}"
WEBHOOK_BASE="${ALERT_WEBHOOK_BASE:-http://127.0.0.1:5001}"

FORCE=0
INSTALL_GRAFANA=1
for arg in "$@"; do
    case "$arg" in
        --force) FORCE=1 ;;
        --skip-grafana) INSTALL_GRAFANA=0 ;;
        -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

RED='\033[0;31m'; GREEN='\033[0;32m'; YELLOW='\033[1;33m'; NC='\033[0m'
log_info() { echo -e "${GREEN}[INFO]${NC} $1"; }
log_warn() { echo -e "${YELLOW}[WARN]${NC} $1"; }
log_error() { echo -e "${RED}[ERROR]${NC} $1" >&2; exit 1; }

check_prerequisites() {
    [[ $EUID -eq 0 ]] || log_error "run as root (systemd units live under /etc)"
    [[ -d /run/systemd/system ]] || log_error "systemd is not running on this host"
    [[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] \
        || log_error "the release archives are fetched for linux/amd64 only"
    local tool
    for tool in curl tar; do
        command -v "$tool" >/dev/null || log_error "missing tool: $tool"
    done
    for file in prometheus/prometheus.yml alertmanager/alertmanager.yml grafana/datasources.yml grafana/dashboards.yml; do
        [[ -f "${MONITORING_DIR}/${file}" ]] || log_error "${MONITORING_DIR}/${file} is missing"
    done
    log_info "prerequisites satisfied"
}

download() {
    local name="$1" version="$2" url="$3" dest="/usr/local/bin"
    local marker="${dest}/.${name}-${version}"
    if [[ -x "${dest}/${name}" && -f "${marker}" ]]; then
        log_info "${name} ${version} already installed"
        return
    fi
    local archive="/tmp/${name}-${version}.tar.gz"
    if [[ ! -f "$archive" ]]; then
        log_info "downloading ${name} v${version}"
        curl -fsSL --retry 3 -o "$archive" "$url" || log_error "failed to download ${name}"
    fi
    tar -xzf "$archive" -C /tmp
    install -m 0755 "/tmp/${name}-${version}.linux-amd64/${name}" "${dest}/${name}"
    if [[ -f "/tmp/${name}-${version}.linux-amd64/amtool" ]]; then
        install -m 0755 "/tmp/${name}-${version}.linux-amd64/amtool" "${dest}/amtool"
    fi
    # One marker per binary: the version last installed wins.
    rm -f "${dest}"/."${name}"-[0-9]*
    touch "$marker"
    log_info "${name} v${version} installed"
}

install_prometheus() {
    download prometheus "$PROMETHEUS_VERSION" \
        "https://github.com/prometheus/prometheus/releases/download/v${PROMETHEUS_VERSION}/prometheus-${PROMETHEUS_VERSION}.linux-amd64.tar.gz"

    if [[ -d /etc/prometheus && $FORCE -eq 0 ]]; then
        log_error "/etc/prometheus exists; pass --force to replace it"
    fi
    install -d -m 0755 /etc/prometheus/alerts
    install -d -m 0755 /etc/default

    # The compose file scrapes the node through host.docker.internal and puts the
    # Prometheus UI on its own port inside the container; on the host the node is
    # on loopback and already owns 9090.
    sed -e "s/host\.docker\.internal:9090/${NODE_METRICS}/" \
        -e "s/'alertmanager:9093'/'127.0.0.1:${ALERTMANAGER_PORT}'/" \
        "${MONITORING_DIR}/prometheus/prometheus.yml" > /etc/prometheus/prometheus.yml
    install -m 0644 "${MONITORING_DIR}"/prometheus/alerts/*.yml /etc/prometheus/alerts/

    cat > /etc/default/prometheus <<EOF
PROMETHEUS_ARGS="--config.file=/etc/prometheus/prometheus.yml \\
 --storage.tsdb.path=/var/lib/prometheus \\
 --storage.tsdb.retention.time=30d \\
 --web.listen-address=127.0.0.1:${PROM_PORT} \\
 --web.enable-lifecycle"
EOF

    cat > /etc/systemd/system/prometheus.service <<'EOF'
[Unit]
Description=Prometheus metrics collector for the Neo node
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
DynamicUser=yes
StateDirectory=prometheus
EnvironmentFile=/etc/default/prometheus
ExecStart=/usr/local/bin/prometheus $PROMETHEUS_ARGS
Restart=on-failure
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF

    /usr/local/bin/promtool check config /etc/prometheus/prometheus.yml
    log_info "Prometheus configured (UI on 127.0.0.1:${PROM_PORT})"
}

install_alertmanager() {
    download alertmanager "$ALERTMANAGER_VERSION" \
        "https://github.com/prometheus/alertmanager/releases/download/v${ALERTMANAGER_VERSION}/alertmanager-${ALERTMANAGER_VERSION}.linux-amd64.tar.gz"

    if [[ -d /etc/alertmanager && $FORCE -eq 0 ]]; then
        log_error "/etc/alertmanager exists; pass --force to replace it"
    fi
    install -d -m 0755 /etc/alertmanager
    # `alertmanager-webhook` is a compose-network host; on a bare host the relay
    # is expected on loopback unless ALERT_WEBHOOK_BASE says otherwise.
    sed -e "s#http://alertmanager-webhook:5001#${WEBHOOK_BASE}#g" \
        "${MONITORING_DIR}/alertmanager/alertmanager.yml" > /etc/alertmanager/alertmanager.yml

    cat > /etc/systemd/system/alertmanager.service <<EOF
[Unit]
Description=Alertmanager for the Neo node
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
DynamicUser=yes
StateDirectory=alertmanager
ExecStart=/usr/local/bin/alertmanager \\
 --config.file=/etc/alertmanager/alertmanager.yml \\
 --storage.path=/var/lib/alertmanager \\
 --web.listen-address=127.0.0.1:${ALERTMANAGER_PORT}
Restart=on-failure
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF
    /usr/local/bin/amtool check-config /etc/alertmanager/alertmanager.yml
    log_info "Alertmanager configured (UI on 127.0.0.1:${ALERTMANAGER_PORT})"
}

install_grafana() {
    if ! command -v apt-get >/dev/null; then
        log_warn "Grafana needs apt; install it from https://grafana.com/grafana/download and copy the provisioning files from ${MONITORING_DIR}/grafana"
        return 0
    fi
    if ! command -v grafana-server >/dev/null && [[ ! -x /usr/sbin/grafana-server ]]; then
        log_info "installing Grafana from packages.grafana.com (stable)"
        install -d -m 0755 /etc/apt/keyrings
        curl -fsSL https://packages.grafana.com/gpg.key | gpg --dearmor -o /etc/apt/keyrings/grafana.gpg
        echo "deb [signed-by=/etc/apt/keyrings/grafana.gpg] https://packages.grafana.com/oss/deb stable main" \
            > /etc/apt/sources.list.d/grafana.list
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq grafana \
            || { log_warn "Grafana installation failed; Prometheus and Alertmanager are unaffected"; return 0; }
    fi

    # Same provisioning files as the container stack; only the Prometheus URL differs.
    install -d -m 0755 /etc/grafana/provisioning/datasources /etc/grafana/provisioning/dashboards
    sed -e "s#http://prometheus:9090#http://127.0.0.1:${PROM_PORT}#" \
        "${MONITORING_DIR}/grafana/datasources.yml" > /etc/grafana/provisioning/datasources/neo.yml
    install -m 0644 "${MONITORING_DIR}/grafana/dashboards.yml" /etc/grafana/provisioning/dashboards/neo.yml

    install -d -o grafana -g grafana -m 0750 /var/lib/grafana/dashboards
    install -o grafana -g grafana -m 0640 "${MONITORING_DIR}"/grafana/dashboards/*.json /var/lib/grafana/dashboards/

    # No default password: generate one and keep it root-readable only.
    if ! grep -q '^GF_SECURITY_ADMIN_PASSWORD=' /etc/default/grafana-server 2>/dev/null; then
        local password
        password="$(openssl rand -hex 16 2>/dev/null || head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9')"
        cat > /etc/default/grafana-server <<EOF
GF_SECURITY_ADMIN_USER=admin
GF_SECURITY_ADMIN_PASSWORD=${password}
GF_USERS_ALLOW_SIGN_UP=false
GF_SERVER_HTTP_ADDR=127.0.0.1
EOF
        chmod 0600 /etc/default/grafana-server
    fi
    mkdir -p /etc/systemd/system/grafana-server.service.d
    printf '[Service]\nEnvironmentFile=/etc/default/grafana-server\n' \
        > /etc/systemd/system/grafana-server.service.d/neo.conf
    log_info "Grafana configured (UI on 127.0.0.1:3000; password in /etc/default/grafana-server)"
}

start_services() {
    systemctl daemon-reload
    systemctl enable --now prometheus alertmanager
    if [[ $INSTALL_GRAFANA -eq 1 ]] && systemctl list-unit-files grafana-server.service >/dev/null 2>&1; then
        systemctl enable --now grafana-server
    fi
    sleep 3
    systemctl is-active --quiet prometheus || log_error "prometheus did not start: journalctl -u prometheus"
    systemctl is-active --quiet alertmanager || log_error "alertmanager did not start: journalctl -u alertmanager"
    log_info "services started"
}

test_connectivity() {
    curl -sf "http://127.0.0.1:${PROM_PORT}/-/healthy" >/dev/null || log_error "Prometheus is not answering on ${PROM_PORT}"
    log_info "Prometheus is answering on 127.0.0.1:${PROM_PORT}"
    curl -sf "http://127.0.0.1:${ALERTMANAGER_PORT}/-/healthy" >/dev/null || log_error "Alertmanager is not answering on ${ALERTMANAGER_PORT}"
    log_info "Alertmanager is answering on 127.0.0.1:${ALERTMANAGER_PORT}"
    curl -sf "http://127.0.0.1:${PROM_PORT}/api/v1/targets?state=active" \
        | grep -q "\"job\":\"neo-node\"" || log_error "the neo-node job is missing from the rendered configuration"
    if curl -sf "http://${NODE_METRICS}/live" >/dev/null; then
        log_info "the node's metrics listener at ${NODE_METRICS} is reachable"
    else
        log_warn "nothing is listening at ${NODE_METRICS}; start the node with [telemetry.metrics] enabled or --health-port"
    fi
    if [[ $INSTALL_GRAFANA -eq 1 ]] && curl -sf http://127.0.0.1:3000/api/health >/dev/null; then
        log_info "Grafana is answering on 127.0.0.1:3000"
    fi
}

display_next_steps() {
    echo ""
    log_info "setup complete"
    log_info "  Prometheus:    http://127.0.0.1:${PROM_PORT}"
    log_info "  Alertmanager:  http://127.0.0.1:${ALERTMANAGER_PORT}"
    [[ $INSTALL_GRAFANA -eq 1 ]] && log_info "  Grafana:       http://127.0.0.1:3000 (admin / password in /etc/default/grafana-server)"
    echo ""
    log_info "next steps:"
    log_info "  1. Point the Alertmanager webhooks at your relay: /etc/alertmanager/alertmanager.yml"
    log_info "     (they currently target ${WEBHOOK_BASE}/neo)"
    log_info "  2. Edit thresholds in /etc/prometheus/alerts/*.yml, then: curl -X POST http://127.0.0.1:${PROM_PORT}/-/reload"
    log_info "  3. Run scripts/verify-monitoring.sh"
}

main() {
    echo "======================================"
    echo "Neo N3 monitoring (native systemd)"
    echo "======================================"
    check_prerequisites
    install_prometheus
    install_alertmanager
    if [[ $INSTALL_GRAFANA -eq 1 ]]; then
        install_grafana
    fi
    start_services
    test_connectivity
    display_next_steps
}

main
