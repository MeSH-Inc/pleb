#!/bin/bash
# install-cef-mac.sh: Build and install the CEF renderer for pleb on macOS arm64.
#
# Usage:
#   bash scripts/install-cef-mac.sh [--force] [--prefix <dir>]
#
# Installs pleb-renderer.app into --prefix <dir> (default: ${PLEB_HOME:-$HOME/.pleb}/cef).

set -euo pipefail

FORCE=0
PREFIX=""
PREFIX_EXPLICIT=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --force)
            FORCE=1
            shift
            ;;
        --prefix)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "Error: --prefix requires a non-empty directory argument." >&2
                exit 1
            fi
            PREFIX_EXPLICIT=1
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX_EXPLICIT=1
            PREFIX="${1#--prefix=}"
            if [[ -z "$PREFIX" ]]; then
                echo "Error: --prefix requires a non-empty directory argument." >&2
                exit 1
            fi
            shift
            ;;
        -h|--help)
            echo "Usage: bash scripts/install-cef-mac.sh [--force] [--prefix <dir>]"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [[ "$(uname)" != "Darwin" ]]; then
    echo "Error: install-cef-mac.sh is for macOS only." >&2
    exit 1
fi

if [[ "$(uname -m)" != "arm64" ]]; then
    echo "Error: only Apple Silicon (arm64) is supported." >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RENDERER_SRC="$(cd "$SCRIPT_DIR/../cef" && pwd)"
PROTOCOL_HEADER="$RENDERER_SRC/protocol.h"

if [[ ! -f "$RENDERER_SRC/renderer.m" ]]; then
    echo "Error: local CEF sources not found at $RENDERER_SRC" >&2
    exit 1
fi

if [[ ! -f "$PROTOCOL_HEADER" ]]; then
    echo "Error: protocol header not found at $PROTOCOL_HEADER" >&2
    exit 1
fi

