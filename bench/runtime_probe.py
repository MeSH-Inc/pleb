"""Small Unix release-binary probes for docs/93. Run from the repository root."""

import argparse
import csv
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import resource
import sys
import threading
import time
from urllib.parse import urlsplit

if __package__:
    from . import eval_contract as ec
else:
    import eval_contract as ec


def json_input(path, rows, exponents, *, lines=False):
    values = (['{"relay":"closed","reading":1.0e4}'] * exponents
              + ['{"relay":"closed","reading":10000}'] * (rows - exponents - 1)
              + ['{"relay":"ravenwood","reading":20000}'])
    body = "\n".join(values) if lines else "[" + ",".join(values) + "]"
    path.write_text(body, encoding="ascii")


def inputs(state):
    paragraphs = [
        f"Relay {i} supports a current of 185 milliamps at 12 volts. "
        "Confirm the winding temperature before use."
        for i in range(1024)
    ]
    tail = "Checkpoint ravenwood marks the last relay in the series."
    html = ("<main><h1>Circuits</h1><h2>Ratings</h2>"
            + "".join(f"<p>{p}</p>" for p in paragraphs)
            + f"<h2>Appendix</h2><p>{tail}</p></main>").encode()
    (state / "guide.html").write_bytes(html)
    markdown = "\n\n".join(["# Circuits", "## Ratings", *paragraphs, "## Appendix", tail])
    (state / "guide.md").write_text(markdown, encoding="utf-8")
    for name, count in (("integer", 0), ("one", 1), ("many", 8191)):
        json_input(state / f"{name}.json", 8192, count)
    return html


def json_controls(state):
    for name in ("integer", "one", "many"):
        base = ["extract", str(state / f"{name}.json"), "--max-bytes", "2048"]
        yield name, base + ["--find", "ravenwood"], b"ravenwood"
        yield f"fields-{name}", base + ["--fields", "8191.relay"], b"ravenwood"


def http_cases(origin, paths):
    for path in paths:
        fetch = ["fetch", origin + path, "--no-daemon", "--no-cache",
                 "--render", "cronet", "--source", "literal"]
        if path == "/guide.html":
            yield "http-raw", fetch + ["--raw"], b"ravenwood"
        name = "find" if path == "/guide.html" else Path(path).stem
        yield f"http-{name}", fetch + ["--max-bytes", "2048", "--find", "ravenwood"], b"ravenwood"


def cases(state, origin):
    yield "version", ["--version"], b"pleb "
    yield "pdf", ["extract", "tests/fixtures/encrypted_empty_user_password.pdf"], b"185 milliamps"
    cap = ["--max-bytes", "2048"]
    find = ["--find", "ravenwood"]
    for ext in ("md", "html"):
        base = ["extract", str(state / f"guide.{ext}"), *cap]
        yield f"{ext}-cap", base, b"Relay 0"
        yield f"{ext}-find", base + find, b"ravenwood"
        yield f"{ext}-both", base + find + ["--section", "Ratings"], b"ravenwood"
    yield from json_controls(state)
    yield from http_cases(origin, ["/guide.html"])


def measure(binary, args, env, state):
    # Measure one child at a time, including the workers it waits for.
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic_ns()
    proc, rss = ec.run_child([binary, "-q", *args], state=state, data=b"", env=env)
    elapsed_us = (time.monotonic_ns() - start) // 1000
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if proc.returncode or rss is None:
        raise RuntimeError(f"{args}: exit={proc.returncode}, rss={rss}, {proc.stderr!r}")
    cpu_us = round((after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime) * 1e6)
    return proc.stdout, elapsed_us, cpu_us, rss // 1024


