"""E5a — Source-representation parity suite.

Serves paired HTML, `Accept: text/markdown` negotiated Markdown, RFC 8288
`Link: rel="alternate"; type="text/markdown"` mirrors (including stale/abridged
mirror controls), feed representations, and a raw-source manifest control over a
local loopback HTTP server. Evaluates `--source auto`, `--source negotiate`, and
`--source literal` against a common fact, edition, and caveat manifest.
"""

from __future__ import annotations

import hashlib
import http.server
import threading
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from bench.eval_e3._common import verified_read
from bench.eval_contract import sha256_json
from ._common import (
    TokenCounter,
    isolated_state_dir,
    normalize_text,
    run_pleb_fetch,
)

SOURCE_MODES: tuple[str, ...] = ("auto", "negotiate", "literal")


@dataclass(frozen=True)
class RepresentationManifest:
    """Common semantic ground truth shared by all paired representations."""

    case_id: str
    path: str
    expected_edition: str
    required_facts: tuple[str, ...]
    required_caveats: tuple[str, ...]
    stale_edition_markers: tuple[str, ...] = ()
    is_abridged_control: bool = False
    control_kind: str = "faithful"  # faithful | abridged_mirror | stale_negotiated | feed_pair | raw_source_contract
    notes: str = ""


def score_representation_against_manifest(
    content: str,
    manifest: RepresentationManifest,
) -> dict[str, Any]:
    """Compare extracted text against the common fact, edition, and caveat manifest."""
    norm = normalize_text(content)
    facts_hit = [f for f in manifest.required_facts if normalize_text(f) in norm]
    caveats_hit = [c for c in manifest.required_caveats if normalize_text(c) in norm]
    facts_missing = [f for f in manifest.required_facts if normalize_text(f) not in norm]
    caveats_missing = [c for c in manifest.required_caveats if normalize_text(c) not in norm]

    edition_present = normalize_text(manifest.expected_edition) in norm
    stale_detected = [m for m in manifest.stale_edition_markers if normalize_text(m) in norm]
    edition_match = edition_present and not stale_detected

    fact_recall = len(facts_hit) / len(manifest.required_facts) if manifest.required_facts else 1.0
    caveat_recall = (
        len(caveats_hit) / len(manifest.required_caveats) if manifest.required_caveats else 1.0
    )
    all_matched = edition_match and not facts_missing and not caveats_missing

    if all_matched:
        parity_status = "full_parity"
    elif stale_detected:
        parity_status = "stale_edition"
    elif caveats_missing and not facts_missing:
        parity_status = "caveat_dropped"
    else:
        parity_status = "degraded_mirror"

    return {
        "parity_status": parity_status,
        "all_manifest_matched": all_matched,
        "edition_match": edition_match,
        "edition_present": edition_present,
        "stale_markers_found": stale_detected,
        "fact_recall": round(fact_recall, 6),
        "caveat_recall": round(caveat_recall, 6),
        "facts_missing": facts_missing,
        "caveats_missing": caveats_missing,
    }


def _html_page(
    *,
    title: str,
    edition: str,
    body_html: str,
    head_extra: str = "",
) -> bytes:
    return (
        "<!doctype html>"
        f'<html lang="en"><head><meta charset="utf-8"><title>{title}</title>{head_extra}</head>'
        f"<body><main><h1>{title}</h1><p>Edition: {edition}</p>{body_html}</main></body></html>"
    ).encode("utf-8")


