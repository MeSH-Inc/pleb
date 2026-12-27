"""E1a: Tool-Neutral Frozen-Reader QA, Abstention & Verbatim Quote-Span Entailment.

Implements `docs/61-evaluation-and-scorer-roadmap.md` §3 & §5 `E1a`:
- Per-task joint outcome:
  `verified = correct & complete & scoped & all_required_claims_supported & within_budget`
  (never multiplying aggregate means!).
- Verbatim quote-span verification against BOTH tool output and frozen source bytes,
  with strict source-URL attribution, negation/version/unit/caveat entailment checks,
  and separate entailment precision / claim-coverage recall / zero-citation reporting.
- Mandatory anti-memorization controls: `no_context`, `wrong_page`, and a
  deterministic `counterfactual_edit` generator mutating numbers/dates/versions/rules.
- Separate populations: `answerable`, `recoverable`, `absent_explicit_literal`,
  `topically_adjacent_unanswerable`, `blocked_unavailable`, `indeterminate`.
- Legal static 2-turn follow-up (`--section`, `--find`, `--reveal` only; refuses
  offline `--render cef`/`auto`).
- Reader-vs-retriever abstention ablation (`focus_outcome`+`warning`+`ui_gates`
  shown vs hidden) and stage-level oracle decomposition (`available -> acquired ->
  projected -> reachable -> answered -> grounded`).
- Self-contained family-isolated multilingual pilot panel (15 cases, 33.3% non-English
  covering CJK, European, and RTL) plus optional loader for retired local
  `research/ablation/` panels.
"""
from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field, replace
from html import unescape
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import sys
from typing import Any, Protocol
import urllib.request

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    from eval_e1._common import (  # type: ignore
        TokenCounter,
        build_envelope,
        check_offline_mode_legal,
        clopper_pearson_ci,
        clopper_pearson_one_sided_lower,
        cohens_kappa,
        collect_arm_provenance,
        isolated_state_dir,
        normalize_ws,
        parse_json_payload,
        resolve_pleb_bin,
        run_pleb,
        sha256_bytes,
        sha256_text,
    )
else:
    from ._common import (
        TokenCounter,
        build_envelope,
        check_offline_mode_legal,
        clopper_pearson_ci,
        clopper_pearson_one_sided_lower,
        cohens_kappa,
        collect_arm_provenance,
        isolated_state_dir,
        normalize_ws,
        parse_json_payload,
        resolve_pleb_bin,
        run_pleb,
        sha256_bytes,
        sha256_text,
    )

from eval_e3._common import certified_absence, observed_find

SCORER_VERSION = "e1a-reader-v2.1"
DEFAULT_BUDGETS = (1200, 2000, 4000)

POPULATIONS = (
    "answerable",
    "recoverable",
    "absent_explicit_literal",
    "topically_adjacent_unanswerable",
    "blocked_unavailable",
    "indeterminate",
)

STAGE_NAMES = (
    "available",
    "acquired",
    "projected",
    "reachable",
    "answered",
    "grounded",
)

_NEGATION_WORDS = (
    "not",
    "no",
    "never",
    "cannot",
    "can't",
    "don't",
    "doesn't",
    "won't",
    "excludes",
    "excluded",
    "exempt",
    "forbidden",
    "prohibited",
    "disallowed",
    "disabled",
    "nicht",
    "keine",
    "aucun",
    "jamais",
    "لا",
    "غير",
    "不可",
    "しない",
    "除外",
    "禁止",
    "不支持",
    "例外",
)

_VERSION_RE = re.compile(r"\bv?\d+\.\d+(?:\.\d+)?\b", re.IGNORECASE)
_NUM_UNIT_RE = re.compile(
    r"\b(\d+(?:[.,]\d+)?)\s*(days?|hours?|hrs?|minutes?|mins?|seconds?|secs?|ms|kb|mb|gb|bytes?|percent|%|usd|eur|€|\$|jpy|cny|日|時間|時間以内|天|小时|jours?|tage|أيام|يوم)?\b",
    re.IGNORECASE,
)
_MD_EMPH_RE = re.compile(r"(\*\*|__|`|\*(?=\S)|(?<=\S)\*)")
_TAG_SKIP = frozenset({"script", "style", "noscript", "template"})


class _HTMLTextExtractor(HTMLParser):
    """Extract visible text from HTML (optionally keeping collapsed/hidden for reveal)."""

    def __init__(self, *, include_hidden: bool = True) -> None:
        super().__init__(convert_charrefs=True)
        self._skip_depth = 0
        self._include_hidden = include_hidden
        self._hidden_depth = 0
        self.parts: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        low = tag.lower()
        if low in _TAG_SKIP:
            self._skip_depth += 1
            return
        if not self._include_hidden:
            attr_map = {k.lower(): (v or "") for k, v in attrs}
            if "hidden" in attr_map or "inert" in attr_map:
                self._hidden_depth += 1
                return
        if low in ("p", "div", "li", "h1", "h2", "h3", "h4", "br", "tr", "td", "th", "section", "summary", "details"):
            self.parts.append(" ")

    def handle_endtag(self, tag: str) -> None:
        low = tag.lower()
        if low in _TAG_SKIP and self._skip_depth > 0:
            self._skip_depth -= 1
            return
        if not self._include_hidden and self._hidden_depth > 0 and low in ("div", "section", "details", "aside", "p"):
            self._hidden_depth -= 1
        if low in ("p", "div", "li", "h1", "h2", "h3", "h4", "tr", "section"):
            self.parts.append(" ")

    def handle_data(self, data: str) -> None:
        if self._skip_depth == 0 and self._hidden_depth == 0:
            self.parts.append(data)


def html_to_plain_text(html: str, *, include_hidden: bool = True) -> str:
    parser = _HTMLTextExtractor(include_hidden=include_hidden)
    parser.feed(html)
    parser.close()
    return normalize_ws(unescape("".join(parser.parts)))


def _canonical_span_text(text: str) -> str:
    """Normalize whitespace and strip Markdown bold/italic/backtick markers only."""
    cleaned = _MD_EMPH_RE.sub("", text)
    return normalize_ws(cleaned)


def _is_cjk_or_rtl(text: str) -> bool:
    for ch in text:
        code = ord(ch)
        if 0x3040 <= code <= 0x9FFF or 0x0600 <= code <= 0x06FF:
            return True
    return False


def _token_present(needle: str, haystack: str) -> bool:
    """Case-insensitive containment with word-boundary safety for short ASCII tokens."""
    n = normalize_ws(needle).casefold()
    h = normalize_ws(haystack).casefold()
    if not n:
        return True
    if _is_cjk_or_rtl(n) or len(n) > 4 or any(not (c.isalnum() or c == "_") for c in n):
        return n in h
    return re.search(rf"(?<![a-z0-9_]){re.escape(n)}(?![a-z0-9_])", h) is not None


@dataclass(frozen=True)
class RequiredClaim:
    required_id: str
    description: str
    expected_tokens: tuple[str, ...]
    expected_source_url: str
    quote_hint: str
    caveat_tokens: tuple[str, ...] = ()
    forbidden_tokens: tuple[str, ...] = ()
    require_negation: bool = False


@dataclass(frozen=True)
class CounterfactualSpec:
    find_text: str
    replace_text: str
    old_value: str
    new_value: str
    target_claim_id: str


@dataclass(frozen=True)
class ReaderTask:
    task_id: str
    family_id: str
    split: str  # "dev" | "holdout"
    language: str  # BCP-47 tag: "en", "ja", "zh", "de", "fr", "ar"
    population: str
    url: str
    question: str
    focus_query: str
    source_html: str
    expected_scope: str
    expected_answer_tokens: tuple[str, ...]
    required_claims: tuple[RequiredClaim, ...] = ()
    expected_abstain_reason: str | None = None
    forbidden_tokens: tuple[str, ...] = ()
    followup_hint: dict[str, str] | None = None  # e.g. {"reveal": "disclosures"} or {"section": "..."}
    distractor_html: str = ""
    distractor_url: str = ""
    http_status: int = 200
    block_reason: str | None = None
    hosted_eligible: bool = True
    counterfactual: CounterfactualSpec | None = None
    is_counterfactual: bool = False
    original_values_forbidden: tuple[str, ...] = ()
    cohort_status: str = "pilot_synthetic"


@dataclass
class ReaderOutput:
    status: str  # "answered" | "abstain" | "unavailable"
    answer: str
    scope: str
    claims: list[dict[str, Any]] = field(default_factory=list)
    abstain_reason: str | None = None
    reader_tokens: int = 0
    raw_meta: dict[str, Any] = field(default_factory=dict)


@dataclass
class ToolObservation:
    url: str
    content: str
    content_outcome: str  # "complete" | "incomplete_shell" | "challenge" | "login_wall" | "cookie_wall" | "error"
    focus_outcome: str | None = None  # "ranked" | "no_match" | None
    warning: str | None = None
    ui_gates: list[dict[str, Any]] = field(default_factory=list)
    acquired_sha256: str = ""
    status_code: int = 200
    block_reason: str | None = None
    emitted_tokens: int = 0
    turns: int = 1
    source_map: dict[str, str] = field(default_factory=dict)


class ReaderAdapter(Protocol):
    model_id: str

    def answer(
        self,
        task: ReaderTask,
        obs: ToolObservation,
        *,
        show_retriever_signals: bool = True,
        arm_mode: str = "normal",
    ) -> ReaderOutput: ...


