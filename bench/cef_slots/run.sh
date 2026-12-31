#!/usr/bin/env bash
# Run from the repository root with the matching installed Linux CEF runtime.
set -euo pipefail
umask 077
ulimit -c 0
export PLEB_NO_HOME_CEF=1 PLEB_NO_KEYCHAIN=1
sdk="$(realpath "${1:?expected the path to the extracted CEF SDK}")"
runtime="$(dirname "$(realpath "${2:?expected the path to pleb-renderer}")")"
shift 2
test -f "$sdk/include/capi/cef_app_capi.h"
test -f "$runtime/libcef.so"
test -x "$runtime/pleb-helper"
scratch="$(mktemp -d /tmp/pleb-cef-slots.XXXXXXXX)"
trap 'rm -rf -- "$scratch"' EXIT
for name in reveal_script shadow_dom; do
    python3 -B -E -S scripts/generate-reveal-header.py "cef/$name.js" "$scratch/$name.h"
done
gcc -O2 -DCEF_API_VERSION=15400 -I"$sdk" -I"$scratch" -I"$PWD/cef" bench/cef_slots/slots.c \
    -o "$scratch/slots" -L"$runtime" -lcef -Wl,-rpath,"$runtime" -pthread
python3 -B -E -S -O -m bench.cef_slots.slots "$scratch/slots" "$runtime" "$@"
