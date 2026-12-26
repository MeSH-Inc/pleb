#!/usr/bin/env bash
# Deterministic daemon + MCP soak harness for pleb 1.0 qualification (S14).
# Exercises concurrent CLI fetches and short MCP sessions, verifies daemon identity,
# active_requests drain, sampled RSS plateau, open-FD delta, child cleanup, socket
# removal, and post-stop PID exit.
#
# Usage:
#   bash scripts/soak-daemon-mcp.sh [--duration-secs 60] [--pleb-bin /path/to/pleb]
set -euo pipefail

DURATION_SECS=30
PLEB_BIN="${PLEB_BIN:-}"
MAX_RSS_DELTA_KB="${MAX_RSS_DELTA_KB:-65536}"
MAX_FD_DELTA="${MAX_FD_DELTA:-16}"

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
        --max-rss-delta-kb)
            MAX_RSS_DELTA_KB="$2"
            shift 2
            ;;
        --max-fd-delta)
            MAX_FD_DELTA="$2"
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

if [[ ! "$MAX_RSS_DELTA_KB" =~ ^[0-9]+$ ]]; then
    echo "Error: MAX_RSS_DELTA_KB must be a non-negative integer." >&2
    exit 1
fi

if [[ ! "$MAX_FD_DELTA" =~ ^[0-9]+$ ]]; then
    echo "Error: MAX_FD_DELTA must be a non-negative integer." >&2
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
unset PLEB_HOME PLEB_MCP_PROFILE PLEB_NO_DAEMON PLEB_PROXY PLEB_CDP_URL PLEB_DAEMON_EXECUTABLE

SOAK_DIR="$(mktemp -d "/tmp/pleb-t-$$-XXXXXX")"
chmod 700 "$SOAK_DIR"
SOCK_PATH="${SOAK_DIR}/daemon.sock"
SOCK_PATH_BYTES="$(printf '%s' "$SOCK_PATH" | LC_ALL=C wc -c | tr -d ' ')"
if [[ "$SOCK_PATH_BYTES" -ge 100 ]]; then
    rm -rf "$SOAK_DIR"
    echo "Error: daemon socket path exceeds 99 bytes (${SOCK_PATH_BYTES}): ${SOCK_PATH}" >&2
    exit 1
fi
SERVER_PID=""
DAEMON_STOPPED=0
cleanup() {
    if [[ "$DAEMON_STOPPED" -eq 0 ]]; then
        "$PLEB_BIN" --state-dir "$SOAK_DIR" daemon stop >/dev/null 2>&1 || true
    fi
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
    { ps -o rss= -p "$1" 2>/dev/null || true; } | tr -d ' '
}
open_fds() {
    local pid="$1"
    local count=""
    if [[ -d "/proc/${pid}/fd" ]]; then
        if ! count="$(find "/proc/${pid}/fd" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ')"; then
            echo "FAIL: unable to query /proc/${pid}/fd" >&2
            return 1
        fi
    elif command -v lsof >/dev/null 2>&1; then
        local out
        if ! out="$(lsof -nP -a -p "$pid")"; then
            echo "FAIL: lsof failed for daemon pid ${pid}" >&2
            return 1
        fi
        count="$(printf '%s\n' "$out" | awk 'NR>1 && $4 ~ /^[0-9]+[rwu]?$/ {c++} END {print c+0}')"
    else
        echo "FAIL: unable to query open FDs (neither /proc/${pid}/fd nor lsof available)" >&2
        return 1
    fi
    if [[ ! "$count" =~ ^[1-9][0-9]*$ ]]; then
        echo "FAIL: invalid open FD count '${count}' for live daemon pid ${pid}" >&2
        return 1
    fi
    printf '%s\n' "$count"
}
list_children() {
    if command -v pgrep >/dev/null 2>&1; then
        pgrep -P "$1" 2>/dev/null || true
    fi
}
wait_pid_exit() {
    local pid="$1"
    local _i
    for _i in $(seq 1 50); do
        if ! kill -0 "$pid" 2>/dev/null; then
            return 0
        fi
        sleep 0.1
    done
    return 1
}

START_RSS_KB="$(rss_kb "$DAEMON_PID")"
START_FDS="$(open_fds "$DAEMON_PID")"
if [[ -z "$START_RSS_KB" ]]; then
    echo "FAIL: unable to read baseline RSS for daemon pid ${DAEMON_PID}" >&2
    exit 1
fi
RSS_SAMPLES=("$START_RSS_KB")
MID_FDS=""

