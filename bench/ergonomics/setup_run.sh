#!/usr/bin/env bash
set -euo pipefail

# Wave 0 pre-flight setup for a pleb Swarm Research Ergonomics Protocol (SREP) run.
# Creates a short-path isolated state dir under /tmp/pe-<run-id>, preserves Keychain-wrapped
# credentials.enc without inspecting secrets, installs the pleb-trace shim, and records
# baseline pleb status.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUN_ID="${1:-$(date +%y%m%d-%H%M)}"
RUN_DIR="/tmp/pe-${RUN_ID}"

PLEB_REAL="$(command -v pleb || true)"
if [[ -z "${PLEB_REAL}" ]]; then
    echo "error: pleb binary not found on PATH" >&2
    exit 1
fi

mkdir -p "${RUN_DIR}/state" "${RUN_DIR}/bin" "${RUN_DIR}/traces" "${RUN_DIR}/reports" "${RUN_DIR}/captures" "${RUN_DIR}/dossiers" "${RUN_DIR}/state-snapshot"
chmod 700 "${RUN_DIR}" "${RUN_DIR}/state"

# Copy encrypted credential vault (0600, AES-256-GCM wrapped by Keychain vault-key)
# without ever reading or printing its contents.
if [[ -f "${HOME}/.pleb/credentials.enc" ]]; then
    cp -p "${HOME}/.pleb/credentials.enc" "${RUN_DIR}/state/credentials.enc"
    chmod 600 "${RUN_DIR}/state/credentials.enc"
fi

cat > "${RUN_DIR}/bin/pleb" <<EOF
#!/usr/bin/env bash
export PLEB_REAL="${PLEB_REAL}"
export PLEB_TRACE_DIR="${RUN_DIR}/traces"
export PLEB_ERG_STATE_DIR="${RUN_DIR}/state"
exec python3 "${SCRIPT_DIR}/pleb_trace.py" "\$@"
EOF
chmod 755 "${RUN_DIR}/bin/pleb"

# Snapshot baseline runtime status against the isolated state directory.
PLEB_HOME="${RUN_DIR}/state" "${PLEB_REAL}" status --json > "${RUN_DIR}/baseline_status.json"

echo "RUN_DIR=${RUN_DIR}"
echo "PLEB_REAL=${PLEB_REAL}"
echo "SHIM=${RUN_DIR}/bin/pleb"
echo "STATE_DIR=${RUN_DIR}/state"
echo "BASELINE=${RUN_DIR}/baseline_status.json"