STUDIES = {
    "pdf-capture": (
        "pages",
        [("capped", 2), ("capped", 128), ("fits", 2), ("uncapped", 2), ("text", 2)],
        ["requests", "robots", "output_bytes", "next_offset", "output_sha256",
         "projected_bytes", "projected_sha256", "unit_index_sha256", "acquired_sha256"]),
    "grouped-read": (
        "section_paragraphs",
        [("single", 128), ("hit", 128), ("miss", 128), ("hits-2", 128), ("hits-4", 128),
         ("mixed-4", 128), ("hit", 2), ("mixed-4", 2)],
        ["requests", "members", "members_sha256"]),
    "html-capture": (
        "sections",
        [("uncapped", 128), ("hit", 128), ("miss", 128), ("partial", 128),
         ("hydrated", 128), ("miss", 2)],
        ["requests", "output_sha256", "find_sha256", "projected_bytes", "projected_sha256"]),
}


def study_probe(suite, binary, against, state):
    """Run release runtime_study executables, each linked with its own library."""
    size_name, cases, contract = STUDIES[suite]
    counts_workers = suite == "pdf-capture"
    arms = [("baseline", against), ("candidate", binary)]
    args = ["--ignored", "--exact", "runtime_study_arm", "--nocapture"]
    writer = csv.writer(sys.stdout, lineterminator="\n")
    fields = ["starts"] * counts_workers + ["capture_us" if counts_workers else "read_us",
                                            "process_cpu_us", "rss_kib"]
    writer.writerow(["round", "view", size_name, *[f"{arm}_{key}" for arm, _ in arms
                                                   for key in fields], *contract])
    reference, starts = {}, {}
    for turn in range(7):
        for view, size in (cases if turn % 2 else reversed(cases)):
            samples = {}
            for arm, executable in (arms if turn % 2 else reversed(arms)):
                # The warm-up counts real launches via exec. Timed arms run the worker directly.
                with ec.isolated_state_dir() as home:
                    env = ec.pleb_env(home)
                    env["RUNTIME_STUDY_ARM"] = json.dumps(
                        [suite.replace("-", "_"), view, int(not turn), size])
                    out, _, cpu, _ = measure(executable, args, env, state)
                row, = (json.loads(line.split(b"W5_RESULT=", 1)[1])
                        for line in out.splitlines() if b"W5_RESULT=" in line)
                elapsed, rss = row.pop("elapsed_us"), row.pop("rss_kib")
                if counts_workers:
                    count = row.pop("worker_starts")
                    if not turn:
                        starts[arm, view, size] = count
                    if (not turn and not count) or (turn and count is not None):
                        raise RuntimeError("worker counter used in the wrong arm")
                if row != reference.setdefault((view, size), row):
                    raise RuntimeError(f"inconsistent {suite} output for {view}/{size}")
                samples[arm] = [*([starts[arm, view, size]] if counts_workers else []),
                                elapsed, cpu, rss]
            if turn:
                writer.writerow([turn, view, size, *samples["baseline"], *samples["candidate"],
                                 *[row[k] for k in contract]])


def check_output(name, out, marker, html, reference):
    if marker not in out or (name.endswith("-both") and b"Relay 0" not in out):
        raise RuntimeError(f"{name} lost expected content: {out[:300]!r}")
    if name in ("one", "many") and b"1.0e4" not in out:
        raise RuntimeError(f"{name} lost the exponent spelling")
    if name == "http-raw" and out != html:
        raise RuntimeError("raw body changed")
    # These fixtures deliver the same prose across input formats and acquisition paths.
    group = name
    if name.startswith("fields-"):
        group = "fields"
    elif name.startswith(("html-", "md-")) or name == "http-find":
        group = name.split("-")[1]
    digest = hashlib.sha256(out).hexdigest()
    if reference.setdefault(group, digest) != digest:
        raise RuntimeError(f"inconsistent {group} output for {name}")
    return digest


