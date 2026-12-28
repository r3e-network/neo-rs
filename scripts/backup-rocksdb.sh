#!/usr/bin/env bash
set -euo pipefail

# Consistent storage backup of a running neo-node.
#
# Asks the node's admin console (POST /api/backup/start) to copy every store it
# has open with an MDBX consistent snapshot copy, then waits for the copy to end.
# Each copy is taken atomically while the node keeps running, so it is one point in
# time per store. Archiving the open database directories at file level is not safe.
#
# The node needs --web and bearer automation (docs/admin-console.md).
# For a node that is stopped use `neo-node --backup-dir <dir>`; it writes the
# same layout without a console.
#
# Usage: scripts/backup-rocksdb.sh [options]
#
# Options:
#   --target DIR     directory to create (default: $BACKUP_DIR/neo-node-<timestamp>)
#   --admin-url URL  console base URL (default: http://127.0.0.1:${NEO_ADMIN_PORT:-49340})
#   --token-file FILE  private admin token file (default: $NEO_ADMIN_TOKEN_FILE)
#   --token TOKEN    admin token (default: $NEO_ADMIN_TOKEN, prefer a file)
#   --poll SECS      seconds between status polls (default: 5)
#   --archive        pack the finished backup into a new <target>.tar.gz
#                    and remove the directory once packing succeeds
#   -h, --help       show this help
#
# The result is restored with scripts/restore-backup.sh <backup_dir> (unpack
# an archive first). The copy runs inside the node: interrupting this script
# does not stop it, the node logs "storage backup written" when it is done.

usage() {
  sed -n '4,/^$/p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
  echo "backup-rocksdb: $*" >&2
  exit 1
}

BACKUP_DIR="${BACKUP_DIR:-backups}"
ADMIN_URL="${NEO_ADMIN_URL:-http://127.0.0.1:${NEO_ADMIN_PORT:-49340}}"
TOKEN="${NEO_ADMIN_TOKEN:-}"
TOKEN_FILE="${NEO_ADMIN_TOKEN_FILE:-}"
unset NEO_ADMIN_TOKEN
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
      TOKEN_FILE=""
      shift 2
      ;;
    --token-file)
      [[ $# -ge 2 ]] || die "$1 needs a path"
      TOKEN_FILE="$2"
      TOKEN=""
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
if [[ -n "$TOKEN_FILE" ]]; then
  [[ -z "$TOKEN" ]] || die "set only one of NEO_ADMIN_TOKEN and NEO_ADMIN_TOKEN_FILE"
  [[ -f "$TOKEN_FILE" && -r "$TOKEN_FILE" ]] || die "cannot read admin token file"
  [[ "$(wc -c < "$TOKEN_FILE")" -le 4096 ]] || die "admin token file exceeds 4096 bytes"
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) ;; # protect the file with Windows ACLs
    *)
      mode="$(stat -Lc '%a' -- "$TOKEN_FILE" 2>/dev/null || stat -Lf '%Lp' "$TOKEN_FILE")"
      [[ "$mode" =~ ^[0-7]+00$ ]] || die "admin token file must be owner-only (0600)"
      ;;
  esac
  TOKEN="$(< "$TOKEN_FILE")"
  TOKEN="${TOKEN%$'\r'}"
fi
[[ -n "$TOKEN" ]] || die "no admin token: set NEO_ADMIN_TOKEN_FILE or NEO_ADMIN_TOKEN"
[[ "$TOKEN" != *$'\r'* && "$TOKEN" != *$'\n'* ]] || die "admin token must be a single line"
[[ "$POLL" =~ ^[1-9][0-9]*$ ]] || die "--poll needs a whole number of seconds"
ADMIN_URL="${ADMIN_URL%/}"
[[ "$ADMIN_URL" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]+)?$ || "$ADMIN_URL" == https://* ]] ||
  die "use the loopback console or a trusted HTTPS origin"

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
if [[ "$ARCHIVE" -eq 1 && -e "$TARGET.tar.gz" ]]; then
  die "archive already exists: $TARGET.tar.gz"
fi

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
    -H @- -H 'Accept: application/json'
    -w '\n%{http_code}')
  if [[ -n "$body" ]]; then
    args+=(-H 'Content-Type: application/json' --data-binary "$body")
  fi
  # Never put the credential in curl's process arguments.
  out="$(printf 'Authorization: Bearer %s\n' "$TOKEN" | curl -q "${args[@]}" "$ADMIN_URL$path")" ||
    die "cannot reach the admin console at $ADMIN_URL ($path). Check --web and --admin-port"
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

# Measure elapsed time locally. The server's Unix timestamp below identifies
# the job and may come from a host with a different clock.
copy_started=$SECONDS
reply="$(api POST /api/backup/start "{\"target\":\"$(json_escape "$node_target")\"}")"
split_reply "$reply"
response="$BODY"
if [[ "$STATUS" != "200" || "$(json_field "$response" ok)" != "true" ]]; then
  reason="$(json_field "$response" error)" || reason="$response"
  [[ "$STATUS" != "401" ]] || reason="check the token and bearer policy. With MFA use the console or an offline backup"
  die "the node did not start the backup: $reason"
fi
# The console reports only the latest job. Another operator may have started
# a different one after ours finished and before our next status poll.
# Compare server-returned paths to account for host path normalization.
job_target="$(json_field "$response" target)" || die "backup started without a target in the reply. Check the node log"
job_start="$(json_field "$response" started_at_unix)" || die "backup started without a start time in the reply. Check the node log"
echo "backup started: $TARGET"

while :; do
  sleep "$POLL"
  reply="$(api GET /api/backup)"
  split_reply "$reply"
  status="$BODY"
  [[ "$STATUS" == "200" ]] ||
    die "cannot read the backup status (HTTP $STATUS); the copy keeps running in the node"
  if [[ "$(json_field "$status" target)" != "$job_target" ||
        "$(json_field "$status" started_at_unix)" != "$job_start" ]]; then
    die "backup status no longer identifies this job. Check the node log and verify $TARGET before retrying"
  fi
  state="$(json_field "$status" state)" || die "unexpected status reply: $status"
  case "$state" in
    running)
      echo "  copying for $((SECONDS - copy_started))s ..."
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
  # The name may have become occupied while the node was copying stores.
  (set -o noclobber; tar -czf - -C "$(dirname "$TARGET")" -- "$(basename "$TARGET")" >"$TARGET.tar.gz") ||
    die "could not create $TARGET.tar.gz. The unpacked backup is still at $TARGET"
  rm -rf "$TARGET"
  echo "archive written: $TARGET.tar.gz"
fi
