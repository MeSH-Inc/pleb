# /// script
# requires-python = ">=3.11"
# dependencies = ["trafilatura==2.4.0"]
# ///
"""Pair ordinary HTTP reads with pleb on the same loopback pages and a private Chromium."""
import argparse
from collections import Counter
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import shutil
import subprocess
import threading
import time
import urllib.error
import urllib.request

from evaluate import (ROOT_DIR, TASKS_PATH, count_evidence_hits, isolated, item_evidence,
                      run_identity, run_pleb)

CORPUS = ROOT_DIR.parents[1] / "tests/corpus"


@dataclass(frozen=True)
class Case:
    name: str
    html: bytes
    expected: str
    evidence: tuple[str, ...] = ()
    status: int = 200
    forbidden: tuple[str, ...] = ()


def panel():
    def body(name):
        # The fixture metadata contains the answer key. Never serve it.
        return (CORPUS / (name + ".html")).read_bytes().split(b"\n", 1)[1]

    spa, = json.loads(TASKS_PATH.read_text())["spa_tasks"]
    report = body("frontier_busy_main_report")
    return [
        Case("existing_spa", (ROOT_DIR / spa["fixture"]).read_bytes(), "browser",
             tuple(spa["required_evidence"]), forbidden=tuple(spa["forbidden_substrings"])),
        Case("monthly_table", report, "browser", ("North", "4721")),
        Case("selected_tab", body("frontier_busy_tab_report"), "browser",
             ("At most 8192 rows", "Quoted fields may contain newlines")),
        Case("stalled", report.split(b"<script>")[0] + b"<script>void 0</script>", "incomplete"),
        Case("metadata", body("frontier_static_metadata_table"), "static", ("Saver", "EUR 12.80")),
        Case("streamed", body("frontier_react_streaming_ssr"), "static",
             ("The audit confirmed that all reserve accounts were reconciled across both entities",
              "Following legal advice delayed the public postmortem")),
        Case("pricing", body("frontier_render_nextjs_stream_and_icons"), "static",
             ("Start for free", "Monthly quota", "Mobile guide"),
             forbidden=("Unclaimed stream", "Invoices arrive")),
        Case("code", body("frontier_canary_bare_pre_highlight"), "static",
             ("import { useState } from 'ui-core';", "const [n, setN] = useState(0);", "return n + 1;")),
        Case("hidden_panel", b'<main><h1>Delivery</h1><p>Pickup closes at 18:00.</p>'
             b'<div hidden><div role="tabpanel" aria-busy="true">Wait</div></div></main>'
             b'<script>void 0</script>', "static", ("Pickup closes at 18:00",)),
        Case("sign_in", body("frontier_login_wall_no_redirect"), "login_wall"),
        Case("sign_in_with_root", body("frontier_login_before_shell"), "login_wall"),
        Case("cookies", body("frontier_cookie_wall_http200"), "cookie_wall"),
        Case("challenge_200", body("frontier_http200_human_challenge"), "challenge"),
        Case("challenge_403", body("ratchet_challenge_403"), "challenge", status=403),
    ]


@contextmanager
def origin(cases):
    routes = {"/" + c.name: c for c in cases}
    hits = Counter()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            case = routes.get(self.path)
            if case is None:
                self.send_error(404)
                return
            hits[case.name] += 1
            self.send_response(case.status)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(case.html)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", hits
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def browser(executable):
    with isolated() as profile:
        args = [executable, "--headless=new", "--user-data-dir=" + profile,
                "--no-first-run", "--disable-background-networking", "--disable-sync",
                "--remote-debugging-port=0", "about:blank"]
        proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            port_file = Path(profile) / "DevToolsActivePort"
            for _ in range(100):
                if port_file.exists():
                    port, path = port_file.read_text().splitlines()[:2]
                    yield f"ws://127.0.0.1:{port}{path}"
                    return
                if proc.poll() is not None:
                    break
                time.sleep(.1)
            raise RuntimeError("private browser did not start")
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def evidence(case, text):
    return (bool(case.evidence) and count_evidence_hits(text, case.evidence) == len(case.evidence)
            and not count_evidence_hits(text, case.forbidden))


def ordinary(case, url):
    import trafilatura
    # A separate reader, with no JavaScript or access to the answer key.
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=5) as r:
            raw = r.read()
    except urllib.error.HTTPError as error:
        if error.code != case.status:
            raise
        raw = error.read()
    if raw != case.html:
        raise ValueError("ordinary reader received different bytes")
    text = trafilatura.extract(raw, output_format="markdown", include_tables=True,
                               include_links=True, favor_recall=True) or ""
    return evidence(case, text)