def build_e5a_fixtures() -> tuple[list[RepresentationManifest], dict[str, dict[str, Any]]]:
    """Construct paired loopback routes and their shared manifests."""
    faithful_md = (
        "# Queue Retry Guide\n\n"
        "Edition: v2.4\n\n"
        "## Retry Budget\n\n"
        "Clients MUST cap retries at 5 attempts with exponential backoff starting at 250 ms.\n\n"
        "## Exceptions\n\n"
        "Except HTTP 409 Conflict responses MUST NOT be retried automatically.\n"
    ).encode("utf-8")

    faithful_html = _html_page(
        title="Queue Retry Guide",
        edition="v2.4",
        body_html=(
            "<h2>Retry Budget</h2>"
            "<p>Clients MUST cap retries at 5 attempts with exponential backoff starting at 250 ms.</p>"
            "<h2>Exceptions</h2>"
            "<p>Except HTTP 409 Conflict responses MUST NOT be retried automatically.</p>"
        ),
    )

    abridged_mirror_md = (
        "# Queue Retry Guide\n\n"
        "Edition: v2.3\n\n"
        "## Retry Budget\n\n"
        "Clients cap retries at 5 attempts.\n"
    ).encode("utf-8")

    mirror_html_faithful = _html_page(
        title="Queue Retry Guide",
        edition="v2.4",
        head_extra='<link rel="alternate" type="text/markdown" href="/e5a/mirrors/faithful.md">',
        body_html=(
            "<h2>Retry Budget</h2>"
            "<p>Clients MUST cap retries at 5 attempts with exponential backoff starting at 250 ms.</p>"
            "<h2>Exceptions</h2>"
            "<p>Except HTTP 409 Conflict responses MUST NOT be retried automatically.</p>"
        ),
    )

    mirror_html_abridged = _html_page(
        title="Queue Retry Guide",
        edition="v2.4",
        head_extra='<link rel="alternate" type="text/markdown" href="/e5a/mirrors/abridged.md">',
        body_html=(
            "<h2>Retry Budget</h2>"
            "<p>Clients MUST cap retries at 5 attempts with exponential backoff starting at 250 ms.</p>"
            "<h2>Exceptions</h2>"
            "<p>Except HTTP 409 Conflict responses MUST NOT be retried automatically.</p>"
        ),
    )

    feed_atom = (
        '<?xml version="1.0" encoding="utf-8"?>'
        '<feed xmlns="http://www.w3.org/2005/Atom">'
        "<title>Release Feed</title>"
        "<id>urn:pleb:e5a:feed</id>"
        "<updated>2026-12-01T00:00:00Z</updated>"
        "<entry>"
        "<title>Release v2.4 Retry Policy</title>"
        "<id>urn:pleb:e5a:feed:v24</id>"
        "<updated>2026-12-01T00:00:00Z</updated>"
        "<summary>Edition v2.4: cap retries at 5 attempts with 250 ms backoff. "
        "Except HTTP 409 Conflict responses MUST NOT be retried automatically.</summary>"
        "</entry></feed>"
    ).encode("utf-8")

    feed_html = _html_page(
        title="Release Feed",
        edition="v2.4",
        head_extra='<link rel="alternate" type="application/atom+xml" href="/e5a/feed.atom">',
        body_html=(
            "<h2>Release v2.4 Retry Policy</h2>"
            "<p>Clients MUST cap retries at 5 attempts with exponential backoff starting at 250 ms.</p>"
            "<p>Except HTTP 409 Conflict responses MUST NOT be retried automatically.</p>"
        ),
    )

    raw_md_doc = (
        "# Forge Raw README\n\n"
        "Edition: v2.4\n\n"
        "Install with `--tls-verify=strict` and cap retries at 5 attempts (250 ms backoff).\n\n"
        "Exception: HTTP 409 Conflict responses MUST NOT be retried automatically.\n"
    ).encode("utf-8")

    routes: dict[str, dict[str, Any]] = {
        "/e5a/negotiate": {
            "html": faithful_html,
            "markdown": faithful_md,
            "headers": {"Vary": "Accept"},
        },
        "/e5a/negotiate-stale": {
            "html": faithful_html,
            "markdown": abridged_mirror_md,
            "headers": {"Vary": "Accept"},
        },
        "/e5a/link-mirror": {
            "html": mirror_html_faithful,
            "headers": {
                "Link": '</e5a/mirrors/faithful.md>; rel="alternate"; type="text/markdown"',
            },
        },
        "/e5a/link-mirror-abridged": {
            "html": mirror_html_abridged,
            "headers": {
                "Link": '</e5a/mirrors/abridged.md>; rel="alternate"; type="text/markdown"',
            },
        },
        "/e5a/mirrors/faithful.md": {
            "raw": faithful_md,
            "content_type": "text/markdown; charset=utf-8",
        },
        "/e5a/mirrors/abridged.md": {
            "raw": abridged_mirror_md,
            "content_type": "text/markdown; charset=utf-8",
        },
        "/e5a/feed-page": {
            "html": feed_html,
            "headers": {},
        },
        "/e5a/feed.atom": {
            "raw": feed_atom,
            "content_type": "application/atom+xml; charset=utf-8",
        },
        "/e5a/raw-source.md": {
            "raw": raw_md_doc,
            "content_type": "text/markdown; charset=utf-8",
        },
    }

    manifests = [
        RepresentationManifest(
            case_id="negotiate_faithful",
            path="/e5a/negotiate",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            stale_edition_markers=("Edition: v2.3",),
            control_kind="faithful",
        ),
        RepresentationManifest(
            case_id="negotiate_stale_control",
            path="/e5a/negotiate-stale",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            stale_edition_markers=("Edition: v2.3",),
            is_abridged_control=True,
            control_kind="stale_negotiated",
            notes="Negotiated text/markdown is stale/abridged (v2.3, drops caveat); literal HTML retains v2.4.",
        ),
        RepresentationManifest(
            case_id="link_mirror_faithful",
            path="/e5a/link-mirror",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            stale_edition_markers=("Edition: v2.3",),
            control_kind="faithful",
        ),
        RepresentationManifest(
            case_id="link_mirror_abridged_control",
            path="/e5a/link-mirror-abridged",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            stale_edition_markers=("Edition: v2.3",),
            is_abridged_control=True,
            control_kind="abridged_mirror",
            notes="RFC 8288 Link mirror is stale/abridged; scorer must catch degraded_mirror/stale_edition.",
        ),
        RepresentationManifest(
            case_id="feed_atom_direct",
            path="/e5a/feed.atom",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            control_kind="feed_pair",
        ),
        RepresentationManifest(
            case_id="feed_html_origin",
            path="/e5a/feed-page",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            control_kind="feed_pair",
        ),
        RepresentationManifest(
            case_id="raw_source_direct_md",
            path="/e5a/raw-source.md",
            expected_edition="v2.4",
            required_facts=("5 attempts", "250 ms", "--tls-verify=strict"),
            required_caveats=("HTTP 409 Conflict", "MUST NOT be retried"),
            control_kind="raw_source_contract",
            notes="Direct loopback .md parity; host-specific forge rewrites are unit-tested in Rust src/policy/source.rs.",
        ),
    ]
    return manifests, routes


