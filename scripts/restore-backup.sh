#!/usr/bin/env bash
set -euo pipefail

# Put a consistent storage backup back in place.
#
# Usage:
#   scripts/restore-backup.sh <backup_dir> [options]
#
# Options:
#   --to ROOT           copy every store to ROOT/<store name>
#   --store NAME=PATH   copy store NAME to PATH (repeatable, wins over --to)
#   --dry-run           print what would happen, do nothing
#   -y, --yes           do not prompt
#   -h, --help          show this help
#
# <backup_dir> is what `neo-node db backup`, `neo-node --backup-dir`, or the
# admin console's "Back up" button wrote: one MDBX + StaticFiles snapshot
# per store and a BACKUP_MANIFEST naming them with SHA-256 checksums. Without
# --to/--store the stores go back to the directories they were taken from.
#
# A directory that already sits at a destination is renamed to
# <dir>.pre-restore-<timestamp>; nothing is deleted and the backup itself is
# never modified.
#
# Refuses to run while a neo-node process is running. Stop the service first.

usage() {
  sed -n '4,26p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "restore-backup: $*" >&2
  exit 1
}

SOURCE=""
TO=""
DRY_RUN=0
YES=0
OVERRIDE_NAMES=()
OVERRIDE_PATHS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --to)
      [[ $# -ge 2 ]] || die "$1 needs a directory"
      TO="$2"
      shift 2
      continue
      ;;
    --store)
      [[ $# -ge 2 && "$2" == *=* ]] || die "$1 expects NAME=PATH"
      OVERRIDE_NAMES+=("${2%%=*}")
      OVERRIDE_PATHS+=("${2#*=}")
      shift 2
      continue
      ;;
    --dry-run) DRY_RUN=1; shift; continue ;;
    -y|--yes) YES=1; shift; continue ;;
    -h|--help) usage; exit 0 ;;
    -*) die "unknown option: $1 (see --help)" ;;
  esac
  [[ -z "$SOURCE" ]] || die "unexpected argument: $1"
  SOURCE="$1"
  shift
done

[[ -n "$SOURCE" ]] || {
  usage >&2
  exit 1
}
SOURCE="${SOURCE%/}"
MANIFEST="$SOURCE/BACKUP_MANIFEST"
[[ -f "$MANIFEST" ]] || die "$SOURCE is not a neo-rs backup (no BACKUP_MANIFEST)"

# Prints the value of a manifest key; fails when the key is absent.
manifest_value() {
  local key="$1" line
  while IFS= read -r line; do
    line="${line%$'\r'}"
    if [[ "$line" == "$key="* ]]; then
      printf '%s\n' "${line#*=}"
      return 0
    fi
  done <"$MANIFEST"
  return 1
}

[[ "$(manifest_value format)" == "neo-rs-backup/1" ]] ||
  die "$MANIFEST is not a neo-rs backup manifest (format=$(manifest_value format || echo '<missing>'))"
