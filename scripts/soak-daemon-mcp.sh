#!/usr/bin/env bash
# Deterministic daemon + MCP soak harness for pleb 1.0 qualification (S14).
# Exercise concurrent CLI fetches and short MCP sessions. Check daemon identity and
# drain, and report endpoint RSS. This does not measure peak memory or child lifetimes.
#
# Usage:
#   bash scripts/soak-daemon-mcp.sh [--duration-secs 60] [--pleb-bin /path/to/pleb]
set -euo pipefail

DURATION_SECS=30
PLEB_BIN="${PLEB_BIN:-}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --duration-secs)
            DURATION_SECS="$2"
            shift 2
            ;;
        --pleb-bin)
            PLEB_BIN="$2"
            shift 2
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [[ ! "$DURATION_SECS" =~ ^[1-9][0-9]*$ ]]; then
    echo "Error: --duration-secs must be a positive integer." >&2
    exit 1
fi

if [[ -z "$PLEB_BIN" ]]; then
    if command -v pleb >/dev/null 2>&1; then
        PLEB_BIN="$(command -v pleb)"
    else
        echo "Error: pass --pleb-bin or install pleb on PATH." >&2
        exit 1
    fi
fi

export PLEB_NO_HOME_CEF=1
export PLEB_NO_KEYCHAIN=1
unset PLEB_MCP_PROFILE PLEB_NO_DAEMON PLEB_PROXY PLEB_CDP_URL PLEB_DAEMON_EXECUTABLE

SOAK_DIR="$(mktemp -d /tmp/pleb-soak-XXXXXX)"
chmod 700 "$SOAK_DIR"
SERVER_PID=""
cleanup() {
    "$PLEB_BIN" --state-dir "$SOAK_DIR" daemon stop >/dev/null 2>&1 || true
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$SOAK_DIR"
}
trap cleanup EXIT

PORT_FILE="${SOAK_DIR}/port.txt"
python3 - "$PORT_FILE" <<'PY' &
import http.server, socketserver, sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (
            f"<!doctype html><html><head><title>Soak {self.path}</title></head>"
            f"<body><main><h1>Soak Test {self.path}</h1>"
            f"<p>Deterministic local soak payload for pleb daemon and MCP qualification.</p>"
            f"</main></body></html>"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        pass

with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as httpd:
    port = httpd.server_address[1]
    with open(sys.argv[1], "w") as f:
        f.write(str(port))
    httpd.serve_forever()
PY
SERVER_PID=$!

for _ in $(seq 1 50); do
    [[ -s "$PORT_FILE" ]] && break
    sleep 0.05
done
PORT="$(cat "$PORT_FILE")"
BASE_URL="http://127.0.0.1:${PORT}"

echo "Starting pleb soak against ${BASE_URL} for ${DURATION_SECS}s (binary: ${PLEB_BIN})..."

# Prime daemon once and record baseline daemon PID & RSS.
"$PLEB_BIN" --state-dir "$SOAK_DIR" --json fetch "${BASE_URL}/prime" >/dev/null
DAEMON_PID="$("$PLEB_BIN" --state-dir "$SOAK_DIR" --json status | python3 -c 'import json,sys; print(json.load(sys.stdin)["daemon"]["pid"])')"
rss_kb() {
    ps -o rss= -p "$1" | tr -d ' '
}
START_RSS_KB="$(rss_kb "$DAEMON_PID")"

START_TS="$(date +%s)"
DEADLINE=$((START_TS + DURATION_SECS))
CLI_CALLS=0
MCP_CALLS=0

while [[ "$(date +%s)" -lt "$DEADLINE" ]]; do
    # 1. Parallel CLI fetch batch over daemon.sock
    FETCH_PIDS=()
    for idx in 1 2 3 4; do
        "$PLEB_BIN" --state-dir "$SOAK_DIR" --json fetch "${BASE_URL}/cli-${CLI_CALLS}-${idx}" >/dev/null &
        FETCH_PIDS+=("$!")
    done
    for pid in "${FETCH_PIDS[@]}"; do
        wait "$pid"
    done
    CLI_CALLS=$((CLI_CALLS + 4))

    # 2. Multi-request stdio MCP session over the same daemon
    python3 - "$PLEB_BIN" "$SOAK_DIR" "$BASE_URL" "$MCP_CALLS" "$DAEMON_PID" <<'PY'
import json, subprocess, sys

pleb_bin, state_dir, base_url, seq = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
reqs = [
    {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "pleb-soak", "version": "1.0"}}},
    {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "pleb_fetch", "arguments": {"url": f"{base_url}/mcp-{seq}"}}},
    {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "pleb_status", "arguments": {}}},
]
proc = subprocess.run(
    [pleb_bin, "--state-dir", state_dir, "mcp"],
    input=b"".join(json.dumps(r).encode() + b"\n" for r in reqs),
    stdout=subprocess.PIPE,
    timeout=20,
    check=True,
)
wire = proc.stdout.splitlines(keepends=True)
assert all(line.endswith(b"\n") for line in wire)
lines = [json.loads(line) for line in wire]
assert len(lines) == 4
by_id = {line["id"]: (raw, line) for raw, line in zip(wire, lines)}
assert set(by_id.keys()) == {1, 2, 3, 4}
assert by_id[1][1]["result"]["protocolVersion"] == "2025-11-25"
assert len(by_id[2][0]) < 12288 and len(by_id[2][1]["result"]["tools"]) == 7
assert by_id[3][1]["result"]["isError"] is False
assert "structuredContent" not in by_id[3][1]["result"]
assert f"Soak Test /mcp-{seq}" in by_id[3][1]["result"]["content"][1]["text"]
assert by_id[4][1]["result"]["isError"] is False
assert by_id[4][1]["result"]["structuredContent"]["daemon"]["pid"] == int(sys.argv[5])
PY
    MCP_CALLS=$((MCP_CALLS + 1))
done

END_RSS_KB="$(rss_kb "$DAEMON_PID")"
STATUS_JSON="$("$PLEB_BIN" --state-dir "$SOAK_DIR" --json status)"
ACTIVE_REQS="$(printf '%s' "$STATUS_JSON" | python3 -c '
import json, sys
daemon = json.load(sys.stdin)["daemon"]
assert daemon["pid"] == int(sys.argv[1]), "daemon changed during soak"
print(daemon["active_requests"])
' "$DAEMON_PID")"
"$PLEB_BIN" --state-dir "$SOAK_DIR" daemon stop >/dev/null

if [[ "$ACTIVE_REQS" != 0 ]]; then
    echo "FAIL: active_requests leaked (${ACTIVE_REQS})" >&2
    exit 1
fi
echo "Soak PASS: duration=${DURATION_SECS}s cli_fetches=${CLI_CALLS} mcp_sessions=${MCP_CALLS} daemon_pid=${DAEMON_PID} rss_kb=${START_RSS_KB}->${END_RSS_KB} active_end=${ACTIVE_REQS}"
