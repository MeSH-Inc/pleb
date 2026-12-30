#!/usr/bin/env bash
# Package, sign/notarize (on macOS tag release queue), and smoke-test a pleb release archive.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

TARGET=""
USE_CONTAINER=0
OFFICIAL_RELEASE=0
UNSIGNED_DEV=0
SEMVER_TAG_RE='^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.]+)?$'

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
        --official-release)
            OFFICIAL_RELEASE=1
            shift
            ;;
        --unsigned-dev)
            UNSIGNED_DEV=1
            shift
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

if [[ "$OFFICIAL_RELEASE" -eq 1 && "$UNSIGNED_DEV" -eq 1 ]]; then
    echo "Error: --official-release and --unsigned-dev are mutually exclusive." >&2
    exit 1
fi
if [[ -n "${BUILDKITE_TAG:-}" && "${BUILDKITE_TAG}" =~ $SEMVER_TAG_RE ]]; then
    if [[ "$UNSIGNED_DEV" -eq 1 ]]; then
        echo "Error: refusing --unsigned-dev on semver release tag ${BUILDKITE_TAG}." >&2
        exit 1
    fi
    OFFICIAL_RELEASE=1
fi
if [[ "$UNSIGNED_DEV" -eq 1 ]]; then
    unset PLEB_APPLE_SIGN_IDENTITY PLEB_NOTARY_KEYCHAIN_PROFILE PLEB_NOTARY_SUBMISSION_ID || true
fi

IS_DARWIN=0
if [[ "$(uname -s)" == "Darwin" ]]; then
    IS_DARWIN=1
fi
REQUIRE_MAC_SIGNING=0
if [[ "$IS_DARWIN" -eq 1 && ( "$TARGET" == "aarch64-apple-darwin" || -z "$TARGET" ) ]]; then
    if [[ "$OFFICIAL_RELEASE" -eq 1 || -n "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
        REQUIRE_MAC_SIGNING=1
    fi
fi
if [[ "$REQUIRE_MAC_SIGNING" -eq 1 ]]; then
    if [[ -z "${PLEB_APPLE_SIGN_IDENTITY:-}" ]]; then
        echo "Error: official macOS release requires PLEB_APPLE_SIGN_IDENTITY (refusing ad-hoc fallback)." >&2
        exit 1
    fi
    if [[ -z "${PLEB_NOTARY_KEYCHAIN_PROFILE:-}" ]]; then
        echo "Error: official macOS release requires PLEB_NOTARY_KEYCHAIN_PROFILE." >&2
        exit 1
    fi
fi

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
if [[ "$REQUIRE_MAC_SIGNING" -eq 1 ]]; then
    PKG_ARGS+=(--require-signed)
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
if [[ "$REQUIRE_MAC_SIGNING" -eq 1 ]]; then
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
    PLEB_NOTARY_SUBMISSION_ID="$(printf '%s' "$NOTARY_JSON" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert isinstance(d, dict) and d.get("status")=="Accepted" and isinstance(d.get("id"), str) and d["id"], d; print(d["id"])')"
    export PLEB_NOTARY_SUBMISSION_ID
    rm -rf "$STAGE_UNPACK" "$NOTARY_ZIP"
fi

echo "--- :test_tube: Running hermetic archive smoke test"
TEST_ARGS=()
if [[ "$(uname -s)" == "Linux" ]]; then
    TEST_ARGS+=(--max-glibc "${PLEB_LINUX_MAX_GLIBC:-2.34}")
elif [[ "$REQUIRE_MAC_SIGNING" -eq 1 ]]; then
    TEST_ARGS+=(--require-notarized)
fi
bash "${REPO_ROOT}/scripts/test-release.sh" "${TEST_ARGS[@]}" "$ARCHIVE"

# Copy verified outputs into workspace dist/ strictly for Buildkite artifact upload.
mkdir -p "${REPO_ROOT}/dist"
cp -f "$ARCHIVE" "${ARCHIVE}.sha256" "${REPO_ROOT}/dist/"
ls -la "${REPO_ROOT}/dist/"
