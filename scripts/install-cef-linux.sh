#!/bin/bash
# install-cef-linux.sh: Build and install the CEF renderer for pleb on Linux.
#
# Usage:
#   bash scripts/install-cef-linux.sh [--force] [--prefix <dir>]
#
# Installs pleb-renderer in --prefix <dir>, with its helper and CEF assets
# in a managed runtime directory beneath the prefix.
# The default prefix is ${PLEB_HOME:-$HOME/.pleb}/cef.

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
            echo "Usage: bash scripts/install-cef-linux.sh [--force] [--prefix <dir>]"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [[ "$(uname)" != "Linux" ]]; then
    echo "Error: install-cef-linux.sh is for Linux only." >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RENDERER_SRC="$(cd "$SCRIPT_DIR/../cef" && pwd)"
PROTOCOL_HEADER="$RENDERER_SRC/protocol.h"

if [[ ! -f "$RENDERER_SRC/renderer_linux.c" ]]; then
    echo "Error: local CEF sources not found at $RENDERER_SRC" >&2
    exit 1
fi

if [[ ! -f "$PROTOCOL_HEADER" ]]; then
    echo "Error: protocol header not found at $PROTOCOL_HEADER" >&2
    exit 1
fi

if ! command -v gcc &>/dev/null; then
    echo "Error: gcc is required to compile the CEF renderer." >&2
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
ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64)
        CEF_PLATFORM="linux64"
        CEF_SHA256="e87e2c76304372dd28b899ceb6efa4b353f52700594ddc358a8237ec07ec6492"
        ;;
    aarch64|arm64)
        CEF_PLATFORM="linuxarm64"
        CEF_SHA256="4598b350e5a43519dbb9f1c732e8b184333572da53244ff55cc063003c34c5e4"
        ;;
    *)
        echo "Error: unsupported Linux architecture: $ARCH" >&2
        exit 1
        ;;
esac
CEF_DIR="cef_binary_${CEF_VERSION}_${CEF_PLATFORM}_minimal"
CEF_URL="https://cef-builds.spotifycdn.com/${CEF_DIR}.tar.bz2"

SDK_CACHE_DIR="${HOME}/.cache/pleb/cef-sdk"
SDK_TARBALL="${SDK_CACHE_DIR}/${CEF_DIR}.tar.bz2"
SDK_DIR="${SDK_CACHE_DIR}/${CEF_DIR}"
SDK_READY="${SDK_DIR}/.extracted-ok"
SDK_LOCK_FILE="${SDK_CACHE_DIR}/.lock"
SDK_LOCK_DIR="${SDK_CACHE_DIR}/.lock.d"

RENDERER_BIN="$INSTALL_DIR/pleb-renderer"

has_exact_marker() {
    local bin="$1" marker="$2" count
    # C string markers in Mach-O/ELF rodata are NUL-terminated; grep -c drains tr so
    # set -o pipefail never fails on SIGPIPE.
    count="$(LC_ALL=C tr '\0' '\n' < "$bin" 2>/dev/null | LC_ALL=C grep -acE -- "${marker}\$" || true)"
    [[ "${count:-0}" -ge 1 ]]
}

if [[ "$FORCE" -eq 0 && -x "$RENDERER_BIN" ]]; then
    INSTALLED_BIN="$(realpath -- "$RENDERER_BIN")"
    INSTALLED_RUNTIME="${INSTALLED_BIN%/*}"
    if [[ -x "$INSTALLED_RUNTIME/pleb-helper" \
          && -f "$INSTALLED_RUNTIME/libcef.so" \
          && -f "$INSTALLED_RUNTIME/icudtl.dat" \
          && -f "$INSTALLED_RUNTIME/resources.pak" ]] && \
       has_exact_marker "$INSTALLED_BIN" "PLEB_RENDERER_PROTOCOL=${RENDERER_PROTOCOL}" && \
       has_exact_marker "$INSTALLED_BIN" "PLEB_RENDERER_SANDBOX=${RENDERER_SANDBOX}" && \
       has_exact_marker "$INSTALLED_BIN" "PLEB_RENDERER_POLICY=${RENDERER_POLICY}" && \
       has_exact_marker "$INSTALLED_BIN" "PLEB_RENDERER_LIFECYCLE=${RENDERER_LIFECYCLE}"; then
        echo "CEF renderer (${RENDERER_PROTOCOL}, ${RENDERER_SANDBOX}, ${RENDERER_POLICY}, ${RENDERER_LIFECYCLE}) already installed at $INSTALL_DIR (use --force to rebuild)."
        exit 0
    fi
fi

GEN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-cef-build.XXXXXX")"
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
    local live_target
    if [[ -L "$RENDERER_BIN" ]]; then
        live_target="$(readlink -- "$RENDERER_BIN")" || return 1
        if [[ "$live_target" == "${STAGE_DIR##*/}/pleb-renderer" ]]; then
            return 0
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
    if command -v sha256sum >/dev/null 2>&1; then
        echo "$CEF_SHA256  $file" | sha256sum -c --status 2>/dev/null
    else
        echo "$CEF_SHA256  $file" | shasum -a 256 -c --status 2>/dev/null
    fi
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

