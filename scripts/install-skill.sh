#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SOURCE_DIR="${REPO_ROOT}/skills/pleb"
CODEX_BASE="${CODEX_HOME:-${HOME}/.codex}"

if [[ ! -f "${SOURCE_DIR}/SKILL.md" ]]; then
    echo "error: canonical skill not found at ${SOURCE_DIR}/SKILL.md" >&2
    exit 1
fi

TARGETS=(
    "${HOME}/.agents/skills/pleb"
    "${HOME}/.gemini/config/skills/pleb"
    "${HOME}/.claude/skills/pleb"
    "${CODEX_BASE}/skills/pleb"
    "${HOME}/.config/opencode/skills/pleb"
)

for dest in "${TARGETS[@]}"; do
    parent="$(dirname "${dest}")"
    mkdir -p "${parent}"
    if [[ -L "${dest}" ]]; then
        rm -f "${dest}"
    elif [[ -e "${dest}" ]]; then
        echo "error: refusing to overwrite non-symlink path ${dest}; remove or move it manually" >&2
        exit 1
    fi
    ln -s "${SOURCE_DIR}" "${dest}"
    echo "linked ${dest} -> ${SOURCE_DIR}"
done

# Retire legacy pre-rename symlinks so no dangling links remain.
LEGACY_SYMLINKS=(
    "${HOME}/.agents/skills/mesh-wick"
    "${HOME}/.gemini/config/skills/mesh-wick"
    "${HOME}/.claude/skills/mesh-wick"
    "${HOME}/.claude/skills/wick"
    "${CODEX_BASE}/skills/mesh-wick"
    "${HOME}/.config/opencode/skills/mesh-wick"
)

for legacy in "${LEGACY_SYMLINKS[@]}"; do
    if [[ -L "${legacy}" ]]; then
        rm -f "${legacy}"
        echo "removed legacy ${legacy}"
    fi
done
