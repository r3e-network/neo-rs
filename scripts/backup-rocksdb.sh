#!/usr/bin/env bash
set -euo pipefail

# Consistent storage backup of a running neo-node.
#
# Asks the node's admin console (POST /api/backup/start) to copy every store it
# has open with a RocksDB checkpoint, then waits for the copy to end. RocksDB
# takes each copy itself while the node keeps running, so it is one point in
# time per store. Archiving the open database directories at file level is not:
# it races compaction and WAL rotation and can leave a store that fails to open
# or has lost its newest blocks.
#
# The node must run with --admin-port and --admin-token (docs/admin-console.md).
# For a node that is stopped use `neo-node --backup-dir <dir>`; it writes the
# same layout without a console.
#
# Usage: scripts/backup-rocksdb.sh [options]
#
# Options:
#   --target DIR     directory to create (default: $BACKUP_DIR/neo-node-<timestamp>)
#   --admin-url URL  admin console base URL (default: http://127.0.0.1:${NEO_ADMIN_PORT:-8080})
#   --token TOKEN    admin token (default: $NEO_ADMIN_TOKEN)
#   --poll SECS      seconds between status polls (default: 5)
#   --archive        also pack the finished backup into <target>.tar.gz and
#                    remove the directory
#   -h, --help       show this help
#
# The result is restored with scripts/restore-backup.sh <backup_dir> (unpack
# an archive first). The copy runs inside the node: interrupting this script
# does not stop it, the node logs "storage backup written" when it is done.

usage() {
  sed -n '4,30p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "backup-rocksdb: $*" >&2
  exit 1
}