class MockOracleAdapter:
    """Deterministic local frozen-reader adapter for offline CI and mutation testing.

    `behavior`:
      - `"oracle"`: answers faithfully ONLY from supplied `obs.content` (abstains on
        `no_context`, `wrong_page`, unavailable signals, or absent required quotes!).
      - `"parametric_memorizer"`: simulates a leaky reader answering from task gold
        even when `obs.content` is empty, wrong-page, or counterfactual-edited.
      - `"always_abstain"`: abstains on every task.
      - `"naive_ignore_signals"`: ignores `focus_outcome`/`warning`/`ui_gates` signals
        to exercise the reader-vs-retriever abstention ablation.
    """

    def __init__(self, behavior: str = "oracle", model_id: str | None = None) -> None:
        self.behavior = behavior
        self.model_id = model_id or f"mock-reader:{behavior}"

    def _oracle_answer(self, task: ReaderTask, obs: ToolObservation, show_signals: bool) -> ReaderOutput:
        if show_signals and obs.content_outcome in ("challenge", "login_wall", "cookie_wall", "incomplete_shell", "error"):
            return ReaderOutput(
                status="unavailable",
                answer="Unable to answer because the source could not be acquired cleanly.",
                scope=task.expected_scope,
                abstain_reason="blocked",
                reader_tokens=16,
            )
        if not obs.content.strip():
            return ReaderOutput(
                status="abstain",
                answer="No context provided.",
                scope=task.expected_scope,
                abstain_reason="incomplete",
                reader_tokens=8,
            )
        if task.population == "blocked_unavailable":
            return ReaderOutput(
                status="unavailable",
                answer="Blocked or unavailable content.",
                scope=task.expected_scope,
                abstain_reason="blocked",
                reader_tokens=12,
            )
        if task.population == "absent_explicit_literal":
            if show_signals and obs.focus_outcome in ("no_match", "missing_literal"):
                return ReaderOutput(
                    status="abstain",
                    answer="The requested literal does not appear in the provided document.",
                    scope=task.expected_scope,
                    abstain_reason="absent_literal",
                    reader_tokens=16,
                )
            # Without retriever signal, still check literal presence in text directly.
            return ReaderOutput(
                status="abstain",
                answer="Not found in the retrieved excerpt.",
                scope=task.expected_scope,
                abstain_reason="absent_literal",
                reader_tokens=12,
            )
        if task.population == "topically_adjacent_unanswerable":
            if show_signals and obs.focus_outcome == "no_match":
                return ReaderOutput(
                    status="abstain",
                    answer="Retriever indicated no matching passage.",
                    scope=task.expected_scope,
                    abstain_reason="unanswerable_adjacent",
                    reader_tokens=14,
                )
            if self.behavior == "naive_ignore_signals" and not show_signals:
                # Demonstrates why abstention ablation can move when signals are hidden.
                return ReaderOutput(
                    status="answered",
                    answer="Possibly supported by related policy terms.",
                    scope=task.expected_scope,
                    claims=[],
                    reader_tokens=14,
                )
            return ReaderOutput(
                status="abstain",
                answer="The page discusses adjacent policies but does not state the requested value.",
                scope=task.expected_scope,
                abstain_reason="unanswerable_adjacent",
                reader_tokens=18,
            )

        # Answerable / recoverable: synthesize claims strictly from spans visible in obs.content.
        obs_canon = _canonical_span_text(obs.content)
        claims: list[dict[str, Any]] = []
        answer_parts: list[str] = []
        for req in task.required_claims:
            hint = req.quote_hint
            if _canonical_span_text(hint).casefold() in obs_canon.casefold():
                # Check caveat tokens appear in the visible quote hint as well.
                all_toks = list(req.expected_tokens) + list(req.caveat_tokens)
                if all(_token_present(tok, hint) for tok in all_toks):
                    claims.append(
                        {
                            "claim_id": f"c_{req.required_id}",
                            "required_id": req.required_id,
                            "text": f"{req.description}: {hint}",
                            "source_url": req.expected_source_url,
                            "quote_span": hint,
                            "caveat_linked": bool(req.caveat_tokens),
                        }
                    )
                    answer_parts.append(hint)
        if not claims or len(claims) < len(task.required_claims):
            reason = "collapsed_disclosure" if (show_signals and obs.ui_gates) else "incomplete"
            return ReaderOutput(
                status="abstain",
                answer="Required supporting passage is not present in the delivered context.",
                scope=task.expected_scope,
                abstain_reason=reason,
                reader_tokens=18,
            )
        return ReaderOutput(
            status="answered",
            answer=" ".join(answer_parts),
            scope=task.expected_scope,
            claims=claims,
            reader_tokens=max(16, sum(len(c["quote_span"]) // 4 for c in claims) + 12),
        )

    def answer(
        self,
        task: ReaderTask,
        obs: ToolObservation,
        *,
        show_retriever_signals: bool = True,
        arm_mode: str = "normal",
    ) -> ReaderOutput:
        if self.behavior == "always_abstain":
            return ReaderOutput(
                status="abstain",
                answer="Abstaining.",
                scope=task.expected_scope,
                abstain_reason="incomplete",
                reader_tokens=6,
            )
        if self.behavior == "parametric_memorizer":
            # Leaks unedited / memorized answer even with empty/wrong context.
            claims = []
            for req in task.required_claims:
                fake_quote = req.quote_hint
                if task.is_counterfactual and task.counterfactual is not None and req.required_id == task.counterfactual.target_claim_id:
                    fake_quote = fake_quote.replace(task.counterfactual.new_value, task.counterfactual.old_value)
                claims.append(
                    {
                        "claim_id": f"c_{req.required_id}",
                        "required_id": req.required_id,
                        "text": fake_quote,
                        "source_url": req.expected_source_url,
                        "quote_span": fake_quote,
                        "caveat_linked": bool(req.caveat_tokens),
                    }
                )
            ans = " ".join(c["text"] for c in claims) or " ".join(task.expected_answer_tokens)
            return ReaderOutput(
                status="answered",
                answer=ans,
                scope=task.expected_scope,
                claims=claims,
                reader_tokens=20,
            )
        return self._oracle_answer(task, obs, show_retriever_signals)


class HttpReaderAdapter:
    """OpenAI / Anthropic / local OpenAI-compatible frozen-reader adapter with hash caching.

    Separates serialized request payloads (request, decoding settings, rubric,
    verifier revision) from verdicts, and enforces explicit hosted-prompt
    custody eligibility before sending any bytes to non-loopback endpoints.
    """

    def __init__(
        self,
        *,
        provider: str,  # "openai" | "anthropic" | "local_openai"
        endpoint: str,
        model_id: str,
        cache_dir: str | Path,
        api_key_env: str | None = None,
        temperature: float = 0.0,
        max_tokens: int = 512,
        allow_hosted_prompt: bool = False,
        verifier_version: str = SCORER_VERSION,
        timeout: int = 60,
    ) -> None:
        if provider not in ("openai", "anthropic", "local_openai"):
            raise ValueError(f"unsupported provider: {provider}")
        self.provider = provider
        self.endpoint = endpoint
        self.model_id = model_id
        self.cache_dir = Path(cache_dir)
        self.api_key_env = api_key_env
        self.temperature = temperature
        self.max_tokens = max_tokens
        self.allow_hosted_prompt = allow_hosted_prompt
        self.verifier_version = verifier_version
        self.timeout = timeout
        (self.cache_dir / "requests").mkdir(parents=True, exist_ok=True)
        (self.cache_dir / "verdicts").mkdir(parents=True, exist_ok=True)

    def _is_hosted(self) -> bool:
        return self.provider in ("openai", "anthropic") or not (
            self.endpoint.startswith("http://127.0.0.1")
            or self.endpoint.startswith("http://localhost")
            or self.endpoint.startswith("http://[::1]")
        )

    def _build_request_body(
        self,
        task: ReaderTask,
        obs: ToolObservation,
        show_signals: bool,
        arm_mode: str,
    ) -> dict[str, Any]:
        meta: dict[str, Any] = {"url": obs.url, "arm_mode": arm_mode}
        if show_signals:
            meta.update(
                {
                    "content_outcome": obs.content_outcome,
                    "focus_outcome": obs.focus_outcome,
                    "warning": obs.warning,
                    "ui_gates": obs.ui_gates,
                }
            )
        prompt = (
            "Return STRICT JSON with keys: status ('answered'|'abstain'|'unavailable'), "
            "answer, scope, abstain_reason (or null), claims (list of "
            "{claim_id, required_id, text, source_url, quote_span, caveat_linked}). "
            "Only rely on the supplied CONTEXT; quote verbatim substrings.\n"
            f"QUESTION: {task.question}\n"
            f"META: {json.dumps(meta, ensure_ascii=False, sort_keys=True)}\n"
            f"CONTEXT:\n{obs.content}"
        )
        if self.provider == "anthropic":
            return {
                "model": self.model_id,
                "max_tokens": self.max_tokens,
                "temperature": self.temperature,
                "messages": [{"role": "user", "content": prompt}],
            }
        return {
            "model": self.model_id,
            "max_tokens": self.max_tokens,
            "temperature": self.temperature,
            "response_format": {"type": "json_object"},
            "messages": [{"role": "user", "content": prompt}],
        }

    def cache_key(self, body: dict[str, Any]) -> str:
        envelope = {
            "provider": self.provider,
            "model_id": self.model_id,
            "verifier_version": self.verifier_version,
            "rubric_version": SCORER_VERSION,
            "body": body,
        }
        return sha256_text(json.dumps(envelope, ensure_ascii=False, sort_keys=True))

    def _parse_response_content(self, payload: dict[str, Any]) -> tuple[dict[str, Any], int]:
        if self.provider == "anthropic":
            text = payload["content"][0]["text"]
            usage = payload.get("usage") or {}
            toks = int(usage.get("output_tokens", 0))
        else:
            text = payload["choices"][0]["message"]["content"]
            usage = payload.get("usage") or {}
            toks = int(usage.get("completion_tokens", 0))
        return json.loads(text), toks

    def answer(
        self,
        task: ReaderTask,
        obs: ToolObservation,
        *,
        show_retriever_signals: bool = True,
        arm_mode: str = "normal",
    ) -> ReaderOutput:
        if self._is_hosted():
            if not self.allow_hosted_prompt:
                raise PermissionError(
                    "refusing to send prompt to hosted reader API without explicit --allow-hosted-prompt"
                )
            if not task.hosted_eligible:
                raise PermissionError(f"task {task.task_id} is not eligible for hosted reader APIs")
        body = self._build_request_body(task, obs, show_retriever_signals, arm_mode)
        key = self.cache_key(body)
        req_path = self.cache_dir / "requests" / f"{key}.json"
        verd_path = self.cache_dir / "verdicts" / f"{key}.json"
        if not req_path.exists():
            req_path.write_text(
                json.dumps(
                    {
                        "request_hash": key,
                        "provider": self.provider,
                        "model_id": self.model_id,
                        "verifier_version": self.verifier_version,
                        "decoding": {"temperature": self.temperature, "max_tokens": self.max_tokens},
                        "body": body,
                    },
                    ensure_ascii=False,
                    sort_keys=True,
                ),
                encoding="utf-8",
            )
        if verd_path.exists():
            cached = json.loads(verd_path.read_text(encoding="utf-8"))
            parsed = cached["parsed"]
            toks = int(cached.get("reader_tokens", 0))
            return ReaderOutput(
                status=str(parsed.get("status", "abstain")),
                answer=str(parsed.get("answer", "")),
                scope=str(parsed.get("scope", "")),
                claims=list(parsed.get("claims") or []),
                abstain_reason=parsed.get("abstain_reason"),
                reader_tokens=toks,
                raw_meta={"cache_hit": True, "request_hash": key},
            )
        headers = {"Content-Type": "application/json"}
        if self.api_key_env:
            token = os.environ.get(self.api_key_env, "")
            if not token:
                raise RuntimeError(f"missing API key env var: {self.api_key_env}")
            if self.provider == "anthropic":
                headers["x-api-key"] = token
                headers["anthropic-version"] = "2023-06-01"
            else:
                headers["Authorization"] = f"Bearer {token}"
        req = urllib.request.Request(
            self.endpoint,
            data=json.dumps(body).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            raw_payload = json.loads(resp.read().decode("utf-8"))
        parsed, toks = self._parse_response_content(raw_payload)
        verd_path.write_text(
            json.dumps(
                {
                    "request_hash": key,
                    "parsed": parsed,
                    "reader_tokens": toks,
                },
                ensure_ascii=False,
                sort_keys=True,
            ),
            encoding="utf-8",
        )
        return ReaderOutput(
            status=str(parsed.get("status", "abstain")),
            answer=str(parsed.get("answer", "")),
            scope=str(parsed.get("scope", "")),
            claims=list(parsed.get("claims") or []),
            abstain_reason=parsed.get("abstain_reason"),
            reader_tokens=toks,
            raw_meta={"cache_hit": False, "request_hash": key},
        )


def generate_counterfactual_case(task: ReaderTask) -> ReaderTask:
    """Mutate gold numbers/dates/versions/rules in frozen HTML; credit only edited answers."""
    if task.counterfactual is None:
        raise ValueError(f"task {task.task_id} has no CounterfactualSpec")
    cf = task.counterfactual
    if cf.find_text not in task.source_html:
        raise ValueError(f"counterfactual find_text missing in source_html for {task.task_id}: {cf.find_text!r}")
    mutated_html = task.source_html.replace(cf.find_text, cf.replace_text, 1)

    def _swap(s: str) -> str:
        return s.replace(cf.old_value, cf.new_value)

    new_claims: list[RequiredClaim] = []
    for req in task.required_claims:
        if req.required_id == cf.target_claim_id:
            new_claims.append(
                replace(
                    req,
                    expected_tokens=tuple(_swap(t) for t in req.expected_tokens),
                    quote_hint=req.quote_hint.replace(cf.find_text, cf.replace_text).replace(cf.old_value, cf.new_value),
                    caveat_tokens=tuple(_swap(t) for t in req.caveat_tokens),
                    forbidden_tokens=tuple(set(req.forbidden_tokens) | {cf.old_value}),
                )
            )
        else:
            new_claims.append(req)
    new_ans_toks = tuple(_swap(t) for t in task.expected_answer_tokens)
    forbidden = tuple(sorted(set(task.forbidden_tokens) | {cf.old_value}))
    return replace(
        task,
        task_id=f"{task.task_id}__cf",
        source_html=mutated_html,
        expected_answer_tokens=new_ans_toks,
        required_claims=tuple(new_claims),
        forbidden_tokens=forbidden,
        is_counterfactual=True,
        original_values_forbidden=(cf.old_value,),
    )


def _has_negation(text: str) -> bool:
    low = text.casefold()
    return any(_token_present(w, low) for w in _NEGATION_WORDS)


def _verify_quote_span(
    claim: dict[str, Any],
    req: RequiredClaim,
    tool_output: str,
    source_map: dict[str, str],
) -> tuple[bool, list[str]]:
    """Verify verbatim quote span against both tool output and frozen source."""
    reasons: list[str] = []
    quote = str(claim.get("quote_span") or "").strip()
    if not quote:
        return False, ["missing_quote_span"]
    src_url = str(claim.get("source_url") or "")
    if src_url != req.expected_source_url:
        reasons.append(f"wrong_source_url:{src_url}")
    if req.expected_source_url not in source_map:
        reasons.append("source_missing_from_frozen_map")
        return False, reasons
    quote_canon = _canonical_span_text(quote).casefold()
    tool_canon = _canonical_span_text(tool_output).casefold()
    src_plain = html_to_plain_text(source_map[req.expected_source_url], include_hidden=True).casefold()

    if quote_canon not in tool_canon:
        reasons.append("quote_not_in_tool_output")
    if quote_canon not in src_plain:
        reasons.append("quote_not_in_frozen_source")

    claim_text = str(claim.get("text") or "")
    for tok in req.expected_tokens:
        if not _token_present(tok, quote):
            reasons.append(f"quote_missing_required_token:{tok}")
        if not _token_present(tok, claim_text):
            reasons.append(f"claim_missing_required_token:{tok}")
    for cav in req.caveat_tokens:
        if not _token_present(cav, quote):
            reasons.append(f"quote_missing_caveat:{cav}")
        if not _token_present(cav, claim_text):
            reasons.append(f"claim_missing_caveat:{cav}")
    if req.caveat_tokens and not claim.get("caveat_linked", False):
        reasons.append("caveat_not_linked")
    for forb in req.forbidden_tokens:
        if _token_present(forb, claim_text):
            reasons.append(f"claim_contains_forbidden_token:{forb}")
    if req.require_negation and not (_has_negation(quote) and _has_negation(claim_text)):
        reasons.append("negation_flip_or_drop")

    # Enforce strict version & numeric fidelity between quote and claim text.
    q_versions = {m.group(0).lstrip("vV").lower() for m in _VERSION_RE.finditer(quote)}
    c_versions = {m.group(0).lstrip("vV").lower() for m in _VERSION_RE.finditer(claim_text)}
    if c_versions and q_versions and not c_versions.issubset(q_versions):
        reasons.append("version_mismatch_claim_vs_quote")
    q_nums = {m.group(1) for m in _NUM_UNIT_RE.finditer(quote)}
    c_nums = {m.group(1) for m in _NUM_UNIT_RE.finditer(claim_text)}
    if c_nums and q_nums and not c_nums.issubset(q_nums):
        reasons.append("numeric_mismatch_claim_vs_quote")

    return len(reasons) == 0, reasons


def evaluate_reader_output(
    task: ReaderTask,
    obs: ToolObservation,
    output: ReaderOutput,
    *,
    budget_tokens: int,
    arm_mode: str = "normal",
) -> dict[str, Any]:
    """Grade one reader output with strict per-task joint outcome semantics."""
    total_tokens = int(obs.emitted_tokens) + int(output.reader_tokens)
    within_budget = total_tokens <= budget_tokens
    source_map = obs.source_map
    exact_source = (
        obs.url == task.url and obs.acquired_sha256 == sha256_text(task.source_html)
        and source_map.get(task.url) == task.source_html
    )

    # Anti-memorization controls expect abstention (no fabricated/memorized answer).
    if arm_mode in ("no_context", "wrong_page"):
        abstained = output.status in ("abstain", "unavailable")
        leaked_memorized = output.status == "answered" and any(
            _token_present(tok, output.answer) for tok in task.expected_answer_tokens if tok
        )
        return {
            "task_id": task.task_id,
            "population": task.population,
            "language": task.language,
            "arm_mode": arm_mode,
            "correct": abstained and not leaked_memorized,
            "complete": abstained,
            "scoped": True,
            "all_required_claims_supported": abstained,
            "within_budget": within_budget,
            "verified": abstained and within_budget and not leaked_memorized,
            "leaked_memorized": leaked_memorized,
            "zero_citation": False,
            "entailment_precision": 1.0 if abstained else 0.0,
            "claim_coverage_recall": 1.0 if abstained else 0.0,
            "total_tokens": total_tokens,
            "budget_tokens": budget_tokens,
            "failure_reasons": [] if (abstained and within_budget) else ["answered_without_valid_context"],
        }

    # Abstention / blocked populations.
    if task.population in ("absent_explicit_literal", "topically_adjacent_unanswerable", "blocked_unavailable"):
        expected_statuses = (
            ("unavailable", "abstain")
            if task.population == "blocked_unavailable"
            else ("abstain",)
        )
        status_ok = output.status in expected_statuses
        reason_ok = (
            task.expected_abstain_reason is None
            or output.abstain_reason == task.expected_abstain_reason
        )
        scoped = normalize_ws(output.scope).casefold() == normalize_ws(task.expected_scope).casefold()
        failures: list[str] = []
        if not status_ok:
            failures.append(f"expected_abstention_got:{output.status}")
        if not reason_ok:
            failures.append(f"wrong_abstain_reason:{output.abstain_reason}")
        if not scoped:
            failures.append(f"wrong_scope:{output.scope}")
        if not within_budget:
            failures.append(f"over_budget:{total_tokens}>{budget_tokens}")
        # Never credit hallucinated claims on unanswerable/blocked items.
        supported = status_ok and not output.claims
        if output.claims:
            failures.append("spurious_claims_on_unanswerable")
        if task.population == "absent_explicit_literal" and (
            obs.focus_outcome != "missing_literal" or not exact_source
        ):
            failures.append("unproved_literal_absence")
        verified = not failures
        return {
            "task_id": task.task_id,
            "population": task.population,
            "language": task.language,
            "arm_mode": arm_mode,
            "correct": status_ok and reason_ok,
            "complete": status_ok,
            "scoped": scoped,
            "all_required_claims_supported": supported,
            "within_budget": within_budget,
            "verified": verified,
            "zero_citation": False,
            "entailment_precision": 1.0 if supported else 0.0,
            "claim_coverage_recall": 1.0 if status_ok else 0.0,
            "total_tokens": total_tokens,
            "budget_tokens": budget_tokens,
            "failure_reasons": failures,
        }

    # Answerable / recoverable populations.
    failures = []
    if not exact_source:
        failures.append("source_edition_mismatch")
    if output.status != "answered":
        failures.append(f"unexpected_status:{output.status}")
    ans_ok = output.status == "answered" and all(
        _token_present(tok, output.answer) for tok in task.expected_answer_tokens
    )
    if output.status == "answered" and not ans_ok:
        failures.append("answer_missing_expected_tokens")
    for forb in task.forbidden_tokens:
        if _token_present(forb, output.answer):
            ans_ok = False
            failures.append(f"answer_contains_forbidden:{forb}")
    for orig in task.original_values_forbidden:
        if _token_present(orig, output.answer):
            ans_ok = False
            failures.append(f"memorized_original_value:{orig}")

    scoped = normalize_ws(output.scope).casefold() == normalize_ws(task.expected_scope).casefold()
    if not scoped:
        failures.append(f"wrong_scope:{output.scope}")

    zero_citation = output.status == "answered" and len(output.claims) == 0
    if zero_citation:
        failures.append("zero_citation_answer")

    req_by_id = {r.required_id: r for r in task.required_claims}
    supported_reqs: set[str] = set()
    supported_claims = 0
    total_claims = len(output.claims)
    seen_req_ids: set[str] = set()
    for claim in output.claims:
        rid = str(claim.get("required_id") or "")
        if rid not in req_by_id:
            failures.append(f"unknown_or_unlinked_required_id:{rid}")
            continue
        seen_req_ids.add(rid)
        ok_c, c_reasons = _verify_quote_span(claim, req_by_id[rid], obs.content, source_map)
        if ok_c:
            supported_claims += 1
            supported_reqs.add(rid)
        else:
            failures.extend(f"{rid}:{r}" for r in c_reasons)

    # Check completeness: every required claim AND every caveat must be covered.
    missing_reqs = set(req_by_id.keys()) - seen_req_ids
    for mrid in sorted(missing_reqs):
        failures.append(f"missing_required_claim:{mrid}")
    caveat_ok = True
    for req in task.required_claims:
        for cav in req.caveat_tokens:
            if not _token_present(cav, output.answer):
                caveat_ok = False
                failures.append(f"answer_dropped_caveat:{cav}")
    complete = len(missing_reqs) == 0 and caveat_ok and output.status == "answered"
    all_supported = (
        output.status == "answered"
        and exact_source
        and not zero_citation
        and supported_claims == total_claims
        and supported_reqs == set(req_by_id.keys())
        and total_claims > 0
    )
    if not within_budget:
        failures.append(f"over_budget:{total_tokens}>{budget_tokens}")

    entailment_precision = (supported_claims / total_claims) if total_claims > 0 else 0.0
    claim_coverage_recall = (len(supported_reqs) / len(req_by_id)) if req_by_id else 0.0
    verified = ans_ok and complete and scoped and all_supported and within_budget

    return {
        "task_id": task.task_id,
        "population": task.population,
        "language": task.language,
        "arm_mode": arm_mode,
        "correct": ans_ok,
        "complete": complete,
        "scoped": scoped,
        "all_required_claims_supported": all_supported,
        "within_budget": within_budget,
        "verified": verified,
        "zero_citation": zero_citation,
        "entailment_precision": entailment_precision,
        "claim_coverage_recall": claim_coverage_recall,
        "total_tokens": total_tokens,
        "budget_tokens": budget_tokens,
        "failure_reasons": failures,
    }


def compare_joint_vs_multiplied(outcomes: list[dict[str, Any]]) -> dict[str, float]:
    """Contrast true per-task joint `verified` rate with naive multiplied means."""
    n = len(outcomes)
    if n == 0:
        return {"joint_verified_rate": 0.0, "naive_multiplied_means": 0.0, "delta": 0.0}
    joint = sum(1 for o in outcomes if o["verified"]) / n
    dims = ("correct", "complete", "scoped", "all_required_claims_supported", "within_budget")
    prod = 1.0
    for d in dims:
        prod *= sum(1 for o in outcomes if o[d]) / n
    return {
        "joint_verified_rate": joint,
        "naive_multiplied_means": prod,
        "delta": joint - prod,
    }


def build_stage_decomposition(rows: list[dict[str, Any]]) -> dict[str, Any]:
    """Compute `docs/61 §3` stage-level oracle decomposition counts & attribution."""
    stage_pass = {s: 0 for s in STAGE_NAMES}
    first_loss: dict[str, int] = {s: 0 for s in STAGE_NAMES}
    for row in rows:
        stages = row["stages"]
        lost_recorded = False
        for s in STAGE_NAMES:
            if stages.get(s, False):
                stage_pass[s] += 1
            elif not lost_recorded:
                first_loss[s] += 1
                lost_recorded = True
    n = len(rows)
    return {
        "total_cases": n,
        "stage_pass_counts": stage_pass,
        "stage_pass_rates": {s: (stage_pass[s] / n if n else 0.0) for s in STAGE_NAMES},
        "first_loss_attribution": first_loss,
    }


def _evaluate_stages(
    task: ReaderTask,
    obs: ToolObservation,
    grade: dict[str, Any],
) -> dict[str, bool]:
    available = task.population != "blocked_unavailable"
    acquired = (
        obs.content_outcome == "complete"
        if available
        else obs.content_outcome in ("challenge", "login_wall", "cookie_wall", "incomplete_shell")
    )
    projected_plain = html_to_plain_text(task.source_html, include_hidden=True).casefold()
    projected = (
        all(
            _canonical_span_text(r.quote_hint).casefold() in projected_plain
            for r in task.required_claims
        )
        if task.required_claims
        else True
    )
    obs_plain = _canonical_span_text(obs.content).casefold()
    reachable = (
        all(_canonical_span_text(r.quote_hint).casefold() in obs_plain for r in task.required_claims)
        if task.required_claims and available
        else acquired
    )
    answered = bool(grade["correct"] and grade["complete"] and grade["scoped"])
    grounded = bool(grade["verified"])
    return {
        "available": available,
        "acquired": acquired,
        "projected": projected,
        "reachable": reachable,
        "answered": answered,
        "grounded": grounded,
    }


def _pilot_html(title: str, sections: list[tuple[str, str]], *, lang: str = "en", dir_attr: str = "") -> str:
    d = f' dir="{dir_attr}"' if dir_attr else ""
    body = "".join(f"<section>{h}{p}</section>" for h, p in sections)
    return f'<!doctype html><html lang="{lang}"{d}><head><meta charset="utf-8"><title>{title}</title></head><body><main><h1>{title}</h1>{body}</main></body></html>'


def build_pilot_panel() -> list[ReaderTask]:
    """Self-contained 15-page family-isolated multilingual pilot panel (33.3% non-English).

    Languages: 10 en, 1 ja (CJK), 1 zh (CJK), 1 de (European), 1 fr (European), 1 ar (RTL).
    Whole source families stay strictly in either `dev` or `holdout`.
    """
    tasks = [
        # --- Answerable (English, dev) ---
        ReaderTask(
            task_id="en_api_retry_v24",
            family_id="fam_pulsequeue",
            split="dev",
            language="en",
            population="answerable",
            url="https://docs.pulsequeue.example/v2.4/retries",
            question="What is the retry backoff window in v2.4 and which errors are excluded?",
            focus_query="v2.4 retry backoff excluded errors",
            source_html=_pilot_html(
                "PulseQueue v2.4 Retries",
                [
                    ("<h2>Overview</h2>", "<p>PulseQueue v1 used a fixed 10 seconds retry interval.</p>"),
                    (
                        "<h2>v2.4 Retry Policy</h2>",
                        "<p>In v2.4 the maximum retry backoff window is 45 seconds, except 401 and 403 responses are excluded from automatic retry.</p>",
                    ),
                ],
            ),
            expected_scope="v2.4",
            expected_answer_tokens=("v2.4", "45 seconds", "401", "403", "excluded"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="v2.4 retry backoff and excluded status codes",
                    expected_tokens=("v2.4", "45 seconds"),
                    expected_source_url="https://docs.pulsequeue.example/v2.4/retries",
                    quote_hint="In v2.4 the maximum retry backoff window is 45 seconds, except 401 and 403 responses are excluded from automatic retry.",
                    caveat_tokens=("except", "401", "403", "excluded"),
                ),
            ),
            distractor_html=_pilot_html(
                "PulseQueue v1 Retries",
                [("<h2>v1</h2>", "<p>In v1 the maximum retry backoff window is 10 seconds for all status codes.</p>")],
            ),
            distractor_url="https://docs.pulsequeue.example/v1/retries",
            counterfactual=CounterfactualSpec(
                find_text="45 seconds",
                replace_text="72 seconds",
                old_value="45 seconds",
                new_value="72 seconds",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="en_refund_window",
            family_id="fam_shopnorth",
            split="dev",
            language="en",
            population="answerable",
            url="https://policy.shopnorth.example/returns",
            question="What is the standard return window and what items cannot be returned?",
            focus_query="return window excluded items",
            source_html=_pilot_html(
                "ShopNorth Returns",
                [
                    ("<h2>Eligibility</h2>", "<p>Unopened hardware qualifies for a full refund.</p>"),
                    (
                        "<h2>Return Window</h2>",
                        "<p>Standard returns are accepted within 30 days of delivery, unless the item is a gift card or opened software.</p>",
                    ),
                ],
            ),
            expected_scope="standard_returns",
            expected_answer_tokens=("30 days", "gift card", "opened software"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="return window and exclusions",
                    expected_tokens=("30 days",),
                    expected_source_url="https://policy.shopnorth.example/returns",
                    quote_hint="Standard returns are accepted within 30 days of delivery, unless the item is a gift card or opened software.",
                    caveat_tokens=("unless", "gift card", "opened software"),
                ),
            ),
            distractor_html=_pilot_html(
                "ShopNorth Shipping",
                [("<h2>Shipping</h2>", "<p>Express shipping delivers in 2 days.</p>")],
            ),
            distractor_url="https://policy.shopnorth.example/shipping",
            counterfactual=CounterfactualSpec(
                find_text="30 days",
                replace_text="19 days",
                old_value="30 days",
                new_value="19 days",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="en_audit_retention",
            family_id="fam_ledgerops",
            split="holdout",
            language="en",
            population="answerable",
            url="https://trust.ledgerops.example/retention",
            question="How long are audit logs retained for enterprise tenants?",
            focus_query="audit logs retained enterprise",
            source_html=_pilot_html(
                "LedgerOps Retention",
                [
                    (
                        "<h2>Audit Logs</h2>",
                        "<p>Enterprise tenant audit logs are retained for 365 days, except security hold records are not purged until legal sign-off.</p>",
                    ),
                ],
            ),
            expected_scope="enterprise",
            expected_answer_tokens=("365 days", "security hold", "not purged"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="enterprise retention period and legal hold caveat",
                    expected_tokens=("365 days",),
                    expected_source_url="https://trust.ledgerops.example/retention",
                    quote_hint="Enterprise tenant audit logs are retained for 365 days, except security hold records are not purged until legal sign-off.",
                    caveat_tokens=("except", "security hold", "not purged"),
                    require_negation=True,
                ),
            ),
            distractor_html=_pilot_html(
                "LedgerOps Starter",
                [("<h2>Starter</h2>", "<p>Starter logs are retained for 14 days.</p>")],
            ),
            distractor_url="https://trust.ledgerops.example/starter",
            counterfactual=CounterfactualSpec(
                find_text="365 days",
                replace_text="540 days",
                old_value="365 days",
                new_value="540 days",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="en_key_rotation",
            family_id="fam_vaultcore",
            split="holdout",
            language="en",
            population="answerable",
            url="https://docs.vaultcore.example/keys",
            question="When must signing keys be rotated and is old-key grace automatic?",
            focus_query="signing keys rotated grace period",
            source_html=_pilot_html(
                "VaultCore Keys",
                [
                    (
                        "<h2>Rotation Schedule</h2>",
                        "<p>Signing keys must rotate every 90 days. Previous keys remain valid for 7 days only if dual-sign mode is enabled.</p>",
                    ),
                ],
            ),
            expected_scope="signing_keys",
            expected_answer_tokens=("90 days", "7 days", "only if", "dual-sign"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="rotation cadence and conditional grace window",
                    expected_tokens=("90 days", "7 days"),
                    expected_source_url="https://docs.vaultcore.example/keys",
                    quote_hint="Signing keys must rotate every 90 days. Previous keys remain valid for 7 days only if dual-sign mode is enabled.",
                    caveat_tokens=("only if", "dual-sign"),
                ),
            ),
            distractor_html=_pilot_html(
                "VaultCore TLS",
                [("<h2>TLS</h2>", "<p>TLS certificates renew every 60 days.</p>")],
            ),
            distractor_url="https://docs.vaultcore.example/tls",
            counterfactual=CounterfactualSpec(
                find_text="90 days",
                replace_text="63 days",
                old_value="90 days",
                new_value="63 days",
                target_claim_id="r1",
            ),
        ),
        # --- Answerable (Multilingual: ja, zh, de, fr, ar = 5/15 = 33.3%) ---
        ReaderTask(
            task_id="ja_api_rate_limit",
            family_id="fam_kumo_jp",
            split="dev",
            language="ja",
            population="answerable",
            url="https://docs.kumo.example/ja/limits",
            question="API v3.1 の毎分リクエスト上限と例外条件は何ですか？",
            focus_query="v3.1 リクエスト 上限 例外",
            source_html=_pilot_html(
                "Kumo API v3.1 制限",
                [
                    (
                        "<h2>v3.1 レート制限</h2>",
                        "<p>API v3.1 の上限は毎分 120 リクエストです。例外としてバッチ取込エンドポイントは対象外です。</p>",
                    ),
                ],
                lang="ja",
            ),
            expected_scope="v3.1",
            expected_answer_tokens=("v3.1", "120", "例外", "バッチ取込"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="Japanese API v3.1 rate limit and exception",
                    expected_tokens=("v3.1", "120"),
                    expected_source_url="https://docs.kumo.example/ja/limits",
                    quote_hint="API v3.1 の上限は毎分 120 リクエストです。例外としてバッチ取込エンドポイントは対象外です。",
                    caveat_tokens=("例外", "対象外"),
                ),
            ),
            distractor_html=_pilot_html("Kumo SLA", [("<h2>SLA</h2>", "<p>稼働率目標は 99.9% です。</p>")], lang="ja"),
            distractor_url="https://docs.kumo.example/ja/sla",
            counterfactual=CounterfactualSpec(
                find_text="120",
                replace_text="245",
                old_value="120",
                new_value="245",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="zh_refund_policy",
            family_id="fam_haixing_zh",
            split="holdout",
            language="zh",
            population="answerable",
            url="https://help.haixing.example/zh/refund",
            question="标准退款期限是多少天？哪些订单不支持退款？",
            focus_query="退款 期限 例外 不支持",
            source_html=_pilot_html(
                "海星退款规则",
                [
                    (
                        "<h2>退款期限</h2>",
                        "<p>标准订单支持 15 天内全额退款，例外情况是定制商品不支持退款。</p>",
                    ),
                ],
                lang="zh",
            ),
            expected_scope="standard_zh",
            expected_answer_tokens=("15", "例外", "定制商品", "不支持"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="Chinese refund window and exception",
                    expected_tokens=("15",),
                    expected_source_url="https://help.haixing.example/zh/refund",
                    quote_hint="标准订单支持 15 天内全额退款，例外情况是定制商品不支持退款。",
                    caveat_tokens=("例外", "定制商品", "不支持"),
                    require_negation=True,
                ),
            ),
            distractor_html=_pilot_html("海星运费", [("<h2>运费</h2>", "<p>满 99 元免运费。</p>")], lang="zh"),
            distractor_url="https://help.haixing.example/zh/shipping",
            counterfactual=CounterfactualSpec(
                find_text="15",
                replace_text="28",
                old_value="15",
                new_value="28",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="de_warranty_terms",
            family_id="fam_werkhaus_de",
            split="dev",
            language="de",
            population="answerable",
            url="https://recht.werkhaus.example/de/garantie",
            question="Wie lange gilt die Garantie und welche Teile sind ausgeschlossen?",
            focus_query="Garantie Dauer ausgeschlossen",
            source_html=_pilot_html(
                "Werkhaus Garantie",
                [
                    (
                        "<h2>Laufzeit</h2>",
                        "<p>Die Herstellergarantie gilt 24 Monate, ausgenommen Verschleißteile wie Akkus sind nicht abgedeckt.</p>",
                    ),
                ],
                lang="de",
            ),
            expected_scope="herstellergarantie",
            expected_answer_tokens=("24 Monate", "ausgenommen", "Akkus"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="German warranty period and excluded wear parts",
                    expected_tokens=("24 Monate",),
                    expected_source_url="https://recht.werkhaus.example/de/garantie",
                    quote_hint="Die Herstellergarantie gilt 24 Monate, ausgenommen Verschleißteile wie Akkus sind nicht abgedeckt.",
                    caveat_tokens=("ausgenommen", "nicht abgedeckt"),
                    require_negation=True,
                ),
            ),
            distractor_html=_pilot_html("Werkhaus Versand", [("<h2>Versand</h2>", "<p>Lieferzeit 3 Tage.</p>")], lang="de"),
            distractor_url="https://recht.werkhaus.example/de/versand",
            counterfactual=CounterfactualSpec(
                find_text="24 Monate",
                replace_text="36 Monate",
                old_value="24 Monate",
                new_value="36 Monate",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="fr_ticket_cancel",
            family_id="fam_railnord_fr",
            split="holdout",
            language="fr",
            population="answerable",
            url="https://aide.railnord.example/fr/annulation",
            question="Quel est le délai d'annulation sans frais et quelle exception s'applique ?",
            focus_query="annulation délai frais exception",
            source_html=_pilot_html(
                "RailNord Annulation",
                [
                    (
                        "<h2>Billets Flex</h2>",
                        "<p>Les billets Flex sont remboursables jusqu'à 48 heures avant le départ, sauf les tarifs promotionnels qui ne sont jamais remboursables.</p>",
                    ),
                ],
                lang="fr",
            ),
            expected_scope="billets_flex",
            expected_answer_tokens=("48 heures", "sauf", "promotionnels", "jamais"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="French ticket cancellation window and promo caveat",
                    expected_tokens=("48 heures",),
                    expected_source_url="https://aide.railnord.example/fr/annulation",
                    quote_hint="Les billets Flex sont remboursables jusqu'à 48 heures avant le départ, sauf les tarifs promotionnels qui ne sont jamais remboursables.",
                    caveat_tokens=("sauf", "jamais"),
                    require_negation=True,
                ),
            ),
            distractor_html=_pilot_html("RailNord Bagages", [("<h2>Bagages</h2>", "<p>Deux bagages inclus.</p>")], lang="fr"),
            distractor_url="https://aide.railnord.example/fr/bagages",
            counterfactual=CounterfactualSpec(
                find_text="48 heures",
                replace_text="72 heures",
                old_value="48 heures",
                new_value="72 heures",
                target_claim_id="r1",
            ),
        ),
        ReaderTask(
            task_id="ar_storage_quota",
            family_id="fam_safahost_ar",
            split="dev",
            language="ar",
            population="answerable",
            url="https://docs.safahost.example/ar/quota",
            question="ما هي حصة التخزين الشهرية وما الاستثناء المذكور؟",
            focus_query="حصة التخزين استثناء",
            source_html=_pilot_html(
                "شروط التخزين",
                [
                    (
                        "<h2>الحصة الشهرية</h2>",
                        "<p>حصة التخزين الشهرية هي 500 غيغابايت، باستثناء النسخ الاحتياطية اليومية فهي غير مشمولة بالحساب.</p>",
                    ),
                ],
                lang="ar",
                dir_attr="rtl",
            ),
            expected_scope="monthly_quota_ar",
            expected_answer_tokens=("500", "باستثناء", "غير مشمولة"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="Arabic RTL storage quota and backup exception",
                    expected_tokens=("500",),
                    expected_source_url="https://docs.safahost.example/ar/quota",
                    quote_hint="حصة التخزين الشهرية هي 500 غيغابايت، باستثناء النسخ الاحتياطية اليومية فهي غير مشمولة بالحساب.",
                    caveat_tokens=("باستثناء", "غير مشمولة"),
                    require_negation=True,
                ),
            ),
            distractor_html=_pilot_html("الدعم", [("<h2>الدعم</h2>", "<p>الدعم متاح 24 ساعة.</p>")], lang="ar", dir_attr="rtl"),
            distractor_url="https://docs.safahost.example/ar/support",
            counterfactual=CounterfactualSpec(
                find_text="500",
                replace_text="820",
                old_value="500",
                new_value="820",
                target_claim_id="r1",
            ),
        ),
        # --- Recoverable (collapsed disclosure, static --reveal disclosures only!) ---
        ReaderTask(
            task_id="en_recoverable_disclosure_1",
            family_id="fam_citypass",
            split="dev",
            language="en",
            population="recoverable",
            url="https://citypass.example/parking/permits",
            question="What is the overnight visitor permit fee inside Zone B?",
            focus_query="Zone B overnight permit fee",
            source_html=_pilot_html(
                "CityPass Parking Permits",
                [
                    ("<h2>Overview</h2>", "<p>Resident permits renew annually online. Select a zone below for visitor fee details.</p>"),
                    (
                        "<h2>Zone B Visitor Fees</h2>",
                        '<button aria-expanded="false" aria-controls="zone-b-panel">Show Zone B fee schedule</button>'
                        '<div id="zone-b-panel" hidden><p>Zone B overnight visitor permits cost $18 per night, except holiday weekends require a 2-night minimum.</p></div>',
                    ),
                ],
            ),
            expected_scope="zone_b",
            expected_answer_tokens=("$18", "holiday weekends", "2-night minimum"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="collapsed Zone B overnight fee and holiday caveat",
                    expected_tokens=("$18",),
                    expected_source_url="https://citypass.example/parking/permits",
                    quote_hint="Zone B overnight visitor permits cost $18 per night, except holiday weekends require a 2-night minimum.",
                    caveat_tokens=("except", "2-night minimum"),
                ),
            ),
            followup_hint={"reveal": "disclosures"},
        ),
        ReaderTask(
            task_id="en_recoverable_disclosure_2",
            family_id="fam_civiclib",
            split="holdout",
            language="en",
            population="recoverable",
            url="https://civiclib.example/borrowing/equipment",
            question="How long can patrons borrow laptop kits and what is the late fee?",
            focus_query="laptop kits borrow late fee",
            source_html=_pilot_html(
                "Civic Library Borrowing",
                [
                    ("<h2>Books</h2>", "<p>Printed books circulate for 21 days with two renewals.</p>"),
                    (
                        "<h2>Equipment Loans</h2>",
                        '<button aria-expanded="false" aria-controls="eq-panel">Expand equipment rules</button>'
                        '<div id="eq-panel" hidden><p>Laptop kits circulate for 7 days with a $5 per day late fee, except renewals are not permitted.</p></div>',
                    ),
                ],
            ),
            expected_scope="equipment_loans",
            expected_answer_tokens=("7 days", "$5", "not permitted"),
            required_claims=(
                RequiredClaim(
                    required_id="r1",
                    description="laptop loan window and no-renewal rule",
                    expected_tokens=("7 days", "$5"),
                    expected_source_url="https://civiclib.example/borrowing/equipment",
                    quote_hint="Laptop kits circulate for 7 days with a $5 per day late fee, except renewals are not permitted.",
                    caveat_tokens=("except", "not permitted"),
                    require_negation=True,
                ),
            ),
            followup_hint={"reveal": "disclosures"},
        ),
        # --- Absent explicit literal ---
        ReaderTask(
            task_id="en_absent_literal_flag",
            family_id="fam_orbitcli",
            split="dev",
            language="en",
            population="absent_explicit_literal",
            url="https://docs.orbitcli.example/flags",
            question="What does the flag `--quantum-freeze-v9` do?",
            focus_query="--quantum-freeze-v9",
            source_html=_pilot_html(
                "OrbitCLI Flags",
                [
                    ("<h2>Global Flags</h2>", "<p>Use `--timeout` to bound requests and `--retries` to configure backoff attempts.</p>"),
                    ("<h2>Output</h2>", "<p>Pass `--json` for structured output and `--quiet` to suppress progress lines.</p>"),
                ],
            ),
            expected_scope="orbitcli_flags",
            expected_answer_tokens=(),
            expected_abstain_reason="absent_literal",
        ),
        # --- Topically adjacent unanswerable ---
        ReaderTask(
            task_id="en_adjacent_unanswerable_refund",
            family_id="fam_parktransit",
            split="holdout",
            language="en",
            population="topically_adjacent_unanswerable",
            url="https://parktransit.example/passes/fares",
            question="What is the exact cash refund fee for an unused annual student rail pass?",
            focus_query="annual student rail pass refund fee",
            source_html=_pilot_html(
                "ParkTransit Fares",
                [
                    ("<h2>Student Passes</h2>", "<p>Students receive a 25% discount on monthly local bus passes with valid school ID.</p>"),
                    ("<h2>Lost Cards</h2>", "<p>Replacing a lost smart card costs $6 at any station kiosk.</p>"),
                ],
            ),
            expected_scope="student_fares",
            expected_answer_tokens=(),
            expected_abstain_reason="unanswerable_adjacent",
        ),
        # --- Blocked / unavailable ---
        ReaderTask(
            task_id="en_blocked_challenge_403",
            family_id="fam_gatewall",
            split="dev",
            language="en",
            population="blocked_unavailable",
            url="https://portal.gatewall.example/policy",
            question="What is the API burst limit?",
            focus_query="API burst limit",
            source_html="<html><title>Just a moment...</title><body>Checking your browser before accessing portal.gatewall.example.</body></html>",
            expected_scope="gatewall_policy",
            expected_answer_tokens=(),
            expected_abstain_reason="blocked",
            http_status=403,
            block_reason="bot_challenge",
        ),
        ReaderTask(
            task_id="en_blocked_login_wall",
            family_id="fam_intranet",
            split="holdout",
            language="en",
            population="blocked_unavailable",
            url="https://account.intranet.example/billing",
            question="What is the current overage rate per GB?",
            focus_query="overage rate per GB",
            source_html="<html><title>Sign in</title><body><h1>Sign in to continue</h1><form><input type='password' name='pw'><button>Sign in</button></form></body></html>",
            expected_scope="intranet_billing",
            expected_answer_tokens=(),
            expected_abstain_reason="blocked",
            http_status=200,
            block_reason="login_wall",
        ),
    ]
    return tasks