RENDERER_PROTOCOL="$(sed -n 's/^#define[[:space:]]\{1,\}PLEB_RENDERER_PROTOCOL_VERSION[[:space:]]\{1,\}"\([^"]*\)"/\1/p' "$PROTOCOL_HEADER" | head -n 1)"
if [[ -z "$RENDERER_PROTOCOL" ]]; then
    echo "Error: failed to parse PLEB_RENDERER_PROTOCOL_VERSION from $PROTOCOL_HEADER" >&2
    exit 1
fi
RENDERER_SANDBOX="$(sed -n 's/^#define[[:space:]]\{1,\}PLEB_RENDERER_SANDBOX_CAPABILITY[[:space:]]\{1,\}"\([^"]*\)"/\1/p' "$PROTOCOL_HEADER" | head -n 1)"
if [[ -z "$RENDERER_SANDBOX" ]]; then
    echo "Error: failed to parse PLEB_RENDERER_SANDBOX_CAPABILITY from $PROTOCOL_HEADER" >&2
    exit 1
fi
RENDERER_POLICY="$(sed -n 's/^#define[[:space:]]\{1,\}PLEB_RENDERER_POLICY_REVISION[[:space:]]\{1,\}"\([^"]*\)"/\1/p' "$PROTOCOL_HEADER" | head -n 1)"
if [[ -z "$RENDERER_POLICY" ]]; then
    echo "Error: failed to parse PLEB_RENDERER_POLICY_REVISION from $PROTOCOL_HEADER" >&2
    exit 1
fi
RENDERER_LIFECYCLE="$(sed -n 's/^#define[[:space:]]\{1,\}PLEB_RENDERER_LIFECYCLE_CAPABILITY[[:space:]]\{1,\}"\([^"]*\)"/\1/p' "$PROTOCOL_HEADER" | head -n 1)"
if [[ -z "$RENDERER_LIFECYCLE" ]]; then
    echo "Error: failed to parse PLEB_RENDERER_LIFECYCLE_CAPABILITY from $PROTOCOL_HEADER" >&2
    exit 1
fi
MACOS_MIN_VERSION="14.0"

STATE_HOME="${PLEB_HOME:-$HOME/.pleb}"
if [[ "$PREFIX_EXPLICIT" -eq 0 ]]; then
    PREFIX="$STATE_HOME/cef"
fi
PREFIX_EXISTED=0
if [[ -d "$PREFIX" ]]; then
    PREFIX_EXISTED=1
fi
if [[ "$PREFIX_EXPLICIT" -eq 0 ]]; then
    mkdir -p -- "$PREFIX"
    chmod -- 700 "$STATE_HOME" "$PREFIX"
elif [[ "$PREFIX_EXISTED" -eq 0 ]]; then
    mkdir -p -- "$(dirname -- "$PREFIX")"
    if ! mkdir -m 700 -- "$PREFIX" && [[ ! -d "$PREFIX" ]]; then
        exit 1
    fi
fi
INSTALL_DIR="$(cd -- "$PREFIX" && pwd -P)"
INSTALL_LOCK="$INSTALL_DIR/.pleb-cef-install.lock"

CEF_VERSION="154.0.34+g14c5a08+chromium-154.0.8037.98"
CEF_API_VERSION="15400"
CEF_PLATFORM="macosarm64"
CEF_DIR="cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal"
CEF_URL="https://cef-builds.spotifycdn.com/${CEF_DIR}.tar.bz2"
CEF_SHA256="b7efb24bcce34b94e836a9f545005aea210e08abdf4ee1483ea03b8daf93f080"

SDK_CACHE_DIR="${HOME}/.cache/pleb/cef-sdk"
SDK_TARBALL="${SDK_CACHE_DIR}/${CEF_DIR}.tar.bz2"
SDK_DIR="${SDK_CACHE_DIR}/${CEF_DIR}"
SDK_READY="${SDK_DIR}/.extracted-ok"
SDK_LOCK_FILE="${SDK_CACHE_DIR}/.lock"
SDK_LOCK_DIR="${SDK_CACHE_DIR}/.lock.d"

APP_DIR="$INSTALL_DIR/pleb-renderer.app"
RENDERER_BIN="$APP_DIR/Contents/MacOS/pleb-renderer"

has_exact_marker() {
    local bin="$1" marker="$2" count
    # C string markers in Mach-O/ELF rodata are NUL-terminated; grep -c drains tr so
    # set -o pipefail never fails on SIGPIPE.
    count="$(LC_ALL=C tr '\0' '\n' < "$bin" 2>/dev/null | LC_ALL=C grep -acE -- "${marker}\$" || true)"
    [[ "${count:-0}" -ge 1 ]]
}

if [[ "$FORCE" -eq 0 && -f "$RENDERER_BIN" ]] && \
   has_exact_marker "$RENDERER_BIN" "PLEB_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" && \
   has_exact_marker "$RENDERER_BIN" "PLEB_RENDERER_SANDBOX=${RENDERER_SANDBOX}" && \
   has_exact_marker "$RENDERER_BIN" "PLEB_RENDERER_POLICY=${RENDERER_POLICY}" && \
   has_exact_marker "$RENDERER_BIN" "PLEB_RENDERER_LIFECYCLE=${RENDERER_LIFECYCLE}" && \
   codesign --verify --deep --strict "$APP_DIR" >/dev/null 2>&1; then
    echo "CEF renderer (${RENDERER_PROTOCOL}, ${RENDERER_SANDBOX}, ${RENDERER_POLICY}, ${RENDERER_LIFECYCLE}) already installed at $APP_DIR (use --force to rebuild)."
    exit 0
fi

GEN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-cef-build.XXXXXX")"
TMP_BUILD_BIN="$GEN_DIR/pleb-renderer"
TMP_TAR=""
LOCK_HELD_DIR=0
INSTALL_LOCK_HELD=0
STAGE_DIR=""

release_sdk_lock() {
    if [[ "$LOCK_HELD_DIR" -eq 1 ]]; then
        rmdir "$SDK_LOCK_DIR" 2>/dev/null || true
        LOCK_HELD_DIR=0
    fi
}

cleanup_stage() {
    if [[ -e "$STAGE_DIR/previous.app" || -L "$STAGE_DIR/previous.app" ]] &&
       [[ ! -e "$APP_DIR" && ! -L "$APP_DIR" ]]; then
        if ! mv -- "$STAGE_DIR/previous.app" "$APP_DIR"; then
            echo "Error: previous CEF renderer retained at $STAGE_DIR/previous.app." >&2
            return 1
        fi
    fi
    rm -rf -- "$STAGE_DIR"
}

cleanup() {
    local status=$?
    if [[ -n "$STAGE_DIR" ]]; then
        cleanup_stage || status=1
    fi
    if [[ "$INSTALL_LOCK_HELD" -eq 1 ]]; then
        rmdir -- "$INSTALL_LOCK" || status=1
    fi
    rm -rf -- "$GEN_DIR"
    if [[ -n "$TMP_TAR" ]]; then
        rm -f -- "$TMP_TAR"
    fi
    release_sdk_lock
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

for name in reveal_script shadow_dom; do
    python3 "$SCRIPT_DIR/generate-reveal-header.py" \
        "$RENDERER_SRC/$name.js" "$GEN_DIR/$name.h"
done

verify_sha256() {
    local file="$1"
    echo "$CEF_SHA256  $file" | shasum -a 256 -c --status 2>/dev/null
}

prepare_sdk() {
    mkdir -p "$SDK_CACHE_DIR"
    if [[ -f "$SDK_READY" ]]; then
        return 0
    fi

    if [[ ! -f "$SDK_TARBALL" ]] || ! verify_sha256 "$SDK_TARBALL"; then
        TMP_TAR="$(mktemp "${SDK_CACHE_DIR}/cef.tar.bz2.XXXXXX")"
        echo "Downloading CEF SDK (${CEF_VERSION}) into ${SDK_CACHE_DIR}..."
        curl -fL --progress-bar -o "$TMP_TAR" "$CEF_URL"
        echo "Verifying CEF SDK SHA-256 checksum..."
        if ! verify_sha256 "$TMP_TAR"; then
            echo "Error: CEF SDK SHA-256 verification failed!" >&2
            echo "Expected: $CEF_SHA256" >&2
            echo "Got:      $(shasum -a 256 "$TMP_TAR" | cut -d' ' -f1)" >&2
            exit 1
        fi
        mv -f "$TMP_TAR" "$SDK_TARBALL"
        TMP_TAR=""
    fi

    echo "Extracting CEF SDK into ${SDK_DIR}..."
    rm -rf "$SDK_DIR"
    tar xjf "$SDK_TARBALL" -C "$SDK_CACHE_DIR"
    touch "$SDK_READY"
}

mkdir -p "$SDK_CACHE_DIR"
if command -v flock >/dev/null 2>&1; then
    exec 9>"$SDK_LOCK_FILE"
    flock 9
    prepare_sdk
    flock -u 9
    exec 9>&-
else
    while ! mkdir "$SDK_LOCK_DIR" 2>/dev/null; do
        sleep 0.2
    done
    LOCK_HELD_DIR=1
    prepare_sdk
    release_sdk_lock
fi

echo "Compiling pleb-renderer (${RENDERER_PROTOCOL}, ${RENDERER_SANDBOX}, dynamic CEF)..."
clang -c -fobjc-arc -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I "$GEN_DIR" \
    -I"$RENDERER_SRC" \
    -I"$SDK_DIR" \
    -o "$GEN_DIR/renderer.o" \
    "$RENDERER_SRC/renderer.m"

clang++ -c -std=c++17 -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -DWRAPPING_CEF_SHARED \
    -I"$SDK_DIR" \
    -o "$GEN_DIR/libcef_dll_dylib.o" \
    "$SDK_DIR/libcef_dll/wrapper/libcef_dll_dylib.cc"

clang++ -c -std=c++17 -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I"$SDK_DIR" \
    -o "$GEN_DIR/cef_scoped_library_loader_mac.o" \
    "$SDK_DIR/libcef_dll/wrapper/cef_scoped_library_loader_mac.mm"

clang++ -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -o "$TMP_BUILD_BIN" \
    "$GEN_DIR/renderer.o" \
    "$GEN_DIR/libcef_dll_dylib.o" \
    "$GEN_DIR/cef_scoped_library_loader_mac.o" \
    -framework Cocoa

if otool -L "$TMP_BUILD_BIN" | grep -q "Chromium Embedded Framework"; then
    echo "Error: pleb-renderer eagerly links Chromium Embedded Framework; Seatbelt requires dynamic loading." >&2
    exit 1
fi

STAGE_DIR="$(mktemp -d "$INSTALL_DIR/.pleb-cef-stage.XXXXXX")"
STAGED_APP="$STAGE_DIR/pleb-renderer.app"
STAGED_BIN="$STAGED_APP/Contents/MacOS/pleb-renderer"
mkdir -p "$STAGED_APP/Contents/MacOS" "$STAGED_APP/Contents/Frameworks"

cat > "$STAGED_APP/Contents/Info.plist" << PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>pleb-renderer</string>
    <key>CFBundleIdentifier</key>
    <string>com.memorysynchub.pleb.renderer</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>${MACOS_MIN_VERSION}</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
</dict>
</plist>
PLIST

echo -n "APPL????" > "$STAGED_APP/Contents/PkgInfo"
mv "$TMP_BUILD_BIN" "$STAGED_BIN"
chmod +x "$STAGED_BIN"

echo "Copying Chromium Embedded Framework.framework..."
cp -a "$SDK_DIR/Release/Chromium Embedded Framework.framework" \
    "$STAGED_APP/Contents/Frameworks/"

echo "Building CEF helper bundles..."
bash "$RENDERER_SRC/setup-helpers.sh" \
    "$STAGED_APP/Contents/Frameworks" \
    "$SDK_DIR" \
    "$CEF_API_VERSION" \
    "$GEN_DIR" \
    "$MACOS_MIN_VERSION"

echo "Signing pleb-renderer.app bundle inside-out..."
CEF_FW="$STAGED_APP/Contents/Frameworks/Chromium Embedded Framework.framework"
if [[ -d "$CEF_FW/Libraries" ]]; then
    for dylib in "$CEF_FW/Libraries"/*.dylib; do
        if [[ -f "$dylib" ]]; then
            codesign --force --sign - "$dylib"
        fi
    done
fi
codesign --force --sign - "$CEF_FW"

for helper in "$STAGED_APP/Contents/Frameworks"/pleb-renderer\ Helper*.app; do
    helper_base="$(basename "$helper")"
    if [[ "$helper_base" == "pleb-renderer Helper (Renderer).app" ]]; then
        codesign --force --sign - --entitlements "$RENDERER_SRC/entitlements-renderer.plist" "$helper"
    elif [[ "$helper_base" == "pleb-renderer Helper (GPU).app" ]]; then
        codesign --force --sign - --entitlements "$RENDERER_SRC/entitlements-gpu.plist" "$helper"
    else
        codesign --force --sign - "$helper"
    fi
done
codesign --force --sign - "$STAGED_APP"

if ! codesign --verify --deep --strict "$STAGED_APP"; then
    echo "Error: staged pleb-renderer.app failed strict deep codesign verification." >&2
    exit 1
fi

if ! STAGED_PROTOCOL="$("$STAGED_BIN" --protocol-version)" ||
   [[ "$STAGED_PROTOCOL" != "$RENDERER_PROTOCOL" ]] ||
   ! has_exact_marker "$STAGED_BIN" "PLEB_RENDERER_SANDBOX=${RENDERER_SANDBOX}" ||
   ! has_exact_marker "$STAGED_BIN" "PLEB_RENDERER_POLICY=${RENDERER_POLICY}" ||
   ! has_exact_marker "$STAGED_BIN" "PLEB_RENDERER_LIFECYCLE=${RENDERER_LIFECYCLE}"; then
    echo "Error: staged CEF renderer did not report ${RENDERER_PROTOCOL}/${RENDERER_SANDBOX}/${RENDERER_POLICY}/${RENDERER_LIFECYCLE}." >&2
    exit 1
fi

if ! mkdir -- "$INSTALL_LOCK"; then
    echo "Error: cannot acquire CEF publication lock at $INSTALL_LOCK." >&2
    exit 1
fi
INSTALL_LOCK_HELD=1
if [[ "$PREFIX_EXPLICIT" -eq 0 ]]; then
    if command -v pleb >/dev/null 2>&1; then
        PLEB_HOME="$STATE_HOME" pleb daemon stop >/dev/null 2>&1 || true
    fi
    USER_TEMP_DIR="$(getconf DARWIN_USER_TEMP_DIR 2>/dev/null || true)"
    if [[ -n "$USER_TEMP_DIR" ]]; then
        CLONE_DIR="$(dirname -- "${USER_TEMP_DIR%/}")/X/com.memorysynchub.pleb.renderer.code_sign_clone"
        if [[ -d "$CLONE_DIR" ]]; then
            rm -rf -- "$CLONE_DIR"
        fi
    fi
fi
if [[ -e "$APP_DIR" || -L "$APP_DIR" ]]; then
    mv -- "$APP_DIR" "$STAGE_DIR/previous.app"
fi
mv -- "$STAGED_APP" "$APP_DIR"

echo "Installed CEF renderer (${RENDERER_PROTOCOL}) at $APP_DIR"
