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
# <dir>.pre-restore-<timestamp>. All copies are staged before publishing.
# On failure the script tries to restore each original in reverse order.
#
# Stop the node and signer first. Keep signer journals outside restored stores.
# A local consensus lease requires Linux flock or the native db restore command.
# Original ConsensusState and default network plugin paths move with the primary.

usage() {
  sed -n '4,27p' "$0" | sed 's/^# \{0,1\}//'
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

# Require unambiguous keys before looking up any paths. Values may contain
# further equals signs, commas and whitespace. Leave them untouched.
awk -F= '
  /^[[:space:]]*(#|$)/ { next }
  NF < 2 || $1 == "" { print "invalid manifest entry at line " NR; exit 1 }
  keys[$1]++ { print "duplicate manifest key " $1; exit 1 }
' <"$MANIFEST" >&2 || die "invalid backup manifest: $MANIFEST"

# Prints the value of a manifest key; fails when the key is absent.
manifest_value() {
  local key="$1" line
  while IFS= read -r line || [[ -n "$line" ]]; do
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
store_list="$(manifest_value stores)" || die "the manifest lists no store"
# Bash read drops a trailing empty field.
case "$store_list" in
  ""|,*|*,|*,,*) die "the manifest has an empty store name" ;;
esac
IFS=, read -r -a STORE_NAMES <<<"$store_list"

# Resolve existing directory aliases as well as . and .. in not-yet-created
# paths. Planning and dry runs must not create destination parents.
absolute() {
  local input="$1" path="" part parts=()
  [[ "$input" == /* ]] || input="$PWD/$input"
  IFS=/ read -r -a parts <<<"$input"
  for part in "${parts[@]}"; do
    case "$part" in
      ""|.) continue ;;
      ..) path="${path%/*}" ;;
      *)
        path="$path/$part"
        if [[ -L "$path" ]]; then
          path="$(cd -P -- "$path" && pwd -P)" || die "cannot resolve directory: $path"
          path="${path%/}"
        elif [[ -e "$path" && ! -d "$path" ]]; then
          die "not a directory: $path"
        fi
        ;;
    esac
  done
  printf '%s' "${path:-/}"
}

overlap() {
  [[ "${1%/}/" == "${2%/}/"* || "${2%/}/" == "${1%/}/"* ]]
}

vacant() { [[ ! -e "$1" && ! -L "$1" ]]; }

SOURCE_ABS="$(absolute "$SOURCE")"
PRIMARY="$(manifest_value primary_store || true)"
NETWORK_ID=""
magic="$(manifest_value network_magic || true)"
if [[ "$magic" =~ ^(0|[1-9][0-9]{0,9})$ ]] && (( magic <= 4294967295 )); then
  printf -v NETWORK_ID '%08X' "$magic"
fi

# An empty slot may share its parents with other files in the primary copy.
check_nested_slot() {
  local root="$1" rel="$2"
  vacant "$root/$rel" || die "primary snapshot already contains $rel"
  while [[ "$rel" == */* ]]; do
    rel="${rel%/*}"
    vacant "$root/$rel" || [[ -d "$root/$rel" && ! -L "$root/$rel" ]] ||
      die "primary snapshot already contains an incompatible $rel"
  done
}

# Keep all targets in the plan so any other overlap, including a second
# store at the same slot, is still rejected regardless of manifest order.
NESTED_PATHS=()
nest_store() {
  local parent="$1" child="$2" index="$3" rel
  [[ "$child" == "$parent/"* ]] || return 1
  rel="${child#"$parent/"}"
  case "$rel" in
    ConsensusState) ;;
    "Plugins/ApplicationLogs/ApplicationLogs_$NETWORK_ID"|\
    "Plugins/TokensTracker/TokensBalanceData_$NETWORK_ID"|\
    "Plugins/StateReads/StateReads_$NETWORK_ID")
      [[ -n "$NETWORK_ID" ]] || return 1 ;;
    *) return 1 ;;
  esac
  check_nested_slot "$SOURCE/$PRIMARY" "$rel"
  NESTED_PATHS[$index]="$rel"
}

