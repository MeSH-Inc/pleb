#!/usr/bin/env bash
# Build the GitHub recipe as an unprivileged Arch user and test the package in isolation.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
work="/tmp/pleb-t-$$-1"
mkdir -m 700 "$work"
trap 'rm -rf -- "$work"' EXIT
cd "$work"
cp "$repo"/packaging/arch/pleb-bin/{PKGBUILD,.SRCINFO,LICENSE} .

export HOME="$work" BUILDDIR="$work" PKGDEST="$work" SRCDEST="$work"
unset XDG_CONFIG_HOME LD_LIBRARY_PATH
makepkg --printsrcinfo | diff -u .SRCINFO -
makepkg --nosign
package=$(makepkg --packagelist)
pacman -Qp "$package"
mkdir stage
bsdtar -xf "$package" -C stage

version=$(awk '$1 == "pkgver" {print $3}' .SRCINFO)
release="$work/src/pleb-v$version-$(uname -m)-unknown-linux-gnu"
prefix="$work/stage/usr"
bin="$prefix/bin/pleb"
test "$(readlink "$bin")" = ../lib/pleb/pleb
cmp "$release/bin/pleb" "$bin"
cmp "$release/bin/libcronet.so" "$prefix/lib/pleb/libcronet.so"
for file in LICENSE THIRD_PARTY_NOTICES.md; do
    cmp "$release/$file" "$prefix/share/licenses/pleb-bin/$file"
done

export PLEB_HOME="$work" PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1 PLEB_NO_DAEMON=1
"$bin" status --json | python3 -c '
import json, sys
status = json.load(sys.stdin)
if status["version"] != sys.argv[1] or not status["cronet_enabled"]:
    sys.exit("Expected the pinned pleb release with Cronet enabled")
' "$version"
"$bin" skill print | cmp - "$prefix/share/pleb/skills/pleb/SKILL.md"
"$bin" extract "$repo/tests/fixtures/fuzz_regressions/fuzz_pdf_worker/minimal_two_page.pdf" \
    | grep -F 'Seed page two.'
python3 -B -S -O "$repo/scripts/check-contract-examples.py" --pleb-bin "$bin"
echo "pleb-bin $version package checks passed"
