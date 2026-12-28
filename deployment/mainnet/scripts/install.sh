#!/bin/bash
# Neo-RS Mainnet Node Installation Script
# Automates production deployment

set -euo pipefail

# Configuration
INSTALL_DIR="/opt/neo-node"
SERVICE_USER="neo"
SERVICE_GROUP="neo"
BINARY_NAME="neo-node"
UNIT_FILE="/etc/systemd/system/neo-node.service"
CONFIG_SOURCE=""

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

log_info() {
    echo -e "${GREEN}[INFO]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

check_root() {
    if [[ $EUID -ne 0 ]]; then
        log_error "This script must be run as root"
        exit 1
    fi
}

reject_existing() {
    log_error "Fresh installation only. Found $1. Follow docs/UPGRADE_GUIDE.md for an existing node."
    exit 1
}

check_installation() {
    local binary="./bin/$BINARY_NAME" version path first state status=0
    if [[ ! -f "$binary" || ! -s "$binary" || ! -x "$binary" ]]; then
        log_error "Prepare a nonempty, executable $binary before installing. See BUILD_NOTES.md."
        exit 1
    fi
    if [[ -L "$INSTALL_DIR" || ( -e "$INSTALL_DIR" && ! -d "$INSTALL_DIR" ) ]]; then
        reject_existing "$INSTALL_DIR"
    fi
    if [[ -d "$INSTALL_DIR" ]]; then
        first=$(find "$INSTALL_DIR" -mindepth 1 -maxdepth 1 -print -quit)
        [[ -z "$first" ]] || reject_existing "a nonempty $INSTALL_DIR"
    fi
    for path in "$UNIT_FILE" "$UNIT_FILE.d"; do
        if [[ -e "$path" || -L "$path" ]]; then
            reject_existing "$path"
        fi
    done
    # Also catch units supplied by packages or held by the service manager.
    state=$(systemctl show --property=LoadState --value neo-node.service) || status=$?
    if [[ -z "$state" || ( $status -ne 0 && $status -ne 4 ) || ! -d "${UNIT_FILE%/*}" ]]; then
        log_error "Cannot verify that neo-node.service is available for installation."
        exit 1
    fi
    [[ "$state" == not-found ]] || reject_existing "neo-node.service ($state)"
    if ! version=$("$binary" --version) || [[ "$version" != "neo-node "[0-9]* ]]; then
        log_error "$binary --version failed or did not identify a neo-node build."
        exit 1
    fi
    for path in ./config/config.toml ../../config/config.example.toml; do
        if [[ -e "$path" || -L "$path" ]]; then
            if [[ ! -f "$path" || ! -s "$path" || ! -r "$path" ]]; then
                log_error "Cannot install configuration from $path."
                exit 1
            fi
            CONFIG_SOURCE="$path"
            break
        fi
    done
}

check_system_requirements() {
    log_info "Checking system requirements..."

    # Check CPU cores
    CPU_CORES=$(nproc)
    if [[ $CPU_CORES -lt 4 ]]; then
        log_warn "CPU cores: $CPU_CORES (minimum 4 recommended)"
    else
        log_info "CPU cores: $CPU_CORES ✓"
    fi

    # Check RAM
    TOTAL_RAM=$(free -g | awk '/^Mem:/{print $2}')
    if [[ $TOTAL_RAM -lt 16 ]]; then
        log_warn "RAM: ${TOTAL_RAM}GB (minimum 16GB recommended)"
    else
        log_info "RAM: ${TOTAL_RAM}GB ✓"
    fi

    # Check disk space
    AVAILABLE_SPACE=$(df -BG / | awk 'NR==2 {print $4}' | sed 's/G//')
    if [[ $AVAILABLE_SPACE -lt 500 ]]; then
        log_warn "Disk space: ${AVAILABLE_SPACE}GB (minimum 500GB recommended)"
    else
        log_info "Disk space: ${AVAILABLE_SPACE}GB ✓"
    fi
}

create_service_user() {
    local entry gid="" uid groups
    local group_args=(--user-group)
    if entry=$(getent group "$SERVICE_GROUP"); then
        IFS=: read -r _ _ gid _ <<< "$entry"
        if [[ ! "$gid" =~ ^[1-9][0-9]*$ ]]; then
            log_error "A dedicated, non-root $SERVICE_GROUP group is required."
            exit 1
        fi
        group_args=(--gid "$SERVICE_GROUP")
    elif [[ $? -ne 2 ]]; then
        log_error "Cannot look up group $SERVICE_GROUP."
        exit 1
    fi
    if uid=$(id -u "$SERVICE_USER" 2>/dev/null); then
        groups=$(id -G "$SERVICE_USER")
        if [[ "$uid" == 0 || -z "$gid" || " $groups " != *" $gid "* ]]; then
            log_error "Existing $SERVICE_USER must be a non-root member of $SERVICE_GROUP to read the private configuration."
            exit 1
        fi
        log_info "Using existing $SERVICE_USER:$SERVICE_GROUP"
    else
        useradd --system "${group_args[@]}" --no-create-home --shell /usr/sbin/nologin "$SERVICE_USER"
        log_info "Created user: $SERVICE_USER ✓"
    fi
}

create_directories() {
    log_info "Creating directory structure..."

    install -d -o root -g root -m 0755 "$INSTALL_DIR" "$INSTALL_DIR/bin"
    install -d -o root -g "$SERVICE_GROUP" -m 0750 "$INSTALL_DIR/config"
    install -d -o "$SERVICE_USER" -g "$SERVICE_GROUP" -m 0700 "$INSTALL_DIR"/{data,logs,backups}

    log_info "Directory structure created ✓"
}

install_binary() {
    log_info "Installing binary..."

    install -o root -g root -m 0755 "./bin/$BINARY_NAME" "$INSTALL_DIR/bin/$BINARY_NAME"

    log_info "Binary installed ✓"
}

install_config() {
    log_info "Installing configuration..."

    local profile="$INSTALL_DIR/config/config.toml"
    if [[ -n "$CONFIG_SOURCE" ]]; then
        install -o root -g "$SERVICE_GROUP" -m 0640 "$CONFIG_SOURCE" "$profile"
    else
        (umask 077; "$INSTALL_DIR/bin/$BINARY_NAME" init --role full --output "$profile")
        chown "root:$SERVICE_GROUP" "$profile"
        chmod 0640 "$profile"
    fi

    log_warn "Review $INSTALL_DIR/config/config.toml and configure RPC credentials before starting the service."

    log_info "Configuration installed ✓"
}

install_systemd_service() {
    log_info "Installing systemd service..."

    # Do not replace a unit created since the preflight.
    (
        set -o noclobber
        umask 022
        cat > "$UNIT_FILE" <<EOF
[Unit]
Description=Neo N3 Mainnet Node
Documentation=https://github.com/r3e-network/neo-rs
After=network.target
Wants=network-online.target

[Service]
Type=simple
User=$SERVICE_USER
Group=$SERVICE_GROUP
WorkingDirectory=$INSTALL_DIR
Environment=NEO_RS_SERVICE_MANAGER=systemd
Environment=NEO_RS_SERVICE_SCOPE=system
ExecStart=$INSTALL_DIR/bin/$BINARY_NAME --network mainnet --config $INSTALL_DIR/config/config.toml --storage $INSTALL_DIR/data/mainnet --health-port 8080
Restart=on-failure
RestartPreventExitStatus=78
RestartSec=10
KillMode=mixed
KillSignal=SIGTERM
TimeoutStopSec=180s
StandardOutput=journal
StandardError=journal
SyslogIdentifier=neo-node

# Security hardening
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=$INSTALL_DIR/data $INSTALL_DIR/logs $INSTALL_DIR/backups
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictRealtime=true
RestrictNamespaces=true
LimitNOFILE=65536
LimitNPROC=4096

[Install]
WantedBy=multi-user.target
EOF
    )

    systemctl daemon-reload
    systemctl enable neo-node

    log_info "Systemd service installed ✓"
    log_info "Use /live for liveness and /healthz for readiness on 127.0.0.1:8080."
}

configure_firewall() {
    log_info "Configuring firewall..."

    if command -v ufw &> /dev/null; then
        # UFW firewall
        ufw allow 10333/tcp comment 'Neo P2P'
        ufw status
        log_info "UFW firewall configured ✓"
    elif command -v firewall-cmd &> /dev/null; then
        # Firewalld
        firewall-cmd --permanent --add-port=10333/tcp
        firewall-cmd --reload
        log_info "Firewalld configured ✓"
    else
        log_warn "No firewall detected. Please manually configure:"
        log_warn "  - Allow inbound/outbound TCP 10333 (P2P)"
        log_warn "  - Block external access to TCP 10332 (RPC)"
        log_warn "  - Block external access to TCP 8080 (health and metrics)"
    fi
}

print_next_steps() {
    echo ""
    log_info "================================================"
    log_info "Installation complete!"
    log_info "================================================"
    echo ""
    echo "Next steps:"
    echo ""
    echo "1. Configure RPC credentials:"
    echo "   sudo nano $INSTALL_DIR/config/config.toml"
    echo ""
    echo "2. Choose history before the first start. Fresh MainNet storage normally uses the signed NCSP catalog."
    echo "   For replay from genesis, disable automatic fast sync in [fast_sync] and omit all imports."
    echo "   cd $INSTALL_DIR && sudo -u $SERVICE_USER ./bin/$BINARY_NAME --network mainnet --config ./config/config.toml --storage ./data/mainnet --health-port 8080 --check-config"
    echo ""
    echo "3. Start the node:"
    echo "   sudo systemctl start neo-node"
    echo ""
    echo "4. Check status:"
    echo "   sudo systemctl status neo-node"
    echo "   sudo journalctl -u neo-node -f"
    echo "   curl -sf http://127.0.0.1:8080/live; curl -sf http://127.0.0.1:8080/healthz"
    echo ""
    echo "5. Verify synchronization:"
    echo "   sudo -u $SERVICE_USER $INSTALL_DIR/bin/$BINARY_NAME sync-status --storage $INSTALL_DIR/data/mainnet --follow"
    echo ""
    log_info "================================================"
}

main() {
    log_info "Neo-RS Mainnet Node Installation"
    echo ""

    check_root
    check_installation
    check_system_requirements
    create_service_user
    create_directories
    install_binary
    install_config
    install_systemd_service
    configure_firewall
    print_next_steps
}

main "$@"