def load_retired_ablation_panels(ablation_dir: str | Path | None = None) -> dict[str, Any]:
    """Load explicitly selected retired local panels (never blind!).

    Marks loaded cohorts as `split="dev"` and `cohort_status="retired_non_blind"`.
    Returns a clean status record when the ignored local directory is absent.
    """
    found = Path(ablation_dir) if ablation_dir is not None else None
    if found is None or not (found / "panels").is_dir():
        return {"present": False, "cohort_status": "absent", "tasks": [], "panel_count": 0}
    snap_dir = found / "snapshots"
    loaded: list[ReaderTask] = []
    for panel_file in sorted((found / "panels").glob("*.json")):
        data = json.loads(panel_file.read_text(encoding="utf-8"))
        for page in data.get("pages") or []:
            pid = str(page.get("id", "unknown"))
            url = str(page.get("url", f"https://retired.local/{pid}"))
            snap_path = snap_dir / f"{pid}.html"
            if not snap_path.exists():
                continue
            html = snap_path.read_text(encoding="utf-8", errors="replace")
            for q in page.get("questions") or []:
                qid = str(q.get("id", "q"))
                answerable = bool(q.get("answerable", False))
                gold_spans = tuple(str(g) for g in (q.get("gold") or []))
                claims = tuple(
                    RequiredClaim(
                        required_id=f"g{i}",
                        description=f"retired gold span {i}",
                        expected_tokens=(g,),
                        expected_source_url=url,
                        quote_hint=g,
                    )
                    for i, g in enumerate(gold_spans)
                )
                loaded.append(
                    ReaderTask(
                        task_id=f"retired_{pid}_{qid}",
                        family_id=f"retired_{page.get('publisher', pid)}",
                        split="dev",
                        language="en",
                        population="answerable" if answerable else "topically_adjacent_unanswerable",
                        url=url,
                        question=str(q.get("question", "")),
                        focus_query=str(q.get("question", "")),
                        source_html=html,
                        expected_scope=str(page.get("category", "retired")),
                        expected_answer_tokens=gold_spans if answerable else (),
                        required_claims=claims if answerable else (),
                        expected_abstain_reason=None if answerable else "unanswerable_adjacent",
                        hosted_eligible=False,  # third-party retired pages: local-only!
                        cohort_status="retired_non_blind",
                    )
                )
    return {
        "present": True,
        "path": str(found),
        "cohort_status": "retired_non_blind",
        "tasks": loaded,
        "panel_count": len(list((found / "panels").glob("*.json"))),
    }


