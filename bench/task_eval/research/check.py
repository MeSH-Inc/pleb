"""Offline contract checks. No third-party packages or token budget claims."""
import argparse
from copy import deepcopy
import json
import shutil

from journey import attempt, collect, contract
from score import approved, compare, validate


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def rejected(fn, *args):
    try:
        fn(*args)
    except ValueError:
        return
    raise AssertionError("unexpectedly accepted invalid report")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default="pleb")
    binary = shutil.which(parser.parse_args().pleb_bin)
    if not binary:
        parser.error("missing executable")
    rows = collect(binary, len, 1)
    cold = [dict(attempt(binary, "cli", "conditions", len, cold=True), run=i) for i in range(3)]
    report = dict(contract=contract(), runs=1, rows=rows, cold=cold,
                  encoding="controls", tokenizer="characters", layout={})
    validate(report, len)
    for row in rows + cold:
        require(approved(row, row in cold), (row["task"], row["surface"], row["terminal"]))

    for surface in ("cli", "mcp"):
        by_key = {r["task"]: r for r in rows if r["surface"] == surface}
        healthy = by_key["conditions"]
        for mutation in [dict(citation="invented"), dict(calls=[], tokens=0, bytes=0),
                         dict(url=by_key["issue"]["url"]), dict(passage="09:00"),
                         dict(sha256="0" * 64), dict(terminal="timeout")]:
            require(not approved(dict(healthy, **mutation)), mutation)
        challenge = by_key["challenge"]
        require(not approved(dict(challenge, requests=challenge["requests"] + ["/index"])),
                "retried challenge")
        require(not approved(dict(by_key["dataset"], sha256="0" * 64)), "changed download")
        require(not approved(dict(by_key["api"], blocker=None)), "missing recovery")
        changed = deepcopy(healthy)
        read = changed["calls"][-1]["streams"]
        payload = json.loads(read[0])
        data = payload["result"]["structuredContent"] if surface == "mcp" else payload
        data["integrity"]["blob_verified"] = False
        read[0] = json.dumps(payload)
        require(not approved(changed), "false blob verification")

    rejected(validate, dict(report, cold=[]), len)
    rejected(validate, dict(report, rows=rows[:-1] + [rows[0]]), len)
    rejected(compare, report, dict(report, layout={"path_sha256": "changed"}))
    rejected(compare, report, dict(report, tokenizer="changed"))
    altered = deepcopy(report)
    altered["rows"][0]["tokens"] = 0
    rejected(validate, altered, len)
    print("24 paired journeys and 3 cold starts passed. Corruption controls rejected.")


if __name__ == "__main__":
    main()
