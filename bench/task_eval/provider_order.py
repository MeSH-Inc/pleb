"""Stress publisher coverage when a provider reverses an otherwise identical payload."""
import argparse
import hashlib
import json

import discovery
from evaluate import FixtureHTTPServer, TokenCounter, normalize_for_evidence
from journeys import HOLDOUT, Journey
import mcp_density


def check_sources(server, case, pages, expected):
    for page, hit in zip(pages, expected, strict=True):
        url = hit["url"]
        path = url.removeprefix(server.base_url)
        digest = hashlib.sha256(server.routes[path]["body"]).hexdigest()
        if not (page["url"] == page.get("final_url", url) == url
                and page["acquired_sha256"] == digest and page["content_outcome"] == "complete"
                and case.passage in normalize_for_evidence(page["content"])):
            raise ValueError(f"{case.name}: lost attribution or passage")
    return any(discovery.supported_page(page, case, server) for page in pages)


def replay(driver):
    counter = TokenCounter()
    with FixtureHTTPServer([]) as server, mcp_density.driver(driver, searxng_url=server.base_url) as call:
        for case in (*discovery.CASES, *HOLDOUT):
            discovery.install_routes(server, case, False)
            result = next(v for k, v in server.routes.items() if k.startswith("/search?"))
            hits = json.loads(result["body"])["results"]
            for reverse in (False, True):
                ordered = hits[::-1] if reverse else hits
                result["body"] = json.dumps(dict(results=ordered)).encode()
                eligible = [h for h in ordered if not case.scoped or "/manual/" in h["url"]]
                for limit in range(1, len(eligible) + 1):
                    for adaptive in (False, True):
                        j = Journey(server, call, counter)
                        pages = j.search(case.question, case.scoped, limit, adaptive)
                        if case.scoped and "/manual-notes/copy" in server.requests[j.start:]:
                            raise ValueError("read outside publisher scope")
                        # Coverage means the intended source is present. Returning a
                        # copy too is not evidence that one publisher outranks another.
                        found = check_sources(server, case, pages, eligible[:limit])
                        if (case.scoped or limit == len(eligible)) and not found:
                            raise ValueError(f"{case.name}: missed publisher despite sufficient scope")
                        yield j.row("scoped" if case.scoped else "unscoped", case.name, found,
                                    limit=limit, reversed_hits=reverse, adaptive=adaptive)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True)
    print(json.dumps(list(replay(parser.parse_args().driver)), indent=2))
