#!/usr/bin/env python3
"""Check that a page cannot send pleb to this computer or its network by name.

It needs a public site whose pages name local services, so it builds a small internet inside
Linux network namespaces and changes /etc/hosts. Run it as root in a throwaway container:

    test-page-destinations.py PLEB... [--renderer PLEB_RENDERER]
"""

import argparse
import http.server
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import threading
import time

# Name, address, and the network namespace that serves it.
HOSTS = {
    "site.example": ("93.184.216.34", "outside"),
    "other.example": ("93.184.216.35", "outside"),
    "wiki.corp.example": ("10.88.0.5", "outside"),
    "files.corp.example": ("10.88.0.6", "outside"),
    "inner.example": ("127.0.0.1", "inside"),
    "inner.site.example": ("127.0.0.1", "inside"),
    "inner.corp.example": ("127.0.0.1", "inside"),
}
OUTSIDE = ["nsenter", "--net=/run/netns/outside"]
FILLER = "Ordinary words that make this page long enough to be read as a page. " * 12


def page(head, body=""):
    text = f"<!doctype html><html><head><title>Start</title>{head}</head><body><main>"
    return f"{text}<h1>Start</h1><p>{FILLER}</p>{body}</main></body></html>"


def serve(log):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            host = self.headers.get("Host", "")
            with open(log, "a") as out:
                out.write(f"{host} {self.path}\n")
            kind, _, to = self.path.strip("/").partition("/")
            target = f"http://{to}/end"
            extra = {}
            status, body = 200, page("", "<p>The end of the chain.</p>")
            if kind == "redirect":
                status, body, extra = 302, "", {"Location": target}
            elif kind == "refresh":
                body = f'<meta http-equiv="refresh" content="0;url={target}"><title>x</title>'
            elif kind == "alternate":
                body, extra = page(""), {"Link": f'<{target}>; rel="alternate"; type="text/markdown"'}
            elif kind == "image":
                body = page("", f'<img src="http://{to}/end.png" alt="A diagram of it">')
            elif kind == "script":
                body = f"<title>x</title><script>location.href='{target}'</script>"
            elif kind == "frame":
                body = page("", f'<iframe src="{target}"></iframe><img src="http://{to}/p.png">')
            elif kind == "robots.txt":
                status, body = 404, ""
            data = body.encode()
            self.send_response(status)
            for name, value in extra.items():
                self.send_header(name, value)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_):
            pass

    http.server.ThreadingHTTPServer(("0.0.0.0", 80), Handler).serve_forever()


def build_network():
    def ip(*args):
        # `ip -n` would also mount /sys, which a rootless container may not do.
        prefix = OUTSIDE if args[:2] == ("-n", "outside") else []
        subprocess.run([*prefix, "ip", *(args[2:] if prefix else args)], check=True)

    ip("netns", "add", "outside")
    ip("link", "add", "near", "type", "veth", "peer", "name", "far", "netns", "outside")
    ip("addr", "add", "10.77.0.1/30", "dev", "near")
    ip("link", "set", "near", "up")
    ip("link", "set", "lo", "up")
    ip("-n", "outside", "addr", "add", "10.77.0.2/30", "dev", "far")
    ip("-n", "outside", "link", "set", "far", "up")
    ip("-n", "outside", "link", "set", "lo", "up")
    for address, where in HOSTS.values():
        if where == "outside":
            ip("-n", "outside", "addr", "add", f"{address}/32", "dev", "lo")
    ip("route", "replace", "default", "via", "10.77.0.2")
    with open("/etc/hosts", "a") as hosts:
        for name, (address, _) in HOSTS.items():
            hosts.write(f"{address} {name}\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pleb", nargs="*")
    parser.add_argument("--renderer")
    parser.add_argument("--serve", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.serve:
        serve(args.serve)
    build_network()
    work = pathlib.Path(tempfile.mkdtemp(prefix="pd", dir="/tmp"))
    work.chmod(0o755)
    log = work / "requests"
    me = [sys.executable, os.path.abspath(__file__), "--serve", str(log)]
    servers = [
        subprocess.Popen(me),
        subprocess.Popen([*OUTSIDE, *me]),
    ]
    time.sleep(1.5)
    failures = 0
    # Chromium's sandbox does not start for root.
    as_user = {"user": "nobody", "group": "nobody", "extra_groups": [], "cwd": "/"}

    def run(label, command, start, to, reaches, env):
        nonlocal failures
        log.write_text("")
        done = subprocess.run(
            command, capture_output=True, text=True, env=env, timeout=90, **as_user
        )
        seen = log.read_text().split("\n")
        started = any(line.startswith(f"{start} ") for line in seen)
        reached = any(line.startswith(f"{to} ") for line in seen)
        ok = started and reached == reaches
        failures += not ok
        word = "reached" if reached else "not reached"
        print(f"{'ok  ' if ok else 'FAIL'} {label}: {start} to {to}: {word}")
        if not ok:
            print("    ", done.returncode, (done.stderr or done.stdout)[-300:], seen)

    routes = [
        ("site.example", "other.example", True),
        ("site.example", "inner.example", False),
        ("site.example", "files.corp.example", False),
        ("wiki.corp.example", "files.corp.example", True),
        ("wiki.corp.example", "inner.corp.example", False),
    ]
    modes = [(binary, ["--no-daemon"]) for binary in args.pleb]
    modes += [(binary, []) for binary in args.pleb[:1]]
    for number, (binary, flags) in enumerate(modes):
        home = work / f"h{number}"
        home.mkdir(mode=0o700)
        shutil.chown(home, "nobody", "nobody")
        env = {**os.environ, "HOME": str(home), "PLEB_HOME": str(home / "state")}
        if args.renderer:
            env["PLEB_CEF_RENDERER"] = args.renderer
        name = f"{binary} {' '.join(flags) or 'daemon'}"

        def fetch(kind, start, to, reaches, *more):
            command = [binary, "fetch", f"http://{start}/{kind}/{to}", "--json", "--no-cache"]
            command += [*flags, "--timeout", "20", *more]
            run(f"{name} {kind}", command, start, to, reaches, env)

        for start, to, reaches in routes:
            fetch("redirect", start, to, reaches)
            fetch("redirect", start, to, reaches, "--robots", "respect")
            fetch("refresh", start, to, reaches)
            fetch("refresh", start, to, reaches, "--robots", "respect")
        fetch("alternate", "site.example", "inner.site.example", False)
        fetch("alternate", "site.example", "inner.site.example", False, "--robots", "respect")
        fetch("image", "site.example", "inner.example", False, "--resources", "all")
        fetch("image", "site.example", "other.example", True, "--resources", "all")
        if args.renderer:
            for start, to, reaches in routes:
                for kind in ("redirect", "script", "frame"):
                    fetch(kind, start, to, reaches, "--render", "cef")
        subprocess.run([binary, "daemon", "stop"], env=env, capture_output=True, **as_user)
    for server in servers:
        server.kill()
    print(f"{failures} failed")
    sys.exit(failures > 0)


if __name__ == "__main__":
    main()
