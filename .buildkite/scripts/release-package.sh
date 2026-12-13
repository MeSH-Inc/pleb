#!/usr/bin/env bash
# Package, sign/notarize (on macOS tag release queue), and smoke-test a pleb release archive.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

TARGET=""
USE_CONTAINER=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --target)
            TARGET="$2"
            shift 2
            ;;
        --container)
            USE_CONTAINER=1
            shift
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-dist-XXXXXX")"
cleanup() {
    rm -rf "$OUT_DIR"
}
trap cleanup EXIT

PKG_ARGS=(--out-dir "$OUT_DIR")
if [[ -n "$TARGET" ]]; then
    PKG_ARGS+=(--target "$TARGET")
fi
if [[ "$USE_CONTAINER" -eq 1 ]]; then
    PKG_ARGS+=(--container)
fi
if [[ -n "${PLEB_LINUX_BUILDER_IMAGE:-}" ]]; then
    PKG_ARGS+=(--container-image "$PLEB_LINUX_BUILDER_IMAGE")
fi

echo "--- :package: Building release archive (${TARGET:-native})"
bash "${REPO_ROOT}/scripts/package-release.sh" "${PKG_ARGS[@]}"

ARCHIVE="$(find "$OUT_DIR" -maxdepth 1 -name 'pleb-v*.tar.gz' | head -n 1)"
if [[ -z "$ARCHIVE" || ! -f "$ARCHIVE" ]]; then
    echo "Error: expected packaged archive in $OUT_DIR" >&2
    exit 1
fi

# On macOS release-signing queue: notarize the Developer ID-signed binary inside a zip wrapper
# and re-verify before running test-release.sh.
if [[ "$(uname -s)" == "Darwin" && -n "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
    if [[ -z "${PLEB_NOTARY_KEYCHAIN_PROFILE:-}" ]]; then
        echo "Error: PLEB_APPLE_SIGN_IDENTITY is set without PLEB_NOTARY_KEYCHAIN_PROFILE." >&2
        exit 1
    fi
    echo "--- :apple: Submitting macOS archive for Apple notarization"
    NOTARY_ZIP="${OUT_DIR}/notary-submit.zip"
    STAGE_UNPACK="$(mktemp -d "${TMPDIR:-/tmp}/pleb-notary-XXXXXX")"
    tar -C "$STAGE_UNPACK" -xzf "$ARCHIVE"
    PLEB_BIN="$(find "$STAGE_UNPACK" -maxdepth 3 -path '*/bin/pleb' | head -n 1)"
    ditto -c -k --keepParent "$PLEB_BIN" "$NOTARY_ZIP"
    NOTARY_JSON="$(xcrun notarytool submit "$NOTARY_ZIP" \
        --keychain-profile "$PLEB_NOTARY_KEYCHAIN_PROFILE" \
        --wait \
        --output-format json)"
    printf '%s\n' "$NOTARY_JSON"
    PLEB_NOTARY_SUBMISSION_ID="$(printf '%s' "$NOTARY_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d.get("status")=="Accepted", d; print(d["id"])')"
    export PLEB_NOTARY_SUBMISSION_ID
    rm -rf "$STAGE_UNPACK" "$NOTARY_ZIP"
fi

echo "--- :test_tube: Running hermetic archive smoke test"
TEST_ARGS=()
if [[ "$(uname -s)" == "Linux" ]]; then
    TEST_ARGS+=(--max-glibc "${PLEB_LINUX_MAX_GLIBC:-2.34}")
elif [[ "$(uname -s)" == "Darwin" && -n "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
    TEST_ARGS+=(--require-notarized)
fi
bash "${REPO_ROOT}/scripts/test-release.sh" "${TEST_ARGS[@]}" "$ARCHIVE"

# Copy verified outputs into workspace dist/ strictly for Buildkite artifact upload.
mkdir -p "${REPO_ROOT}/dist"
cp -f "$ARCHIVE" "${ARCHIVE}.sha256" "${REPO_ROOT}/dist/"
ls -la "${REPO_ROOT}/dist/"