def json_cases(state):
    yield from json_controls(state)
    cap = ["--max-bytes", "2048"]
    for name, rows, count in (("small", 8, 1), ("large", 119000, 1),
                              ("large-dense", 119000, 118999)):
        path = state / f"{name}.json"
        json_input(path, rows, count)
        yield name, ["extract", str(path), *cap, "--find", "ravenwood"], b"ravenwood"
    path = state / "readings.ndjson"
    json_input(path, 8192, 8191, lines=True)
    yield "ndjson", ["extract", str(path), *cap, "--focus", "1.0e4"], b"1.0e4"
    api = state / "openapi.json"
    paths = (f'"/v1/relays/{i}":{{"get":{{"summary":"Inspect relay {i}",'
             '"responses":{"200":{"description":"ready"}}}}' for i in range(16384))
    api.write_text('{"openapi":"3.0.3","info":{"title":"Relay API"},"paths":{'
                   + ",".join(paths) + "}}", encoding="ascii")
    yield "openapi", ["extract", str(api), *cap], b"GET"
    one = ["extract", str(state / "one.json"), *cap]
    yield "exponent", one + ["--find", "1.0e4"], b"1.0e4"
    yield "miss", ["extract", str(state / "small.json"), *cap, "--find", "1.0e+4"], b"certified absent"


def probe(binary, state, against=None, suite="opening"):
    html = inputs(state)
    arms = [("candidate", binary)]
    if against:
        arms.insert(0, ("baseline", against))
    envs = {}
    for arm, _ in arms:
        home = state / arm
        home.mkdir(mode=0o700)
        envs[arm] = ec.pleb_env(home)
    requests = []
    pages = {"/guide.html": html}
    if suite == "http":
        hints = b'<head><meta name="generator" content="Sphinx"><script src="searchindex.js"></script></head>'
        pages["/hints.html"] = hints + html
        pages["/long.html"] = hints + html.replace(b"<main>", b"<main>" + b"<p>Extra coil data.</p>" * 2048)
        pages["/small.html"] = hints + b"<main><h1>Guide</h1><p>Inspect ravenwood relays.</p></main>"

    class Guide(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if self.path not in pages:
                self.send_error(404)
                return
            body = pages[self.path]
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    with HTTPServer(("127.0.0.1", 0), Guide) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            origin = f"http://127.0.0.1:{server.server_port}"
            if suite == "json":
                workloads = list(json_cases(state))
            elif suite == "http":
                workloads = list(http_cases(origin, pages))
            else:
                workloads = list(cases(state, origin))
            reference = {}
            writer = csv.writer(sys.stdout, lineterminator="\n")
            fields = ["wall_us", "cpu_us", "rss_kib"]
            timings = ([f"{arm}_{field}" for arm, _ in arms for field in fields]
                       if against else fields)
            writer.writerow(["round", "case", *timings, "requests", "stdout_bytes", "stdout_sha256"])
            for turn in range(7):  # Warm each arm once, then alternate within a pair.
                order = workloads if turn % 2 else reversed(workloads)
                for name, args, marker in order:
                    samples = {}
                    for arm, executable in (arms if turn % 2 else reversed(arms)):
                        requests.clear()
                        out, wall, cpu, rss = measure(executable, args, envs[arm], state)
                        expected = [urlsplit(args[1]).path] if name.startswith("http-") else []
                        if requests != expected:
                            raise RuntimeError(f"{name} unexpected requests: {requests}")
                        digest = check_output(name, out, marker, html, reference)
                        samples[arm] = [wall, cpu, rss]
                    if turn:
                        values = [v for arm, _ in arms for v in samples[arm]]
                        writer.writerow([turn, name, *values, len(requests), len(out), digest])
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--against", type=Path, help="pair each run with a baseline binary")
    parser.add_argument("--suite", choices=("opening", "json", "http", *STUDIES),
                        default="opening",
                        help=f"{' and '.join(STUDIES)} require two release runtime_study executables")
    args = parser.parse_args()
    if args.suite in STUDIES and not args.against:
        parser.error(f"{args.suite} requires --against")
    with ec.isolated_state_dir() as directory:
        candidate = str(args.binary.resolve(strict=True))
        baseline = str(args.against.resolve(strict=True)) if args.against else None
        if args.suite in STUDIES:
            study_probe(args.suite, candidate, baseline, directory)
        else:
            probe(candidate, directory, baseline, args.suite)