STAGE_DIR="$(mktemp -d "$INSTALL_DIR/.pleb-cef-runtime.XXXXXX")"
cd "$STAGE_DIR"

echo "Copying CEF runtime files..."
# Do NOT copy user-owned chrome-sandbox into the unprivileged runtime: Chromium
# checks alongside the real executable before CHROME_DEVEL_SANDBOX, so a
# non-root chrome-sandbox would shadow an administrator-provisioned SUID helper.
cp -f "$SDK_DIR/Release/libcef.so" .
for library in libEGL.so libGLESv2.so libvk_swiftshader.so libvulkan.so.1; do
    if [[ -f "$SDK_DIR/Release/$library" ]]; then
        cp "$SDK_DIR/Release/$library" .
    fi
done
cp -f "$SDK_DIR/Release/v8_context_snapshot.bin" .
cp -f "$SDK_DIR/Resources/icudtl.dat" .
cp -f "$SDK_DIR/Resources/resources.pak" .
cp -f "$SDK_DIR/Resources/chrome_100_percent.pak" .
cp -f "$SDK_DIR/Resources/chrome_200_percent.pak" .
cp -R "$SDK_DIR/Resources/locales" .
strip libcef.so libEGL.so libGLESv2.so libvk_swiftshader.so libvulkan.so.1 2>/dev/null || true

echo "Compiling pleb-renderer and pleb-helper (${RENDERER_PROTOCOL})..."
gcc -o pleb-renderer "$RENDERER_SRC/renderer_linux.c" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I"$SDK_DIR" \
    -I "$GEN_DIR" \
    -I"$RENDERER_SRC" \
    -L. -lcef \
    -Wl,-rpath,'$ORIGIN' \
    -pthread

gcc -o pleb-helper "$RENDERER_SRC/helper_linux.c" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I"$SDK_DIR" \
    -I "$GEN_DIR" \
    -I"$RENDERER_SRC" \
    -L. -lcef \
    -Wl,-rpath,'$ORIGIN' \
    -pthread

strip pleb-renderer pleb-helper 2>/dev/null || true
chmod +x pleb-renderer pleb-helper

if ! STAGED_PROTOCOL="$("$STAGE_DIR/pleb-renderer" --protocol-version)" ||
   [[ "$STAGED_PROTOCOL" != "$RENDERER_PROTOCOL" ]] ||
   ! has_exact_marker "$STAGE_DIR/pleb-renderer" "PLEB_RENDERER_SANDBOX=${RENDERER_SANDBOX}" ||
   ! has_exact_marker "$STAGE_DIR/pleb-renderer" "PLEB_RENDERER_POLICY=${RENDERER_POLICY}" ||
   ! has_exact_marker "$STAGE_DIR/pleb-renderer" "PLEB_RENDERER_LIFECYCLE=${RENDERER_LIFECYCLE}"; then
    echo "Error: staged CEF renderer did not report ${RENDERER_PROTOCOL}/${RENDERER_SANDBOX}/${RENDERER_POLICY}/${RENDERER_LIFECYCLE}." >&2
    exit 1
fi

# The executable resolves its real path to load the helper and resources.
# Publish it with one rename. If the rename fails, the old entry point
# still selects the entire previous runtime.
ln -s "${STAGE_DIR##*/}/pleb-renderer" "$STAGE_DIR/renderer-link"
chmod -- a+rx "$STAGE_DIR"
cd "$INSTALL_DIR"
if ! mkdir -- "$INSTALL_LOCK"; then
    echo "Error: cannot acquire CEF publication lock at $INSTALL_LOCK." >&2
    exit 1
fi
INSTALL_LOCK_HELD=1
PREVIOUS_TARGET=""
WAS_FLAT_INSTALL=0
if [[ -L "$RENDERER_BIN" ]]; then
    PREVIOUS_TARGET="$(readlink -- "$RENDERER_BIN")"
elif [[ -f "$RENDERER_BIN" ]]; then
    WAS_FLAT_INSTALL=1
fi
mv -Tf -- "$STAGE_DIR/renderer-link" "$RENDERER_BIN"
if [[ "$PREVIOUS_TARGET" =~ ^[.]pleb-cef-runtime[.][[:alnum:]]{6}/pleb-renderer$ ]]; then
    rm -rf -- "${INSTALL_DIR:?}/${PREVIOUS_TARGET%/*}"
elif [[ "$WAS_FLAT_INSTALL" -eq 1 ]]; then
    rm -rf -- \
        "$INSTALL_DIR/pleb-helper" \
        "$INSTALL_DIR/libcef.so" \
        "$INSTALL_DIR/libEGL.so" \
        "$INSTALL_DIR/libGLESv2.so" \
        "$INSTALL_DIR/libvk_swiftshader.so" \
        "$INSTALL_DIR/libvulkan.so.1" \
        "$INSTALL_DIR/v8_context_snapshot.bin" \
        "$INSTALL_DIR/icudtl.dat" \
        "$INSTALL_DIR/resources.pak" \
        "$INSTALL_DIR/chrome_100_percent.pak" \
        "$INSTALL_DIR/chrome_200_percent.pak" \
        "$INSTALL_DIR/locales"
fi

echo "Installed CEF renderer (${RENDERER_PROTOCOL}) at $INSTALL_DIR"
