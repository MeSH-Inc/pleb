#!/bin/bash
# Creates the sandboxed CEF helper app bundles for macOS multi-process mode.
# Uses dynamic CEF loading + libcef_sandbox.dylib (no eager framework linkage).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
DEST="${1:-$SCRIPT_DIR/Frameworks}"
CEF_DIR="${2:-$(ls -d "$SCRIPT_DIR"/cef_binary_* 2>/dev/null | head -1 || true)}"
CEF_API_VERSION="${3:-15400}"
GEN_DIR="${4:?expected generated CEF header directory}"
MACOS_MIN_VERSION="${5:-13.0}"

if [ -z "$CEF_DIR" ] || [ ! -d "$CEF_DIR" ]; then
    echo "Error: CEF distribution not found (checked '$CEF_DIR')" >&2
    exit 1
fi

TMP_BUILD_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pleb-helper-build.XXXXXX")"
cleanup() {
    rm -rf "$TMP_BUILD_DIR"
}
trap cleanup EXIT

TMP_HELPER="$TMP_BUILD_DIR/pleb-renderer-helper"

echo "Setting up sandboxed CEF helper bundles in $DEST..."

# Compile helper + CEF 154 dynamic loader/sandbox wrappers (no eager CEF framework link).
echo "Compiling pleb-renderer Helper (dynamic CEF + Seatbelt)..."
clang -c -fobjc-arc -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I "$GEN_DIR" \
    -I"$SCRIPT_DIR" \
    -I"$CEF_DIR" \
    -o "$TMP_BUILD_DIR/helper.o" \
    "$SCRIPT_DIR/helper.m"

clang++ -c -std=c++17 -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -DWRAPPING_CEF_SHARED \
    -I"$CEF_DIR" \
    -o "$TMP_BUILD_DIR/libcef_dll_dylib.o" \
    "$CEF_DIR/libcef_dll/wrapper/libcef_dll_dylib.cc"

clang++ -c -std=c++17 -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I"$CEF_DIR" \
    -o "$TMP_BUILD_DIR/cef_scoped_library_loader_mac.o" \
    "$CEF_DIR/libcef_dll/wrapper/cef_scoped_library_loader_mac.mm"

clang++ -c -std=c++17 -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -DCEF_API_VERSION="${CEF_API_VERSION}" \
    -I"$CEF_DIR" \
    -o "$TMP_BUILD_DIR/cef_scoped_sandbox_context_mac.o" \
    "$CEF_DIR/libcef_dll/wrapper/cef_scoped_sandbox_context_mac.mm"

clang++ -mmacosx-version-min="${MACOS_MIN_VERSION}" \
    -o "$TMP_HELPER" \
    "$TMP_BUILD_DIR/helper.o" \
    "$TMP_BUILD_DIR/libcef_dll_dylib.o" \
    "$TMP_BUILD_DIR/cef_scoped_library_loader_mac.o" \
    "$TMP_BUILD_DIR/cef_scoped_sandbox_context_mac.o" \
    -framework Cocoa

if otool -L "$TMP_HELPER" | grep -q "Chromium Embedded Framework"; then
    echo "Error: helper binary eagerly links Chromium Embedded Framework; Seatbelt requires dynamic loading." >&2
    exit 1
fi

# Create Frameworks directory and copy the CEF framework if not already copied.
mkdir -p "$DEST"
if [ ! -e "$DEST/Chromium Embedded Framework.framework" ]; then
    cp -a "$CEF_DIR/Release/Chromium Embedded Framework.framework" "$DEST/"
fi

# Helper variants matching CEF's basename-derived default for pleb-renderer.app:
# "suffix:bundle_id_suffix"
HELPERS=(
    "::"
    " (GPU):.gpu"
    " (Renderer):.renderer"
    " (Alerts):.alerts"
    " (Plugin):.plugin"
)

for entry in "${HELPERS[@]}"; do
    IFS=: read -r suffix bid_suffix <<< "$entry"
    name="pleb-renderer Helper${suffix}"
    bundle_id="com.memorysynchub.pleb.renderer.helper${bid_suffix}"
    bundle_dir="$DEST/${name}.app/Contents"

    echo "  Creating ${name}.app (${bundle_id})"
    mkdir -p "$bundle_dir/MacOS"

    # Distinct file copy per helper bundle (no hardlinks, so each bundle can be signed independently).
    cp "$TMP_HELPER" "$bundle_dir/MacOS/$name"
    chmod +x "$bundle_dir/MacOS/$name"

    cat > "$bundle_dir/Info.plist" << PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>${name}</string>
    <key>CFBundleIdentifier</key>
    <string>${bundle_id}</string>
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
    echo -n "APPL????" > "$bundle_dir/PkgInfo"
done

echo "CEF helper bundles ready in $DEST"
