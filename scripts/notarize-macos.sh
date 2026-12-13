#!/usr/bin/env bash
# Submit a Developer ID-signed macOS pleb release archive to Apple's Notary Service
# and verify Acceptance via `xcrun notarytool`.
#
# Usage:
#   bash scripts/notarize-macos.sh --profile <keychain-profile> <path/to/pleb-v...-aarch64-apple-darwin.tar.gz>
#
# One-time credential setup (either App Store Connect API Key or Apple ID):
#   xcrun notarytool store-credentials "pleb-notary" \
#     --key ~/path/to/AuthKey_XXXXXXXXXX.p8 --key-id "XXXXXXXXXX" --issuer "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
#   # or:
#   xcrun notarytool store-credentials "pleb-notary" \
#     --apple-id "<apple-id>" --team-id "5APA84WTW9" --password "<app-specific-password>"
set -euo pipefail

PROFILE="${PLEB_NOTARY_KEYCHAIN_PROFILE:-}"
ARCHIVE=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile)
            PROFILE="$2"
            shift 2
            ;;
        --profile=*)
            PROFILE="${1#--profile=}"
            shift
            ;;
        -h|--help)
            sed -n '2,14p' "$0"
            exit 0
            ;;
        *)
            if [[ -n "$ARCHIVE" ]]; then
                echo "Error: unexpected extra argument: $1" >&2
                exit 1
            fi
            ARCHIVE="$1"
            shift
            ;;
    esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: macOS notarization requires Darwin." >&2
    exit 1
fi
if [[ -z "$PROFILE" ]]; then
    echo "Error: pass --profile <keychain-profile> or set PLEB_NOTARY_KEYCHAIN_PROFILE." >&2
    exit 1
fi
if [[ -z "$ARCHIVE" || ! -f "$ARCHIVE" ]]; then
    echo "Error: archive not found: ${ARCHIVE:-<missing>}" >&2
    exit 1
fi

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-notarize-XXXXXX")"
chmod 700 "$WORK_DIR"
trap 'rm -rf "$WORK_DIR"' EXIT

tar -C "$WORK_DIR" -xzf "$ARCHIVE"
PLEB_BIN="$(find "$WORK_DIR" -maxdepth 3 -path '*/bin/pleb' | head -n 1)"
if [[ -z "$PLEB_BIN" || ! -x "$PLEB_BIN" ]]; then
    echo "Error: could not locate bin/pleb inside $ARCHIVE" >&2
    exit 1
fi

echo "[1/3] Verifying Developer ID + Hardened Runtime signature..."
codesign --verify --deep --strict --verbose=2 "$PLEB_BIN"
SIGN_INFO="$(codesign -dvvv "$PLEB_BIN" 2>&1)"
printf '%s\n' "$SIGN_INFO" | grep -q "Authority=Developer ID Application:" || {
    echo "Error: binary is not signed with a Developer ID Application certificate." >&2
    exit 1
}
printf '%s\n' "$SIGN_INFO" | grep -q "(runtime)" || {
    echo "Error: binary is missing Hardened Runtime flag (0x10000)." >&2
    exit 1
}
CDHASH="$(printf '%s\n' "$SIGN_INFO" | awk -F= '/^CDHash=/{print $2}')"
echo "Verified Developer ID binary (CDHash=${CDHASH})."

NOTARY_ZIP="${WORK_DIR}/pleb-notary.zip"
ditto -c -k --keepParent "$PLEB_BIN" "$NOTARY_ZIP"

echo "[2/3] Submitting to Apple Notary Service (profile=${PROFILE})..."
RESULT_JSON="$(xcrun notarytool submit "$NOTARY_ZIP" \
    --keychain-profile "$PROFILE" \
    --wait \
    --output-format json)"
printf '%s\n' "$RESULT_JSON"

STATUS="$(printf '%s' "$RESULT_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("status",""))')"
SUBMISSION_ID="$(printf '%s' "$RESULT_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("id",""))')"

if [[ "$STATUS" != "Accepted" ]]; then
    echo "Error: Apple notarization failed (status=${STATUS}, id=${SUBMISSION_ID}). Fetching notary log..." >&2
    if [[ -n "$SUBMISSION_ID" ]]; then
        xcrun notarytool log "$SUBMISSION_ID" --keychain-profile "$PROFILE" >&2 || true
    fi
    exit 1
fi

echo "[3/3] Apple notarization ACCEPTED (submission=${SUBMISSION_ID}, CDHash=${CDHASH})."
echo "Note: Standalone Mach-O CLI binaries cannot be stapled via xcrun stapler; Apple records the ticket online by CDHash."
