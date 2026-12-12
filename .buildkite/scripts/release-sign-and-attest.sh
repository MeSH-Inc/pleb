#!/usr/bin/env bash
# Keyless Sigstore cosign signing (via Buildkite OIDC), SHA256SUMS, SBOM, and Homebrew formula render.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
cd "$REPO_ROOT"

mkdir -p dist
buildkite-agent artifact download "dist/pleb-v*.tar.gz" .
buildkite-agent artifact download "dist/pleb-v*.tar.gz.sha256" .

echo "--- :mag: Verifying downloaded archive SHA-256 sidecars"
(
    cd dist
    for sha in pleb-v*.tar.gz.sha256; do
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c "$sha"
        else
            shasum -a 256 -c "$sha"
        fi
    done
    cat pleb-v*.tar.gz.sha256 | sort > SHA256SUMS
)

echo "--- :lock: Keyless Sigstore cosign signing via Buildkite OIDC"
if ! command -v cosign >/dev/null 2>&1; then
    echo "Error: cosign is required on the release-publish queue." >&2
    exit 1
fi
SIGSTORE_ID_TOKEN="$(buildkite-agent oidc request --audience sigstore)"
export SIGSTORE_ID_TOKEN

for archive in dist/pleb-v*.tar.gz; do
    cosign sign-blob --yes "$archive" --bundle "${archive}.bundle"
done

echo "--- :memo: Generating SPDX SBOM (when syft or cargo-cyclonedx is available)"
if command -v syft >/dev/null 2>&1; then
    syft "dir:${REPO_ROOT}" -o spdx-json=dist/pleb.sbom.json
else
    echo "Warning: syft not installed on release-publish queue; skipping SBOM generation until S16." >&2
fi

VERSION="$(sed -n '/^\[package\]/,/^\[/{s/^version = "\([^"]*\)"/\1/p;}' Cargo.toml | head -n 1)"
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
