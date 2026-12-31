#!/usr/bin/env bash
# package-release.sh: Build and package a relocatable prebuilt Cronet release archive for pleb.
#
# Usage:
#   bash scripts/package-release.sh [--out-dir <dir>] [--target <triple>] [--skip-build]
#                                   [--container] [--container-image <image>]
#
# Outputs:
#   <out-dir>/pleb-v<VERSION>-<TARGET>.tar.gz
#   <out-dir>/pleb-v<VERSION>-<TARGET>.tar.gz.sha256

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

OUT_DIR="${TMPDIR:-/tmp}/pleb-dist"
TARGET=""
SKIP_BUILD=0
USE_CONTAINER=0
REQUIRE_SIGNED=0
CONTAINER_IMAGE=""
DEFAULT_CONTAINER_TAG="pleb-linux-release:almalinux9"

usage() {
    cat <<'EOF'
Usage: bash scripts/package-release.sh [OPTIONS]

Options:
  --out-dir <dir>            Output directory for .tar.gz and .sha256 (default: ${TMPDIR:-/tmp}/pleb-dist)
  --target <triple>          Target triple (default: auto-detected native host target)
  --skip-build               Package existing release binary without re-running cargo build
  --require-signed           Fail closed on macOS if PLEB_APPLE_SIGN_IDENTITY is unset (no ad-hoc fallback)
  --container                Build Linux release inside pinned AlmaLinux 9 container (glibc <= 2.34)
  --container-image <image>  Override container image for --container (default: built from packaging/containers/Containerfile.linux-release)
  -h, --help                 Show this help text
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out-dir)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "Error: --out-dir requires a non-empty directory argument." >&2
                exit 1
            fi
            OUT_DIR="$2"
            shift 2
            ;;
        --out-dir=*)
            OUT_DIR="${1#--out-dir=}"
            shift
            ;;
        --target)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "Error: --target requires a non-empty target triple." >&2
                exit 1
            fi
            TARGET="$2"
            shift 2
            ;;
        --target=*)
            TARGET="${1#--target=}"
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --require-signed)
            REQUIRE_SIGNED=1
            shift
            ;;
        --container)
            USE_CONTAINER=1
            shift
            ;;
        --container-image)
            if [[ $# -lt 2 || -z "$2" ]]; then
                echo "Error: --container-image requires a non-empty image name." >&2
                exit 1
            fi
            CONTAINER_IMAGE="$2"
            USE_CONTAINER=1
            shift 2
            ;;
        --container-image=*)
            CONTAINER_IMAGE="${1#--container-image=}"
            USE_CONTAINER=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Error: unknown argument: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

detect_host_target() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}:${arch}" in
        Darwin:arm64)  echo "aarch64-apple-darwin" ;;
        Linux:x86_64)  echo "x86_64-unknown-linux-gnu" ;;
        Linux:aarch64) echo "aarch64-unknown-linux-gnu" ;;
        *)
            echo "Error: unsupported host platform for Cronet release packaging: ${os}/${arch}" >&2
            exit 1
            ;;
    esac
}

HOST_TARGET="$(detect_host_target)"
if [[ -z "$TARGET" ]]; then
    TARGET="$HOST_TARGET"
elif [[ "$TARGET" != "$HOST_TARGET" ]] \
    && ! [[ "$USE_CONTAINER" -eq 1 && "$TARGET" == *-unknown-linux-gnu ]]; then
    echo "Error: native packaging requires --target ($TARGET) to match host ($HOST_TARGET); Linux targets may use --container from any host." >&2
    exit 1
fi