START_TS="$(date +%s)"
HALF_TS=$((START_TS + DURATION_SECS / 2))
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

    SAMPLE_RSS_KB="$(rss_kb "$DAEMON_PID")"
    if [[ -z "$SAMPLE_RSS_KB" ]]; then
        echo "FAIL: daemon pid ${DAEMON_PID} exited during soak" >&2
        exit 1
    fi
    RSS_SAMPLES+=("$SAMPLE_RSS_KB")
    if [[ -z "$MID_FDS" && "$(date +%s)" -ge "$HALF_TS" ]]; then
        MID_FDS="$(open_fds "$DAEMON_PID")"
    fi
done

END_RSS_KB="$(rss_kb "$DAEMON_PID")"
END_FDS="$(open_fds "$DAEMON_PID")"
if [[ -z "$END_RSS_KB" ]]; then
    echo "FAIL: daemon pid ${DAEMON_PID} exited before final snapshot" >&2
    exit 1
fi
if [[ -z "$MID_FDS" ]]; then
    MID_FDS="$END_FDS"
fi
CHILDREN_BEFORE="$(list_children "$DAEMON_PID")"
STATUS_JSON="$("$PLEB_BIN" --state-dir "$SOAK_DIR" --json status)"
ACTIVE_REQS="$(printf '%s' "$STATUS_JSON" | python3 -c '
import json, sys
daemon = json.load(sys.stdin)["daemon"]
assert daemon["pid"] == int(sys.argv[1]), "daemon changed during soak"
print(daemon["active_requests"])
' "$DAEMON_PID")"

RSS_SUMMARY="$(printf '%s\n' "${RSS_SAMPLES[@]}" "$END_RSS_KB" | python3 -c '
import sys
vals = [int(line) for line in sys.stdin if line.strip()]
start = vals[0]
mid = vals[len(vals) // 2]
peak = max(vals)
end = vals[-1]
second_half_delta = end - mid
print(f"samples={len(vals)} start={start} mid={mid} peak={peak} end={end} delta2={second_half_delta:+d}")
')"

"$PLEB_BIN" --state-dir "$SOAK_DIR" daemon stop >/dev/null
DAEMON_STOPPED=1

if ! wait_pid_exit "$DAEMON_PID"; then
    echo "FAIL: daemon pid ${DAEMON_PID} still alive after daemon stop" >&2
    exit 1
fi

CHILD_LEAKS=0
for cpid in $CHILDREN_BEFORE; do
    if ! wait_pid_exit "$cpid"; then
        echo "FAIL: daemon child pid ${cpid} still alive after daemon stop" >&2
        CHILD_LEAKS=$((CHILD_LEAKS + 1))
    fi
done

if [[ -e "$SOCK_PATH" ]]; then
    echo "FAIL: daemon socket remained after stop: ${SOCK_PATH}" >&2
    exit 1
fi

if [[ "$ACTIVE_REQS" != 0 ]]; then
    echo "FAIL: active_requests leaked (${ACTIVE_REQS})" >&2
    exit 1
fi

if [[ "$CHILD_LEAKS" != 0 ]]; then
    exit 1
fi

FD_DELTA=$((END_FDS - START_FDS))
FD_DELTA2=$((END_FDS - MID_FDS))
RSS_DELTA_KB=$((END_RSS_KB - START_RSS_KB))
FD_SUMMARY="fds=${START_FDS}->${MID_FDS}->${END_FDS}(d=${FD_DELTA},d2=${FD_DELTA2})"

if [[ "$RSS_DELTA_KB" -gt "$MAX_RSS_DELTA_KB" ]]; then
    echo "FAIL: daemon RSS delta ${RSS_DELTA_KB} KiB exceeded MAX_RSS_DELTA_KB=${MAX_RSS_DELTA_KB} (start=${START_RSS_KB}, end=${END_RSS_KB})" >&2
    exit 1
fi

if [[ "$FD_DELTA" -gt "$MAX_FD_DELTA" ]]; then
    echo "FAIL: daemon FD delta ${FD_DELTA} exceeded MAX_FD_DELTA=${MAX_FD_DELTA} (start=${START_FDS}, end=${END_FDS})" >&2
    exit 1
fi

echo "Soak PASS: duration=${DURATION_SECS}s cli_fetches=${CLI_CALLS} mcp_sessions=${MCP_CALLS} daemon_pid=${DAEMON_PID} rss_kb=(${RSS_SUMMARY},d=${RSS_DELTA_KB}) ${FD_SUMMARY} active_end=${ACTIVE_REQS} daemon_exited=yes child_leaks=${CHILD_LEAKS} socket_removed=yes"
