#!/usr/bin/env bash
# Isolate SREP from the personal installation, including provider keys and renderers.
set -euo pipefail
umask 077
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUN_ID="${1:-$(date +%y%m%d-%H%M)}"
[[ "$RUN_ID" =~ ^[a-zA-Z0-9_-]{1,32}$ ]] || exit 2
RUN_DIR="/tmp/pe-$RUN_ID"
PLEB_REAL="${PLEB_REAL:-$(command -v pleb)}"
[[ -x "$PLEB_REAL" && "$PLEB_REAL" == /* ]] || { echo 'Need absolute pleb path' >&2; exit 1; }
mkdir "$RUN_DIR"
mkdir "$RUN_DIR"/{bin,traces,reports,captures,dossiers,state-snapshot}
STATE="/tmp/pleb-t-$$-1"
mkdir -m 700 "$STATE"
ln -s "$STATE" "$RUN_DIR/state"
for name in pleb mcp-call; do
    script=pleb_trace
    [[ "$name" == pleb ]] || script=mcp_call
    {
        echo '#!/usr/bin/env bash'
        printf 'exec env -i PATH=%q HOME=%q PLEB_HOME=%q PLEB_REAL=%q PLEB_NO_KEYCHAIN=1 PLEB_NO_HOME_CEF=1 PLEB_TRACE_DIR=%q ' \
            "$PATH" "$STATE" "$STATE" "$PLEB_REAL" "$RUN_DIR/traces"
        printf 'PLEB_TRACE_WORKER="$PLEB_TRACE_WORKER" PLEB_TRACE_TASK="$PLEB_TRACE_TASK" python3 -B %q "$@"\n' "$SCRIPT_DIR/$script.py"
    } > "$RUN_DIR/bin/$name"
    chmod 700 "$RUN_DIR/bin/$name"
done
env -i PATH="$PATH" HOME="$STATE" PLEB_HOME="$STATE" PLEB_NO_KEYCHAIN=1 PLEB_NO_HOME_CEF=1 \
    "$PLEB_REAL" status --json > "$RUN_DIR/baseline_status.json"
printf 'RUN_DIR=%s\nPLEB_REAL=%s\nSTATE_DIR=%s\n' "$RUN_DIR" "$PLEB_REAL" "$STATE"