VERSION="$(sed -n '/^\[package\]/,/^\[/{s/^version = "\([^"]*\)"/\1/p;}' "$REPO_ROOT/Cargo.toml" | head -n 1)"
if [[ -z "$VERSION" ]]; then
    echo "Error: failed to read package version from $REPO_ROOT/Cargo.toml" >&2
    exit 1
fi

# Resolve output directory and ensure it stays outside the repository working tree.
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
case "$OUT_DIR" in
    "$REPO_ROOT"|"$REPO_ROOT"/*)
        echo "Error: --out-dir ($OUT_DIR) must be outside the repository working tree ($REPO_ROOT)." >&2
        exit 1
        ;;
esac

# Verify pinned Cronet library before building/packaging.
LINUX_LIB_PATH=""
case "$TARGET" in
    aarch64-apple-darwin)
        if [[ "$USE_CONTAINER" -eq 1 ]]; then
            echo "Error: --container is only supported for Linux release targets." >&2
            exit 1
        fi
        if [[ "$REQUIRE_SIGNED" -eq 1 && -z "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
            echo "Error: --require-signed set, but PLEB_APPLE_SIGN_IDENTITY is empty (refusing ad-hoc fallback)." >&2
            exit 1
        fi
        bash "$REPO_ROOT/scripts/download-cronet-macos.sh"
        ;;
    x86_64-unknown-linux-gnu)
        # --container re-runs this script inside the target container, which downloads there.
        [[ "$USE_CONTAINER" -eq 1 ]] || bash "$REPO_ROOT/scripts/download-cronet-linux.sh"
        LINUX_LIB_PATH="$REPO_ROOT/lib/linux_amd64/libcronet.so"
        ;;
    aarch64-unknown-linux-gnu)
        # --container re-runs this script inside the target container, which downloads there.
        [[ "$USE_CONTAINER" -eq 1 ]] || bash "$REPO_ROOT/scripts/download-cronet-linux.sh"
        LINUX_LIB_PATH="$REPO_ROOT/lib/linux_arm64/libcronet.so"
        ;;
esac

if [[ "$USE_CONTAINER" -eq 1 ]]; then
    if [[ "$SKIP_BUILD" -eq 1 ]]; then
        echo "Error: --container cannot be combined with --skip-build." >&2
        exit 1
    fi
    if command -v podman >/dev/null 2>&1; then
        ENGINE="podman"
        MOUNT_OPT=":Z"
    elif command -v docker >/dev/null 2>&1; then
        ENGINE="docker"
        MOUNT_OPT=""
    else
        echo "Error: --container requires podman or docker on PATH." >&2
        exit 1
    fi
    case "$TARGET" in
        x86_64-unknown-linux-gnu) PLATFORM="linux/amd64" ;;
        aarch64-unknown-linux-gnu) PLATFORM="linux/arm64" ;;
    esac
    if [[ -z "$CONTAINER_IMAGE" ]]; then
        CONTAINER_IMAGE="${DEFAULT_CONTAINER_TAG}-${PLATFORM#linux/}"
        echo "Building Linux release container ${CONTAINER_IMAGE} (${PLATFORM}) from packaging/containers/Containerfile.linux-release..."
        "$ENGINE" build \
            --platform "$PLATFORM" \
            -f "${REPO_ROOT}/packaging/containers/Containerfile.linux-release" \
            -t "$CONTAINER_IMAGE" \
            "$REPO_ROOT"
    fi
    echo "Packaging ${TARGET} inside ${CONTAINER_IMAGE} via ${ENGINE}..."
    exec "$ENGINE" run --rm \
        --platform "$PLATFORM" \
        -e CARGO_TARGET_DIR=/tmp/pleb-cargo-target \
        -v "${REPO_ROOT}:/src${MOUNT_OPT}" \
        -v "${OUT_DIR}:/out${MOUNT_OPT}" \
        -w /src \
        "$CONTAINER_IMAGE" \
        bash /src/scripts/package-release.sh --out-dir /out --target "$TARGET"
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "Building pleb v${VERSION} (${TARGET}) with --features cronet --locked (PLEB_RELEASE_RPATH=1)..."
    (
        cd "$REPO_ROOT"
        PLEB_RELEASE_RPATH=1 cargo build --release --features cronet --locked
    )
fi

TARGET_DIR="$(
    cd "$REPO_ROOT" && python3 -c '
import json, subprocess, sys
out = subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"], text=True)
for line in reversed(out.splitlines()):
    line = line.strip()
    if not line.startswith("{"):
        continue
    try:
        obj = json.loads(line)
    except json.JSONDecodeError:
        continue
    if isinstance(obj, dict) and "target_directory" in obj:
        print(obj["target_directory"])
        sys.exit(0)
sys.exit("failed to locate target_directory in cargo metadata output")
'
)"
BIN_PATH="${TARGET_DIR}/release/pleb"
if [[ ! -x "$BIN_PATH" ]]; then
    echo "Error: expected release binary at $BIN_PATH" >&2
    exit 1
fi

ROOT_NAME="pleb-v${VERSION}-${TARGET}"
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-pkg-XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

PKG_ROOT="${STAGE_DIR}/${ROOT_NAME}"
mkdir -p \
    "${PKG_ROOT}/bin" \
    "${PKG_ROOT}/share/pleb/cef" \
    "${PKG_ROOT}/share/pleb/scripts" \
    "${PKG_ROOT}/share/pleb/skills/pleb"

STAGED_BIN="${PKG_ROOT}/bin/pleb"
install -m 0755 "$BIN_PATH" "$STAGED_BIN"
PRE_STRIP_BYTES="$(wc -c < "$STAGED_BIN" | tr -d '[:space:]')"
case "$(uname -s)" in
    Darwin)
        strip "$STAGED_BIN"
        if [[ -n "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
            codesign --force --options runtime --timestamp \
                --sign "$PLEB_APPLE_SIGN_IDENTITY" "$STAGED_BIN"
        elif [[ "$REQUIRE_SIGNED" -eq 1 ]]; then
            echo "Error: --require-signed set, but PLEB_APPLE_SIGN_IDENTITY is empty (refusing ad-hoc fallback)." >&2
            exit 1
        else
            codesign --force --sign - "$STAGED_BIN"
        fi
        ;;
    Linux)
        strip --strip-all "$STAGED_BIN"
        ;;
esac
POST_STRIP_BYTES="$(wc -c < "$STAGED_BIN" | tr -d '[:space:]')"
echo "Stripped pleb: ${PRE_STRIP_BYTES} -> ${POST_STRIP_BYTES} bytes"

if [[ -n "$LINUX_LIB_PATH" ]]; then
    if [[ ! -f "$LINUX_LIB_PATH" ]]; then
        echo "Error: expected Linux Cronet shared library at $LINUX_LIB_PATH" >&2
        exit 1
    fi
    install -m 0755 "$LINUX_LIB_PATH" "${PKG_ROOT}/bin/libcronet.so"
fi

cp -R "$REPO_ROOT/cef/." "${PKG_ROOT}/share/pleb/cef/"
install -m 0755 "$REPO_ROOT/scripts/install-cef-mac.sh" "${PKG_ROOT}/share/pleb/scripts/install-cef-mac.sh"
install -m 0755 "$REPO_ROOT/scripts/install-cef-linux.sh" "${PKG_ROOT}/share/pleb/scripts/install-cef-linux.sh"
install -m 0755 "$REPO_ROOT/scripts/generate-reveal-header.py" "${PKG_ROOT}/share/pleb/scripts/generate-reveal-header.py"
install -m 0755 "$REPO_ROOT/scripts/install-skill.sh" "${PKG_ROOT}/share/pleb/scripts/install-skill.sh"
install -m 0644 "$REPO_ROOT/skills/pleb/SKILL.md" "${PKG_ROOT}/share/pleb/skills/pleb/SKILL.md"
install -m 0644 "$REPO_ROOT/LICENSE" "${PKG_ROOT}/LICENSE"
install -m 0644 "$REPO_ROOT/THIRD_PARTY_NOTICES.md" "${PKG_ROOT}/THIRD_PARTY_NOTICES.md"
install -m 0644 "$REPO_ROOT/STABILITY.md" "${PKG_ROOT}/STABILITY.md"
install -m 0644 "$REPO_ROOT/SECURITY.md" "${PKG_ROOT}/SECURITY.md"
mkdir -p "${PKG_ROOT}/docs" "${PKG_ROOT}/tests/golden"
for guide in README.md README-FULL.md tests/golden/contracts-v2.json docs/32-migration-0x-to-1.0.md \
    docs/73-architecture-and-qualification.md docs/74-structured-document-reads.md; do
    install -m 0644 "$REPO_ROOT/$guide" "${PKG_ROOT}/$guide"
done

# Neither the umask nor the permissions in the checkout may decide who can use the package.
chmod -R u=rwX,go=rX "$PKG_ROOT"

ARCHIVE_NAME="${ROOT_NAME}.tar.gz"
ARCHIVE_PATH="${OUT_DIR}/${ARCHIVE_NAME}"
SHA_PATH="${ARCHIVE_PATH}.sha256"

# Prevent macOS AppleDouble (._*) metadata files in release archives.
COPYFILE_DISABLE=1 tar -C "$STAGE_DIR" -czf "$ARCHIVE_PATH" "$ROOT_NAME"

compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    else
        shasum -a 256 "$file" | awk '{print $1}'
    fi
}

SHA256="$(compute_sha256 "$ARCHIVE_PATH")"
printf '%s  %s\n' "$SHA256" "$ARCHIVE_NAME" > "$SHA_PATH"

SIZE_BYTES="$(wc -c < "$ARCHIVE_PATH" | tr -d '[:space:]')"
echo "Packaged: ${ARCHIVE_PATH}"
echo "Checksum: ${SHA_PATH}"
echo "SHA-256:  ${SHA256}"
echo "Size:     ${SIZE_BYTES} bytes"
