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
# `pleb skill install`, and checks offline `pleb schema` and negotiated `pleb mcp` results.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MAX_GLIBC=""
REQUIRE_NOTARIZED=0
ARCHIVE_PATH=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --require-notarized)
            REQUIRE_NOTARIZED=1
            shift
            ;;
        --max-glibc)
            if [[ $# -lt 2 || ! "$2" =~ ^[0-9]+\.[0-9]+$ ]]; then
                echo "Error: --max-glibc requires a MAJOR.MINOR version (for example 2.31)." >&2
                exit 1
            fi
            MAX_GLIBC="$2"
            shift 2
            ;;
        --max-glibc=*)
            MAX_GLIBC="${1#--max-glibc=}"
            if [[ ! "$MAX_GLIBC" =~ ^[0-9]+\.[0-9]+$ ]]; then
                echo "Error: --max-glibc requires a MAJOR.MINOR version (for example 2.31)." >&2
                exit 1
            fi
            shift
            ;;
        -h|--help)
            echo "Usage: bash scripts/test-release.sh [--max-glibc <MAJOR.MINOR>] [--require-notarized] <path/to/pleb-v<VERSION>-<TARGET>.tar.gz>"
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

# Verify the archive basename and digest against the sidecar.
SHA_FILE="${ARCHIVE_ABS}.sha256"
if [[ ! -f "$SHA_FILE" ]]; then
    echo "Error: required SHA-256 sidecar not found: $SHA_FILE" >&2
    exit 1
fi
echo "[1/6] Verifying archive SHA-256 against $(basename "$SHA_FILE")..."
CHECKSUM_LINE="$(cat "$SHA_FILE")"
CHECKSUM_PATTERN='^[[:xdigit:]]{64} [ *](.+)$'
if [[ ! "$CHECKSUM_LINE" =~ $CHECKSUM_PATTERN || "${BASH_REMATCH[1]}" != "$ARCHIVE_NAME" ]]; then
    echo "Error: SHA-256 sidecar must contain a checksum for exactly $ARCHIVE_NAME." >&2
    exit 1
fi
(
    cd "$(dirname "$ARCHIVE_ABS")"
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s\n' "$CHECKSUM_LINE" | sha256sum -c -
    else
        printf '%s\n' "$CHECKSUM_LINE" | shasum -a 256 -c -
    fi
)

# Audit tarball layout before extraction.
echo "[2/6] Auditing archive contents..."
TAR_LIST="$(tar -tzf "$ARCHIVE_ABS")"
if printf '%s\n' "$TAR_LIST" | grep -qE '(^|/)\._'; then
    echo "Error: archive contains macOS AppleDouble (._*) metadata files." >&2
    exit 1
fi
# A package is often unpacked or installed by one user and run by another.
python3 - "$ARCHIVE_ABS" <<'PY'
import sys, tarfile

with tarfile.open(sys.argv[1]) as archive:
    wrong = [
        f"{entry.mode:04o} {entry.name}"
        for entry in archive
        if entry.mode not in ((0o755,) if entry.isdir() else (0o644, 0o755))
    ]
if wrong:
    sys.exit("Error: archive entries need mode 0755, or 0644 for plain files: " + ", ".join(wrong))
PY
for required in \
    "${ROOT_NAME}/bin/pleb" \
    "${ROOT_NAME}/LICENSE" \
    "${ROOT_NAME}/THIRD_PARTY_NOTICES.md" \
    "${ROOT_NAME}/STABILITY.md" \
    "${ROOT_NAME}/tests/golden/contracts-v2.json" \
    "${ROOT_NAME}/README.md" \
    "${ROOT_NAME}/README-FULL.md" \
    "${ROOT_NAME}/docs/32-migration-0x-to-1.0.md" \
    "${ROOT_NAME}/docs/73-architecture-and-qualification.md" \
    "${ROOT_NAME}/docs/74-structured-document-reads.md" \
    "${ROOT_NAME}/share/pleb/cef/destination_rules.h" \
    "${ROOT_NAME}/SECURITY.md" \
    "${ROOT_NAME}/share/pleb/skills/pleb/SKILL.md" \
    "${ROOT_NAME}/share/pleb/cef/protocol.h" \
    "${ROOT_NAME}/share/pleb/cef/ssrf.h" \
    "${ROOT_NAME}/share/pleb/cef/reveal_script.js" \
    "${ROOT_NAME}/share/pleb/cef/shadow_dom.js" \
    "${ROOT_NAME}/share/pleb/scripts/generate-reveal-header.py" \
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
STATE_DIR="/tmp/pleb-t-$$-1"
mkdir -m 700 "$STATE_DIR" || { rmdir "$WORK_DIR"; exit 1; }

