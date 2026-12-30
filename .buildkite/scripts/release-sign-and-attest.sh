#!/usr/bin/env bash
# Keyless Sigstore cosign signing (via Buildkite OIDC), SHA256SUMS, SBOM, and Homebrew formula render.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "$REPO_ROOT"

mkdir -p dist
buildkite-agent artifact download "dist/pleb-v*.tar.gz" .
buildkite-agent artifact download "dist/pleb-v*.tar.gz.sha256" .

VERSION="$(sed -n '/^\[package\]/,/^\[/{s/^version = "\([^"]*\)"/\1/p;}' Cargo.toml | head -n 1)"
if [[ -z "$VERSION" ]]; then
    echo "Error: failed to read package version from Cargo.toml" >&2
    exit 1
fi
if [[ -n "${BUILDKITE_TAG:-}" && "${BUILDKITE_TAG}" == v* && "v${VERSION}" != "${BUILDKITE_TAG}" ]]; then
    echo "Error: BUILDKITE_TAG (${BUILDKITE_TAG}) does not match Cargo.toml version (v${VERSION})." >&2
    exit 1
fi

SBOM_NAME="pleb-v${VERSION}.sbom.json"
SBOM_PATH="dist/${SBOM_NAME}"
ARCHIVES=(
    "pleb-v${VERSION}-aarch64-apple-darwin.tar.gz"
    "pleb-v${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
    "pleb-v${VERSION}-aarch64-unknown-linux-gnu.tar.gz"
)

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

echo "--- :memo: Generating SPDX 2.3 SBOM (${SBOM_NAME})"
python3 scripts/generate-sbom.py --output "$SBOM_PATH"
printf '%s  %s\n' "$(sha256_file "$SBOM_PATH")" "$SBOM_NAME" > "${SBOM_PATH}.sha256"

echo "--- :mag: Verifying downloaded archive and SBOM SHA-256 sidecars"
(
    cd dist
    CHECKSUMS=("${ARCHIVES[@]/%/.sha256}" "${SBOM_NAME}.sha256")
    for sha in "${CHECKSUMS[@]}"; do
        if [[ ! -f "$sha" ]]; then
            echo "Error: missing checksum sidecar dist/${sha}" >&2
            exit 1
        fi
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c "$sha"
        else
            shasum -a 256 -c "$sha"
        fi
    done
    cat "${CHECKSUMS[@]}" | sort -k2 > SHA256SUMS
)

echo "--- :lock: Keyless Sigstore cosign blob signing via Buildkite OIDC"
if ! command -v cosign >/dev/null 2>&1; then
    echo "Error: cosign is required on the release-publish queue." >&2
    exit 1
fi
SIGSTORE_ID_TOKEN="$(buildkite-agent oidc request --audience sigstore)"
export SIGSTORE_ID_TOKEN

for payload in "${ARCHIVES[@]}" "$SBOM_NAME"; do
    cosign sign-blob --yes "dist/${payload}" --bundle "dist/${payload}.bundle"
done

MAC_SHA="$(awk '{print $1}' "dist/pleb-v${VERSION}-aarch64-apple-darwin.tar.gz.sha256")"
LIN_X64_SHA="$(awk '{print $1}' "dist/pleb-v${VERSION}-x86_64-unknown-linux-gnu.tar.gz.sha256")"
LIN_ARM_SHA="$(awk '{print $1}' "dist/pleb-v${VERSION}-aarch64-unknown-linux-gnu.tar.gz.sha256")"

if [[ -n "${PLEB_SOURCE_TARBALL_SHA256:-}" ]]; then
    echo "--- :beer: Rendering Homebrew formula candidate"
    python3 scripts/render-homebrew-formula.py \
        --version "$VERSION" \
        --source-sha256 "$PLEB_SOURCE_TARBALL_SHA256" \
        --macos-arm64-sha256 "$MAC_SHA" \
        --linux-x86-64-sha256 "$LIN_X64_SHA" \
        --linux-aarch64-sha256 "$LIN_ARM_SHA" \
        --output dist/pleb.rb
fi
