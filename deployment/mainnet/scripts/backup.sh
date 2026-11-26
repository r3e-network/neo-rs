#!/bin/bash
# Neo-RS Backup Script
# Creates a consistent backup of the node's stores and a copy of its configuration
#
# The stores are copied by RocksDB itself (a checkpoint), never by archiving
# the open database files: a file-level copy of a running store races
# compaction and WAL rotation and can leave a store that fails to open or has
# lost its newest blocks.
#
# BACKUP_MODE=offline (default)
#     Stops the service, runs `neo-node --backup-dir`, starts the service again.
#     The checkpoint links the SST files when the backup directory is on the
#     data filesystem, so the pause is short; on another filesystem it is a
#     full copy and the pause is as long as the copy.
# BACKUP_MODE=online
#     Asks the running node's admin console for the checkpoint and does not
#     stop the service. The service has to run with --admin-port and
#     --admin-token; pass the same values in NEO_ADMIN_PORT and NEO_ADMIN_TOKEN.
#     Uses scripts/backup-rocksdb.sh from the repository checkout.
#
# Restore: scripts/restore-backup.sh <backup_dir>/data (stop the service first).

set -euo pipefail

BACKUP_DIR="${BACKUP_DIR:-/opt/neo-node/backups}"
CONFIG_DIR="${CONFIG_DIR:-/opt/neo-node/config}"
INSTALL_DIR="${INSTALL_DIR:-/opt/neo-node}"
BINARY="${INSTALL_DIR}/bin/neo-node"
CONFIG_FILE="${CONFIG_FILE:-${INSTALL_DIR}/config/mainnet-production.toml}"
SERVICE="${SERVICE:-neo-node}"
SERVICE_USER="${SERVICE_USER:-neo}"
SERVICE_GROUP="${SERVICE_GROUP:-${SERVICE_USER}}"
BACKUP_MODE="${BACKUP_MODE:-offline}"
RETENTION_DAYS="${RETENTION_DAYS:-7}"
TIMESTAMP=$(date +%Y%m%d_%H%M%S)
BACKUP_NAME="neo-node-backup-${TIMESTAMP}"

log() {
    echo "[$(date +'%Y-%m-%d %H:%M:%S')] $1"
}

log_error() {
    echo "[$(date +'%Y-%m-%d %H:%M:%S')] ERROR: $1" >&2
}

fail() {
    log_error "$1"
    exit 1
}

create_backup_dir() {
    mkdir -p "$BACKUP_DIR/$BACKUP_NAME"
    # The checkpoint is written by the node, which runs as the service user.
    if [[ "$(id -un)" == "root" ]] && id "$SERVICE_USER" &>/dev/null; then
        chown "$SERVICE_USER:$SERVICE_GROUP" "$BACKUP_DIR/$BACKUP_NAME"
    fi
    log "Created backup directory: $BACKUP_DIR/$BACKUP_NAME"
}

backup_config() {
    log "Backing up configuration..."
    cp -r "$CONFIG_DIR" "$BACKUP_DIR/$BACKUP_NAME/"
    log "Configuration backup complete"
}

# The node opens its stores and copies each one with a RocksDB checkpoint.
backup_stores_offline() {
    local was_active=0
    if systemctl is-active --quiet "$SERVICE"; then
        was_active=1
    fi
    if [[ "$was_active" -eq 1 ]]; then
        log "Stopping $SERVICE for the checkpoint..."
        systemctl stop "$SERVICE"
    fi
    # The service comes back whatever happens below.
    trap 'if [[ "$was_active" -eq 1 ]]; then log "Starting $SERVICE..."; systemctl start "$SERVICE"; fi' EXIT

    log "Checkpointing the stores into $BACKUP_DIR/$BACKUP_NAME/data ..."
    if [[ "$(id -un)" == "root" ]] && id "$SERVICE_USER" &>/dev/null; then
        sudo -u "$SERVICE_USER" "$BINARY" --config "$CONFIG_FILE" --backup-dir "$BACKUP_DIR/$BACKUP_NAME/data"
    else
        "$BINARY" --config "$CONFIG_FILE" --backup-dir "$BACKUP_DIR/$BACKUP_NAME/data"
    fi
    log "Store backup complete"
}