SERVER_PID=""
PLEB_BIN="${WORK_DIR}/${ROOT_NAME}/bin/pleb"

cleanup() {
    if [[ -n "$SERVER_PID" ]]; then
        kill "$SERVER_PID" >/dev/null 2>&1 || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    if [[ -x "$PLEB_BIN" ]]; then
        PLEB_HOME="$STATE_DIR" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 \
            "$PLEB_BIN" daemon stop >/dev/null 2>&1 || true
    fi
    rm -rf "$WORK_DIR" "$STATE_DIR"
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
    codesign --verify --deep --strict "$PLEB_BIN"
    if [[ "$REQUIRE_NOTARIZED" -eq 1 ]]; then
        CODESIGN_INFO="$(codesign -dvvv "$PLEB_BIN" 2>&1)"
        if ! printf '%s\n' "$CODESIGN_INFO" | grep -q "Authority=Developer ID Application:"; then
            echo "Error: --require-notarized set, but binary is not Developer ID signed." >&2
            exit 1
        fi
        if ! printf '%s\n' "$CODESIGN_INFO" | grep -q "(runtime)"; then
            echo "Error: --require-notarized set, but binary lacks Hardened Runtime." >&2
            exit 1
        fi
        if ! printf '%s\n' "$CODESIGN_INFO" | grep -q "^Timestamp="; then
            echo "Error: --require-notarized set, but binary lacks Apple secure timestamp." >&2
            exit 1
        fi
        # Note: spctl --assess --type execute rejects standalone Mach-O CLI binaries
        # ("the code is valid but does not seem to be an app"); require notarytool info
        # verification so --require-notarized fails closed if receipt inputs are missing.
        if [[ -z "${PLEB_NOTARY_SUBMISSION_ID:-}" || -z "${PLEB_NOTARY_KEYCHAIN_PROFILE:-}" ]]; then
            echo "Error: --require-notarized requires both PLEB_NOTARY_SUBMISSION_ID and PLEB_NOTARY_KEYCHAIN_PROFILE." >&2
            exit 1
        fi
        NOTARY_STATUS="$(xcrun notarytool info "$PLEB_NOTARY_SUBMISSION_ID" \
            --keychain-profile "$PLEB_NOTARY_KEYCHAIN_PROFILE" \
            --output-format json | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("status","") if isinstance(d, dict) else "")')"
        if [[ "$NOTARY_STATUS" != "Accepted" ]]; then
            echo "Error: Apple notary status for ${PLEB_NOTARY_SUBMISSION_ID} is ${NOTARY_STATUS} (expected Accepted)." >&2
            exit 1
        fi
    fi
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
    if ! DYNAMIC_SECTION="$(LC_ALL=C readelf -d "$PLEB_BIN")"; then
        echo "Error: readelf -d failed for $PLEB_BIN." >&2
        exit 1
    fi
    if ! RPATH="$(awk '
        /\((RPATH|RUNPATH)\)/ {
            count++
            if (match($0, /\[[^]]*\]/))
                value = substr($0, RSTART + 1, RLENGTH - 2)
        }
        END {
            if (count != 1)
                exit 1
            print value
        }
    ' <<< "$DYNAMIC_SECTION")" || [[ "$RPATH" != "\$ORIGIN" ]]; then
        echo "Error: Linux bin/pleb must have exactly one RPATH/RUNPATH with value \$ORIGIN." >&2
        exit 1
    fi
    for binary in "$PLEB_BIN" "${PREFIX}/bin/libcronet.so"; do
        if ! VERSIONS="$(LC_ALL=C readelf -V "$binary")"; then
            echo "Error: readelf -V failed for $binary." >&2
            exit 1
        fi
        python3 - "$binary" "$MAX_GLIBC" 3<<< "$VERSIONS" <<'PY'
