#!/usr/bin/env bash
# Run the loopback soak from a checkout, independent of the caller's working directory.
set -euo pipefail
script_dir="$(cd "$(dirname "$0")" && pwd)"
exec python3 -B "$script_dir/../bench/soak_daemon_mcp.py" "$@"