DEST_NAMES=()
DEST_PATHS=()
plan() {
  local index name copy dest dest_abs source_path i original originals=()
  if [[ ${#OVERRIDE_NAMES[@]} -gt 0 ]]; then
    for index in "${!OVERRIDE_NAMES[@]}"; do
      manifest_value "store.${OVERRIDE_NAMES[$index]}" >/dev/null ||
        die "--store names a store the backup does not hold: ${OVERRIDE_NAMES[$index]}"
    done
  fi
  for name in "${STORE_NAMES[@]}"; do
    case "$name" in ""|.|..|*/*|*\\*) die "invalid store name: $name" ;; esac
    source_path="$(manifest_value "store.$name")" ||
      die "the manifest lists store '$name' but not where it came from"
    copy="$SOURCE/$name"
    [[ ! -L "$copy" ]] || die "unsupported backup file type: $copy"
    [[ -f "$copy/mdbx.dat" ]] || die "the copy of store '$name' is missing mdbx.dat: $copy"
    dest="$source_path"
    original=1
    if [[ -n "$TO" ]]; then dest="$TO/$name"; original=0; fi
    if [[ ${#OVERRIDE_NAMES[@]} -gt 0 ]]; then
      for i in "${!OVERRIDE_NAMES[@]}"; do
        if [[ "${OVERRIDE_NAMES[$i]}" == "$name" ]]; then dest="${OVERRIDE_PATHS[$i]}"; original=0; fi
      done
    fi
    [[ -n "$dest" ]] || die "store '$name' has no destination"
    dest_abs="$(absolute "$dest")"
    overlap "$dest_abs" "$SOURCE_ABS" && die "store '$name' overlaps the backup: $dest"
    for i in "${!DEST_PATHS[@]}"; do
      [[ "${DEST_NAMES[$i]}" != "$name" ]] || die "duplicate store in backup manifest: $name"
      overlap "${DEST_PATHS[$i]}" "$dest_abs" || continue
      # Only fold original paths. --to and explicit overrides stay independent.
      if [[ -n "$PRIMARY" && "$original" == 1 && "${originals[$i]}" == 1 ]]; then
        if [[ "$name" == "$PRIMARY" ]]; then
          nest_store "$dest_abs" "${DEST_PATHS[$i]}" "$i" && continue
        elif [[ "${DEST_NAMES[$i]}" == "$PRIMARY" ]]; then
          nest_store "${DEST_PATHS[$i]}" "$dest_abs" "${#DEST_PATHS[@]}" && continue
        fi
      fi
      die "store targets overlap: ${DEST_PATHS[$i]} and $dest. Use --to for separate directories"
    done
    [[ ! -L "${dest%/}" ]] || die "use the actual destination directory, not a symlink: $dest"
    DEST_NAMES+=("$name")
    DEST_PATHS+=("$dest_abs")
    originals+=("$original")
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

# Only a root consensus watermark can be merged. Never strand another signer
# journal in the renamed directory, or transfer a lease from a snapshot.
LEASE_MARKER='neo-rs journal lease v1'
LOCAL_LEASES=()
check_signing_records() {
  local root kind="$2" path name journal fd
  root="$(absolute "$1")"
  [[ -d "$root" ]] || return 0
  while IFS= read -r -d '' path; do
    [[ -n "$path" ]] || return 0
    if [[ "$kind" != destination && ( -L "$path" || ! -f "$path" ) ]]; then
      die "unsupported backup file type: $path"
    fi
    name="${path##*/}"
    journal="${name%.lease}"
    if [[ "$kind" == nested || "$journal" == *.watermark.jsonl || "$journal" == double-sign-watermark.jsonl ||
          "$journal" != consensus-watermark-*.jsonl || "${path%/*}" != "$root" ||
          -L "$path" || ! -f "$path" ]]; then
      die "cannot replace or import signing state at $path. Restore separately with --to and preserve the signer directory"
    fi
    [[ "$name" == *.lease ]] || continue
    [[ "$kind" == destination ]] || die "a backup must not import signing leases: $path"
    [[ -f "$root/$journal" && ! -L "$root/$journal" ]] ||
      die "missing original signing watermark: $root/$journal"
    [[ "$OSTYPE" == linux* ]] && command -v flock >/dev/null 2>&1 ||
      die "checking a signing lease needs Linux flock. Use neo-node db restore instead"
    # Keep every descriptor open through the rename. An inherited read-only
    # descriptor also ensures that a dry run never creates a missing lease.
    exec {fd}< "$path" || die "cannot open signing lease: $path"
    flock -n "$fd" || die "cannot lock signing watermark: $path. Stop the signer first"
    cmp -s "$path" <(printf '%s\n' "$LEASE_MARKER") ||
      die "incomplete or unrecognized signing lease: $path"
    LOCAL_LEASES+=("$path")
  done < <(find "$root" \( \( ! -type f ! -type d \) -o -name '*.lease' -o -name '*.watermark.jsonl' -o \
    -name double-sign-watermark.jsonl -o -name 'consensus-watermark-*.jsonl' \) -print0 && printf '\0')
  die "cannot inspect signing state under $root"
}
for index in "${!DEST_NAMES[@]}"; do
  if [[ -n "${NESTED_PATHS[$index]-}" ]]; then
    # The live child is checked recursively from the primary, never as a
    # separate root where a consensus watermark could be merged.
    check_signing_records "$SOURCE/${DEST_NAMES[$index]}" nested
  else
    check_signing_records "$SOURCE/${DEST_NAMES[$index]}" snapshot
    check_signing_records "${DEST_PATHS[$index]}" destination
  fi
done

# Match the native restore contract. Every MDBX copy needs a checksum.
if command -v sha256sum >/dev/null 2>&1; then
  hash_cmd=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
  hash_cmd=(shasum -a 256)
else
  die "cannot verify SHA-256 without sha256sum or shasum. Use neo-node db restore instead"
fi
for name in "${STORE_NAMES[@]}"; do
  manifest_value "sha256.$name/mdbx.dat" >/dev/null ||
    die "missing database checksum for $name/mdbx.dat"
done
while IFS= read -r line || [[ -n "$line" ]]; do
  line="${line%$'\r'}"
  [[ "$line" == sha256.*=* ]] || continue
  rel="${line#sha256.}"
  rel="${rel%%=*}"
  expected="${line#*=}"
  case "/$rel/" in
    *//*|*/../*|*/./*|*\\*) die "unsafe checksum path in manifest: $rel" ;;
  esac
  [[ -f "$SOURCE/$rel" ]] || die "missing backup file for checksum: $SOURCE/$rel"
  actual="$("${hash_cmd[@]}" < "$SOURCE/$rel")" || die "cannot read $SOURCE/$rel"
  actual="${actual%% *}"
  # Native restore accepts either hex case. Keep path comparisons case-sensitive.
  [[ "$actual" == "$expected" ]] || (shopt -s nocasematch && [[ "$actual" == "$expected" ]]) ||
    die "SHA-256 mismatch for $SOURCE/$rel (expected $expected, got $actual)"
done <"$MANIFEST"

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

# Matching device and inode lets rollback distinguish our published copy
# from a different directory that appeared at the same path.
directory_id() {
  local id
  [[ -d "$1" && ! -L "$1" ]] || return 1
  case "$OSTYPE" in
    darwin*|*bsd*) id="$(stat -f '%d:%i' "$1")" || return 1 ;;
    *) id="$(stat -c '%d:%i' "$1")" || return 1 ;;
  esac
  [[ "$id" =~ ^[0-9]+:[0-9]+$ ]] || return 1
  printf '%s' "$id"
}