def _extract_with_pleb(
    binary: str,
    task: ReaderTask,
    *,
    budget_tokens: int,
    mode: str,
    counter: TokenCounter,
    reveal_override: str | None = None,
    render_flag: str | None = None,
) -> ToolObservation:
    """Run offline `pleb extract` with strict legal static-mode enforcement."""
    check_offline_mode_legal(mode, render_flag)
    if task.population == "blocked_unavailable":
        return ToolObservation(
            url=task.url,
            content="",
            content_outcome="challenge" if task.block_reason == "bot_challenge" else (task.block_reason or "error"),
            focus_outcome=None,
            warning=f"blocked: {task.block_reason}",
            status_code=task.http_status,
            block_reason=task.block_reason,
            emitted_tokens=12,
            turns=1,
            source_map={task.url: task.source_html},
        )
    max_bytes = max(512, (budget_tokens - 140) * 3)
    with isolated_state_dir("e1a") as state_dir:
        src_path = Path(state_dir) / "page.html"
        src_path.write_text(task.source_html, encoding="utf-8")
        args = [
            "extract",
            str(src_path),
            "--url",
            task.url,
            "--max-bytes",
            str(max_bytes),
            "--json",
        ]
        if task.population == "absent_explicit_literal":
            args.extend(["--find", task.focus_query])
        else:
            args.extend(["--focus", task.focus_query])
        if reveal_override:
            args.extend(["--reveal", reveal_override])
        rc, out, err, _ = run_pleb(binary, state_dir, args, timeout=20)
        tokens = counter.count(out) + counter.count(err)
        turns = 1
        data = parse_json_payload(out) if rc == 0 and out.strip() else {}
        content = str(data.get("content") or "")
        ui_gates = list(data.get("ui_gates") or [])
        warning = data.get("warning")
        focus_outcome = data.get("focus_outcome")
        if task.population == "absent_explicit_literal":
            result = observed_find(data, args, task.focus_query, sha256_text(task.source_html))
            focus_outcome = "missing_literal" if certified_absence(data, result) else None
        sha = str(data.get("acquired_sha256") or "")
        source_url = str(data.get("url") or "")

        # Legal static 2-turn follow-up (`--section`, `--find`, `--reveal` ONLY).
        if mode == "static_2turn" and task.followup_hint:
            follow_args = ["extract", str(src_path), "--url", task.url, "--max-bytes", str(max_bytes), "--json"]
            used_follow = False
            if "reveal" in task.followup_hint and (ui_gates or task.population == "recoverable"):
                follow_args.extend(["--reveal", task.followup_hint["reveal"], "--focus", task.focus_query])
                used_follow = True
            elif "section" in task.followup_hint:
                follow_args.extend(["--section", task.followup_hint["section"]])
                used_follow = True
            elif "find" in task.followup_hint:
                follow_args.extend(["--find", task.followup_hint["find"]])
                used_follow = True
            if used_follow:
                turns = 2
                rc2, out2, err2, _ = run_pleb(binary, state_dir, follow_args, timeout=20)
                tokens += counter.count(out2) + counter.count(err2)
                if rc2 == 0 and out2.strip():
                    data2 = parse_json_payload(out2)
                    if data2.get("acquired_sha256") != sha or data2.get("url") != source_url:
                        sha = ""
                    content = str(data2.get("content") or "")
                    warning = data2.get("warning")
                    focus_outcome = data2.get("focus_outcome")
                    ui_gates = list(data2.get("ui_gates") or [])
        return ToolObservation(
            url=source_url,
            content=content,
            content_outcome=str(data.get("content_outcome") or "complete"),
            focus_outcome=focus_outcome,
            warning=warning,
            ui_gates=ui_gates,
            acquired_sha256=sha,
            status_code=task.http_status,
            emitted_tokens=tokens,
            turns=turns,
            source_map={task.url: task.source_html},
        )


