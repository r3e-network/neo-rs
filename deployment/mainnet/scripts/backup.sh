#!/bin/bash
# Neo-RS Backup Script
# Creates a consistent backup of the node's stores and a copy of its configuration
#
# The stores are copied via consistent MDBX + StaticFiles snapshots, never by
# archiving open database files: a file-level copy of a running store can
# capture torn pages and leave a store that fails to open or loses recent
# blocks.
#
# BACKUP_MODE=offline (default)
#     Stops the service, runs `neo-node --backup-dir`, starts the service again.
#     Copies each MDBX environment with mdbx_env_copy_ex and snapshots static
#     block archives with SHA-256 checksums.
# BACKUP_MODE=online
#     Asks the running node's admin console for a live backup and does not
#     stop the service. Requires --web and bearer access. Set
#     NEO_ADMIN_TOKEN_FILE or NEO_ADMIN_TOKEN. NEO_ADMIN_PORT defaults to 49340.
#     Uses scripts/backup-rocksdb.sh (legacy helper name) from the repository checkout.
#
# Restore: scripts/restore-backup.sh <backup_dir>/data (stop the service first).

set -euo pipefail

ORIG_PWD="$(pwd)"
resolve_abs_path() {
    case "$1" in
        /*) printf '%s\n' "$1" ;;
        *) printf '%s/%s\n' "$ORIG_PWD" "$1" ;;
    esac
}

BACKUP_DIR="$(resolve_abs_path "${BACKUP_DIR:-/opt/neo-node/backups}")"
CONFIG_DIR="$(resolve_abs_path "${CONFIG_DIR:-/opt/neo-node/config}")"
INSTALL_DIR="$(resolve_abs_path "${INSTALL_DIR:-/opt/neo-node}")"
STORAGE_DIR="$(resolve_abs_path "${STORAGE_DIR:-${INSTALL_DIR}/data/mainnet}")"
NETWORK="${NETWORK:-mainnet}"
BINARY="${INSTALL_DIR}/bin/neo-node"
CONFIG_FILE="$(resolve_abs_path "${CONFIG_FILE:-${INSTALL_DIR}/config/config.toml}")"
SERVICE="${SERVICE:-neo-node}"
SERVICE_USER="${SERVICE_USER:-neo}"
SERVICE_GROUP="${SERVICE_GROUP:-${SERVICE_USER}}"
BACKUP_MODE="${BACKUP_MODE:-offline}"
RETENTION_DAYS="${RETENTION_DAYS:-7}"
WAS_ACTIVE=0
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

# The node opens its stores and copies each one with a consistent MDBX checkpoint.
backup_stores_offline() {
    WAS_ACTIVE=0
    if systemctl is-active --quiet "$SERVICE"; then
        WAS_ACTIVE=1
    fi
    if [[ "$WAS_ACTIVE" -eq 1 ]]; then
        log "Stopping $SERVICE for the checkpoint..."
        systemctl stop "$SERVICE"
    fi
    # The service comes back whatever happens below (`WAS_ACTIVE` is global so
    # the EXIT trap stays valid under `set -u` after this function returns).
    trap 'if [[ "${WAS_ACTIVE:-0}" -eq 1 ]]; then log "Starting $SERVICE..."; systemctl start "$SERVICE"; fi' EXIT

    log "Checkpointing the stores into $BACKUP_DIR/$BACKUP_NAME/data ..."
    (
        cd "$INSTALL_DIR"
        if [[ "$(id -un)" == "root" ]] && id "$SERVICE_USER" &>/dev/null; then
            sudo -u "$SERVICE_USER" "$BINARY" --network "$NETWORK" --config "$CONFIG_FILE" --storage "$STORAGE_DIR" --backup-dir "$BACKUP_DIR/$BACKUP_NAME/data"
        else
            "$BINARY" --network "$NETWORK" --config "$CONFIG_FILE" --storage "$STORAGE_DIR" --backup-dir "$BACKUP_DIR/$BACKUP_NAME/data"
        fi
    )
    log "Store backup complete"
}

# The running node takes the checkpoint itself; the service keeps serving.
backup_stores_online() {
    local helper
    helper="$(cd "$(dirname "$0")/../../.." && pwd)/scripts/backup-rocksdb.sh"
    if [[ ! -f "$helper" ]]; then
        fail "online backup needs $helper; run from the repository checkout or use BACKUP_MODE=offline"
    fi
    if [[ -z "${NEO_ADMIN_TOKEN_FILE:-}" && -z "${NEO_ADMIN_TOKEN:-}" ]]; then
        fail "online backup needs --web with bearer access and NEO_ADMIN_TOKEN_FILE or NEO_ADMIN_TOKEN"
    fi
    "$helper" --admin-url "http://127.0.0.1:${NEO_ADMIN_PORT:-49340}" --target "$BACKUP_DIR/$BACKUP_NAME/data"
}

verify_backup() {
    local manifest="$BACKUP_DIR/$BACKUP_NAME/data/BACKUP_MANIFEST" stores name
    local -a names
    log "Verifying backup layout..."
    if [[ ! -f "$manifest" ]]; then
        fail "no BACKUP_MANIFEST in the backup; it is not a restorable backup"
    fi
    if ! grep -qx 'format=neo-rs-backup/1' "$manifest"; then
        fail "$manifest is not a neo-rs backup manifest"
    fi
    stores="$(grep '^stores=' "$manifest")" || fail "BACKUP_MANIFEST lists no stores"
    stores="${stores#stores=}"
    # read consumes one line and drops a trailing empty field. Reject both
    # ambiguous manifests and missing names before checking each literal path.
    case "$stores" in
        ""|,*|*,|*,,*|*$'\n'*) fail "BACKUP_MANIFEST has an invalid store list" ;;
    esac
    IFS=, read -r -a names <<< "$stores"
    for name in "${names[@]}"; do
        case "$name" in
            .|..|*/*|*\\*) fail "BACKUP_MANIFEST has an invalid store name: $name" ;;
        esac
        if [[ ! -f "$BACKUP_DIR/$BACKUP_NAME/data/$name/mdbx.dat" ]]; then
            fail "the copy of store '$name' is incomplete (missing mdbx.dat)"
        fi
        log "  store '$name': complete"
    done
    log "MDBX files found. To verify checksums, run neo-node db verify-backup '$BACKUP_DIR/$BACKUP_NAME/data'"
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
- Store copies, one consistent MDBX + StaticFiles snapshot per store (data/)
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