same_directory() {
  [[ -n "$2" && "$(directory_id "$1")" == "$2" ]]
}

TIMESTAMP="$(date +%Y%m%d-%H%M%S)"
ORIGINAL_IDS=()
SCRATCH=()
SCRATCH_IDS=()
STAGED_IDS=()
PUBLISHING=()

rollback_store() {
  local dest="${DEST_PATHS[$1]}" scratch="${SCRATCH[$1]}" original="${ORIGINAL_IDS[$1]}"
  local previous="$dest.pre-restore-$TIMESTAMP"
  if same_directory "$dest" "${STAGED_IDS[$1]}"; then
    # Withdraw our copy, including when there was no original to put back.
    same_directory "$scratch" "${SCRATCH_IDS[$1]}" && vacant "$scratch/store" &&
      mv "$dest" "$scratch/store" || return 1
  fi
  if [[ -z "$original" ]]; then
    vacant "$dest"
  elif ! same_directory "$dest" "$original"; then
    vacant "$dest" && same_directory "$previous" "$original" &&
      mv "$previous" "$dest" && same_directory "$dest" "$original"
  fi
}

finish() {
  local status=$? pos i dest scratch
  trap - EXIT
  trap '' HUP INT TERM
  set +e
  if (( status != 0 )); then
    for ((pos=${#PUBLISHING[@]}-1; pos>=0; --pos)); do
      i="${PUBLISHING[$pos]}"
      dest="${DEST_PATHS[$i]}"
      rollback_store "$i" ||
        echo "restore-backup: rollback failed. Keep the node stopped. Check $dest and $dest.pre-restore-$TIMESTAMP" >&2
    done
  fi
  for i in "${!SCRATCH_IDS[@]}"; do
    dest="${DEST_PATHS[$i]}"
    scratch="${SCRATCH[$i]}"
    # Never recursively remove a live or historical path. Only remove this
    # invocation's verified private scratch tree, beside its intended target.
    if [[ "$scratch" != "${dest%/*}/.neo-restore-"?????????? ]] ||
       ! same_directory "$scratch" "${SCRATCH_IDS[$i]}" ||
       { ! vacant "$scratch/store" && [[ -n "${STAGED_IDS[$i]-}" ]] && ! same_directory "$scratch/store" "${STAGED_IDS[$i]}"; }; then
      echo "restore-backup: temporary directory changed, left in place: $scratch" >&2
      continue
    fi
    rm -rf -- "$scratch/store" && rm -f -- "$scratch/merged" && rmdir "$scratch" ||
      echo "restore-backup: could not remove temporary copy $scratch" >&2
  done
  exit "$status"
}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Prepare every store before moving the first live directory.
for index in "${!DEST_NAMES[@]}"; do
  [[ -z "${NESTED_PATHS[$index]-}" ]] || continue
  name="${DEST_NAMES[$index]}"
  dest="${DEST_PATHS[$index]}"
  previous="$dest.pre-restore-$TIMESTAMP"
  vacant "$previous" || die "previous restore already exists: $previous"
  for target in "${DEST_PATHS[@]}"; do
    overlap "$previous" "$target" && die "store target overlaps rollback directory: $previous"
  done
  ORIGINAL_IDS[$index]=""
  if ! vacant "$dest"; then
    ORIGINAL_IDS[$index]="$(directory_id "$dest")" || die "cannot identify original directory $dest"
  fi
  mkdir -p "$(dirname "$dest")"
  # Stage alongside the destination while holding the original leases. A
  # failed copy or watermark merge must not publish a stale signing state.
  scratch="$(mktemp -d "$(dirname "$dest")/.neo-restore-XXXXXXXXXX")"
  SCRATCH[$index]="$scratch"
  SCRATCH_IDS[$index]="$(directory_id "$scratch")" || die "cannot identify temporary directory $scratch"
  staged="$scratch/store"
  echo "  copying $name to $staged ..."
  cp -a "$SOURCE/$name" "$staged" || die "failed to stage store '$name'"
  STAGED_IDS[$index]="$(directory_id "$staged")" || die "cannot identify staged store '$name'"
  if [[ "$name" == "$PRIMARY" ]]; then
    for child in "${!NESTED_PATHS[@]}"; do
      rel="${NESTED_PATHS[$child]}"
      check_nested_slot "$staged" "$rel"
      nested="$staged/$rel"
      mkdir -p "${nested%/*}"
      cp -a "$SOURCE/${DEST_NAMES[$child]}" "$nested" ||
        die "failed to stage $rel for '$name'"
    done
  fi
  if [[ -e "$dest" ]]; then
    for wm in "$dest"/consensus-watermark-*.jsonl; do
      [[ -f "$wm" ]] || continue
      wm_base="$(basename "$wm")"
      if [[ -f "$staged/$wm_base" ]]; then
        awk '!seen[$0]++ && NF' "$staged/$wm_base" "$wm" >"$scratch/merged" ||
          die "cannot merge signing watermark $wm. Keep the node stopped"
        mv "$scratch/merged" "$staged/$wm_base"
      else
        cp -p "$wm" "$staged/$wm_base"
      fi
    done
    # A previously initialized local watermark must still be recognized if
    # it disappears before the next node startup. Use a new, unlocked file.
    root="$(absolute "$dest")"
    for marker in "${LOCAL_LEASES[@]}"; do
      [[ "${marker%/*}" == "$root" ]] || continue
      lease_name="${marker##*/}"
      [[ -f "${marker%.lease}" && -f "$staged/${lease_name%.lease}" ]] ||
        die "missing local signing watermark during restore"
      printf '%s\n' "$LEASE_MARKER" >"$staged/$lease_name"
    done
  fi
done

for index in "${!STAGED_IDS[@]}"; do
  dest="${DEST_PATHS[$index]}"
  previous="$dest.pre-restore-$TIMESTAMP"
  staged="${SCRATCH[$index]}/store"
  same_directory "$staged" "${STAGED_IDS[$index]}" || die "staged directory changed: $staged"
  # Register before rename so a signal between the two moves is recoverable.
  PUBLISHING+=("$index")
  if [[ -n "${ORIGINAL_IDS[$index]}" ]]; then
    echo "  keeping $dest as $previous"
    vacant "$previous" && same_directory "$dest" "${ORIGINAL_IDS[$index]}" &&
      mv "$dest" "$previous" || die "failed to preserve original store $dest"
  fi
  vacant "$dest" && mv "$staged" "$dest" && same_directory "$dest" "${STAGED_IDS[$index]}" ||
    die "failed to publish store '${DEST_NAMES[$index]}'. Keep the node stopped and check $dest"
done
PUBLISHING=()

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