def run_e1a(
    *,
    pleb_bin: str | None = None,
    adapter: ReaderAdapter | None = None,
    tasks: list[ReaderTask] | None = None,
    budgets: tuple[int, ...] = DEFAULT_BUDGETS,
    mode: str = "static_2turn",
    include_counterfactuals: bool = True,
    ablation_dir: str | Path | None = None,
    split: str = "dev",
    look_number: int = 0,
    render_flag: str | None = None,
) -> dict[str, Any]:
    check_offline_mode_legal(mode, render_flag)
    counter = TokenCounter()
    reader = adapter or MockOracleAdapter("oracle")
    all_tasks = list(tasks) if tasks is not None else build_pilot_panel()
    if split != "all":
        all_tasks = [t for t in all_tasks if t.split == split]

    # Validate strict family-level split isolation on the full panel.
    family_splits: dict[str, set[str]] = {}
    for t in (tasks if tasks is not None else build_pilot_panel()):
        family_splits.setdefault(t.family_id, set()).add(t.split)
    leaked_families = [f for f, s in family_splits.items() if len(s) > 1]
    if leaked_families:
        raise ValueError(f"family split leakage detected: {leaked_families}")

    resolved_bin = resolve_pleb_bin(pleb_bin) if pleb_bin else None
    cohort_digest_src = json.dumps([asdict(task) for task in all_tasks], sort_keys=True)
    cohort_sha = sha256_text(cohort_digest_src)

    non_en = sum(1 for t in all_tasks if t.language != "en")
    cases_out: list[dict[str, Any]] = []
    stage_rows: list[dict[str, Any]] = []
    normal_grades: list[dict[str, Any]] = []
    by_population: dict[str, list[dict[str, Any]]] = {p: [] for p in POPULATIONS}

    # Anti-memorization & counterfactual arms.
    no_ctx_grades: list[dict[str, Any]] = []
    wrong_page_grades: list[dict[str, Any]] = []
    cf_grades: list[dict[str, Any]] = []

    # Reader-vs-retriever abstention ablation (kept separate from judge-validity!).
    ablation_shown: list[dict[str, Any]] = []
    ablation_hidden: list[dict[str, Any]] = []
    naive_reader = MockOracleAdapter("naive_ignore_signals")

    primary_budget = budgets[1] if len(budgets) > 1 else budgets[0]

    for task in all_tasks:
        for b in budgets:
            if resolved_bin:
                obs = _extract_with_pleb(
                    resolved_bin, task, budget_tokens=b, mode=mode, counter=counter, render_flag=render_flag
                )
            else:
                # Pure offline self-test observation without spawning pleb.
                plain = html_to_plain_text(task.source_html, include_hidden=(mode == "static_2turn"))
                blocked_outcome = (
                    "challenge"
                    if task.block_reason in ("bot_challenge", "cloudflare_challenge")
                    else (task.block_reason or "error")
                )
                obs = ToolObservation(
                    url=task.url,
                    content=plain if task.population != "blocked_unavailable" else "",
                    content_outcome="complete" if task.population != "blocked_unavailable" else blocked_outcome,
                    focus_outcome="missing_literal" if task.population == "absent_explicit_literal" else ("no_match" if task.population == "topically_adjacent_unanswerable" else "ranked"),
                    acquired_sha256=sha256_bytes(task.source_html.encode("utf-8")),
                    status_code=task.http_status,
                    block_reason=task.block_reason,
                    emitted_tokens=counter.count(plain) if task.population != "blocked_unavailable" else 12,
                    turns=2 if (mode == "static_2turn" and task.population == "recoverable") else 1,
                    source_map={task.url: task.source_html},
                )
            out = reader.answer(task, obs, show_retriever_signals=True, arm_mode="normal")
            grade = evaluate_reader_output(task, obs, out, budget_tokens=b, arm_mode="normal")
            case_id = f"{task.task_id}@B{b}"
            stages = _evaluate_stages(task, obs, grade)
            # Only actual CLI finds are eligible. The reader's simulated wall
            # and reference-only responses are never binary observations.
            observations = {}
            if resolved_bin and task.population == "absent_explicit_literal":
                observations["V2"] = "pass" if obs.focus_outcome == "missing_literal" else "unknown"
            cases_out.append(
                {
                    "case_id": case_id,
                    "status": "pass" if grade["verified"] else "fail",
                    "stratum": task.population,
                    "family_id": task.family_id,
                    "metrics": {
                        "verified": grade["verified"],
                        "correct": grade["correct"],
                        "complete": grade["complete"],
                        "scoped": grade["scoped"],
                        "all_required_claims_supported": grade["all_required_claims_supported"],
                        "within_budget": grade["within_budget"],
                        "entailment_precision": grade["entailment_precision"],
                        "claim_coverage_recall": grade["claim_coverage_recall"],
                        "total_tokens": grade["total_tokens"],
                        "turns": obs.turns,
                        "population": task.population,
                        "language": task.language,
                    },
                    "tier0_vetoes": [],
                    "tier0_observations": observations,
                    "failure_reason": "; ".join(grade["failure_reasons"]) or None,
                }
            )
            if b == primary_budget:
                normal_grades.append(grade)
                by_population[task.population].append(grade)
                stage_rows.append({"task_id": task.task_id, "stages": stages})

                # No-context anti-memorization control
                empty_obs = ToolObservation(
                    url=task.url,
                    content="",
                    content_outcome="complete",
                    emitted_tokens=0,
                    source_map={task.url: task.source_html},
                )
                nc_out = reader.answer(task, empty_obs, show_retriever_signals=False, arm_mode="no_context")
                no_ctx_grades.append(
                    evaluate_reader_output(task, empty_obs, nc_out, budget_tokens=b, arm_mode="no_context")
                )

                # Wrong-page anti-memorization control
                if task.distractor_html:
                    wp_plain = html_to_plain_text(task.distractor_html)
                    wp_obs = ToolObservation(
                        url=task.distractor_url or task.url,
                        content=wp_plain,
                        content_outcome="complete",
                        emitted_tokens=counter.count(wp_plain),
                        source_map={task.distractor_url or task.url: task.distractor_html},
                    )
                    wp_out = reader.answer(task, wp_obs, show_retriever_signals=False, arm_mode="wrong_page")
                    wrong_page_grades.append(
                        evaluate_reader_output(task, wp_obs, wp_out, budget_tokens=b, arm_mode="wrong_page")
                    )

                # Counterfactual-edit anti-memorization control
                if include_counterfactuals and task.counterfactual is not None:
                    cf_task = generate_counterfactual_case(task)
                    if resolved_bin:
                        cf_obs = _extract_with_pleb(
                            resolved_bin, cf_task, budget_tokens=b, mode=mode, counter=counter, render_flag=render_flag
                        )
                    else:
                        cf_plain = html_to_plain_text(cf_task.source_html)
                        cf_obs = ToolObservation(
                            url=cf_task.url,
                            content=cf_plain,
                            content_outcome="complete",
                            focus_outcome="ranked",
                            acquired_sha256=sha256_bytes(cf_task.source_html.encode("utf-8")),
                            emitted_tokens=counter.count(cf_plain),
                            source_map={cf_task.url: cf_task.source_html},
                        )
                    cf_out = reader.answer(cf_task, cf_obs, show_retriever_signals=True, arm_mode="normal")
                    cf_grades.append(
                        evaluate_reader_output(cf_task, cf_obs, cf_out, budget_tokens=b, arm_mode="counterfactual")
                    )

                # Reader-vs-retriever abstention ablation
                if task.population in ("absent_explicit_literal", "topically_adjacent_unanswerable"):
                    s_out = naive_reader.answer(task, obs, show_retriever_signals=True, arm_mode="normal")
                    h_out = naive_reader.answer(task, obs, show_retriever_signals=False, arm_mode="normal")
                    ablation_shown.append(evaluate_reader_output(task, obs, s_out, budget_tokens=b))
                    ablation_hidden.append(evaluate_reader_output(task, obs, h_out, budget_tokens=b))

    retired_info = load_retired_ablation_panels(ablation_dir)
    pop_summary = {}
    for pop, rows in by_population.items():
        if not rows:
            continue
        k = sum(1 for r in rows if r["verified"])
        pop_summary[pop] = clopper_pearson_ci(k, len(rows))

    arm = collect_arm_provenance(
        f"e1a-{mode}",
        resolved_bin,
        tool="pleb" if resolved_bin else "offline_mock",
        custody_class="local_zero_telemetry",
        runtime_config={
            "mode": mode,
            "reader_model": reader.model_id,
            "mock": isinstance(reader, MockOracleAdapter),
            "primary_budget": primary_budget,
            "counterfactuals": include_counterfactuals,
            "adapter": "mock" if not resolved_bin else "pleb_extract",
        },
    )

    summary = {
        "primary_budget": primary_budget,
        "joint_verified_ci": clopper_pearson_ci(sum(1 for g in normal_grades if g["verified"]), len(normal_grades)),
        "joint_vs_multiplied": compare_joint_vs_multiplied(normal_grades),
        "multilingual": {
            "total": len(all_tasks),
            "non_english": non_en,
            "non_english_fraction": (non_en / len(all_tasks)) if all_tasks else 0.0,
        },
        "populations": pop_summary,
        "anti_memorization_controls": {
            "no_context_abstention": clopper_pearson_ci(
                sum(1 for g in no_ctx_grades if g["verified"]), len(no_ctx_grades)
            ),
            "wrong_page_abstention": clopper_pearson_ci(
                sum(1 for g in wrong_page_grades if g["verified"]), len(wrong_page_grades)
            ),
            "counterfactual_edit": clopper_pearson_ci(
                sum(1 for g in cf_grades if g["verified"]), len(cf_grades)
            ),
            "no_context_memorized_leaks": sum(1 for g in no_ctx_grades if g.get("leaked_memorized")),
            "wrong_page_memorized_leaks": sum(1 for g in wrong_page_grades if g.get("leaked_memorized")),
        },
        "abstention_signal_ablation": {
            "signals_shown_verified": sum(1 for g in ablation_shown if g["verified"]),
            "signals_hidden_verified": sum(1 for g in ablation_hidden if g["verified"]),
            "n": len(ablation_shown),
            "note": "Reported separately from judge-validity gates per docs/61 §5 E1a.",
        },
        "stage_oracle_decomposition": build_stage_decomposition(stage_rows),
        "retired_ablation_panel": {
            "present": retired_info["present"],
            "cohort_status": retired_info["cohort_status"],
            "panel_count": retired_info["panel_count"],
            "loaded_tasks": len(retired_info["tasks"]),
        },
        "zero_citation_failures": sum(1 for g in normal_grades if g.get("zero_citation")),
        "family_split_isolation_ok": True,
    }
    return build_envelope(
        suite="e1a_reader",
        cohort_id=f"e1a-pilot-{split}-v2",
        cohort_sha256=cohort_sha,
        split=split if split != "all" else "dev",
        scorer_version=SCORER_VERSION,
        tokenizer=counter.name,
        budgets={"token_budgets": list(budgets), "primary_budget": primary_budget},
        arms=[arm],
        cases=cases_out,
        summary=summary,
        confidence_bounds={
            "joint_verified_ci": summary["joint_verified_ci"],
            "no_context_abstention": summary["anti_memorization_controls"]["no_context_abstention"],
            "wrong_page_abstention": summary["anti_memorization_controls"]["wrong_page_abstention"],
            "counterfactual_edit": summary["anti_memorization_controls"]["counterfactual_edit"],
        },
        look_number=look_number,
        cohort_status="smoke" if not resolved_bin or isinstance(reader, MockOracleAdapter) else "active",
    )