import os
import re
import sys

binary, ceiling = sys.argv[1:]
with os.fdopen(3) as versions:
    required = re.findall(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b", versions.read())
if not required:
    sys.exit(f"Error: no GLIBC symbol versions detected in {binary}.")

def version(text):
    return tuple(map(int, text.split(".")))

maximum = max(required, key=version)
print(f"  {os.path.basename(binary)}: max GLIBC symbol GLIBC_{maximum}")
if ceiling and version(maximum) > version(ceiling):
    sys.exit(f"Error: {binary} requires GLIBC_{maximum}, exceeding --max-glibc {ceiling}.")
PY
    done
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

# Large schemas and diagnostic payloads can exceed the per-argument limit.
# Keep the complete JSON in this run's private directory for the validators.
STATUS_JSON="$WORK_DIR/status.json"
"$PLEB_BIN" status --json > "$STATUS_JSON"
python3 - "$STATUS_JSON" "$EXPECTED_VERSION" <<'PY'
import json, sys
with open(sys.argv[1], "rb") as stream:
    data = json.load(stream)
expected_ver = sys.argv[2]
if data.get("version") != expected_ver:
    sys.exit(f"unexpected version: {data.get('version')}")
if data.get("cronet_enabled") is not True:
    sys.exit(f"expected cronet_enabled == True, got {data.get('cronet_enabled')}")
PY

SKILL_PRINT="${WORK_DIR}/skill-print.md"
"$PLEB_BIN" skill print > "$SKILL_PRINT"
if ! grep -q '^name: pleb$' "$SKILL_PRINT"; then
    echo "Error: pleb skill print did not contain 'name: pleb'" >&2
    exit 1
fi

SKILL_OUT="${WORK_DIR}/skill-install"
"$PLEB_BIN" skill install --dir "$SKILL_OUT" >/dev/null
if [[ ! -f "${SKILL_OUT}/SKILL.md" || ! -f "${SKILL_OUT}/.pleb-skill.sha256" ]]; then
    echo "Error: pleb skill install did not write SKILL.md and .pleb-skill.sha256" >&2
    exit 1
fi
files_equal() {
    if command -v cmp >/dev/null 2>&1; then
        cmp -s "$1" "$2"
    else
        python3 -c 'import pathlib, sys; sys.exit(0 if pathlib.Path(sys.argv[1]).read_bytes() == pathlib.Path(sys.argv[2]).read_bytes() else 1)' "$1" "$2"
    fi
}
for skill in "${PREFIX}/share/pleb/skills/pleb/SKILL.md" "${SKILL_OUT}/SKILL.md"; do
    if ! files_equal "$SKILL_PRINT" "$skill"; then
        echo "Error: $skill differs from pleb skill print." >&2
        exit 1
    fi
done
python3 - "${SKILL_OUT}/SKILL.md" "${SKILL_OUT}/.pleb-skill.sha256" <<'PY'
import hashlib, pathlib, re, sys
actual = hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest()
sidecar = pathlib.Path(sys.argv[2]).read_text(encoding="utf-8").strip()
if not re.fullmatch(r"[0-9a-f]{64}", sidecar):
    sys.exit(f"Error: malformed .pleb-skill.sha256 content: {sidecar!r}")
if sidecar != actual:
    sys.exit(f"Error: .pleb-skill.sha256 mismatch (sidecar={sidecar}, actual={actual})")
PY

# Exercise the packaged generator and CEF installer assets against sibling sources.
test -f "${PREFIX}/share/pleb/cef/entitlements-renderer.plist"
test -f "${PREFIX}/share/pleb/cef/entitlements-gpu.plist"
bash -n "${PREFIX}/share/pleb/scripts/install-cef-mac.sh"
bash -n "${PREFIX}/share/pleb/scripts/install-cef-linux.sh"
bash -n "${PREFIX}/share/pleb/cef/setup-helpers.sh"
for name in reveal_script shadow_dom; do
    python3 "${PREFIX}/share/pleb/scripts/generate-reveal-header.py" \
        "${PREFIX}/share/pleb/cef/${name}.js" "${WORK_DIR}/${name}.h"
    test -s "${WORK_DIR}/${name}.h"
done

if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" ]] && \
   [[ -f "${HOME}/.cache/pleb/cef-sdk/cef_binary_154.0.34+g14c5a08+chromium-154.0.8037.98_macosarm64_minimal/.extracted-ok" ]]; then
    CEF_STAGE="${WORK_DIR}/cef stage"
    bash "${PREFIX}/share/pleb/scripts/install-cef-mac.sh" --force --prefix "$CEF_STAGE"
    codesign --verify --deep --strict "$CEF_STAGE/pleb-renderer.app"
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

check_smoke_response() {
    local url="$1" marker="$2"
    shift 2
    local payload="$WORK_DIR/smoke.json"
    "$PLEB_BIN" fetch --json "$@" "$url" > "$payload"
    python3 - "$payload" "$url" "$marker" <<'PY'
import json, sys
with open(sys.argv[1], "rb") as stream:
    doc = json.load(stream)
if doc.get("url") != sys.argv[2] or doc.get("status_code") != 200:
    sys.exit("smoke request identity mismatch")
if doc.get("content_outcome") != "complete" or doc.get("truncated") is not False:
    sys.exit("incomplete smoke response")
if sys.argv[3] not in doc.get("content", ""):
    sys.exit(f"missing smoke marker {sys.argv[3]}")
PY
}

check_smoke_response "http://127.0.0.1:$PORT/article" RELEASE-SMOKE-HTML-PASSAGE-OK --no-daemon
check_smoke_response "http://127.0.0.1:$PORT/doc.pdf" RELEASE-SMOKE-PDF-WORKER-OK --no-daemon
check_smoke_response "http://127.0.0.1:$PORT/article" RELEASE-SMOKE-HTML-PASSAGE-OK
"$PLEB_BIN" daemon stop >/dev/null

echo "[6/6] Verifying offline schema and negotiated MCP results..."
touch "$WORK_DIR/blocker"
for operation in fetch evidence; do
    SCHEMA_OUT="$WORK_DIR/schema-$operation.json"
    PLEB_HOME="$WORK_DIR/blocker/state" "$PLEB_BIN" schema "$operation" > "$SCHEMA_OUT"
    python3 - "$SCHEMA_OUT" "$operation" <<'PY'
import json, sys
with open(sys.argv[1], "rb") as stream:
    catalog = json.load(stream)
if type(catalog.get("contract_version")) is not int or catalog["contract_version"] != 2:
    sys.exit("expected schema contract 2")
outputs = catalog["outputs"]
if "mcp_structured" not in outputs or (sys.argv[2] == "evidence" and "cli_read_json" not in outputs):
    sys.exit(f"missing required {sys.argv[2]} schema output")
PY
done

python3 -B -S -O "$SCRIPT_DIR/check-contract-examples.py" --pleb-bin "$PLEB_BIN"

# Exercise the default full catalog and the opt-in core catalog on the shipped executable.
unset PLEB_MCP_PROFILE
python3 - "$PLEB_BIN" "$EXPECTED_VERSION" <<'PY'
import json, subprocess, sys

binary, expected_ver = sys.argv[1:]
max_id = "x" * 1022
if len(json.dumps(max_id).encode()) != 1024:
    sys.exit("wrong maximum ID fixture")


def check_catalog(profile, limit, expected_tools, calls=()):
    requests = [
        (1, "initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "release-smoke", "version": "1.0"}}),
        (max_id, "tools/list", {}),
        *calls,
    ]
    stdin = b"".join(json.dumps(dict(jsonrpc="2.0", id=i, method=m, params=p)).encode() + b"\n"
                     for i, m, p in requests)
    command = [binary, "mcp"] + (["--profile", profile] if profile == "core" else [])
    output = subprocess.run(command, input=stdin, stdout=subprocess.PIPE, check=True, timeout=30)
    wire = output.stdout.splitlines(keepends=True)
    if len(wire) != len(requests) or any(not line.endswith(b"\n") for line in wire):
        sys.exit(f"{profile} incomplete MCP response framing")
    lines = [json.loads(line) for line in wire]
    for line in lines:
        if (line.get("jsonrpc") != "2.0" or "result" not in line or "error" in line
                or type(line.get("id")) not in (str, int)):
            sys.exit("invalid JSON-RPC response")
    if lines[0]["id"] != requests[0][0]:
        sys.exit("initialize must be first")
    by_id = {line["id"]: line for line in lines}
    if set(by_id) != {r[0] for r in requests}:
        sys.exit(f"{profile} wrong or duplicate response ID")
    info = by_id[1]["result"]
    if (info["protocolVersion"] != "2025-11-25" or info["serverInfo"]["name"] != "pleb"
            or info["serverInfo"]["version"] != expected_ver):
        sys.exit(f"{profile} initialization mismatch")
    tools_wire_idx = next(i for i, line in enumerate(lines) if line["id"] == max_id)
    size = len(wire[tools_wire_idx])
    print(f"MCP {profile} tools/list, 1024-byte ID including quotes, response including LF: {size} B")
    if size >= limit:
        sys.exit(f"{profile} tools/list response is {size} bytes (limit < {limit})")
    tools = by_id[max_id]["result"]["tools"]
    if len(tools) != len(expected_tools) or {t["name"] for t in tools} != expected_tools:
        sys.exit(f"{profile} incorrect tool catalog")
    for tool in tools:
        if tool["name"] in {"pleb_extract", "pleb_fetch", "pleb_evidence"}:
            fields = tool["inputSchema"]["properties"]
            if any(fields.get(key, {}).get("type") != "string" for key in ("structure", "expected_sha256")):
                sys.exit(f"{profile} missing structure or source pin for {tool['name']}")
    return by_id


core = {"pleb_fetch", "pleb_search", "pleb_status"}
check_catalog("core", 4096, core)
by_id = check_catalog("full", 12288, core | {"pleb_crawl", "pleb_map", "pleb_extract", "pleb_evidence"}, [
    (3, "tools/call", {"name": "pleb_extract", "arguments": {
        "content": "<main><p>Release smoke.</p></main>", "content_type": "text/html"}}),
    (4, "tools/call", {"name": "pleb_evidence", "arguments": {"action": "list"}}),
])
tools = by_id[max_id]["result"]["tools"]
catalog_bytes = len(json.dumps(tools, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
if catalog_bytes >= 12288:
    sys.exit(f"MCP tool catalog is {catalog_bytes} bytes")
if any("outputSchema" in tool for tool in tools) or "#/properties/" in json.dumps(tools):
    sys.exit("unexpected output schema or property reference")
evidence_tool = next(tool for tool in tools if tool["name"] == "pleb_evidence")
evidence_bytes = len(json.dumps(evidence_tool, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
if evidence_bytes > 1536:
    sys.exit(f"MCP evidence descriptor is {evidence_bytes} bytes")
properties = evidence_tool["inputSchema"]["properties"]
expected_fields = {
    "string": "action citation collection expected_sha256 left query right snapshot_id structure url",
    "integer": "limit max_bytes max_collection_bytes offset",
    "boolean": "reextract verify_blob",
}
expected_types = {key: kind for kind, fields in expected_fields.items() for key in fields.split()}
actions = properties.get("action", {}).get("enum")
if ({key: prop.get("type") for key, prop in properties.items()} != expected_types
        or not isinstance(actions, list)
        or sorted(actions) != ["capture", "delete", "diff", "list", "outline", "read", "search"]):
    sys.exit("incorrect evidence tool descriptor")
extract = by_id[3]["result"]
if extract.get("isError") is not False or "structuredContent" in extract:
    sys.exit("invalid compact extraction result")
metadata, page = (block["text"] for block in extract["content"])
if json.loads(metadata)["content_outcome"] != "complete" or "Release smoke." not in page:
    sys.exit("missing or incomplete smoke extraction")
evidence = by_id[4]["result"]
if evidence.get("isError") is not False or evidence.get("structuredContent") != {"action": "list", "collections": []}:
    sys.exit("invalid evidence list result")
PY

echo "PASS: ${ARCHIVE_NAME} passed all release smoke checks."
