"""Add SREP08 public dossiers and full visible output capture to a fresh isolated run."""
import argparse
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("run")
parser.add_argument("--holdout", action="store_true")
args = parser.parse_args()
if not re.fullmatch(r"[a-zA-Z0-9_-]{1,32}", args.run):
    parser.error("invalid run ID")
root = Path("/tmp/pe-" + args.run)
data = json.loads(Path(__file__).with_name("dossiers.json").read_text())
questions = dict(sum(data.values(), []))
for role, tasks in data.items():
    if role == "holdout" and not args.holdout:
        continue
    for key, question in tasks:
        if role.startswith("control"):
            question = questions[question]
        (root / "dossiers" / key).write_text(question + "\n")

for name in ("pleb", "mcp-call"):
    app = root / "bin" / name
    original = app.with_suffix(".real")
    if original.exists():
        raise ValueError("Already prepared")
    app.rename(original)
    app.write_text('''#!/usr/bin/env bash
set -eu
umask 077
here="$(dirname "$0")"
[[ "$PLEB_TRACE_WORKER" =~ ^(fielda|fieldb|control|holdout)$ ]] || exit 2
[[ "$PLEB_TRACE_TASK" =~ ^([A-J][1-4]|guide)$ ]] || exit 2
prefix="$here/../captures/$PLEB_TRACE_WORKER-$PLEB_TRACE_TASK-$$"
exec "$0.real" "$@" > >(tee "$prefix.out") 2> >(tee "$prefix.err" >&2)
''')
    app.chmod(0o700)