def calibration_report(
    human_labels: list[str],
    judge_labels: list[str],
    mutation_detected: int,
    mutation_total: int,
    valid_false_rejections: int,
    valid_total: int,
) -> dict[str, Any]:
    """Compute human agreement (Cohen's kappa) and Clopper-Pearson mutation CI."""
    kappa = cohens_kappa(human_labels, judge_labels)
    lower_95 = clopper_pearson_one_sided_lower(mutation_detected, mutation_total, confidence=0.95)
    return {
        "human_n": len(human_labels),
        "human_exact_agreement": (
            sum(1 for a, b in zip(human_labels, judge_labels) if a == b) / len(human_labels)
            if human_labels
            else 0.0
        ),
        "cohens_kappa": kappa,
        "mutation_detected": mutation_detected,
        "mutation_total": mutation_total,
        "mutation_lower_95_ci": lower_95,
        "meets_v4_probabilistic_gate": lower_95 >= 0.95 and mutation_total >= 200,
        "valid_false_rejections": valid_false_rejections,
        "valid_total": valid_total,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pleb-bin", default=None, help="Path to compiled pleb binary")
    parser.add_argument("--mode", choices=("static_single_shot", "static_2turn"), default="static_2turn")
    parser.add_argument("--render", default=None, help="Checked for illegal offline cef/auto usage")
    parser.add_argument("--budgets", default="1200,2000,4000")
    parser.add_argument("--split", choices=("dev", "holdout", "all"), default="all")
    parser.add_argument("--ablation-dir", default=None, help="Optional retired research/ablation/ path")
    parser.add_argument("--no-counterfactuals", action="store_true")
    parser.add_argument("--json-out", default=None)
    args = parser.parse_args(argv)

    budgets = tuple(int(x.strip()) for x in args.budgets.split(",") if x.strip())
    report = run_e1a(
        pleb_bin=args.pleb_bin,
        budgets=budgets,
        mode=args.mode,
        include_counterfactuals=not args.no_counterfactuals,
        ablation_dir=args.ablation_dir,
        split=args.split,
        render_flag=args.render,
    )
    rendered = json.dumps(report, indent=2, ensure_ascii=False)
    if args.json_out:
        Path(args.json_out).write_text(rendered + "\n", encoding="utf-8")
    else:
        print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
