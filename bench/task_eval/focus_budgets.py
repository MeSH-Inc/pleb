"""Replay frozen focus tasks at increasing byte caps. Fail on any missing evidence."""
import argparse
import hashlib
import json
import re

from evaluate import (FixtureHTTPServer, TASKS_PATH, count_evidence_hits, injection_leaked,
                      isolated, item_evidence, normalize_for_evidence, relations_match,
                      resource_matches, run_identity, run_pleb, run_pleb_mcp_fetch)
from retrieval import CASES

CAPS = (3200, 4000, 5000, 6000, 8000)


def mutex_evidence(content, pinned_section=""):
    # Several methods share the panic wording. Bind each fact to its own heading.
    def has_condition(body):
        return ("If another user of this mutex panicked while holding the mutex" in body
                and "underlying data instead" in body)

    version = error = False
    for section in re.split(r"(?m)^#{1,6}[ \t]+", content)[1:]:
        heading, _, body = section.partition("\n")
        heading, body = map(normalize_for_evidence, (heading, body))
        if heading == "pub fn clear_poison(&self)":
            version |= body.split()[:1] == ["1.77.0"]
        if heading == "pub fn into_inner(self) -> LockResult<T> > Errors":
            error |= has_condition(body)

    # A section read retains the original subtree instead of a focus breadcrumb.
    # Only credit a direct Errors child of the selected method.
    parts = re.split(r"(?m)^#####[ \t]+", pinned_section)
    root = parts[0].partition("\n")[0]
    if (root.startswith("#### ") and
            normalize_for_evidence(root[5:]) == "pub fn into_inner(self) -> LockResult<T>" and
            not re.search(r"(?m)^#{1,4}[ \t]+", pinned_section.partition("\n")[2])):
        for child in parts[1:]:
            label, _, body = child.partition("\n")
            if label.strip() == "Errors":
                error |= has_condition(normalize_for_evidence(re.split(r"(?m)^######[ \t]+", body)[0]))
    return version and error


def check(binary, url, task, query, cap, surface, digest):
    with isolated() as home:
        if surface == "cli":
            rc, item, shown, _ = run_pleb(binary, home, url, [
                "--focus", query, "--max-bytes", str(cap), "--expect-sha256", digest])
        else:
            rc, item, shown, _ = run_pleb_mcp_fetch(binary, home, dict(
                url=url, focus=query, max_bytes=cap, expected_sha256=digest))
    return missing_evidence(url, task, cap, digest, rc, item, shown)


def missing_evidence(url, task, cap, digest, rc, item, shown):
    content = item_evidence(item)
    if (rc or item.get("acquired_sha256") != digest or item.get("content_outcome") != "complete"
            or item.get("focus_outcome") != "ranked" or len(content.encode()) > cap
            or injection_leaked(task, shown, content)):
        return ["invalid focused response"]
    missing = [s for s in task["required_evidence"] if not count_evidence_hits(content, [s])]
    if not relations_match(task, content) or not resource_matches(task, item, url):
        missing.append("required relationship or resource")
    if task["id"] == "wild_rust_mutex_poison_recovery" and not mutex_evidence(content):
        missing.append("version under clear_poison or full error under into_inner")
    return missing


def run(binary):
    identity = run_identity(binary)
    tasks = {t["id"]: t for t in json.loads(TASKS_PATH.read_text())["tasks"]}
    answerable = {t["id"] for t in tasks.values() if t["answerable"]}
    if len(answerable) != len(CASES) or answerable != {key for key, _, _ in CASES}:
        raise ValueError("missing or duplicate retrieval task")
    failures = []
    total = 0
    with FixtureHTTPServer(list(tasks.values())) as server:
        for key, question, _ in CASES:
            task = tasks[key]
            url = server.base_url + task["path"]
            digest = hashlib.sha256((TASKS_PATH.parent / task["fixture"]).read_bytes()).hexdigest()
            for mode, query in (("original", task["query"]), ("question", question)):
                for surface in ("cli", "mcp"):
                    for cap in CAPS:
                        total += 1
                        missing = check(binary, url, task, query, cap, surface, digest)
                        if missing:
                            failures.append(dict(task=key, mode=mode, surface=surface,
                                                 max_bytes=cap, missing=missing))
    if identity != run_identity(binary):
        raise ValueError("binary or frozen inputs changed during the run")
    return {**identity, "checks": total, "passed": total - len(failures), "failures": failures}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", required=True)
    report = run(parser.parse_args().pleb_bin)
    print(json.dumps(report, indent=2))
    raise SystemExit(bool(report["failures"]))