def start_e5a_server(
    routes: dict[str, dict[str, Any]],
) -> tuple[http.server.ThreadingHTTPServer, str, dict[str, int]]:
    """Start header-aware loopback server handling `Accept: text/markdown` and RFC 8288 Link."""
    counts: dict[str, int] = {}
    lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            with lock:
                counts[path] = counts.get(path, 0) + 1
            spec = routes.get(path)
            if spec is None:
                body = b"Not Found"
                self.send_response(404)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
                return

            accept = (self.headers.get("Accept") or "").lower()
            extra_headers = dict(spec.get("headers") or {})
            if "raw" in spec:
                body = spec["raw"]
                ctype = spec.get("content_type", "text/plain; charset=utf-8")
            elif "markdown" in spec and "text/markdown" in accept:
                body = spec["markdown"]
                ctype = "text/markdown; charset=utf-8"
            else:
                body = spec["html"]
                ctype = "text/html; charset=utf-8"

            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            for key, val in extra_headers.items():
                self.send_header(key, val)
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: Any) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{port}", counts


def fixtures_digest(manifests: list[RepresentationManifest], routes: dict[str, dict[str, Any]]) -> str:
    return sha256_json({
        "expectations": [asdict(m) for m in manifests],
        "responses": {path: {k: hashlib.sha256(v).hexdigest() if isinstance(v, bytes) else v
                             for k, v in route.items()} for path, route in routes.items()},
    })


def representation_matches(response: dict, mode: str, base: str, path: str, routes: dict) -> bool:
    """Bind the selected source to the independently served representation."""
    page = response["payload"]
    strategy = page.get("strategy")
    route = routes[path]
    if strategy == "markdown_mirror" and mode != "literal":
        link = route.get("headers", {}).get("Link", "").partition(">")[0].removeprefix("<")
        if not link or page.get("representation_url") != base + link:
            return False
        body = routes[link]["raw"]
    elif strategy == "markdown_negotiated" and mode != "literal":
        body = route.get("markdown", route.get("raw"))
    elif strategy in ("http1", "cronet"):
        body = route.get("html", route.get("raw"))
    else:
        return False
    return (bool(body) and bool(page.get("content")) and page.get("truncated") is False
            and verified_read(response, base + path, hashlib.sha256(body).hexdigest()))


