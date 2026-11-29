#!/usr/bin/env bash
# test-release.sh: Hermetic end-to-end smoke test for a prebuilt pleb release archive.
#
# Usage:
#   bash scripts/test-release.sh [--max-glibc <MAJOR.MINOR>] <path/to/pleb-v<VERSION>-<TARGET>.tar.gz>
#
# Extracts the archive into an isolated /tmp/pleb-reltest-* prefix outside the checkout,
# clears LD_LIBRARY_PATH / DYLD_* variables, audits binary linkage/rpath (and optional
# Linux GLIBC symbol ceiling), verifies `cronet_enabled: true`, exercises local HTTP HTML +
# env-scrubbed PDF worker extraction (both direct and daemon-backed), verifies
# `pleb skill install`, and checks `pleb mcp`.

set -euo pipefail

MAX_GLIBC=""
ARCHIVE_PATH=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --max-glibc)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "Error: --max-glibc requires a MAJOR.MINOR version (for example 2.31)." >&2
                exit 1
            fi
            MAX_GLIBC="$2"
            shift 2
            ;;
        --max-glibc=*)
            MAX_GLIBC="${1#--max-glibc=}"
            shift
            ;;
        -h|--help)
            echo "Usage: bash scripts/test-release.sh [--max-glibc <MAJOR.MINOR>] <path/to/pleb-v<VERSION>-<TARGET>.tar.gz>"
            exit 0
            ;;
        -*)
            echo "Error: unknown argument: $1" >&2
            exit 1
            ;;
        *)
            if [[ -n "$ARCHIVE_PATH" ]]; then
                echo "Error: unexpected extra argument: $1" >&2
                exit 1
            fi
            ARCHIVE_PATH="$1"
            shift
            ;;
    esac
done

if [[ -z "$ARCHIVE_PATH" ]]; then
    echo "Usage: bash scripts/test-release.sh [--max-glibc <MAJOR.MINOR>] <path/to/pleb-v<VERSION>-<TARGET>.tar.gz>" >&2
    exit 1
fi
if [[ ! -f "$ARCHIVE_PATH" ]]; then
    echo "Error: archive not found: $ARCHIVE_PATH" >&2
    exit 1
fi

ARCHIVE_ABS="$(cd "$(dirname "$ARCHIVE_PATH")" && pwd)/$(basename "$ARCHIVE_PATH")"
ARCHIVE_NAME="$(basename "$ARCHIVE_ABS")"