STORE_NAMES=()
IFS=',' read -r -a STORE_NAMES <<<"$(manifest_value stores)"
[[ ${#STORE_NAMES[@]} -gt 0 && -n "${STORE_NAMES[0]}" ]] || die "the manifest lists no store"

# Absolute spelling without resolving symlinks, to compare locations.
absolute() {
  local path="$1"
  path="${path%/}"
  if [[ "$path" == /* ]]; then printf '%s' "$path"; else printf '%s/%s' "$PWD" "$path"; fi
}
SOURCE_ABS="$(absolute "$SOURCE")"

DEST_NAMES=()
DEST_PATHS=()
plan() {
  local index name copy dest dest_abs source_path i
  if [[ ${#OVERRIDE_NAMES[@]} -gt 0 ]]; then
    for index in "${!OVERRIDE_NAMES[@]}"; do
      manifest_value "store.${OVERRIDE_NAMES[$index]}" >/dev/null ||
        die "--store names a store the backup does not hold: ${OVERRIDE_NAMES[$index]}"
    done
  fi
  for name in "${STORE_NAMES[@]}"; do
    source_path="$(manifest_value "store.$name")" ||
      die "the manifest lists store '$name' but not where it came from"
    copy="$SOURCE/$name"
    [[ -f "$copy/mdbx.dat" ]] || die "the copy of store '$name' is missing mdbx.dat: $copy"
    if [[ -n "$TO" ]]; then dest="$TO/$name"; else dest="$source_path"; fi
    if [[ ${#OVERRIDE_NAMES[@]} -gt 0 ]]; then
      for i in "${!OVERRIDE_NAMES[@]}"; do
        if [[ "${OVERRIDE_NAMES[$i]}" == "$name" ]]; then dest="${OVERRIDE_PATHS[$i]}"; fi
      done
    fi
    [[ -n "$dest" ]] || die "store '$name' has no destination"
    dest_abs="$(absolute "$dest")"
    case "$dest_abs/" in
      "$SOURCE_ABS/"*) die "store '$name' would be restored inside the backup: $dest" ;;
    esac
    case "$SOURCE_ABS/" in
      "$dest_abs/"*) die "store '$name' would be restored over the backup: $dest" ;;
    esac
    for i in "${DEST_PATHS[@]}"; do
      [[ "$(absolute "$i")" != "$dest_abs" ]] || die "two stores would be restored to $dest"
    done
    DEST_NAMES+=("$name")
    DEST_PATHS+=("$dest")
  done
}
plan

# Safety: refuse while a writer is live. Hosts without the tools skip a check.
if command -v pgrep >/dev/null 2>&1; then
  PIDS="$(pgrep -x neo-node || true)"
  if [[ -n "$PIDS" ]]; then
    ps -fp $PIDS >&2 || true
    die "a neo-node process is running; stop it first"
  fi
elif command -v tasklist >/dev/null 2>&1; then
  if tasklist -FI 'IMAGENAME eq neo-node.exe' -NH 2>/dev/null | grep -qi '^neo-node.exe'; then
    tasklist -FI 'IMAGENAME eq neo-node.exe' -NH >&2 || true
    die "a neo-node process is running; stop it first"
  fi
fi
if command -v fuser >/dev/null 2>&1; then
  for dest in "${DEST_PATHS[@]}"; do
    if [[ -f "$dest/mdbx.lck" ]] && fuser "$dest/mdbx.lck" >/dev/null 2>&1; then
      die "$dest/mdbx.lck is held by another process"
    fi
  done
fi

# Verify SHA-256 checksums recorded in BACKUP_MANIFEST when a hash tool is available.
HASH_CMD=""
if command -v sha256sum >/dev/null 2>&1; then
  HASH_CMD="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  HASH_CMD="shasum -a 256"
fi
if [[ -n "$HASH_CMD" ]]; then
  while IFS= read -r line; do
    line="${line%$'\r'}"
    if [[ "$line" == sha256.*=* ]]; then
      rel="${line#sha256.}"
      rel="${rel%%=*}"
      expected="${line#*=}"
      case "$rel" in
        ""|/*|*..*|*\\*) die "unsafe checksum path in manifest: $rel" ;;
      esac
      [[ -f "$SOURCE/$rel" ]] || die "missing backup file for checksum: $SOURCE/$rel"
      actual="$($HASH_CMD "$SOURCE/$rel" | awk '{print $1}')"
      [[ "$actual" == "$expected" ]] || die "SHA-256 mismatch for $SOURCE/$rel (expected $expected, got $actual)"
    fi
  done <"$MANIFEST"
fi

echo "restoring from backup: $SOURCE"
echo "  network: $(manifest_value network || echo '?') (magic $(manifest_value network_magic || echo '?')), chain at height $(manifest_value block_height_at_start || echo '?') when the copy started"
echo "  stores:"
for index in "${!DEST_NAMES[@]}"; do
  echo "    ${DEST_NAMES[$index]} -> ${DEST_PATHS[$index]}"
done
echo "  existing directories are renamed to <dir>.pre-restore-<timestamp> (not deleted)"
if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "(dry-run, nothing was changed)"
  exit 0
fi

if [[ "$YES" -ne 1 ]]; then
  read -r -p "proceed? [y/N] " answer
  case "$answer" in y|Y|yes|YES) ;; *) echo "aborted"; exit 1 ;; esac
fi

TIMESTAMP="$(date +%Y%m%d-%H%M%S)"
for index in "${!DEST_NAMES[@]}"; do
  name="${DEST_NAMES[$index]}"
  dest="${DEST_PATHS[$index]}"
  mkdir -p "$(dirname "$dest")"
  if [[ -e "$dest" ]]; then
    echo "  keeping $dest as $dest.pre-restore-$TIMESTAMP"
    mv "$dest" "$dest.pre-restore-$TIMESTAMP"
  fi
  echo "  copying $name ..."
  cp -a "$SOURCE/$name" "$dest" ||
    die "failed to copy store '$name'; the stores before it were already replaced"
  # Preserve any higher local consensus double-sign watermark records.
  if [[ -d "$dest.pre-restore-$TIMESTAMP" ]]; then
    for wm in "$dest.pre-restore-$TIMESTAMP"/consensus-watermark-*.jsonl; do
      [[ -f "$wm" ]] || continue
      wm_base="$(basename "$wm")"
      if [[ -f "$dest/$wm_base" ]]; then
        awk '!seen[$0]++ && NF' "$dest/$wm_base" "$wm" >"$dest/$wm_base.merged" &&
          mv "$dest/$wm_base.merged" "$dest/$wm_base"
      else
        cp -p "$wm" "$dest/$wm_base"
      fi
    done
  fi
done

PRIMARY="$(manifest_value primary_store || true)"
echo "restore complete."
if [[ ( -n "$TO" || ${#OVERRIDE_NAMES[@]} -gt 0 ) && ${#DEST_NAMES[@]} -gt 1 ]]; then
  echo "Before restarting, point each plugin and recovery store at its restored path above."
fi
if [[ -n "$PRIMARY" ]]; then
  for index in "${!DEST_NAMES[@]}"; do
    if [[ "${DEST_NAMES[$index]}" == "$PRIMARY" ]]; then
      echo "Start the node with --storage ${DEST_PATHS[$index]}."
    fi
  done
fi
