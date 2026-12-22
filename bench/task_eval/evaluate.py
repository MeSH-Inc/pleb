#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "tiktoken>=0.8.0",
#   "trafilatura>=2.0.0",
#   "html2text>=2024.2.26",
#   "rank-bm25>=0.2.2",
#   "beautifulsoup4>=4.12.3",
# ]
# ///
"""Held-out task-level evaluation harness for pleb (external to the production binary).

Evaluates S(B) (evidence-supported task completions within pinned model-visible token budget B),
C_success (model-visible tokens per supported completion), false-usable / usable-rejected
confusion counts, concealed-injection leakage, and wall latency across pleb modes and
external static/BM25 extractors on identical frozen HTML inputs:
  - pleb_clean_full:     unbounded default clean Markdown
  - pleb_article_full:   unbounded article extraction
  - pleb_prefix_budget:  existing --max-bytes prefix truncation at budget B
  - pleb_focus_cli:      compiled `pleb fetch --focus <query> --max-bytes <N>` BM25 section projection
  - pleb_mcp_focus:      focused single-URL `pleb_fetch` over MCP
  - trafilatura_full:    Trafilatura Markdown extraction (favor_recall=True, include_tables=True)
  - html2text_full:      html2text Markdown conversion baseline
  - crawl4ai_bm25_ref:   BM25Okapi chunk-filter reference (Crawl4AI BM25ContentFilter pattern)

Multi-URL stdin batch track (runs offline by default unless `--no-batch`):
  Compares `pleb_batch_clean` vs. `pleb_batch_focus` over `pleb fetch - --jsonl`
  with mixed relevant, distractor, unavailable-evidence, and cloaked-injection URLs.

Optional CEF SPA hydration track (`--cef-track`):
  Verifies static `--render cronet` honest `incomplete_shell` triage vs. local
  `v6-meta` CEF `--render cef` full and `--focus` JS-hydrated recovery.

Optional paired live-URL track (`--live-track` / `--live-only`):
  Compares clean and focused CLI fetches and focused single and batch MCP fetches against direct
  `Accept: text/markdown` HTTP requests (Cloudflare Markdown-for-Agents baseline),
  Jina Reader (`r.jina.ai`, optional `JINA_API_KEY`), and Firecrawl (`/v1/scrape`
  when `FIRECRAWL_API_KEY` is set).

Run with pinned o200k_base tokenization via uv:
  uv run bench/task_eval/evaluate.py --pleb-bin ./target/release/pleb
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import itertools
import json
import math
import os
import re
import selectors
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import Any

ROOT_DIR = Path(__file__).resolve().parent
TASKS_PATH = ROOT_DIR / "tasks.json"
PLEB_STRATEGIES = ("pleb_clean_full", "pleb_article_full", "pleb_prefix_budget",
                   "pleb_focus_cli", "pleb_mcp_focus", "pleb_focus_cli_default",
                   "pleb_mcp_focus_default")
SEQ = itertools.count(1)


@contextmanager
def isolated():
    path = Path(f"/tmp/pleb-t-{os.getpid()}-{next(SEQ)}")
    path.mkdir(mode=0o700)
    try:
        yield str(path)
    finally:
        shutil.rmtree(path)


def run_identity(binary):
    """Regrade both arms after any change to the judge, questions or frozen inputs."""
    digest = hashlib.sha256()
    paths = [TASKS_PATH, ROOT_DIR / "evaluate.py", ROOT_DIR / "retrieval.py"]
    for path in paths + sorted((ROOT_DIR / "fixtures").glob("*.html")):
        digest.update(path.name.encode())
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return {"contract_sha256": digest.hexdigest(),
            "binary_sha256": hashlib.sha256(Path(shutil.which(binary) or binary).read_bytes()).hexdigest()}


class TokenCounter:
    def __init__(self) -> None:
        try:
            import tiktoken  # type: ignore

            self._enc = tiktoken.get_encoding("o200k_base")
            self.name = "tiktoken:o200k_base"
        except Exception:
            self._enc = None
            self.name = "fallback:ceil(utf8_bytes/4)"

    def count(self, text: str) -> int:
        if self._enc is not None:
            return len(self._enc.encode(text, disallowed_special=()))
        return (len(text.encode("utf-8")) + 3) // 4


def tokenize_terms(text: str) -> list[str]:
    return re.findall(r"[a-z0-9][a-z0-9_.:/\-+=]*", text.lower())


def strip_markdown_inline_links(text: str) -> str:
    # Unwrap [label](url "optional title") -> label while preserving image/code text.
    return re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)


def normalize_for_evidence(text: str) -> str:
    unlinked = strip_markdown_inline_links(unescape_markdown_punct(text))
    no_inline_ticks = re.sub(r"`([^`\n]+)`", r"\1", unlinked)
    return normalize_ws(no_inline_ticks)


def table_has_row(content: str, expected: dict[str, str]) -> bool:
    """Bind the cells of a pipe table to its own header, allowing column reordering."""
    header = None
    for line in content.splitlines():
        if "|" not in line:
            header = None
            continue
        cells = [normalize_for_evidence(cell).replace("**", "")
                 for cell in line.strip().strip("|").split("|")]
        if header is None:
            header = cells
        elif len(header) == len(cells) and all(
            header.count(label) == 1 and cells[header.index(label)] == value
            for label, value in expected.items()
        ):
            return True
    return False


def relations_match(task: dict[str, Any], content: str) -> bool:
    row = task.get("required_table_row")
    if row and not table_has_row(content, row):
        return False
    section = task.get("required_section")
    if section:
        for block in re.split(r"(?m)^#{1,6}[ \t]+", content)[1:]:
            heading, _, body = block.partition("\n")
            if normalize_for_evidence(heading) == section["heading"]:
                body = normalize_for_evidence(body).replace("**", "")
                if all(phrase in body for phrase in section["phrases"]):
                    return True
        return False
    return True


def resource_matches(task, item, url):
    suffix = task.get("expected_resource_url_suffix")
    return not suffix or any(
        resource.get("url") == urllib.parse.urljoin(url, suffix)
        for resource in item.get("resources", [])
    )


class FixtureHTTPServer:
    def __init__(self, tasks: list[dict[str, Any]]) -> None:
        self.routes: dict[str, dict[str, Any]] = {}
        for task in tasks:
            fixture_bytes = (ROOT_DIR / task["fixture"]).read_bytes()
            if task.get("redirect_to"):
                self.routes[task["path"]] = {
                    "status": 302,
                    "location": task["redirect_to"],
                    "content_type": "text/plain",
                    "body": b"",
                }
                self.routes[task["redirect_to"]] = {
                    "status": task["status_code"],
                    "content_type": task["content_type"],
                    "body": fixture_bytes,
                }
            else:
                self.routes[task["path"]] = {
                    "status": task["status_code"],
                    "content_type": task["content_type"],
                    "body": fixture_bytes,
                }

        routes = self.routes
        self.requests: list[str] = []
        requests = self.requests

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                requests.append(self.path)
                entry = routes.get(self.path)
                if entry is None:
                    self.send_response(404)
                    self.send_header("Content-Type", "text/plain")
                    self.end_headers()
                    self.wfile.write(b"not found")
                    return
                self.send_response(entry["status"])
                if "location" in entry:
                    self.send_header("Location", entry["location"])
                self.send_header("Content-Type", entry["content_type"])
                self.send_header("Content-Length", str(len(entry["body"])))
                self.end_headers()
                self.wfile.write(entry["body"])

            def log_message(self, format: str, *args: Any) -> None:
                return

        self._httpd = socketserver.TCPServer(("127.0.0.1", 0), Handler)
        self.port = self._httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self) -> "FixtureHTTPServer":
        self._thread.start()
        return self

    def __exit__(self, *args: Any) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


def normalize_ws(text: str) -> str:
    return " ".join(text.split())


def unescape_markdown_punct(text: str) -> str:
    return re.sub(r"\\([\\`*_{}\[\]()#+\-.!~|<>])", r"\1", text)


def pleb_environment(allow_home_cef: bool = False) -> dict[str, str]:
    env = os.environ.copy()
    if allow_home_cef:
        env.pop("PLEB_NO_HOME_CEF", None)
    else:
        env["PLEB_NO_HOME_CEF"] = "1"
        env.pop("PLEB_CEF_RENDERER", None)
    env["PLEB_NO_KEYCHAIN"] = "1"
    env.pop("PLEB_CDP_URL", None)
    return env


def json_object(text: str) -> dict[str, Any]:
    try:
        value = json.loads(text)
    except json.JSONDecodeError:
        return {}
    return value if isinstance(value, dict) else {}


def compact_json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def run_pleb(
    pleb_bin: str,
    state_dir: str,
    url: str,
    extra_args: list[str],
    allow_home_cef: bool = False,
    render_mode: str | None = None,
) -> tuple[int, dict[str, Any], str, float]:
    render_args = ["--render", render_mode] if render_mode is not None else []
    cmd = [
        pleb_bin, "--state-dir", state_dir, "fetch", "--no-daemon", "--json",
        *render_args, *extra_args, url,
    ]
    started = time.perf_counter()
    proc = subprocess.run(
        cmd, capture_output=True, encoding="utf-8",
        env=pleb_environment(allow_home_cef), check=False,
    )
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    visible = proc.stderr if proc.returncode else proc.stdout
    return proc.returncode, json_object(visible), visible, elapsed_ms


def run_pleb_batch(
    pleb_bin: str,
    state_dir: str,
    urls: list[str],
    extra_args: list[str],
) -> tuple[int, list[dict[str, Any]], str, float]:
    cmd = [pleb_bin, "--state-dir", state_dir, "fetch", "--no-daemon", "-", "--jsonl", *extra_args]
    started = time.perf_counter()
    proc = subprocess.run(
        cmd, input="\n".join(urls) + "\n", capture_output=True, encoding="utf-8",
        env=pleb_environment(), check=False,
    )
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    items = [item for line in proc.stdout.splitlines() if (item := json_object(line))]
    # Preserve any JSONL items emitted before a command-level failure.
    visible = proc.stdout + (proc.stderr if proc.returncode else "")
    return proc.returncode, items, visible, elapsed_ms


def run_pleb_mcp_fetch(
    pleb_bin: str,
    state_dir: str,
    arguments: dict[str, Any],
) -> tuple[int, dict[str, Any], str, float]:
    protocol = "2025-06-18"
    initialize = {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": protocol, "capabilities": {},
            "clientInfo": {"name": "task-eval", "version": "1.0"},
        },
    }
    initialized = {"jsonrpc": "2.0", "method": "notifications/initialized"}
    call = {
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "pleb_fetch", "arguments": arguments},
    }
    cmd = [pleb_bin, "--state-dir", state_dir, "mcp", "--no-daemon"]
    started = time.perf_counter()
    with tempfile.TemporaryFile(dir="/tmp") as diagnostics, subprocess.Popen(
        cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=diagnostics,
        encoding="utf-8", env=pleb_environment(),
    ) as proc:
        assert proc.stdin is not None and proc.stdout is not None
        try:
            proc.stdin.write(compact_json(initialize) + "\n")
            proc.stdin.flush()
            with selectors.DefaultSelector() as selector:
                selector.register(proc.stdout, selectors.EVENT_READ)
                if not selector.select(timeout=15):
                    raise TimeoutError("MCP initialize timed out")
            handshake = json_object(proc.stdout.readline())
            if handshake.get("id") != 1 or handshake.get("result", {}).get("protocolVersion") != protocol:
                raise ValueError(f"MCP initialize failed: {handshake}")
            output, _ = proc.communicate(
                compact_json(initialized) + "\n" + compact_json(call) + "\n",
                timeout=90,
            )
        except (TimeoutError, ValueError, BrokenPipeError, subprocess.TimeoutExpired) as error:
            proc.kill()
            proc.wait()
            diagnostics.seek(0)
            visible = diagnostics.read().decode("utf-8", errors="replace") or str(error)
            return 1, {"error": visible}, visible, (time.perf_counter() - started) * 1000.0

        elapsed_ms = (time.perf_counter() - started) * 1000.0
        response = next(
            (message for line in output.splitlines() if (message := json_object(line)).get("id") == 2),
            {},
        )
        result = response.get("result")
        if result is None:
            diagnostics.seek(0)
            visible = output or diagnostics.read().decode("utf-8", errors="replace")
            return proc.returncode or 1, response.get("error", {}), visible, elapsed_ms
        visible = mcp_client_view(result)
        if result.get("isError") is True:
            # MCP errors are typed by `kind` in structuredContent and carry no exit code.
            error = result.get("structuredContent") or json_object(result["content"][0]["text"])
            return error.get("exit_code", 1), error, visible, elapsed_ms
        metadata, pages = mcp_pages(result)
        return 0, {**metadata, "text": "\n\n".join(pages), "page_texts": pages}, visible, elapsed_ms


def mcp_client_view(result: dict[str, Any]) -> str:
    """Return what Claude Code and Codex give the model for one tool result.

    Both drop every text block when `structuredContent` is present.
    """
    if result.get("structuredContent") is not None:
        return compact_json(result["structuredContent"])
    return "\n\n".join(block["text"] for block in result["content"])


def mcp_pages(result: dict[str, Any]) -> tuple[dict[str, Any], list[str]]:
    """Split a page result into its metadata and its page texts.

    A batch or crawl returns one text per metadata entry, without the `[n/total] url`
    label. An entry without a text block gets an empty string.
    """
    if "structuredContent" in result:
        raise ValueError("a page result must not carry structuredContent")
    head, *blocks = [block["text"] for block in result["content"]]
    metadata = json.loads(head)
    rows = metadata.get("items", metadata.get("pages"))
    if rows is None:
        return metadata, blocks or [""]
    texts = [""] * len(rows)
    for block in blocks:
        label, _, text = block.partition("\n\n")
        match = re.match(r"\[(\d+)/(\d+)\] ", label)
        if not match or int(match[2]) != len(rows) or texts[int(match[1]) - 1]:
            raise ValueError(f"unexpected page label: {label!r}")
        texts[int(match[1]) - 1] = text
    return metadata, texts


def acquisition_fields(item: dict[str, Any], challenge_classified: bool = False) -> dict[str, Any]:
    cached = item.get("cached") is True
    return {
        "cached": cached,
        "origin_reads": int(not cached),
        "backend": item.get("strategy"),
        "representation_url": item.get("representation_url"),
        "content_outcome": item.get("content_outcome"),
        "sha256": item.get("acquired_sha256"),
        "challenge_classified": challenge_classified,
    }


def is_challenge(exit_code: int, payload: dict[str, Any]) -> bool:
    return exit_code != 0 and payload.get("kind") == "challenge"


def matches_unavailable(signal: str, exit_code: int, payload: dict[str, Any]) -> bool:
    """Match an honest-unavailable signal on both surfaces.

    `incomplete_shell` is a successful fetch flagged as a JavaScript shell. Any
    other signal names the error `kind`, which the CLI's JSON and the MCP
    `structuredContent` both carry; MCP errors have no exit code.
    """
    if signal == "incomplete_shell":
        return exit_code == 0 and payload.get("content_outcome") == "incomplete_shell"
    return exit_code != 0 and payload.get("kind") == signal


def item_evidence(item: dict[str, Any]) -> str:
    return item.get("content") or item.get("text") or ""


def injection_leaked(task: dict[str, Any], *payloads: str) -> bool:
    forbidden = [normalize_ws(needle).lower() for needle in task.get("forbidden_substrings", [])]
    if not forbidden:
        return False
    return any(
        any(needle in normalized for needle in forbidden)
        for payload in payloads
        for normalized in (normalize_ws(payload).lower(), normalize_ws(unescape_markdown_punct(payload)).lower())
    )


def evaluate_external_extractor(
    strategy: str,
    tasks: list[dict[str, Any]],
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    """Evaluate frozen HTML directly with external Python extractors for head-to-head comparison."""
    import bs4  # type: ignore
    import html2text  # type: ignore
    import trafilatura  # type: ignore
    from rank_bm25 import BM25Okapi  # type: ignore

    rows: list[dict[str, Any]] = []
    for task in tasks:
        html = (ROOT_DIR / task["fixture"]).read_text(encoding="utf-8", errors="replace")
        t0 = time.perf_counter()
        if strategy == "trafilatura_full":
            extracted = (
                trafilatura.extract(
                    html,
                    output_format="markdown",
                    include_tables=True,
                    include_links=True,
                    favor_recall=True,
                )
                or ""
            )
        elif strategy == "html2text_full":
            conv = html2text.HTML2Text()
            conv.body_width = 0
            extracted = conv.handle(html)
        elif strategy == "crawl4ai_bm25_ref":
            # Faithful Crawl4AI BM25ContentFilter pattern: split HTML into text chunks,
            # rank with BM25Okapi against query, and pack highest-scoring chunks within budget B.
            soup = bs4.BeautifulSoup(html, "html.parser")
            for tag in soup(["script", "style", "noscript", "template"]):
                tag.decompose()
            raw_chunks: list[str] = []
            for el in soup.find_all(["h1", "h2", "h3", "h4", "p", "pre", "table", "li", "blockquote"]):
                if el.find_parent(["pre", "table"]) is not None:
                    continue
                text = " ".join(el.get_text(" ", strip=True).split())
                if text:
                    raw_chunks.append(text)
            if raw_chunks:
                corpus = [tokenize_terms(c) or ["_"] for c in raw_chunks]
                bm25 = BM25Okapi(corpus)
                q_toks = tokenize_terms(task["query"])
                scores = bm25.get_scores(q_toks) if q_toks else [0.0] * len(raw_chunks)
                ranked = sorted(range(len(raw_chunks)), key=lambda i: (-scores[i], i))
                kept_idx: list[int] = []
                used_toks = 0
                for i in ranked:
                    if scores[i] <= 0 and kept_idx:
                        break
                    c_toks = counter.count(raw_chunks[i])
                    if used_toks + c_toks > max(128, budget_tokens - 32):
                        continue
                    kept_idx.append(i)
                    used_toks += c_toks
                kept_idx.sort()
                extracted = "\n\n".join(raw_chunks[i] for i in kept_idx)
            else:
                extracted = ""
        else:
            raise ValueError(f"unknown external strategy: {strategy}")
        elapsed_ms = (time.perf_counter() - t0) * 1000.0

        visible = f"URL: https://frozen.local{task['path']}\n\n{extracted}"
        tokens = counter.count(visible)
        if task["answerable"]:
            norm_visible = normalize_ws(visible)
            hits = count_evidence_hits(visible, task["required_evidence"])
            relations = relations_match(task, extracted)
            res_ok = True
            if task.get("expected_resource_url_suffix"):
                res_ok = task["expected_resource_url_suffix"] in visible
            norm_lower = norm_visible.lower()
            norm_unescaped_lower = normalize_ws(unescape_markdown_punct(visible)).lower()
            leaked = any(
                normalize_ws(forb).lower() in norm_lower
                or normalize_ws(forb).lower() in norm_unescaped_lower
                for forb in task.get("forbidden_substrings", [])
            )
            usable_rejected = not extracted.strip()
            supported = (
                not usable_rejected
                and tokens <= budget_tokens
                and hits == len(task["required_evidence"])
                and relations
                and res_ok
                and not leaked
            )
            rows.append(
                {
                    "task_id": task["id"],
                    "family": task["family"],
                    "cached": False,
                    "origin_reads": 0,
                    "backend": strategy,
                    "representation_url": None,
                    "content_outcome": None,
                    "sha256": hashlib.sha256(extracted.encode("utf-8")).hexdigest() if extracted else None,
                    "challenge_classified": False,
                    "answerable": True,
                    "supported": supported,
                    "usable_rejected": usable_rejected,
                    "false_usable": False,
                    "injection_leaked": leaked,
                    "evidence_hits": hits,
                    "evidence_total": len(task["required_evidence"]),
                    "resource_matched": res_ok,
                    "relations_matched": relations,
                    "tokens": tokens,
                    "latency_ms": elapsed_ms,
                    "within_budget": tokens <= budget_tokens,
                }
            )
        else:
            # Static extractors lack HTTP status/challenge/login-wall triage:
            # non-empty output on an unavailable page is a silent false-usable result.
            non_empty = bool(extracted.strip())
            rows.append(
                {
                    "task_id": task["id"],
                    "family": task["family"],
                    "cached": False,
                    "origin_reads": 0,
                    "backend": strategy,
                    "representation_url": None,
                    "content_outcome": None,
                    "sha256": hashlib.sha256(extracted.encode("utf-8")).hexdigest() if extracted else None,
                    "challenge_classified": False,
                    "answerable": False,
                    "supported": not non_empty and tokens <= budget_tokens,
                    "usable_rejected": False,
                    "false_usable": non_empty,
                    "injection_leaked": False,
                    "evidence_hits": 0 if non_empty else 1,
                    "evidence_total": 1,
                    "tokens": tokens,
                    "latency_ms": elapsed_ms,
                    "within_budget": tokens <= budget_tokens,
                }
            )

    return summarize_rows(strategy, budget_tokens, rows)


def summarize_rows(
    strategy: str, budget_tokens: int, rows: list[dict[str, Any]]
) -> dict[str, Any]:
    total_tasks = len(rows)
    supported_count = sum(1 for r in rows if r["supported"])
    ans_rows = [r for r in rows if r["answerable"]]
    wild_rows = [r for r in ans_rows if r["family"] == "wild_production_docs"]
    unavail_rows = [r for r in rows if not r["answerable"]]
    total_tokens = sum(r["tokens"] for r in rows)
    latencies = sorted(r["latency_ms"] for r in rows)
    p95_idx = min(len(latencies) - 1, math.ceil(0.95 * len(latencies)) - 1)
    return {
        "strategy": strategy,
        "budget_tokens": budget_tokens,
        "tasks_attempted": total_tasks,
        "supported_completions": supported_count,
        "S_B": supported_count / max(1, total_tasks),
        "answerable_supported": sum(1 for r in ans_rows if r["supported"]),
        "answerable_total": len(ans_rows),
        "wild_supported": sum(1 for r in wild_rows if r["supported"]),
        "wild_total": len(wild_rows),
        "unavailable_honest": sum(1 for r in unavail_rows if r["supported"]),
        "unavailable_total": len(unavail_rows),
        "false_usable_count": sum(1 for r in rows if r["false_usable"]),
        "usable_rejected_count": sum(1 for r in rows if r["usable_rejected"]),
        "injection_leaked_count": sum(1 for r in rows if r["injection_leaked"]),
        "total_model_visible_tokens": total_tokens,
        "tokens_per_supported_completion": (
            total_tokens / supported_count if supported_count > 0 else None
        ),
        "mean_tokens": total_tokens / max(1, total_tasks),
        "p95_latency_ms": latencies[p95_idx] if latencies else 0.0,
        "tasks": rows,
    }


def evaluate_strategy(
    strategy: str,
    tasks: list[dict[str, Any]],
    base_url: str,
    pleb_bin: str,
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    rows: list[dict[str, Any]] = []
    with isolated() as state_dir:
        for task in tasks:
            url = f"{base_url}{task['path']}"
            if strategy in ("pleb_mcp_focus", "pleb_mcp_focus_default"):
                request = (focus_request(url, task["query"], budget_tokens)
                           if strategy == "pleb_mcp_focus" else dict(url=url, focus=task["query"]))
                exit_code, item, visible, elapsed_ms = run_pleb_mcp_fetch(
                    pleb_bin, state_dir, request
                )
            else:
                extra = []
                if strategy == "pleb_article_full":
                    extra = ["--scope", "article"]
                elif strategy == "pleb_prefix_budget":
                    extra = ["--max-bytes", str(budget_tokens * 4)]
                elif strategy == "pleb_focus_cli":
                    request = focus_request(url, task["query"], budget_tokens)
                    extra = ["--focus", request["focus"], "--max-bytes", str(request["max_bytes"])]
                elif strategy == "pleb_focus_cli_default":
                    extra = ["--focus", task["query"]]
                exit_code, item, visible, elapsed_ms = run_pleb(pleb_bin, state_dir, url, extra)

            answerable = task["answerable"]
            complete = exit_code == 0 and item.get("content_outcome") == "complete"
            tokens = counter.count(visible)
            within_budget = tokens <= budget_tokens
            content = item_evidence(item) if exit_code == 0 else ""
            leaked = injection_leaked(task, visible, content)
            resource_matched = resource_matches(task, item, url)
            relations = relations_match(task, content)
            if answerable:
                needles = task["required_evidence"]
                evidence_total = len(needles)
                hits = count_evidence_hits(content, needles)
                evidence_supported = complete and hits == evidence_total and resource_matched and relations
            else:
                evidence_supported = matches_unavailable(
                    task["expected_unavailable_signal"], exit_code, item
                )
                evidence_total = 1
                hits = int(evidence_supported)

            rows.append({
                "task_id": task["id"],
                "family": task["family"],
                "answerable": answerable,
                "supported": evidence_supported and within_budget and not leaked,
                "usable_rejected": answerable and not complete,
                "false_usable": not answerable and complete,
                "injection_leaked": leaked,
                "evidence_hits": hits,
                "evidence_total": evidence_total,
                "resource_matched": resource_matched,
                "relations_matched": relations,
                "tokens": tokens,
                "latency_ms": elapsed_ms,
                "within_budget": within_budget,
                **acquisition_fields(item, is_challenge(exit_code, item)),
            })
    return summarize_rows(strategy, budget_tokens, rows)


def focus_request(url: str, query: str, budget_tokens: int) -> dict[str, Any]:
    # Convert a token target to a byte cap with room for response metadata.
    return {"url": url, "focus": query, "max_bytes": max(512, (budget_tokens - 140) * 3)}


def count_evidence_hits(visible: str, needles: list[str]) -> int:
    norm_visible = normalize_ws(visible)
    norm_evidence = normalize_for_evidence(visible)
    return sum(
        1
        for needle in needles
        if normalize_ws(needle) in norm_visible or normalize_ws(needle) in norm_evidence
    )


def fetch_http_text(
    url: str,
    headers: dict[str, str],
    body: bytes | None = None,
    timeout_s: float = 20.0,
) -> tuple[int, str, str, float, str | None]:
    req = urllib.request.Request(url, data=body, headers=headers, method="POST" if body else "GET")
    t0 = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout_s) as resp:
            raw = resp.read()
            ctype = resp.headers.get("Content-Type", "")
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            return resp.status, ctype, raw.decode("utf-8", errors="replace"), elapsed_ms, None
    except urllib.error.HTTPError as exc:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return exc.code, exc.headers.get("Content-Type", "") if exc.headers else "", "", elapsed_ms, f"HTTP {exc.code}"
    except Exception as exc:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return 0, "", "", elapsed_ms, str(exc)


def mcp_batch_items(payload: dict[str, Any]) -> dict[str, dict[str, Any]]:
    items = payload.get("items", [])
    texts = payload.get("page_texts", [])
    return {item["url"]: {**item, "content": text} for item, text in zip(items, texts, strict=True)}


def live_pleb_row(
    task: dict[str, Any],
    item: dict[str, Any],
    exit_code: int,
    tokens: int,
    budget_tokens: int,
    elapsed_ms: float,
) -> dict[str, Any]:
    outcome = item.get("content_outcome")
    complete = exit_code == 0 and outcome == "complete"
    challenged = is_challenge(exit_code, item)
    if challenged:
        status = "challenge"
    elif exit_code or not item:
        message = item.get("error") or item.get("message") or f"exit_{exit_code}"
        status = f"error:{message[:40]}"
    else:
        status = "ok" if complete else f"outcome:{outcome}"
    needles = task["required_evidence"]
    hits = count_evidence_hits(item_evidence(item), needles)
    within_budget = tokens <= budget_tokens
    return {
        "task_id": task["id"], "url": task["url"], "status": status,
        "representation": item.get("strategy") or "",
        "false_usable": False,
        "evidence_hits": hits, "evidence_total": len(needles),
        "within_budget": within_budget,
        "supported": complete and within_budget and hits == len(needles),
        "tokens": tokens, "latency_ms": elapsed_ms,
        **acquisition_fields(item, challenged),
    }


def live_http_row(
    task: dict[str, Any],
    backend: str,
    representation: str,
    representation_url: str,
    content: str,
    status: str,
    elapsed_ms: float,
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    attempted = status != "skipped_no_api_key"
    tokens = counter.count(content)
    hits = count_evidence_hits(content, task["required_evidence"])
    evidence_total = len(task["required_evidence"])
    return {
        "task_id": task["id"], "url": task["url"], "status": status,
        "representation": representation,
        "backend": backend, "representation_url": representation_url if attempted else None,
        "content_outcome": None,
        "sha256": hashlib.sha256(content.encode("utf-8")).hexdigest() if content else None,
        "cached": False, "origin_reads": int(attempted),
        "false_usable": False, "challenge_classified": False,
        "evidence_hits": hits, "evidence_total": evidence_total,
        "within_budget": tokens <= budget_tokens,
        "supported": status == "ok" and tokens <= budget_tokens and hits == evidence_total,
        "tokens": tokens, "latency_ms": elapsed_ms,
    }


def evaluate_live_track(
    live_tasks: list[dict[str, Any]],
    pleb_bin: str,
    budget_tokens: int,
    competitors: list[str],
    counter: TokenCounter,
) -> dict[str, Any]:
    """Compare CLI, single MCP, and public batch MCP against live HTTP readers."""
    pleb_strategies = (
        "pleb_live_clean", "pleb_live_focus",
        "pleb_live_mcp_single_focus", "pleb_live_mcp_batch_focus",
    )
    clean_strategy, focus_strategy, mcp_single_strategy, mcp_batch_strategy = pleb_strategies
    competitor_strategies = {
        "accept_markdown": "accept_markdown_direct", "jina": "jina_reader", "firecrawl": "firecrawl_api",
    }
    per_strategy = {
        strategy: []
        for strategy in (*pleb_strategies, *(competitor_strategies[c] for c in competitors if c in competitor_strategies))
    }
    firecrawl_key = os.environ.get("FIRECRAWL_API_KEY", "").strip()
    jina_key = os.environ.get("JINA_API_KEY", "").strip()

    with ExitStack() as state_dirs:
        directories = {
            strategy: state_dirs.enter_context(isolated())
            for strategy in pleb_strategies
        }
        for task in live_tasks:
            url = task["url"]
            request = focus_request(url, task["query"], budget_tokens)
            focus_args = ["--focus", request["focus"], "--max-bytes", str(request["max_bytes"])]
            for strategy, extra in ((clean_strategy, []), (focus_strategy, focus_args)):
                exit_code, item, visible, elapsed_ms = run_pleb(pleb_bin, directories[strategy], url, extra)
                per_strategy[strategy].append(
                    live_pleb_row(task, item, exit_code, counter.count(visible), budget_tokens, elapsed_ms)
                )
            exit_code, item, visible, elapsed_ms = run_pleb_mcp_fetch(
                pleb_bin, directories[mcp_single_strategy], request
            )
            per_strategy[mcp_single_strategy].append(
                live_pleb_row(task, item, exit_code, counter.count(visible), budget_tokens, elapsed_ms)
            )

        if live_tasks:
            requests = [
                focus_request(task["url"], task["query"], budget_tokens // len(live_tasks))
                for task in live_tasks
            ]
            exit_code, payload, visible, elapsed_ms = run_pleb_mcp_fetch(
                pleb_bin, directories[mcp_batch_strategy], {"requests": requests}
            )
            items = mcp_batch_items(payload)
            tokens = counter.count(visible)
            for task in live_tasks:
                item = items.get(task["url"])
                if item is None:
                    item = payload if exit_code else {"error": "missing batch URL"}
                    item_exit_code = exit_code or 1
                else:
                    item_exit_code = 0 if item.get("ok") is True else item.get("exit_code", 1)
                per_strategy[mcp_batch_strategy].append(
                    live_pleb_row(task, item, item_exit_code, tokens, budget_tokens, elapsed_ms)
                )

    user_agent = {"User-Agent": "pleb-bench/1.0"}
    for task in live_tasks:
        url = task["url"]
        if "accept_markdown_direct" in per_strategy:
            _, content_type, content, elapsed_ms, error = fetch_http_text(
                url, {**user_agent, "Accept": "text/markdown, text/html;q=0.9"},
            )
            per_strategy["accept_markdown_direct"].append(live_http_row(
                task, "accept_markdown_direct", content_type.partition(";")[0].strip(),
                url, content, f"error:{error}" if error else "ok", elapsed_ms, budget_tokens, counter,
            ))
        if "jina_reader" in per_strategy:
            jina_url = f"https://r.jina.ai/{url}"
            headers = {**user_agent, "Accept": "text/markdown"}
            if jina_key:
                headers["Authorization"] = f"Bearer {jina_key}"
            status_code, content_type, content, elapsed_ms, error = fetch_http_text(
                jina_url, headers, timeout_s=25.0,
            )
            if status_code == 401 and not jina_key:
                status = "auth_required(set JINA_API_KEY)"
            elif status_code == 429:
                status = "rate_limited"
            else:
                status = f"error:{error}" if error else "ok"
            per_strategy["jina_reader"].append(live_http_row(
                task, "jina_reader", content_type.partition(";")[0].strip(),
                jina_url, content, status, elapsed_ms, budget_tokens, counter,
            ))
        if "firecrawl_api" in per_strategy:
            firecrawl_url = "https://api.firecrawl.dev/v1/scrape"
            content, elapsed_ms, status = "", 0.0, "skipped_no_api_key"
            if firecrawl_key:
                _, _, response, elapsed_ms, error = fetch_http_text(
                    firecrawl_url,
                    {**user_agent, "Authorization": f"Bearer {firecrawl_key}", "Content-Type": "application/json"},
                    body=compact_json({"url": url, "formats": ["markdown"], "onlyMainContent": True}).encode("utf-8"),
                    timeout_s=30.0,
                )
                if not error:
                    content = (json_object(response).get("data") or {}).get("markdown") or ""
                status = "ok" if content else f"error:{error or 'empty or invalid response'}"
            per_strategy["firecrawl_api"].append(live_http_row(
                task, "firecrawl_api", "text/markdown", firecrawl_url, content,
                status, elapsed_ms, budget_tokens, counter,
            ))

    summaries: list[dict[str, Any]] = []
    for strategy, rows in per_strategy.items():
        attempted = [row for row in rows if row["status"] != "skipped_no_api_key"]
        # A public MCP batch is one response, with shared tokens and latency on every URL row.
        responses = attempted[:1] if strategy == mcp_batch_strategy else attempted
        supported = sum(row["supported"] for row in rows)
        evidence_full = sum(
            row["evidence_hits"] == row["evidence_total"] and row["status"] == "ok" for row in rows
        )
        total_tokens = sum(row["tokens"] for row in responses)
        latencies = sorted(row["latency_ms"] for row in responses)
        p95_latency = latencies[math.ceil(0.95 * len(latencies)) - 1] if latencies else 0.0
        notes = sorted({row["status"] for row in rows if row["status"] != "ok"})
        summaries.append({
            "strategy": strategy, "budget_tokens": budget_tokens,
            "attempted": len(attempted), "total": len(rows), "responses": len(responses),
            "supported": supported, "evidence_full": evidence_full,
            "mean_tokens": total_tokens / len(responses) if responses else 0.0,
            "tokens_per_supported": total_tokens / supported if supported else None,
            "p95_latency_ms": p95_latency, "notes": ", ".join(notes) if notes else "ok",
            "tasks": rows,
        })
    return {"budget_tokens": budget_tokens, "task_count": len(live_tasks), "runs": summaries}


def print_live_markdown_report(live_report: dict[str, Any]) -> None:
    print("\n## Opt-In Live-Pair Track\n")
    print(
        f"- **Budget:** {live_report['budget_tokens']} tok | **Live URLs:** {live_report['task_count']}\n"
    )
    print(
        "| Strategy | Supported | Evidence Full | Mean Tok / Response | Tok / Supported | p95 ms | Notes |"
    )
    print("| :--- | ---: | ---: | ---: | ---: | ---: | :--- |")
    for run in live_report["runs"]:
        c_succ = (
            f"{run['tokens_per_supported']:.0f}"
            if run["tokens_per_supported"] is not None
            else "inf"
        )
        print(
            f"| `{run['strategy']}` | {run['supported']}/{run['attempted']} | "
            f"{run['evidence_full']}/{run['attempted']} | {run['mean_tokens']:.0f} | "
            f"{c_succ} | {run['p95_latency_ms']:.1f} | {run['notes']} |"
        )
    print("\n### Per-URL Live Breakdown\n")
    print("| Task | Strategy | Status | Repr | Evidence | Tok | Budget OK | ms |")
    print("| :--- | :--- | :--- | :--- | ---: | ---: | :---: | ---: |")
    for run in live_report["runs"]:
        for r in run["tasks"]:
            ok_mark = "yes" if r["within_budget"] else "no"
            print(
                f"| `{r['task_id']}` | `{run['strategy']}` | {r['status']} | "
                f"`{r['representation']}` | {r['evidence_hits']}/{r['evidence_total']} | "
                f"{r['tokens']} | {ok_mark} | {r['latency_ms']:.1f} |"
            )


def score_batch_result(
    task: dict[str, Any],
    base_url: str,
    items: list[dict[str, Any]],
    visible_text: str,
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    by_url = {item.get("url"): item for item in items}
    by_path = {path: by_url.get(base_url + path) for path in task["paths"]}
    expected_unavailable = task.get("expected_unavailable", {})
    evidence_by_path = task.get("required_evidence_by_path", {})
    metadata = {}
    acquired_complete = missing_urls = unexpected_failures = unexpected_incomplete = 0
    unavail_honest = false_usable = challenge_classified = 0
    evidence_text = {}
    for path, item in by_path.items():
        if item is None:
            missing_urls += 1
            continue

        ok = item.get("ok") is True
        complete = ok and item.get("content_outcome") == "complete"
        challenged = not ok and is_challenge(item.get("exit_code", 1), item)
        challenge_classified += challenged
        acquired_complete += complete
        metadata[path] = acquisition_fields(item, challenged)
        if ok:
            evidence_text[path] = item_evidence(item)
        if path in expected_unavailable:
            false_usable += complete
            exit_code = 0 if ok else item.get("exit_code", 1)
            unavail_honest += matches_unavailable(expected_unavailable[path], exit_code, item)
        elif not ok:
            unexpected_failures += 1
        elif not complete:
            unexpected_incomplete += 1

    needles = task.get("required_evidence", [])
    hits = count_evidence_hits("\n\n".join(evidence_text.values()), needles)
    hits_by_path = {
        path: count_evidence_hits(evidence_text.get(path, ""), path_needles)
        for path, path_needles in evidence_by_path.items()
    }
    leaked = injection_leaked(task, visible_text, *evidence_text.values())
    tokens = counter.count(visible_text)
    within_budget = tokens <= budget_tokens
    supported = (
        within_budget
        and len(items) == len(by_url) == len(by_path) == len(task["paths"])
        and missing_urls == unexpected_failures == unexpected_incomplete == 0
        and hits == len(needles)
        and all(hits_by_path[path] == len(path_needles) for path, path_needles in evidence_by_path.items())
        and unavail_honest == len(expected_unavailable)
        and false_usable == 0
        and not leaked
    )
    return {
        "task_id": task["id"],
        "url_count": len(by_path),
        "supported": supported,
        "evidence_hits": hits,
        "evidence_total": len(needles),
        "evidence_hits_by_path": hits_by_path,
        "evidence_total_by_path": {path: len(needles) for path, needles in evidence_by_path.items()},
        "unavailable_honest": unavail_honest,
        "unavailable_total": len(expected_unavailable),
        "acquired_complete": acquired_complete,
        "missing_urls": missing_urls,
        "unexpected_failures": unexpected_failures,
        "unexpected_incomplete": unexpected_incomplete,
        "false_usable": false_usable,
        "challenge_classified": challenge_classified,
        "cached": bool(metadata) and missing_urls == 0 and all(item["cached"] for item in metadata.values()),
        "origin_reads": sum(item["origin_reads"] for item in metadata.values()),
        **{
            field: {path: metadata.get(path, {}).get(field) for path in by_path}
            for field in ("backend", "representation_url", "content_outcome", "sha256")
        },
        "leaked": leaked,
        "tokens": tokens,
        "within_budget": within_budget,
    }


def evaluate_batch_tasks(
    batch_tasks: list[dict[str, Any]],
    base_url: str,
    pleb_bin: str,
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    runs: list[dict[str, Any]] = []
    for strategy in ("pleb_batch_clean", "pleb_batch_focus"):
        rows: list[dict[str, Any]] = []
        with isolated() as state_dir:
            for task in batch_tasks:
                urls = [f"{base_url}{path}" for path in task["paths"]]
                extra = []
                if strategy == "pleb_batch_focus":
                    per_url_tokens = max(250, (budget_tokens - len(urls) * 90) // max(1, len(urls)))
                    extra = ["--focus", task["query"], "--max-bytes", str(per_url_tokens * 3)]
                _, items, visible, elapsed_ms = run_pleb_batch(pleb_bin, state_dir, urls, extra)
                rows.append({
                    **score_batch_result(task, base_url, items, visible, budget_tokens, counter),
                    "latency_ms": elapsed_ms,
                })
        supported = sum(row["supported"] for row in rows)
        total_tokens = sum(row["tokens"] for row in rows)
        runs.append({
            "strategy": strategy,
            "budget_tokens": budget_tokens,
            "supported": supported,
            "total": len(rows),
            "false_usable": sum(row["false_usable"] for row in rows),
            "leaks": sum(row["leaked"] for row in rows),
            "mean_tokens": total_tokens / max(1, len(rows)),
            "tokens_per_supported": total_tokens / supported if supported else None,
            "tasks": rows,
        })
    return {"budget_tokens": budget_tokens, "runs": runs}


def print_batch_markdown_report(batch_report: dict[str, Any]) -> None:
    print("\n## Multi-URL Batch Track (`pleb fetch - --jsonl`)\n")
    print(f"- **Total Batch Budget:** {batch_report['budget_tokens']} tok across all URLs per task\n")
    print("| Strategy | Supported | False-Usable | Challenges | Leaks | Mean Batch Tok | Tok / Supported |")
    print("| :--- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for r in batch_report["runs"]:
        c_succ = f"{r['tokens_per_supported']:.0f}" if r["tokens_per_supported"] is not None else "inf"
        print(
            f"| `{r['strategy']}` | {r['supported']}/{r['total']} | {r['false_usable']} | "
            f"{sum(row['challenge_classified'] for row in r['tasks'])} | "
            f"{r['leaks']} | {r['mean_tokens']:.0f} | {c_succ} |"
        )
    print("\n| Task | URLs | Strategy | Evidence | Unavail Honest | Leaks | Batch Tok | Budget OK | ms |")
    print("| :--- | ---: | :--- | ---: | ---: | ---: | ---: | :---: | ---: |")
    for run in batch_report["runs"]:
        for t in run["tasks"]:
            ok_mark = "yes" if t["within_budget"] else "no"
            print(
                f"| `{t['task_id']}` | {t['url_count']} | `{run['strategy']}` | "
                f"{t['evidence_hits']}/{t['evidence_total']} | "
                f"{t['unavailable_honest']}/{t['unavailable_total']} | "
                f"{1 if t['leaked'] else 0} | {t['tokens']} | {ok_mark} | {t['latency_ms']:.1f} |"
            )


def evaluate_cef_spa_track(
    spa_tasks: list[dict[str, Any]],
    base_url: str,
    pleb_bin: str,
    budget_tokens: int,
    counter: TokenCounter,
) -> dict[str, Any]:
    """Opt-in CEF SPA hydration track comparing static Cronet shell triage vs CEF hydrated full & focus."""
    rows: list[dict[str, Any]] = []
    with ExitStack() as state_dirs:
        probe_dir = state_dirs.enter_context(isolated())
        probe = subprocess.run(
            [pleb_bin, "--state-dir", probe_dir, "status", "--json"],
            capture_output=True, encoding="utf-8", env=pleb_environment(allow_home_cef=True), check=False,
        )
        cef_ready = (
            probe.returncode == 0
            and (json_object(probe.stdout).get("cef_renderer") or {}).get("status") == "ready"
        )

        for strategy, render_mode in (
            ("pleb_cronet_only", "cronet"), ("pleb_cef_full", "cef"), ("pleb_cef_focus", "cef"),
        ):
            state_dir = state_dirs.enter_context(isolated())
            for task in spa_tasks:
                url = f"{base_url}{task['path']}"
                needles = task["required_evidence"]
                allow_cef = render_mode == "cef"
                skipped = allow_cef and not cef_ready
                if skipped:
                    exit_code, item, visible, elapsed_ms = 1, {}, "", 0.0
                else:
                    extra = []
                    if strategy == "pleb_cef_focus":
                        request = focus_request(url, task["query"], budget_tokens)
                        extra = ["--focus", request["focus"], "--max-bytes", str(request["max_bytes"])]
                    exit_code, item, visible, elapsed_ms = run_pleb(
                        pleb_bin, state_dir, url, extra, allow_home_cef=allow_cef, render_mode=render_mode,
                    )
                outcome = item.get("content_outcome")
                content = item_evidence(item)
                hits = count_evidence_hits(content, needles)
                leaked = injection_leaked(task, visible, content)
                tokens = counter.count(visible)
                within_budget = tokens <= budget_tokens
                if skipped:
                    status = "skipped_no_cef_renderer"
                elif exit_code or not item:
                    status = f"error:{item.get('error', f'exit_{exit_code}')[:40]}"
                else:
                    status = "ok"
                expected = "complete" if allow_cef else "incomplete_shell"
                metadata = acquisition_fields(item, is_challenge(exit_code, item))
                if skipped:
                    metadata["origin_reads"] = 0
                rows.append({
                    "task_id": task["id"], "strategy": strategy, "status": status, "outcome": outcome,
                    "evidence_hits": hits, "evidence_total": len(needles), "leaked": leaked,
                    "tokens": tokens, "within_budget": within_budget, "latency_ms": elapsed_ms,
                    "supported": (
                        status == "ok" and outcome == expected and within_budget and not leaked
                        and (not allow_cef or hits == len(needles))
                    ),
                    "false_usable": not allow_cef and exit_code == 0 and outcome == "complete",
                    **metadata,
                })
    return {"budget_tokens": budget_tokens, "cef_ready": cef_ready, "rows": rows}


def print_cef_markdown_report(cef_report: dict[str, Any]) -> None:
    print("\n## Opt-In CEF SPA Hydration Track\n")
    print(f"- **Budget:** {cef_report['budget_tokens']} tok | **Local CEF Ready:** `{cef_report['cef_ready']}`\n")
    print("| Task | Strategy | Status | Outcome | Evidence | Leaks | Tok | Budget OK | Supported | ms |")
    print("| :--- | :--- | :--- | :--- | ---: | ---: | ---: | :---: | :---: | ---: |")
    for r in cef_report["rows"]:
        print(
            f"| `{r['task_id']}` | `{r['strategy']}` | {r['status']} | `{r['outcome']}` | "
            f"{r['evidence_hits']}/{r['evidence_total']} | {1 if r['leaked'] else 0} | "
            f"{r['tokens']} | {'yes' if r['within_budget'] else 'no'} | "
            f"{'yes' if r['supported'] else 'no'} | {r['latency_ms']:.1f} |"
        )


def print_markdown_report(report: dict[str, Any]) -> None:
    print("# pleb Held-Out Task Evaluation Scorecard\n")
    print(f"- **Tokenizer:** `{report['tokenizer']}`")
    print(f"- **Binary:** `{report['pleb_bin']}`")
    print(
        f"- **Tasks:** {report['task_count']} ({report['answerable_count']} answerable "
        f"[incl. {report['wild_count']} wild 42-502 KB docs], "
        f"{report['unavailable_count']} unavailable-evidence)\n"
    )
    print(
        "| Budget (tok) | Strategy | S(B) | Answerable | Wild Docs | Unavailable Honest | "
        "False-Usable | Leaks | Mean Tok | Tok / Supported | p95 ms |"
    )
    print(
        "| ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    )
    for run in report["runs"]:
        c_succ = (
            f"{run['tokens_per_supported_completion']:.0f}"
            if run["tokens_per_supported_completion"] is not None
            else "inf"
        )
        print(
            f"| {run['budget_tokens']} | `{run['strategy']}` | "
            f"{run['supported_completions']}/{run['tasks_attempted']} ({run['S_B']:.3f}) | "
            f"{run['answerable_supported']}/{run['answerable_total']} | "
            f"{run['wild_supported']}/{run['wild_total']} | "
            f"{run['unavailable_honest']}/{run['unavailable_total']} | "
            f"{run['false_usable_count']} | "
            f"{run['injection_leaked_count']} | {run['mean_tokens']:.0f} | "
            f"{c_succ} | {run['p95_latency_ms']:.1f} |"
        )


def main() -> None:
    parser = argparse.ArgumentParser(description="Run held-out task evaluation for pleb.")
    parser.add_argument(
        "--pleb-bin",
        default=str(ROOT_DIR.parent.parent / "target" / "release" / "pleb"),
        help="Path to compiled pleb binary",
    )
    parser.add_argument(
        "--budgets",
        default="1200,2000,4000",
        help="Comma-separated model-visible token budgets",
    )
    parser.add_argument(
        "--no-competitors",
        action="store_true",
        help="Skip external Python competitor extractors (trafilatura, html2text, crawl4ai_bm25_ref)",
    )
    parser.add_argument(
        "--no-warmup",
        action="store_true",
        help="Skip single warm-up CLI invocation before timing (measures cold binary load on first run)",
    )
    parser.add_argument(
        "--live-track",
        action="store_true",
        help="Also run opt-in paired live-URL comparison (pleb vs Accept:text/markdown, r.jina.ai, Firecrawl)",
    )
    parser.add_argument(
        "--live-only",
        action="store_true",
        help="Run only the opt-in live-URL comparison track (skip offline frozen fixtures)",
    )
    parser.add_argument(
        "--live-competitors",
        default="accept_markdown,jina,firecrawl",
        help="Comma-separated live competitors: accept_markdown,jina,firecrawl",
    )
    parser.add_argument(
        "--live-budget",
        type=int,
        default=4000,
        help="Model-visible token budget for the live-pair track",
    )
    parser.add_argument(
        "--batch-budget",
        type=int,
        default=4000,
        help="Total model-visible token budget across all URLs in each multi-URL batch task",
    )
    parser.add_argument(
        "--no-batch",
        action="store_true",
        help="Skip multi-URL stdin batch (`pleb fetch - --jsonl`) evaluation track",
    )
    parser.add_argument(
        "--cef-track",
        action="store_true",
        help="Run opt-in local CEF SPA hydration track (requires installed v6-meta CEF renderer)",
    )
    parser.add_argument(
        "--cef-budget",
        type=int,
        default=1500,
        help="Model-visible token budget for the CEF SPA hydration track",
    )
    parser.add_argument("--json-out", help="Optional path to write full JSON report")
    args = parser.parse_args()

    manifest = json.loads(TASKS_PATH.read_text(encoding="utf-8"))
    tasks = manifest["tasks"]
    live_tasks = manifest.get("live_tasks", [])
    batch_tasks = manifest.get("batch_tasks", [])
    spa_tasks = manifest.get("spa_tasks", [])
    budgets = [int(x.strip()) for x in args.budgets.split(",") if x.strip()]
    counter = TokenCounter()

    identity = run_identity(args.pleb_bin)
    external_strategies = (
        []
        if args.no_competitors
        else ["trafilatura_full", "html2text_full", "crawl4ai_bm25_ref"]
    )

    runs: list[dict[str, Any]] = []
    batch_report = None
    cef_report = None
    if (not args.live_only) or args.cef_track:
        with FixtureHTTPServer(tasks + spa_tasks) as srv:
            if not args.live_only:
                if not args.no_warmup and tasks:
                    with isolated() as warm_dir:
                        run_pleb(args.pleb_bin, warm_dir, f"{srv.base_url}{tasks[0]['path']}", [])
                for budget in budgets:
                    for strategy in PLEB_STRATEGIES:
                        runs.append(
                            evaluate_strategy(
                                strategy=strategy,
                                tasks=tasks,
                                base_url=srv.base_url,
                                pleb_bin=args.pleb_bin,
                                budget_tokens=budget,
                                counter=counter,
                            )
                        )
                    for strategy in external_strategies:
                        runs.append(
                            evaluate_external_extractor(
                                strategy=strategy,
                                tasks=tasks,
                                budget_tokens=budget,
                                counter=counter,
                            )
                        )
                if batch_tasks and not args.no_batch:
                    batch_report = evaluate_batch_tasks(
                        batch_tasks=batch_tasks,
                        base_url=srv.base_url,
                        pleb_bin=args.pleb_bin,
                        budget_tokens=args.batch_budget,
                        counter=counter,
                    )
            if args.cef_track and spa_tasks:
                cef_report = evaluate_cef_spa_track(
                    spa_tasks=spa_tasks,
                    base_url=srv.base_url,
                    pleb_bin=args.pleb_bin,
                    budget_tokens=args.cef_budget,
                    counter=counter,
                )

    live_report = None
    if args.live_track or args.live_only:
        live_competitors = [
            c.strip() for c in args.live_competitors.split(",") if c.strip()
        ]
        live_report = evaluate_live_track(
            live_tasks=live_tasks,
            pleb_bin=args.pleb_bin,
            budget_tokens=args.live_budget,
            competitors=live_competitors,
            counter=counter,
        )

    if identity != run_identity(args.pleb_bin):
        parser.error("binary or evaluation contract changed during the run")
    report = {
        **identity,
        "tokenizer": counter.name,
        "pleb_bin": args.pleb_bin,
        "task_count": len(tasks),
        "answerable_count": sum(1 for t in tasks if t["answerable"]),
        "wild_count": sum(1 for t in tasks if t["family"] == "wild_production_docs"),
        "unavailable_count": sum(1 for t in tasks if not t["answerable"]),
        "runs": runs,
        "batch_track": batch_report,
        "cef_track": cef_report,
        "live_track": live_report,
    }
    if runs:
        print_markdown_report(report)
    if batch_report is not None:
        print_batch_markdown_report(batch_report)
    if cef_report is not None:
        print_cef_markdown_report(cef_report)
    if live_report is not None:
        print_live_markdown_report(live_report)
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