BACKUP_DIR="${BACKUP_DIR:-backups}"
ADMIN_URL="${NEO_ADMIN_URL:-http://127.0.0.1:${NEO_ADMIN_PORT:-8080}}"
TOKEN="${NEO_ADMIN_TOKEN:-}"
TARGET=""
POLL=5
ARCHIVE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target)
      [[ $# -ge 2 ]] || die "$1 needs a directory"
      TARGET="$2"
      shift 2
      ;;
    --admin-url)
      [[ $# -ge 2 ]] || die "$1 needs a URL"
      ADMIN_URL="$2"
      shift 2
      ;;
    --token)
      [[ $# -ge 2 ]] || die "$1 needs a token"
      TOKEN="$2"
      shift 2
      ;;
    --poll)
      [[ $# -ge 2 ]] || die "$1 needs a number of seconds"
      POLL="$2"
      shift 2
      ;;
    --archive) ARCHIVE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
done

command -v curl >/dev/null 2>&1 || die "curl is required"
[[ -n "$TOKEN" ]] || die "no admin token: pass --token or set NEO_ADMIN_TOKEN (the node must run with --admin-token)"
[[ "$POLL" =~ ^[1-9][0-9]*$ ]] || die "--poll needs a whole number of seconds"
ADMIN_URL="${ADMIN_URL%/}"

if [[ -z "$TARGET" ]]; then
  TARGET="$BACKUP_DIR/neo-node-$(date +%Y%m%d-%H%M%S)"
fi
[[ "$TARGET" == /* ]] || TARGET="$PWD/$TARGET"
TARGET="${TARGET%/}"
[[ -n "$TARGET" && "$TARGET" != "/" ]] || die "the target must not be the filesystem root"

# The node resolves the target in its own working directory, so it is handed
# an absolute path. MSYS shells (Git for Windows) spell paths differently from
# native Windows programs; convert when the tool for it is there.
node_target="$TARGET"
if command -v cygpath >/dev/null 2>&1; then
  node_target="$(cygpath -m "$TARGET")"
fi
if [[ -e "$node_target" ]]; then die "target already exists: $TARGET"; fi

json_escape() {
  local text="$1"
  text="${text//\\/\\\\}"
  text="${text//\"/\\\"}"
  printf '%s' "$text"
}

# api <method> <path> [body]: prints the HTTP status, a newline and the body.
api() {
  local method="$1" path="$2" body="${3:-}" out
  local args=(-sS --connect-timeout 5 -X "$method"
    -H "Authorization: Bearer $TOKEN" -H 'Accept: application/json'
    -w '\n%{http_code}')
  if [[ -n "$body" ]]; then
    args+=(-H 'Content-Type: application/json' --data-binary "$body")
  fi
  out="$(curl "${args[@]}" "$ADMIN_URL$path")" ||
    die "cannot reach the admin console at $ADMIN_URL ($path); is the node running with --admin-port?"
  printf '%s\n%s' "${out##*$'\n'}" "${out%$'\n'*}"
}

# Splits what `api` printed into STATUS and BODY.
split_reply() {
  STATUS="${1%%$'\n'*}"
  BODY="${1#*$'\n'}"
}

# Prints the reply text that follows the value of `"key":` (leading space
# removed). Fails when the object has no such field.
json_after_key() {
  local json="$1" needle="\"$2\"" trimmed
  while [[ "$json" == *"$needle"* ]]; do
    json="${json#*"$needle"}"
    trimmed="${json#"${json%%[![:space:]]*}"}"
    if [[ "$trimmed" == :* ]]; then
      trimmed="${trimmed#:}"
      printf '%s' "${trimmed#"${trimmed%%[![:space:]]*}"}"
      return 0
    fi
  done
  return 1
}

# Prints the value of a field of a JSON object. Strings are decoded, anything
# else is printed as it stands. Fails when the field is absent or null, so a
# response that lacks it is never mistaken for an empty one.
json_field() {
  local value="" rest="" char="" esc=""
  local field_end='[,}]*'
  rest="$(json_after_key "$1" "$2")" || return 1
  case "$rest" in
    \"*)
      rest="${rest#\"}"
      while [[ -n "$rest" ]]; do
        char="${rest:0:1}"
        rest="${rest:1}"
        if [[ "$char" == '\' ]]; then
          esc="${rest:0:1}"
          rest="${rest:1}"
          case "$esc" in
            n) value+=$'\n' ;;
            t) value+=$'\t' ;;
            r) value+=$'\r' ;;
            u)
              printf -v char "\\u${rest:0:4}"
              rest="${rest:4}"
              value+="$char"
              ;;
            *) value+="$esc" ;;
          esac
        elif [[ "$char" == '"' ]]; then
          break
        else
          value+="$char"
        fi
      done
      ;;
    '') return 1 ;;
    *)
      value="${rest%%$field_end}"
      [[ "$value" != null ]] || return 1
      ;;
  esac
  printf '%s' "$value"
}

# Prints a JSON array of strings as a comma-separated list.
json_list() {
  local rest
  rest="$(json_after_key "$1" "$2")" || return 1
  [[ "$rest" == \[*\]* ]] || return 1
  rest="${rest#\[}"
  rest="${rest%%\]*}"
  printf '%s' "${rest//\"/}"
}

split_reply "$(api POST /api/backup/start "{\"target\":\"$(json_escape "$node_target")\"}")"
response="$BODY"
if [[ "$STATUS" != "200" || "$(json_field "$response" ok)" != "true" ]]; then
  reason="$(json_field "$response" error)" || reason="$response"
  [[ "$STATUS" != "401" ]] || reason="admin token rejected ($reason)"
  die "the node did not start the backup: $reason"
fi
echo "backup started: $TARGET"

started=$SECONDS
while :; do
  sleep "$POLL"
  split_reply "$(api GET /api/backup)"
  status="$BODY"
  [[ "$STATUS" == "200" ]] ||
    die "cannot read the backup status (HTTP $STATUS); the copy keeps running in the node"
  state="$(json_field "$status" state)" || die "unexpected status reply: $status"
  case "$state" in
    running)
      echo "  copying for $((SECONDS - started))s ..."
      ;;
    done)
      stores="$(json_list "$status" stores)" || stores="?"
      echo "backup complete: $TARGET"
      echo "  stores: $stores"
      echo "  chain at height $(json_field "$status" block_height_at_start) when the copy started, $(json_field "$status" block_height_at_end) when it ended"
      break
      ;;
    *)
      reason="$(json_field "$status" error)" || reason="state $state"
      die "backup failed: $reason"
      ;;
  esac
done

if [[ "$ARCHIVE" -eq 1 ]]; then
  [[ -f "$TARGET/BACKUP_MANIFEST" ]] || die "no $TARGET/BACKUP_MANIFEST; the directory is left in place"
  echo "packing $TARGET.tar.gz ..."
  tar -czf "$TARGET.tar.gz" -C "$(dirname "$TARGET")" "$(basename "$TARGET")"
  rm -rf "$TARGET"
  echo "archive written: $TARGET.tar.gz"
fi
