#!/usr/bin/env bash
# Hermetic Buildkite qualification script for macOS arm64, Linux x86_64, and Linux aarch64.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

TARGET=""
USE_CONTAINER=0
CONTAINER_IMAGE="${PLEB_LINUX_BUILDER_IMAGE:-}"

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
        --container-image)
            CONTAINER_IMAGE="$2"
            USE_CONTAINER=1
            shift 2
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

# Scrub ambient credentials/overrides so qualification runs hermetically.
# Also unset PLEB_RELEASE_RPATH from Containerfile.linux-release so dev test binaries
# retain the checkout libcronet.so rpath (package-release.sh sets PLEB_RELEASE_RPATH=1 explicitly).
unset BRAVE_API_KEY TAVILY_API_KEY SERPER_API_KEY EXA_API_KEY FIRECRAWL_API_KEY SEARXNG_URL \
      PLEB_CREDENTIALS PLEB_PROXY PLEB_CDP_URL \
      PLEB_WEB_BOT_AUTH_JWK PLEB_WEB_BOT_AUTH_AGENT \
      PLEB_CDP_ACCESS_CLIENT_ID PLEB_CDP_ACCESS_CLIENT_SECRET PLEB_CDP_ACCESS_HOST \
      PLEB_RELEASE_RPATH || true

if [[ "${PLEB_RUN_LIVE_CEF:-0}" != "1" ]]; then
    unset PLEB_CEF_RENDERER || true
fi

export PLEB_NO_HOME_CEF=1
export PLEB_NO_KEYCHAIN=1
export PLEB_REQUIRE_SANITIZERS="${PLEB_REQUIRE_SANITIZERS:-1}"

if [[ "$USE_CONTAINER" -eq 1 ]]; then
    if command -v podman >/dev/null 2>&1; then
        ENGINE="podman"
        MOUNT_OPT=":Z"
    elif command -v docker >/dev/null 2>&1; then
        ENGINE="docker"
        MOUNT_OPT=""
    else
        echo "Error: --container requires podman or docker." >&2
        exit 1
    fi

    if [[ -z "$CONTAINER_IMAGE" ]]; then
        CONTAINER_IMAGE="pleb-linux-release:almalinux9"
        echo "--- :docker: Building pinned AlmaLinux 9 builder (${CONTAINER_IMAGE})"
        "$ENGINE" build \
            -f "${REPO_ROOT}/packaging/containers/Containerfile.linux-release" \
            -t "$CONTAINER_IMAGE" \
            "$REPO_ROOT"
    fi

    exec "$ENGINE" run --rm \
        -e CARGO_TARGET_DIR=/tmp/pleb-ci-target \
        -e PLEB_MSRV="${PLEB_MSRV:-1.92.0}" \
        -e PLEB_RUN_LIVE_CEF="${PLEB_RUN_LIVE_CEF:-0}" \
        -e PLEB_REQUIRE_SANITIZERS="${PLEB_REQUIRE_SANITIZERS:-1}" \
        -v "${REPO_ROOT}:/src${MOUNT_OPT}" \
        -w /src \
        "$CONTAINER_IMAGE" \
        bash /src/.buildkite/scripts/ci-verify.sh --target "$TARGET"
fi

cd "$REPO_ROOT"

if [[ "${PLEB_RUN_LIVE_CEF:-0}" == "1" ]]; then
    if [[ -z "${PLEB_CEF_RENDERER:-}" || ! -x "${PLEB_CEF_RENDERER}" ]]; then
        echo "Error: PLEB_RUN_LIVE_CEF=1 requires PLEB_CEF_RENDERER to point to an executable staged renderer binary." >&2
        exit 1
    fi
fi

# A real renderer would take precedence over per-test stubs and turn
# unavailable-renderer controls into live acquisitions.
live_renderer="${PLEB_CEF_RENDERER:-}"
unset PLEB_CEF_RENDERER
WORK_TMP="$(mktemp -d "${TMPDIR:-/tmp}/pleb-ci-XXXXXX")"
chmod 700 "$WORK_TMP"
export PLEB_HOME="/tmp/pleb-t-$$-1"
mkdir -m 700 "$PLEB_HOME" || { rmdir "$WORK_TMP"; exit 1; }
cleanup() {
    rm -rf "$WORK_TMP" "$PLEB_HOME"
}
trap cleanup EXIT
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${WORK_TMP}/target}"

echo "--- :info: Host and toolchain inventory (${TARGET:-native})"
uname -a
rustc --version
cargo --version