if [[ ! "$ARCHIVE_NAME" =~ ^pleb-v([0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?)-(aarch64-apple-darwin|x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu)\.tar\.gz$ ]]; then
    echo "Error: archive name must match pleb-v<VERSION>-<TARGET>.tar.gz for a supported target (got: $ARCHIVE_NAME)" >&2
    exit 1
fi
EXPECTED_VERSION="${BASH_REMATCH[1]}"
ARCHIVE_TARGET="${BASH_REMATCH[3]}"
ROOT_NAME="pleb-v${EXPECTED_VERSION}-${ARCHIVE_TARGET}"

# Verify checksum sidecar when present.
SHA_FILE="${ARCHIVE_ABS}.sha256"
if [[ -f "$SHA_FILE" ]]; then
    echo "[1/6] Verifying archive SHA-256 against $(basename "$SHA_FILE")..."
    (
        cd "$(dirname "$ARCHIVE_ABS")"
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c "$(basename "$SHA_FILE")"
        else
            shasum -a 256 -c "$(basename "$SHA_FILE")"
        fi
    )
else
    echo "[1/6] Skipping sidecar SHA-256 verification (no $(basename "$SHA_FILE") present)."
fi

# Audit tarball layout before extraction.
echo "[2/6] Auditing archive contents..."
TAR_LIST="$(tar -tzf "$ARCHIVE_ABS")"
if printf '%s\n' "$TAR_LIST" | grep -qE '(^|/)\._'; then
    echo "Error: archive contains macOS AppleDouble (._*) metadata files." >&2
    exit 1
fi
for required in \
    "${ROOT_NAME}/bin/pleb" \
    "${ROOT_NAME}/LICENSE" \
    "${ROOT_NAME}/THIRD_PARTY_NOTICES.md" \
    "${ROOT_NAME}/share/pleb/skills/pleb/SKILL.md" \
    "${ROOT_NAME}/share/pleb/cef/protocol.h" \
    "${ROOT_NAME}/share/pleb/scripts/install-cef-mac.sh" \
    "${ROOT_NAME}/share/pleb/scripts/install-cef-linux.sh" \
    "${ROOT_NAME}/share/pleb/scripts/install-skill.sh"
do
    if ! printf '%s\n' "$TAR_LIST" | grep -Fxq "$required"; then
        echo "Error: missing required archive entry: $required" >&2
        exit 1
    fi
done
if [[ "$ARCHIVE_TARGET" == *linux* ]]; then
    if ! printf '%s\n' "$TAR_LIST" | grep -Fxq "${ROOT_NAME}/bin/libcronet.so"; then
        echo "Error: missing required Linux archive entry: ${ROOT_NAME}/bin/libcronet.so" >&2
        exit 1
    fi
fi

# Extract into short-path isolated directory under /tmp (keeps daemon.sock < 100 bytes).
WORK_DIR="$(mktemp -d /tmp/pleb-reltest-XXXXXX)"
chmod 700 "$WORK_DIR"
STATE_DIR="${WORK_DIR}/state"
mkdir -m 700 "$STATE_DIR"

SERVER_PID=""
PLEB_BIN="${WORK_DIR}/${ROOT_NAME}/bin/pleb"

cleanup() {
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
    fi
    if [[ -x "$PLEB_BIN" ]]; then
        PLEB_HOME="$STATE_DIR" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 \
            "$PLEB_BIN" daemon stop >/dev/null 2>&1 || true
    fi
    rm -rf "$WORK_DIR"
}
trap cleanup EXIT

tar -C "$WORK_DIR" -xzf "$ARCHIVE_ABS"
PREFIX="${WORK_DIR}/${ROOT_NAME}"

# Clear dynamic loader overrides and leave the source checkout completely.
unset LD_LIBRARY_PATH || true
unset DYLD_LIBRARY_PATH || true
unset DYLD_FALLBACK_LIBRARY_PATH || true
export PLEB_HOME="$STATE_DIR"
export PLEB_NO_HOME_CEF=1
export PLEB_NO_KEYCHAIN=1
cd "$WORK_DIR"

echo "[3/6] Auditing native linkage and relocation hygiene..."
HOST_OS="$(uname -s)"
if [[ "$HOST_OS" == "Darwin" ]]; then
    codesign --verify --strict "$PLEB_BIN"
    OTOOL_LIBS="$(otool -L "$PLEB_BIN" | tail -n +2 | awk '{print $1}')"
    while IFS= read -r lib; do
        [[ -z "$lib" ]] && continue
        case "$lib" in
            /System/Library/Frameworks/*|/usr/lib/*) ;;
            *)
                echo "Error: unexpected non-system Mach-O dependency: $lib" >&2
                exit 1
                ;;
        esac
    done <<< "$OTOOL_LIBS"
    RPATHS="$(otool -l "$PLEB_BIN" | awk '/cmd LC_RPATH/{getline; getline; print $2}')"
    if printf '%s\n' "$RPATHS" | grep -qE '(/Users/|/Volumes/|lib/darwin_)'; then
        echo "Error: checkout path leaked into LC_RPATH: $RPATHS" >&2
        exit 1
    fi
elif [[ "$HOST_OS" == "Linux" ]]; then
    if command -v readelf >/dev/null 2>&1; then
        DYN_PATHS="$(readelf -d "$PLEB_BIN" | grep -E 'RPATH|RUNPATH' || true)"
        if ! printf '%s\n' "$DYN_PATHS" | grep -Fq '$ORIGIN'; then
            echo "Error: Linux binary is missing \$ORIGIN in RPATH/RUNPATH: $DYN_PATHS" >&2
            exit 1
        fi
        if printf '%s\n' "$DYN_PATHS" | grep -qE '(/home/|/Users/|/Volumes/|/root/|lib/linux_)'; then
            echo "Error: checkout path leaked into Linux RPATH/RUNPATH: $DYN_PATHS" >&2
            exit 1
        fi
        MAX_SYM="$(readelf -V "$PLEB_BIN" | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | sort -Vu | tail -n 1 || true)"
        if [[ -n "$MAX_SYM" ]]; then
            echo "  Detected max GLIBC symbol: ${MAX_SYM}"
            if [[ -n "$MAX_GLIBC" ]]; then
                python3 - "$MAX_SYM" "$MAX_GLIBC" <<'PY'
import sys
sym = sys.argv[1].removeprefix("GLIBC_")
cap = sys.argv[2].removeprefix("GLIBC_")
sym_t = tuple(int(x) for x in sym.split("."))
cap_t = tuple(int(x) for x in cap.split("."))
if sym_t > cap_t:
    sys.exit(f"Error: binary requires GLIBC_{sym}, exceeding --max-glibc {cap}")
PY
            fi
        fi
    elif [[ -n "$MAX_GLIBC" ]]; then
        echo "Error: --max-glibc requires readelf on PATH." >&2
        exit 1
    fi
    LDD_OUT="$(ldd "$PLEB_BIN")"
    if printf '%s\n' "$LDD_OUT" | grep -q 'not found'; then
        echo "Error: unresolved shared library in ldd output:" >&2
        printf '%s\n' "$LDD_OUT" >&2
        exit 1
    fi
    if ! printf '%s\n' "$LDD_OUT" | grep -Fq "${PREFIX}/bin/libcronet.so"; then
        echo "Error: libcronet.so did not resolve via \$ORIGIN inside extracted prefix (${PREFIX}/bin/libcronet.so):" >&2
        printf '%s\n' "$LDD_OUT" >&2
        exit 1
    fi
fi

echo "[4/6] Checking version, status (cronet_enabled == true), and skill install..."
ACTUAL_VER="$("$PLEB_BIN" --version)"
if [[ "$ACTUAL_VER" != "pleb ${EXPECTED_VERSION}" ]]; then
    echo "Error: expected 'pleb ${EXPECTED_VERSION}', got '$ACTUAL_VER'" >&2
    exit 1
fi

STATUS_JSON="$("$PLEB_BIN" status --json)"
python3 - "$STATUS_JSON" "$EXPECTED_VERSION" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
expected_ver = sys.argv[2]
assert data.get("version") == expected_ver, f"unexpected version: {data.get('version')}"
assert data.get("cronet_enabled") is True, f"expected cronet_enabled == True, got {data.get('cronet_enabled')}"
PY

SKILL_TEXT="$("$PLEB_BIN" skill print)"
if ! printf '%s\n' "$SKILL_TEXT" | grep -q '^name: pleb$'; then
    echo "Error: pleb skill print did not contain 'name: pleb'" >&2
    exit 1
fi

SKILL_OUT="${WORK_DIR}/skill-install"
"$PLEB_BIN" skill install --dir "$SKILL_OUT" >/dev/null
if [[ ! -f "${SKILL_OUT}/SKILL.md" || ! -f "${SKILL_OUT}/.pleb-skill.sha256" ]]; then
    echo "Error: pleb skill install did not write SKILL.md and .pleb-skill.sha256" >&2
    exit 1
fi

# Verify packaged CEF script sees its sibling ../cef/protocol.h.
if [[ ! -f "${PREFIX}/share/pleb/scripts/../cef/protocol.h" ]]; then
    echo "Error: packaged scripts/../cef/protocol.h resolution failed" >&2
    exit 1
fi

echo "[5/6] Running local HTTP HTML + env-scrubbed PDF worker + daemon smoke..."
PORT_FILE="${WORK_DIR}/http.port"
python3 - "$PORT_FILE" <<'PY' &
import http.server, socketserver, sys

def build_minimal_pdf(text: str) -> bytes:
    stream = f"BT /F1 12 Tf 72 720 Td ({text}) Tj ET\n".encode("ascii")
    objs = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>\nendobj\n",
        b"4 0 obj\n<< /Length " + str(len(stream)).encode("ascii") + b" >>\nstream\n" + stream + b"endstream\nendobj\n",
        b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    ]
    out = bytearray(b"%PDF-1.4\n")
    offsets = []
    for obj in objs:
        offsets.append(len(out))
        out.extend(obj)
    xref_pos = len(out)
    out.extend(f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n".encode("ascii"))
    for off in offsets:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode("ascii")
    )
    return bytes(out)

HTML_BODY = (
    b"<!doctype html><html><head><title>Release Smoke</title></head>"
    b"<body><main><h1>Release Verification</h1>"
    b"<p>RELEASE-SMOKE-HTML-PASSAGE-OK: Cronet packaged binary fetch succeeded.</p>"
    b"</main></body></html>"
)
PDF_BODY = build_minimal_pdf("RELEASE-SMOKE-PDF-WORKER-OK")

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/article":
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(HTML_BODY)))
            self.end_headers()
            self.wfile.write(HTML_BODY)
        elif self.path == "/doc.pdf":
            self.send_response(200)
            self.send_header("Content-Type", "application/pdf")
            self.send_header("Content-Length", str(len(PDF_BODY)))
            self.end_headers()
            self.wfile.write(PDF_BODY)
        else:
            self.send_response(404)
            self.end_headers()
    def log_message(self, fmt, *args):
        pass

with socketserver.TCPServer(("127.0.0.1", 0), Handler) as httpd:
    port = httpd.server_address[1]
    with open(sys.argv[1], "w", encoding="utf-8") as fh:
        fh.write(str(port))
    httpd.serve_forever()
PY
SERVER_PID=$!

for _ in $(seq 1 50); do
    [[ -s "$PORT_FILE" ]] && break
    sleep 0.1
done
if [[ ! -s "$PORT_FILE" ]]; then
    echo "Error: local smoke HTTP server did not start." >&2
    exit 1
fi
PORT="$(cat "$PORT_FILE")"

HTML_OUT="$("$PLEB_BIN" fetch --no-daemon --json "http://127.0.0.1:${PORT}/article")"
python3 - "$HTML_OUT" <<'PY'
import json, sys
doc = json.loads(sys.argv[1])
assert "RELEASE-SMOKE-HTML-PASSAGE-OK" in doc.get("content", ""), f"missing HTML marker: {doc}"
PY

PDF_OUT="$("$PLEB_BIN" fetch --no-daemon --json "http://127.0.0.1:${PORT}/doc.pdf")"
python3 - "$PDF_OUT" <<'PY'
import json, sys
doc = json.loads(sys.argv[1])
assert "RELEASE-SMOKE-PDF-WORKER-OK" in doc.get("content", ""), f"missing PDF marker: {doc}"
PY

DAEMON_OUT="$("$PLEB_BIN" fetch --json "http://127.0.0.1:${PORT}/article")"
python3 - "$DAEMON_OUT" <<'PY'
import json, sys
doc = json.loads(sys.argv[1])
assert "RELEASE-SMOKE-HTML-PASSAGE-OK" in doc.get("content", ""), f"missing daemon HTML marker: {doc}"
PY
"$PLEB_BIN" daemon stop >/dev/null

echo "[6/6] Verifying pleb mcp JSON-RPC initialize + tools/list..."
MCP_OUT="$(
    printf '%s\n%s\n' \
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"release-smoke","version":"1.0"}}}' \
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' \
    | "$PLEB_BIN" mcp
)"
python3 - "$MCP_OUT" "$EXPECTED_VERSION" <<'PY'
import json, sys
lines = [json.loads(line) for line in sys.argv[1].splitlines() if line.strip()]
expected_ver = sys.argv[2]
assert len(lines) == 2, f"expected 2 JSON-RPC responses, got {len(lines)}: {lines}"
init_res = lines[0]["result"]
assert init_res["serverInfo"]["name"] == "pleb", init_res
assert init_res["serverInfo"]["version"] == expected_ver, init_res
tool_names = {t["name"] for t in lines[1]["result"]["tools"]}
for required in ("pleb_fetch", "pleb_search", "pleb_crawl", "pleb_map", "pleb_extract", "pleb_status"):
    assert required in tool_names, f"missing MCP tool {required} in {tool_names}"
PY

echo "PASS: ${ARCHIVE_NAME} passed all release smoke checks."