# The running node takes the checkpoint itself; the service keeps serving.
backup_stores_online() {
    local helper
    helper="$(cd "$(dirname "$0")/../../.." && pwd)/scripts/backup-rocksdb.sh"
    if [[ ! -f "$helper" ]]; then
        fail "online backup needs $helper; run from the repository checkout or use BACKUP_MODE=offline"
    fi
    if [[ -z "${NEO_ADMIN_PORT:-}" || -z "${NEO_ADMIN_TOKEN:-}" ]]; then
        fail "online backup needs NEO_ADMIN_PORT and NEO_ADMIN_TOKEN (the service must run with --admin-port and --admin-token)"
    fi
    "$helper" --admin-url "http://127.0.0.1:${NEO_ADMIN_PORT}" --target "$BACKUP_DIR/$BACKUP_NAME/data"
}

verify_backup() {
    local manifest="$BACKUP_DIR/$BACKUP_NAME/data/BACKUP_MANIFEST" stores name
    log "Verifying backup layout..."
    if [[ ! -f "$manifest" ]]; then
        fail "no BACKUP_MANIFEST in the backup; it is not a restorable backup"
    fi
    if ! grep -qx 'format=neo-rs-backup/1' "$manifest"; then
        fail "$manifest is not a neo-rs backup manifest"
    fi
    stores="$(sed -n 's/^stores=//p' "$manifest")"
    for name in ${stores//,/ }; do
        if [[ ! -f "$BACKUP_DIR/$BACKUP_NAME/data/$name/CURRENT" ]]; then
            fail "the copy of store '$name' is incomplete"
        fi
        log "  store '$name': complete"
    done
    log "Backup layout verified (RocksDB checks the block checksums of a copy when a node opens it)"
}

create_manifest() {
    log "Creating backup manifest..."
    cat > "$BACKUP_DIR/$BACKUP_NAME/manifest.txt" <<EOF
Neo-RS Backup Manifest
======================
Backup ID: $BACKUP_NAME
Timestamp: $(date)
Hostname: $(hostname)
Backup Mode: $BACKUP_MODE
Data Size: $(du -sh "$BACKUP_DIR/$BACKUP_NAME/data" | cut -f1)
Backup Size: $(du -sh "$BACKUP_DIR/$BACKUP_NAME" | cut -f1)

Contents:
- Store copies, one RocksDB checkpoint per store (data/)
- Storage manifest naming the stores and the block range (data/BACKUP_MANIFEST)
- Configuration files (config/)

Restore Instructions:
1. Stop neo-node service
2. scripts/restore-backup.sh $BACKUP_DIR/$BACKUP_NAME/data
   (or --to <dir> to put the copies somewhere else first)
3. Restore config files if needed
4. Start neo-node service
EOF
    log "Manifest created"
}

cleanup_old_backups() {
    log "Cleaning up old backups (retention: $RETENTION_DAYS days)..."
    find "$BACKUP_DIR" -maxdepth 1 -type d -name "neo-node-backup-*" -mtime +"$RETENTION_DAYS" -exec rm -rf {} \;
    log "Old backups cleaned"
}

main() {
    log "Starting Neo-RS backup (mode: $BACKUP_MODE)..."

    case "$BACKUP_MODE" in
        offline) ;;
        online) ;;
        *) fail "unknown BACKUP_MODE '$BACKUP_MODE' (offline or online)" ;;
    esac
    if [[ ! -x "$BINARY" ]]; then
        fail "node binary not found or not executable: $BINARY"
    fi
    if [[ "$BACKUP_MODE" == "offline" ]] && ! command -v systemctl >/dev/null 2>&1; then
        fail "offline backup manages the service with systemctl, which is not available"
    fi
    if [[ "$BACKUP_MODE" == "online" ]] && ! systemctl is-active --quiet "$SERVICE"; then
        log "WARNING: $SERVICE service is not running; start it to take an online backup"
    fi

    create_backup_dir
    backup_config
    if [[ "$BACKUP_MODE" == "online" ]]; then
        backup_stores_online
    else
        backup_stores_offline
    fi
    verify_backup
    create_manifest
    cleanup_old_backups

    log "Backup complete: $BACKUP_DIR/$BACKUP_NAME"
    log "Backup size: $(du -sh "$BACKUP_DIR/$BACKUP_NAME" | cut -f1)"
}

main "$@"
