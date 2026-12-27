#!/usr/bin/env bash
set -euo pipefail

# Neo Rust node Docker entrypoint. Chooses the correct config file, ensures
# persistent directories exist, and forwards any additional CLI arguments.

# Compose passes these optional settings as NAME= when omitted. An empty
# value still counts as a supplied option to the node's argument parser.
for name in NEO_CONFIG NEO_NETWORK NEO_BACKEND NEO_STORAGE NEO_LISTEN_PORT NEO_RPC_PORT NEO_RPC_USER NEO_RPC_PASS; do
  [[ -n ${!name:-} ]] || unset "$name"
done

# Resolve the options used by the image without flattening argv. Keep the
# original arguments intact so the node still checks conflicts around "run".
declare -A options=()
standalone=0
read_image_options() {
  local arg name before_command=1
  while (( $# )); do
    arg=$1
    shift
    case "$arg" in
      --) break ;;
      -c|-c=*) arg=--config${arg#-c} ;;
      -c?*) arg=--config=${arg#-c} ;;
    esac
    name=${arg%%=*}
    case "$name" in
      --init-config|--docker-defaults|--help|-h|--version|-V)
        standalone=1; return ;;
      run) before_command=0 ;;
      --autoupgrade|--check-config) options[${name#--}]=1 ;;
      --role|--config|--network|--network-magic|--storage|--backend|--rpc-port|--listen-port|--health-port|--health-bind)
        if [[ $arg == *=* ]]; then
          options[${name#--}]=${arg#*=}
        elif (( $# )); then
          options[${name#--}]=$1
          shift
        fi ;;
      # Accepted parent options, e.g. --web devnet or --upgrade-dir DIR upgrade.
      --web|--explorer|--agent|--stop-on-eof) ;;
      --upgrade-dir|--role-public-key|--explorer-port|--agent-port|--agent-token-file|--agent-control-token-file|\
      --admin-port|--admin-bind|--admin-token|--admin-token-file|--admin-trusted-proxy|--admin-public-origin|--admin-policy-file)
        if [[ $arg != *=* && $# -gt 0 ]]; then shift; fi ;;
      -*) # An unknown option's value must never be mistaken for a command.
        if [[ $arg != *=* ]]; then before_command=0; fi ;;
      *) if (( before_command )); then standalone=1; return; fi ;;
    esac
  done
}
read_image_options "$@"
# Only the root command and "run" use ordinary N3 image defaults. In
# particular, never inspect node arguments after "service plan --".
if (( standalone )); then exec neo-node "$@"; fi

CONFIG="${options[config]-${NEO_CONFIG:-}}"
ROLE="${options[role]-${NEO_ROLE:-}}"
if [[ ${ROLE,,} == neofs ]]; then exec neo-node "$@"; fi

# Ask Rust about declarations, not the fully resolved profile: an omitted
# network must keep the image's TestNet default. Never probe with caller argv.
profile_magic= profile_storage=- profile_backend=- profile_rpc=-
if [[ -n $CONFIG ]]; then
  if [[ ! -f $CONFIG ]]; then
    echo "Config file not found at $CONFIG; set NEO_CONFIG to a valid path." >&2
    exit 1
  fi
  hints=$(neo-node --docker-defaults --config "$CONFIG")
  if [[ $hints == neofs ]]; then exec neo-node "$@"; fi
  format='^n3 (-|(type-)?[0-9]{1,10}) (set|-) (set|-) (-|[0-9]{1,5})$'
  if [[ ! $hints =~ $format ]]; then
    echo "Invalid node profile metadata. Check the node and entrypoint versions." >&2
    exit 1
  fi
  read -r _ profile_magic profile_storage profile_backend profile_rpc <<< "$hints"
  if [[ $profile_magic == - ]]; then profile_magic=; fi
fi

# The updater also checks the actual installation before draining. Warn at
# startup without changing the node's availability or its CLI validation.
if [[ -v options[autoupgrade] && ! -v options[check-config] ]] &&
   executable=$(readlink -f -- "$(command -v neo-node)") &&
   [[ ! -w ${executable%/*} ]]; then
  echo "Warning: --autoupgrade cannot write the installation directory. To upgrade, replace the container image." >&2
fi

NETWORK="${options[network]-${NEO_NETWORK:-}}"
# In legacy configurations an explicit network fills in the missing
# magic before network_type is considered. Named roles still check the
# original TOML in Rust and reject a conflicting profile.
requested=
if [[ -n $NETWORK ]]; then
  read -r profile_name <<< "$NETWORK"
  case "${profile_name,,}" in
    mainnet|main) requested=mainnet ;;
    testnet|test) requested=testnet ;;
    *) exec neo-node "$@" ;; # Leave unsupported profiles to the CLI.
  esac
fi
declared_magic=$profile_magic
if [[ $profile_magic == type-* ]]; then
  declared_magic=
  profile_magic=${profile_magic#type-}
  if [[ -n $requested ]]; then profile_magic=; fi
fi
MAGIC="${options[network-magic]-${NEO_NETWORK_MAGIC:-$profile_magic}}"
STORAGE="${options[storage]-${NEO_STORAGE:-}}"
BACKEND="${options[backend]-${NEO_BACKEND:-}}"
PLUGINS_DIR="${NEO_PLUGINS_DIR:-/data/Plugins}"
LISTEN_PORT="${options[listen-port]-${NEO_LISTEN_PORT:-}}"

# CLI magic overrides the file's inferred private magic. Canonical decimal
# names keep leading zeroes from selecting a second ledger for the same chain.
if [[ -n $MAGIC ]]; then
  if [[ ! $MAGIC =~ ^[+]?0*([0-9]{1,10})$ ]] || (( 10#${BASH_REMATCH[1]} > 4294967295 )); then
    echo "Invalid --network-magic; use an unsigned 32-bit decimal number." >&2
    exit 1
  fi
  MAGIC=$(( 10#${BASH_REMATCH[1]} ))
  if [[ -n $declared_magic && $MAGIC != "$declared_magic" ]]; then
    echo "Selected network magic conflicts with network_magic in the configuration." >&2
    exit 1
  fi
  case "$MAGIC" in
    860833102) chain=mainnet ;;
    894710606) chain=testnet ;;
    *)
      if [[ -z $CONFIG && -z $ROLE && -z $NETWORK ]]; then
        echo "Private --network-magic requires --role dev for an isolated node or a private chain --config." >&2
        exit 1
      fi
      chain=private-$MAGIC ;;
  esac
  if [[ -n $requested && $requested != "$chain" ]]; then
    echo "Selected --network conflicts with the network magic. Check NEO_NETWORK, NEO_NETWORK_MAGIC and the configuration." >&2
    exit 1
  fi
else
  chain=${requested:-testnet}
fi

if [[ -z $STORAGE && $profile_storage == - ]]; then STORAGE="/data/$chain"; fi
if [[ -z $BACKEND && $profile_backend == - && ${ROLE,,} != dev ]]; then BACKEND=mdbx; fi

mkdir -p -- "$PLUGINS_DIR" /data/Logs
export NEO_PLUGINS_DIR="$PLUGINS_DIR"

check_writable() {
  local probe
  if ! probe=$(mktemp -- "$2/.write_test.XXXXXXXX" 2>/dev/null); then
    echo "$1 path $2 is not writable; check volume permissions for user $(whoami)." >&2
    exit 1
  fi
  rm -f -- "$probe"
}
# Keep configured paths in Rust instead of copying them out of TOML.
if [[ -n $STORAGE ]]; then
  mkdir -p -- "$STORAGE"
  check_writable Storage "$STORAGE"
fi
check_writable Plugins "$PLUGINS_DIR"

RPC_PORT="${options[rpc-port]-${NEO_RPC_PORT:-$profile_rpc}}"
if [[ $RPC_PORT == - ]]; then
  if [[ $chain == testnet ]]; then RPC_PORT=20332; else RPC_PORT=10332; fi
fi
# The port file is a hint. Do not override a TOML or private RPC listener.
if [[ -z $CONFIG && $chain != private-* ]]; then
  export NEO_RPC_PORT="$RPC_PORT"
fi
echo "$RPC_PORT" > /tmp/neo_rpc_port || true

# Health and metrics listener, used by the image health check. It stays on
# loopback unless NEO_HEALTH_BIND says otherwise (docker-compose.yml sets
# 0.0.0.0 and publishes the port on host loopback only).
HEALTH_PORT="${options[health-port]-${NEO_HEALTH_PORT:-8080}}"
HEALTH_BIND="${options[health-bind]-${NEO_HEALTH_BIND:-127.0.0.1}}"

ARGS=()
if [[ -z $NETWORK && $chain != private-* ]]; then
  ARGS+=(--network "$chain")
elif [[ $profile_magic == 1313165136 && -z $NETWORK && -z $ROLE &&
        -z ${NEO_NETWORK_MAGIC:-} && ! -v options[network-magic] ]]; then
  # A standalone TOML without a role leaves private network_type at magic
  # zero. Match the role resolver's private default (0x4E454F50).
  ARGS+=(--network-magic "$MAGIC")
fi
if [[ ! -v options[storage] && -n $STORAGE ]]; then ARGS+=(--storage "$STORAGE"); fi
# Keep health listener defaults unless the caller explicitly overrides bind/port
# (passing threshold flags like --health-max-header-lag must not disable it).
[[ -v options[health-bind] ]] || ARGS+=(--health-bind "${HEALTH_BIND}")
[[ -v options[health-port] ]] || ARGS+=(--health-port "${HEALTH_PORT}")
if [[ ! -v options[backend] && -n $BACKEND ]]; then
  ARGS+=(--backend "${BACKEND}")
fi
if [[ ! -v options[listen-port] && -n $LISTEN_PORT ]]; then
  ARGS+=(--listen-port "${LISTEN_PORT}")
fi

echo "neo-node starting with network=${chain}, config=${CONFIG:-<built-in>}, storage=${STORAGE:-<config>}, backend=${BACKEND:-<default>}, listen_port=${LISTEN_PORT:-<config>}, plugins_dir=${PLUGINS_DIR}, rpc_port=${RPC_PORT}, health_port=${HEALTH_PORT}, health_bind=${HEALTH_BIND}" >&2

exec neo-node "${ARGS[@]}" "$@"
