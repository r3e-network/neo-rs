#!/usr/bin/env bash
set -euo pipefail

# Neo Rust node Docker entrypoint. Chooses the correct config file, ensures
# persistent directories exist, and forwards any additional CLI arguments.

NETWORK="${NEO_NETWORK:-testnet}"
CONFIG_OVERRIDE="${NEO_CONFIG:-}"
STORAGE="${NEO_STORAGE:-}"
BACKEND="${NEO_BACKEND:-}"
PLUGINS_DIR="${NEO_PLUGINS_DIR:-/data/Plugins}"
LISTEN_PORT="${NEO_LISTEN_PORT:-}"

detect_rpc_port() {
  # Extract the RPC port from the TOML config's [rpc] section if present.
  local cfg="$1"
  awk '
    /^\[rpc\]/{in_rpc=1; next}
    in_rpc && /^\[/{exit}
    in_rpc && /^[[:space:]]*port[[:space:]]*=/{
      match($0, /[0-9]+/)
      if (RSTART > 0) {
        print substr($0, RSTART, RLENGTH)
        exit
      }
    }
  ' "$cfg" 2>/dev/null | head -n1
}

shopt -s nocasematch
if [[ -z "${CONFIG_OVERRIDE}" ]]; then
  CONFIG=""
  case "${NETWORK}" in
    mainnet|main)
      RPC_PORT_DEFAULT=10332
      ;;
    testnet|test)
      RPC_PORT_DEFAULT=20332
      ;;
    *)
      RPC_PORT_DEFAULT=20332
      ;;
  esac
else
  CONFIG="${CONFIG_OVERRIDE}"
  RPC_PORT_DEFAULT=20332
fi
shopt -u nocasematch

if [[ -z "${STORAGE}" ]]; then
  shopt -s nocasematch
  case "${NETWORK}" in
    mainnet|main)
      STORAGE="/data/mainnet"
      ;;
    testnet|test)
      STORAGE="/data/testnet"
      ;;
    *)
      STORAGE="/data/blockchain"
      ;;
  esac
  shopt -u nocasematch
fi

if [[ -n "${CONFIG}" && ! -f "${CONFIG}" ]]; then
  echo "Config file not found at ${CONFIG}; set NEO_CONFIG to a valid path." >&2
  exit 1
fi

mkdir -p "${STORAGE}" "${PLUGINS_DIR}" /data/Logs
export NEO_PLUGINS_DIR="${PLUGINS_DIR}"

if ! touch "${STORAGE}/.write_test" >/dev/null 2>&1; then
  echo "Storage path ${STORAGE} is not writable; check volume permissions for user $(whoami)." >&2
  exit 1
fi
rm -f "${STORAGE}/.write_test" || true

if ! touch "${PLUGINS_DIR}/.write_test" >/dev/null 2>&1; then
  echo "Plugins path ${PLUGINS_DIR} is not writable; check volume permissions for user $(whoami)." >&2
  exit 1
fi
rm -f "${PLUGINS_DIR}/.write_test" || true

RPC_PORT="${NEO_RPC_PORT:-}"
if [[ -z "${RPC_PORT}" && -n "${CONFIG}" ]]; then
  RPC_PORT="$(detect_rpc_port "${CONFIG}")"
fi
if [[ -z "${RPC_PORT}" ]]; then
  RPC_PORT="${RPC_PORT_DEFAULT}"
fi

export NEO_RPC_PORT="${RPC_PORT}"
echo "${RPC_PORT}" > /tmp/neo_rpc_port || true

# Health and metrics listener, used by the image health check. It stays on
# loopback unless NEO_HEALTH_BIND says otherwise (docker-compose.yml sets
# 0.0.0.0 and publishes the port on host loopback only).
HEALTH_PORT="${NEO_HEALTH_PORT:-8080}"
HEALTH_BIND="${NEO_HEALTH_BIND:-127.0.0.1}"

ARGS=()
case " $* " in
  *" --config "*|*" --config="*|*" -c "*|*" --network "*|*" --network="*) ;;
  *)
    if [[ -n "${CONFIG}" ]]; then
      ARGS+=(--config "${CONFIG}")
    else
      ARGS+=(--network "${NETWORK}")
    fi
    ;;
esac
case " $* " in
  *" --storage "*|*" --storage="*) ;;
  *) ARGS+=(--storage "${STORAGE}") ;;
esac
# Keep health listener defaults unless the caller explicitly overrides bind/port
# (passing threshold flags like --health-max-header-lag must not disable it).
case " $* " in
  *" --health-bind "*|*" --health-bind="*) ;;
  *) ARGS+=(--health-bind "${HEALTH_BIND}") ;;
esac
case " $* " in
  *" --health-port "*|*" --health-port="*) ;;
  *) ARGS+=(--health-port "${HEALTH_PORT}") ;;
esac
case " $* " in
  *" --backend "*|*" --backend="*) ;;
  *)
    if [[ -n "${BACKEND}" ]]; then
      ARGS+=(--backend "${BACKEND}")
    fi
    ;;
esac
case " $* " in
  *" --listen-port "*|*" --listen-port="*) ;;
  *)
    if [[ -n "${LISTEN_PORT}" ]]; then
      ARGS+=(--listen-port "${LISTEN_PORT}")
    fi
    ;;
esac

echo "neo-node starting with network=${NETWORK}, config=${CONFIG:-<built-in>}, storage=${STORAGE}, backend=${BACKEND:-<default>}, listen_port=${LISTEN_PORT:-<config>}, plugins_dir=${PLUGINS_DIR}, rpc_port=${RPC_PORT}, health_port=${HEALTH_PORT}, health_bind=${HEALTH_BIND}"

exec neo-node "${ARGS[@]}" "$@"