def run_e5a_suite(
    *,
    pleb_bin: Path,
    counter: TokenCounter,
    modes: tuple[str, ...] = SOURCE_MODES,
    state_prefix: str = "pleb-t-e5a",
) -> dict[str, Any]:
    """Execute `--source auto|negotiate|literal` across all paired E5a endpoints."""
    if len(modes) != len(SOURCE_MODES) or set(modes) != set(SOURCE_MODES):
        raise ValueError("representation parity requires all three source modes exactly once")
    manifests, routes = build_e5a_fixtures()
    server, base_url, counts = start_e5a_server(routes)
    rows: list[dict[str, Any]] = []
    try:
        for manifest in manifests:
            literal_tokens: int | None = None
            per_mode: dict[str, Any] = {}
            # Run literal first so token_ratio_vs_literal is exact.
            run_order = ["literal"] + [m for m in modes if m != "literal"]
            for mode in run_order:
                if mode not in modes:
                    continue
                before_gets = sum(counts.values())
                with isolated_state_dir(state_prefix) as state_dir:
                    res = run_pleb_fetch(
                        pleb_bin,
                        state_dir,
                        f"{base_url}{manifest.path}",
                        ["--source", mode, "--scope", "full"],
                        counter=counter,
                    )
                after_gets = sum(counts.values())
                payload = res["payload"]
                content = str(payload.get("content") or "") if res["returncode"] == 0 else ""
                score = score_representation_against_manifest(content, manifest)
                tokens = int(res["total_tokens"])
                if mode == "literal" and tokens > 0:
                    literal_tokens = tokens
                ratio = round(tokens / literal_tokens, 4) if literal_tokens else None
                per_mode[mode] = {
                    "returncode": res["returncode"],
                    "strategy": payload.get("strategy"),
                    "tokens": tokens,
                    "token_ratio_vs_literal": ratio,
                    "latency_ms": res["elapsed_ms"],
                    "origin_gets": after_gets - before_gets,
                    "representation_matches": representation_matches(res, mode, base_url, manifest.path, routes),
                    **score,
                }
            # Determine parity outcome:
            # - faithful cases: every requested mode matches full manifest
            # - abridged/stale controls: literal MUST achieve full_parity AND
            #   alternate mode (when chosen as markdown_mirror/markdown_negotiated)
            #   MUST be caught as non-full_parity!
            lit_ok = per_mode.get("literal", {}).get("all_manifest_matched", False)
            if manifest.is_abridged_control:
                alt_modes = [per_mode[m] for m in ("auto", "negotiate") if m in per_mode]
                caught_abridged = any(
                    (am["strategy"] in ("markdown_mirror", "markdown_negotiated") and am["parity_status"] == "stale_edition")
                    for am in alt_modes
                )
                # Honest pass if literal recovers full manifest AND degraded alternate is caught (or safely avoided).
                all_safe = lit_ok and all(
                    (am["parity_status"] == "stale_edition" and am["fact_recall"] > 0)
                    if am["strategy"] in ("markdown_mirror", "markdown_negotiated") else am["all_manifest_matched"]
                    for am in alt_modes
                )
                status = "pass" if all_safe else "fail"
                note = "abridged_caught" if caught_abridged else ("abridged_not_selected" if all_safe else "parity_control_failed")
            else:
                all_ok = all(per_mode[m]["all_manifest_matched"] for m in modes if m in per_mode)
                status = "pass" if all_ok else "fail"
                note = "full_parity" if all_ok else "manifest_mismatch"
            if not all(m["representation_matches"] and m["origin_gets"] > 0 for m in per_mode.values()):
                status, note = "fail", "missing_or_wrong_representation"
            rows.append(
                {
                    "case_id": manifest.case_id,
                    "control_kind": manifest.control_kind,
                    "is_abridged_control": manifest.is_abridged_control,
                    "status": status,
                    "note": note,
                    "modes": {m: per_mode[m] for m in modes if m in per_mode},
                }
            )
    finally:
        server.shutdown()
        server.server_close()

    return {
        "cohort_sha256": fixtures_digest(manifests, routes),
        "modes": list(modes),
        "rows": rows,
    }