echo "--- :test_tube: Offline evaluation contract tests"
python3 -B -m unittest discover -s bench/task_eval
python3 -B -m unittest discover -s bench/webmainbench
python3 -B -S -O -m unittest \
  bench.test_eval_contract bench.test_scorecard bench.test_offline_qualification \
  bench.eval_e1.test_e1 bench.structural.test_e2 bench.structural.test_relationship_study \
  bench.eval_e3.test_e3 bench.eval_e4.test_e4 bench.eval_e5.test_e5 \
  bench.eval_e6.test_e6 bench.eval_e7.test_e7 bench.test_release_qualification \
  bench.test_fuzz_witnesses bench.test_mcp_guidance bench.test_search_allocation
python3 -B -O -S scripts/generate-destination-policy.py --check

echo "--- :mag: Download and verify pinned Cronet archive"
case "$(uname -s)" in
    Darwin) bash scripts/download-cronet-macos.sh ;;
    Linux)  bash scripts/download-cronet-linux.sh ;;
    *)      echo "Unsupported OS: $(uname -s)" >&2; exit 1 ;;
esac

echo "--- :broom: Formatting, rustdoc, clippy, and supply-chain gates"
cargo fmt --check
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --features cronet --locked
cargo clippy --all-targets --locked -- -D warnings
cargo clippy --all-targets --features cronet --locked -- -D warnings
if ! command -v cargo-deny >/dev/null 2>&1; then
    echo "Error: cargo-deny is required for supply-chain verification but was not found in PATH." >&2
    exit 1
fi
cargo deny check
python3 scripts/generate-crate-notices.py --check
python3 scripts/generate-sbom.py --output "${WORK_TMP}/pleb.sbom.json"

echo "--- :test_tube: Default pure-Rust HTTP/1.1 test suite"
cargo test --locked

echo "--- :test_tube: Cronet-enabled test suite + corpus ratchet"
CRONET_TEST_LOG="${WORK_TMP}/cronet-tests.log"
cargo test --features cronet --locked | tee "$CRONET_TEST_LOG"
python3 -c '
import re, sys
text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
required = {
    "corpus_evaluation_scorecard": r"^test corpus_evaluation_scorecard \.\.\. ok$",
    "wave2_silent_losses": r"^test (?:metamorphic::)?wave2_silent_losses \.\.\. ok$",
}
missing = [name for name, pat in required.items() if not re.search(pat, text, flags=re.MULTILINE)]
if missing:
    sys.exit("missing passing Cronet corpus ratchet test(s): " + ", ".join(missing))
if re.search(r"^test result:\s+FAILED\.", text, flags=re.MULTILINE):
    sys.exit("Cronet test suite reported a failing test binary")
summaries = re.findall(r"^test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;", text, flags=re.MULTILINE)
if not summaries or any(int(failed) != 0 for _, failed in summaries):
    sys.exit("missing or failing cargo test summary in Cronet suite")
' "$CRONET_TEST_LOG"

echo "--- :test_tube: Versioned CLI and MCP examples"
python3 -B -S -O scripts/check-contract-examples.py --pleb-bin "$CARGO_TARGET_DIR/debug/pleb"

if [[ "${PLEB_RUN_LIVE_CEF:-0}" == "1" ]]; then
    echo "--- :test_tube: Live CEF protocol & egress-v1 tests (--ignored)"
    LIVE_CEF_LOG="${WORK_TMP}/live-cef.log"
    PLEB_CEF_RENDERER="$live_renderer" cargo test --features cronet --locked --test cef_protocol_tests -- --ignored --test-threads=1 | tee "$LIVE_CEF_LOG"
    LIVE_CEF_PASSED="$(python3 -c '
import re, sys
text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
matches = re.findall(r"^test result:\s+ok\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;", text, flags=re.MULTILINE)
if not matches:
    sys.exit("missing cargo test summary for live CEF suite")
passed, failed, ignored = map(int, matches[-1])
if failed != 0 or ignored != 0 or passed < 5:
    sys.exit(f"unexpected live CEF result: passed={passed} failed={failed} ignored={ignored} (expected >= 5 passed, 0 failed, 0 ignored)")
print(passed)
' "$LIVE_CEF_LOG")"
    echo "Live CEF suite passed ${LIVE_CEF_PASSED} ignored test(s)."
fi

MSRV_TOOLCHAIN="${PLEB_MSRV:-1.92.0}"
if ! command -v rustup >/dev/null 2>&1; then
    echo "Error: rustup is required for MSRV (${MSRV_TOOLCHAIN}) verification but was not found in PATH." >&2
    exit 1
fi
if ! rustup toolchain list | grep -q "^${MSRV_TOOLCHAIN}"; then
    echo "Error: Rust MSRV toolchain '${MSRV_TOOLCHAIN}' is required but not installed." >&2
    exit 1
fi
echo "--- :rust: MSRV (${MSRV_TOOLCHAIN}) check (default + cronet)"
cargo "+${MSRV_TOOLCHAIN}" check --all-targets --locked
cargo "+${MSRV_TOOLCHAIN}" check --all-targets --features cronet --locked

echo "--- :white_check_mark: Qualification passed for ${TARGET:-native}"