def grade(case, url, rc, item, reads, auto):
    expected = case.expected
    if expected == "browser" and not auto:
        expected = "incomplete"
    render = auto and case.expected in ("browser", "incomplete")
    strategy = item.get("strategy")
    complete = rc == 0 and item.get("content_outcome") == "complete"
    digest = item.get("acquired_sha256") or ""
    original = hashlib.sha256(case.html).hexdigest()
    valid_hash = len(digest) == 64 and all(c in "0123456789abcdef" for c in digest)
    identity = (item.get("url") == url and item.get("final_url") == url
                and item.get("status_code") == case.status and valid_hash
                and (render or digest == original))
    verified = (complete and identity and evidence(case, item_evidence(item))
                and (expected != "browser" or digest != original))
    if expected in ("static", "browser", "incomplete"):
        outcome = (rc == 0 and item.get("content_outcome") == "incomplete_shell"
                   and bool(item.get("warning"))) if expected == "incomplete" else verified
        ok = (identity and outcome and strategy == ("cdp" if render else "cronet")
              and item.get("escalated") == render)
    elif expected == "challenge":
        ok = (rc == 2 and item.get("kind") == "challenge"
              and item.get("block_reason") in ("bot_challenge", "cloudflare_challenge"))
    else:
        ok = rc == 2 and item.get("block_reason") == expected
    return dict(passed=ok and reads == 1 + int(render), verified=verified,
                false_usable=complete and not verified, unexpected_render=not render and reads > 1,
                reads=reads, strategy=strategy, outcome=item.get("content_outcome", item.get("kind")),
                reason=item.get("block_reason"), acquired_sha256=digest, source_sha256=original,
                url=url, representation_url=item.get("representation_url", item.get("final_url")))


def recovery_identity(binary):
    identity = run_identity(binary)
    contract = hashlib.sha256(Path(__file__).read_bytes())
    contract.update(identity["contract_sha256"].encode())
    for case in panel():
        contract.update(case.name.encode())
        contract.update(hashlib.sha256(case.html).digest())
    identity["contract_sha256"] = contract.hexdigest()
    return identity


def run(binary, chrome):
    identity = recovery_identity(binary)
    cases = panel()
    if len({case.name for case in cases}) != len(cases):
        raise ValueError("duplicate recovery case")
    rows = []
    with origin(cases) as (base, hits), browser(chrome) as endpoint:
        for case in cases:
            url = base + "/" + case.name
            before = ordinary(case, url)
            for auto in (False, True):
                previous = hits[case.name]
                args = ["--prefer-cdp", "--cdp-url", endpoint] if auto else ["--render", "cronet"]
                with isolated() as home:
                    rc, item, _, ms = run_pleb(binary, home, url, ["--no-cache", *args])
                row = grade(case, url, rc, item, hits[case.name] - previous, auto)
                rows.append(dict(case=case.name, mode="auto" if auto else "network",
                                 expected=case.expected, ordinary_verified=before,
                                 elapsed_ms=round(ms, 1), **row))
    if recovery_identity(binary) != identity:
        raise ValueError("binary or benchmark inputs changed")
    opportunities = [r for r in rows if r["mode"] == "auto" and not r["ordinary_verified"]
                     and r["expected"] in ("static", "browser")]
    recovered = [r for r in opportunities if r["verified"]]
    times = sorted(r["elapsed_ms"] for r in recovered)
    return dict(**identity, checks=len(rows), passed=sum(r["passed"] for r in rows),
                opportunities=len(opportunities), recovered=len(recovered),
                recovered_by_strategy=dict(Counter(r["strategy"] for r in recovered)),
                p95_recovery_ms=times[math.ceil(.95 * len(times)) - 1] if times else None,
                false_usable=sum(r["false_usable"] for r in rows),
                unexpected_renders=sum(r["unexpected_render"] for r in rows), rows=rows)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--pleb-bin", required=True)
    cli.add_argument("--chrome", default=shutil.which("chromium") or shutil.which("google-chrome")
                     or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    args = cli.parse_args()
    report = run(args.pleb_bin, args.chrome)
    print(json.dumps(report, indent=2))
    raise SystemExit(report["passed"] != report["checks"])
