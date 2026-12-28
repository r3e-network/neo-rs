#!/usr/bin/env bash
# Neo N3 node synchronisation runner (Linux, macOS, Git Bash).
#
# Starts neo-node with a profile and prints its progress until the node stops.
# The implementation is tools/sync-monitor/sync.sh; this launcher only
# forwards the arguments.
#
#   bash tools/sync-launcher.sh [--config <toml>] [--node <binary>] [--interval <seconds>]
#   bash tools/sync-launcher.sh help

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

case "${1:-}" in
    help|--help|-h)
        cat <<'EOF'
Usage: bash tools/sync-launcher.sh [options]

Options:
  --config <toml>       Node profile (default: config/testnet-production.toml
                        if present, otherwise built-in TestNet)
  --node <binary>       neo-node executable (default: target/release/neo-node)
  --interval <seconds>  Seconds between progress lines (default: 5)
  help                  Show this help

The node resumes from whatever the configured storage already holds.
Press Ctrl+C to stop the node. Output: logs/neo-sync-*.log,
reports/final-sync-report-*.md. Details: tools/sync-monitor/README.md
EOF
        exit 0
        ;;
esac

exec bash "$SCRIPT_DIR/sync-monitor/sync.sh" "$@"
