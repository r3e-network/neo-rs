#!/bin/bash
# Neo-RS Migration Script: C# Neo Node to Rust Neo-RS
# Back up the C# data and prepare a separate N3 MainNet bootstrap plan.

set -euo pipefail
# A cold backup can include wallet files and private configuration.
umask 077

CSHARP_DATA_DIR="${CSHARP_DATA_DIR:-}"
NEORS_DATA_DIR="${NEORS_DATA_DIR:-/opt/neo-node/data/mainnet}"
BACKUP_DIR="${BACKUP_DIR:-/opt/neo-node/backups/migration-$(date +%Y%m%d_%H%M%S)}"
BOOTSTRAP_METHOD=

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;36m'
NC='\033[0m'

log_info() {
    echo -e "${GREEN}[INFO]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

paths_overlap() {
    [[ "${1%/}/" == "${2%/}/"* || "${2%/}/" == "${1%/}/"* ]]
}

check_prerequisites() {
    log_info "Checking prerequisites..."

    if [[ -z "$CSHARP_DATA_DIR" ]]; then
        log_error "CSHARP_DATA_DIR not set"
        echo "Usage: CSHARP_DATA_DIR=/path/to/csharp/data $0"
        exit 1
    fi

    if [[ ! -d "$CSHARP_DATA_DIR" ]]; then
        log_error "C# data directory not found: $CSHARP_DATA_DIR"
        exit 1
    fi

    CSHARP_DATA_DIR=$(realpath -e -- "$CSHARP_DATA_DIR")
    NEORS_DATA_DIR=$(realpath -m -- "$NEORS_DATA_DIR")
    if [[ -e "$BACKUP_DIR" || -L "$BACKUP_DIR" ]]; then
        log_error "Choose a new backup directory: $BACKUP_DIR"
        exit 1
    fi
    BACKUP_DIR=$(realpath -m -- "$BACKUP_DIR")
    if paths_overlap "$CSHARP_DATA_DIR" "$NEORS_DATA_DIR" ||
        paths_overlap "$BACKUP_DIR" "$CSHARP_DATA_DIR" ||
        paths_overlap "$BACKUP_DIR" "$NEORS_DATA_DIR"; then
        log_error "Source, backup and neo-rs storage must be separate directories"
        exit 1
    fi
    log_info "Prerequisites OK"
}

stop_csharp_node() {
    log_info "Checking C# node status..."

    if systemctl is-active --quiet neo-cli 2>/dev/null; then
        log_warn "C# neo-cli service is running"
        read -r -p "Stop C# node? (yes/no): " confirm
        if [[ "$confirm" == "yes" ]]; then
            systemctl stop neo-cli
            log_info "C# node stopped"
        else
            log_error "Cannot migrate while C# node is running"
            exit 1
        fi
    else
        log_info "No active neo-cli systemd unit found. Confirm any other writer is stopped."
    fi
}

backup_csharp_data() {
    log_info "Backing up C# data..."
    tar -czf "$BACKUP_DIR/csharp-data-backup.tar.gz" -C "$CSHARP_DATA_DIR" .
    log_info "Backup created: $BACKUP_DIR/csharp-data-backup.tar.gz"
}

analyze_csharp_data() {
    log_info "Analyzing C# blockchain data..."

    CSHARP_DB_PATH=$(find "$CSHARP_DATA_DIR" -type d -name 'Data_LevelDB_*' -print -quit)
    if [[ -z "$CSHARP_DB_PATH" ]]; then
        log_error "No recognized database format found"
        exit 1
    fi

    CSHARP_DB_TYPE=leveldb
    log_info "Database type: $CSHARP_DB_TYPE"
    log_info "Database path: $CSHARP_DB_PATH"
}

migrate_data() {
    log_info "Preparing a bootstrap plan. No neo-rs database or profile will be modified."
    log_warn "C# LevelDB cannot be copied into an MDBX store."
    log_info "Use fresh ledger and index paths. Compact snapshots can omit earlier history."
    read -r -p "Plan automatic snapshot download on first startup? (yes/no): " use_snapshot
    if [[ "$use_snapshot" == "yes" ]]; then
        BOOTSTRAP_METHOD="Use the built-in signed MainNet catalog on an empty store with [fast_sync] auto = true."
    else
        BOOTSTRAP_METHOD="Set [fast_sync] auto = false and enabled = false, omit url and import flags, and replay from genesis."
    fi
    log_info "$BOOTSTRAP_METHOD"
    log_info "A MainNet replay from genesis with --import-acc FILE --import-only can stop at height 5,209."
    log_info "For production, prefer a verified NCSP package covering the role's required history."
    log_warn "Plan wallet and signing history migration separately. Never run both signers."
}

verify_migration() {
    log_info "Verification steps..."
    echo ""
    echo "After starting neo-rs, verify:"
    echo "1. Block height matches expected mainnet height"
    echo "2. Peer connections meet the configured readiness threshold"
    echo "3. RPC endpoint responding correctly"
    echo "4. If consensus node: verify validator status"
    echo ""
    echo "Verification commands:"
    echo "  bash scripts/healthcheck.sh"
    printf '  neo-node sync-status --storage %q\n' "$NEORS_DATA_DIR"
}

create_migration_report() {
    log_info "Creating migration report..."

    cat > "$BACKUP_DIR/migration-report.txt" <<EOF
Neo-RS Migration Report
=======================
Date: $(date)
Source: C# Neo Node
Target: neo-rs MainNet ($NEORS_DATA_DIR)

C# Data:
- Directory: $CSHARP_DATA_DIR
- Database: $CSHARP_DB_TYPE
- Backup: $BACKUP_DIR/csharp-data-backup.tar.gz

Planned bootstrap (no stores have been imported):
- $BOOTSTRAP_METHOD

Next Steps:
1. Review profile, chain, empty paths and signing identity, then start neo-rs with systemctl start neo-node
2. Monitor sync: journalctl -u neo-node -f
3. Verify: bash scripts/healthcheck.sh
4. Keep C# backup for 30 days minimum

Rollback Procedure:
1. Stop neo-rs: systemctl stop neo-node
2. Check the original C# store and reconcile signing history before restarting
3. Start the original C# service if appropriate
EOF

    log_info "Migration report: $BACKUP_DIR/migration-report.txt"
}

main() {
    echo -e "${BLUE}================================================${NC}"
    echo -e "${BLUE}Neo-RS Migration: C# to Rust${NC}"
    echo -e "${BLUE}================================================${NC}"
    echo ""

    check_prerequisites
    analyze_csharp_data
    # Reserve an unused directory before interrupting a service.
    mkdir -p -- "$(dirname -- "$BACKUP_DIR")"
    mkdir -- "$BACKUP_DIR"
    stop_csharp_node
    backup_csharp_data
    migrate_data
    verify_migration
    create_migration_report

    echo ""
    log_info "================================================"
    log_info "Migration preparation complete!"
    log_info "================================================"
    echo ""
    log_info "Backup location: $BACKUP_DIR"
    log_warn "Do NOT delete C# data until neo-rs is verified (minimum 30 days)"
    echo ""
    log_info "Review the plan in $BACKUP_DIR/migration-report.txt before starting neo-rs."
}

main "$@"
