"""Contextual link, image/srcset, tracking-hygiene, and synthetic presigned-query scorer (docs/61 §5 E2a #2).

Key contract:
- Extracts `(section_heading, anchor_text, raw_url, resolved_url, fragment)` from HTML & Markdown.
- Honors HTML `<base href>` (first `<base href>` wins, resolved against document `base_url`).
- Tool-neutral primary metric is **exact `href` preservation** (including query params, encoding,
  order, and `#fragment`).
- Tracking-parameter stripping (`utm_*`, `fbclid`, `gclid`, etc.) is reported **separately** as a
  preference metric (`tracking_hygiene` + `canonical_non_tracking_f1`) so faithful competitors
  are never penalized.
- Presigned-query integrity checks exact raw query string/encoding (`%2F`, `%3A`, order, signature)
  and rejects non-synthetic real presigned URLs via `verify_presigned_custody`.
- Images and `srcset` candidate resolution are scored strictly separately from links.
"""

from __future__ import annotations

import collections
import dataclasses
import re
from html.parser import HTMLParser
from typing import Any, Iterable, Sequence
from urllib.parse import parse_qsl, urljoin, urlsplit, urlunsplit

from ._match import (
    detect_is_html,
    hungarian_max_weight,
    mask_markdown_code,
    multiset_prf,
    normalize_heading,
    normalize_ws,
    prf_from_counts,
    strip_inline_markup,
)

TRACKING_PARAMS = frozenset(
    {
        "utm_source",
        "utm_medium",
        "utm_campaign",
        "utm_term",
        "utm_content",
        "utm_id",
        "utm_name",
        "fbclid",
        "gclid",
        "dclid",
        "gbraid",
        "wbraid",
        "msclkid",
        "mc_cid",
        "mc_eid",
        "_hsenc",
        "_hsmi",
        "igshid",
        "ref_src",
    }
)

_PRESIGNED_KEYS = frozenset(
    {
        "x-amz-signature",
        "x-amz-algorithm",
        "x-amz-credential",
        "x-amz-signedheaders",
        "x-goog-signature",
        "x-goog-credential",
    }
)
_AZURE_SAS_KEYS = frozenset({"sig", "se", "sv"})

_SYNTHETIC_HOST_SUFFIXES = (
    ".example",
    ".example.com",
    ".example.org",
    ".example.net",
    ".test",
    ".invalid",
)
_SYNTHETIC_HOSTS = frozenset({"example.com", "example.org", "example.net", "localhost", "127.0.0.1", "::1"})
_SYNTHETIC_SIG_PREFIXES = ("synthetic", "test", "fake", "dummy", "placeholder", "example", "deadbeef")

_ATX_RE = re.compile(r"^[ ]{0,3}(#{1,6})[ \t]+(.*?)(?:[ \t]+#+[ \t]*)?$")
_REF_DEF_RE = re.compile(r"^[ ]{0,3}\[([^\]]+)\]:[ \t]+(?:<([^>]+)>|(\S+))(?:[ \t]+[\"'(].*[\"')])?[ \t]*$")
_AUTOLINK_RE = re.compile(r"<((?:https?|mailto|ftp):[^\s<>]+)>", re.IGNORECASE)
_MD_REF_LINK_RE = re.compile(r"(!?)\[([^\]]*)\]\[([^\]]*)\]")


@dataclasses.dataclass(frozen=True)
class LinkRef:
    section_heading: str
    anchor_text: str
    raw_url: str
    resolved_url: str
    fragment: str
    is_relative: bool
    is_presigned: bool


@dataclasses.dataclass(frozen=True)
class SrcsetCandidate:
    raw_url: str
    resolved_url: str
    descriptor: str


@dataclasses.dataclass(frozen=True)
class ImageRef:
    section_heading: str
    alt_text: str
    raw_src: str
    resolved_src: str
    srcset: tuple[SrcsetCandidate, ...] = ()


def _is_relative_url(raw_url: str) -> bool:
    s = raw_url.strip()
    if not s:
        return False
    if s.startswith("#"):
        return True
    parts = urlsplit(s)
    return not parts.scheme


def _resolve_url(raw_url: str, base_url: str) -> str:
    raw = raw_url.strip()
    if not raw:
        return ""
    if not base_url:
        return raw
    # Preserve raw query string and fragment encoding verbatim without unquote/re-encode.
    return urljoin(base_url, raw)


def _split_fragment(url: str) -> str:
    parts = urlsplit(url)
    return parts.fragment


def _raw_query_keys_lower(url: str) -> set[str]:
    q = urlsplit(url).query
    if not q:
        return set()
    keys: set[str] = set()
    for seg in q.split("&"):
        if not seg:
            continue
        k = seg.split("=", 1)[0]
        keys.add(k.lower())
    return keys


def is_presigned_url(url: str) -> bool:
    keys = _raw_query_keys_lower(url)
    if keys & _PRESIGNED_KEYS:
        return True
    return len(keys & _AZURE_SAS_KEYS) == len(_AZURE_SAS_KEYS)


def _is_synthetic_host(host: str) -> bool:
    h = (host or "").strip().lower().strip("[]")
    if h in _SYNTHETIC_HOSTS:
        return True
    return any(h.endswith(suf) for suf in _SYNTHETIC_HOST_SUFFIXES)


def _is_synthetic_sig_value(val: str) -> bool:
    low = val.strip().lower()
    if not low:
        return False
    if any(low.startswith(p) for p in _SYNTHETIC_SIG_PREFIXES):
        return True
    if "example" in low or "synthetic" in low or "placeholder" in low:
        return True
    if len(set(low)) <= 2 and len(low) >= 8:
        return True
    if low.startswith("00000000") or low.startswith("12345678"):
        return True
    return False


def verify_presigned_custody(urls: Iterable[str]) -> tuple[bool, list[str]]:
    """Verify no real (non-synthetic) presigned URLs appear in a fixture/report.

    Returns (ok, violations).
    """
    violations: list[str] = []
    for url in urls:
        if not is_presigned_url(url):
            continue
        parts = urlsplit(url)
        host_ok = _is_synthetic_host(parts.hostname or "")
        q_pairs = parse_qsl(parts.query, keep_blank_values=True)
        q_map = {k.lower(): v for k, v in q_pairs}
        sig = q_map.get("x-amz-signature") or q_map.get("x-goog-signature") or q_map.get("sig") or ""
        cred = q_map.get("x-amz-credential") or q_map.get("x-goog-credential") or ""
        sig_ok = _is_synthetic_sig_value(sig) or ("EXAMPLE" in cred.upper()) or ("SYNTHETIC" in cred.upper())
        if not (host_ok or sig_ok):
            # Redact the signature value in any error string.
            violations.append(f"non-synthetic presigned URL host={parts.hostname or '<none>'}")
    return (len(violations) == 0, violations)


def _strip_tracking_params(url: str) -> tuple[str, int]:
    """Return (url_without_tracking_params, count_of_tracking_params_removed)."""
    parts = urlsplit(url)
    if not parts.query or is_presigned_url(url):
        return (url, 0)
    kept: list[str] = []
    removed = 0
    for seg in parts.query.split("&"):
        if not seg:
            continue
        key = seg.split("=", 1)[0].lower()
        if key in TRACKING_PARAMS:
            removed += 1
        else:
            kept.append(seg)
    if removed == 0:
        return (url, 0)
    new_query = "&".join(kept)
    return (urlunsplit((parts.scheme, parts.netloc, parts.path, new_query, parts.fragment)), removed)


def _count_tracking_params(url: str) -> int:
    return _strip_tracking_params(url)[1]


def parse_srcset(srcset_attr: str, base_url: str = "") -> list[SrcsetCandidate]:
    """Parse HTML `srcset` per Living Standard (commas inside URLs handled correctly)."""
    s = srcset_attr.strip()
    if not s:
        return []
    candidates: list[SrcsetCandidate] = []
    pos = 0
    n = len(s)
    while pos < n:
        # Skip leading ASCII whitespace and commas.
        while pos < n and s[pos] in " \t\r\n,":
            pos += 1
        if pos >= n:
            break
        # Read URL up to whitespace. Note: trailing commas delimit only if no descriptor follows.
        url_start = pos
        while pos < n and s[pos] not in " \t\r\n":
            pos += 1
        raw_token = s[url_start:pos]
        if raw_token.endswith(","):
            raw_url = raw_token.rstrip(",")
            desc = ""
        else:
            raw_url = raw_token
            # Skip whitespace before optional descriptor.
            while pos < n and s[pos] in " \t\r\n":
                pos += 1
            desc_start = pos
            in_parens = False
            while pos < n:
                ch = s[pos]
                if ch == "(":
                    in_parens = True
                elif ch == ")":
                    in_parens = False
                elif ch == "," and not in_parens:
                    pos += 1
                    break
                pos += 1
            desc = normalize_ws(s[desc_start : pos - (1 if pos > 0 and s[pos - 1] == "," else 0)])
        if raw_url:
            candidates.append(
                SrcsetCandidate(
                    raw_url=raw_url,
                    resolved_url=_resolve_url(raw_url, base_url),
                    descriptor=desc,
                )
            )
    return candidates


class _HTMLLinkImageParser(HTMLParser):
    def __init__(self, doc_base_url: str) -> None:
        super().__init__(convert_charrefs=True)
        self.doc_base_url = doc_base_url
        self.base_href_raw = ""
        self.effective_base_url = doc_base_url
        self.raw_links: list[tuple[str, str, str]] = []  # (heading, anchor, raw_url)
        self.raw_images: list[tuple[str, str, str, str]] = []  # (heading, alt, raw_src, raw_srcset)
        self._skip_depth = 0
        self._heading_stack: list[list[str]] = []
        self._last_heading = ""
        self._anchor_stack: list[dict[str, Any]] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        ad = {k.lower(): (v if v is not None else "") for k, v in attrs}
        if t in ("script", "style", "noscript", "template"):
            self._skip_depth += 1
            return
        if self._skip_depth > 0:
            return
        if t == "base" and not self.base_href_raw and "href" in ad and ad["href"].strip():
            self.base_href_raw = ad["href"].strip()
            self.effective_base_url = _resolve_url(self.base_href_raw, self.doc_base_url)
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6"):
            self._heading_stack.append([])
            return
        if t == "a" and "href" in ad:
            self._anchor_stack.append(
                {
                    "heading": self._last_heading,
                    "href": ad["href"].strip(),
                    "parts": [],
                    "img_alt": "",
                }
            )
            return
        if t == "img":
            alt = normalize_ws(ad.get("alt", ""))
            src = ad.get("src", "").strip()
            srcset = ad.get("srcset", "").strip()
            if src or srcset:
                self.raw_images.append((self._last_heading, alt, src, srcset))
            if self._anchor_stack and alt and not self._anchor_stack[-1]["img_alt"]:
                self._anchor_stack[-1]["img_alt"] = alt
        elif t == "source" and "srcset" in ad and ad["srcset"].strip():
            srcset = ad["srcset"].strip()
            self.raw_images.append((self._last_heading, "", "", srcset))

    def handle_endtag(self, tag: str) -> None:
        t = tag.lower()
        if t in ("script", "style", "noscript", "template"):
            if self._skip_depth > 0:
                self._skip_depth -= 1
            return
        if self._skip_depth > 0:
            return
        if t in ("h1", "h2", "h3", "h4", "h5", "h6") and self._heading_stack:
            text = normalize_heading("".join(self._heading_stack.pop()))
            if text:
                self._last_heading = text
            return
        if t == "a" and self._anchor_stack:
            a = self._anchor_stack.pop()
            text = normalize_ws("".join(a["parts"])) or a["img_alt"]
            if a["href"]:
                self.raw_links.append((a["heading"], text, a["href"]))

    def handle_data(self, data: str) -> None:
        if self._skip_depth > 0:
            return
        if self._heading_stack:
            self._heading_stack[-1].append(data)
        if self._anchor_stack:
            self._anchor_stack[-1]["parts"].append(data)


def extract_html_links_and_images(
    html_text: str,
    *,
    base_url: str = "",
) -> tuple[list[LinkRef], list[ImageRef], str]:
    """Extract links, images (with srcset), and effective `<base href>` URL from HTML."""
    parser = _HTMLLinkImageParser(base_url)
    parser.feed(html_text)
    parser.close()
    eff_base = parser.effective_base_url

    links: list[LinkRef] = []
    for heading, anchor, raw_url in parser.raw_links:
        resolved = _resolve_url(raw_url, eff_base)
        links.append(
            LinkRef(
                section_heading=heading,
                anchor_text=anchor,
                raw_url=raw_url,
                resolved_url=resolved,
                fragment=_split_fragment(resolved),
                is_relative=_is_relative_url(raw_url),
                is_presigned=is_presigned_url(resolved),
            )
        )

    images: list[ImageRef] = []
    for heading, alt, raw_src, raw_srcset in parser.raw_images:
        cands = tuple(parse_srcset(raw_srcset, eff_base))
        resolved_src = _resolve_url(raw_src, eff_base) if raw_src else (cands[0].resolved_url if cands else "")
        images.append(
            ImageRef(
                section_heading=heading,
                alt_text=alt,
                raw_src=raw_src,
                resolved_src=resolved_src,
                srcset=cands,
            )
        )

    return (links, images, parser.base_href_raw)


def _scan_inline_md_links(line: str) -> list[tuple[bool, str, str]]:
    """Scan inline Markdown links/images `[text](dest)` handling balanced parens in URLs and `\\]`."""
    out: list[tuple[bool, str, str]] = []
    n = len(line)
    i = 0
    while i < n:
        is_img = False
        if line[i] == "!" and i + 1 < n and line[i + 1] == "[":
            is_img = True
            start_bracket = i + 1
        elif line[i] == "[":
            start_bracket = i
        else:
            i += 1
            continue

        # Find matching `]` (allow nested `![alt](src)` inside `[...]` links!)
        depth = 1
        j = start_bracket + 1
        while j < n and depth > 0:
            if line[j] == "\\" and j + 1 < n:
                j += 2
                continue
            if line[j] == "[":
                depth += 1
            elif line[j] == "]":
                depth -= 1
            j += 1
        if depth != 0 or j >= n or line[j] != "(":
            i += 1
            continue

        label_raw = line[start_bracket + 1 : j - 1]
        k = j + 1
        while k < n and line[k] in " \t":
            k += 1
        if k >= n:
            i += 1
            continue

        if line[k] == "<":
            close = line.find(">", k + 1)
            if close == -1:
                i += 1
                continue
            dest = line[k + 1 : close].strip()
            end_k = close + 1
            while end_k < n and line[end_k] != ")":
                end_k += 1
            if end_k >= n:
                i += 1
                continue
            close_paren = end_k
        else:
            pdepth = 0
            p = k
            while p < n:
                ch = line[p]
                if ch == "\\" and p + 1 < n:
                    p += 2
                    continue
                if ch == "(":
                    pdepth += 1
                elif ch == ")":
                    if pdepth == 0:
                        break
                    pdepth -= 1
                elif ch in " \t":
                    break
                p += 1
            dest = line[k:p]
            close_paren = p
            if close_paren < n and line[close_paren] in " \t":
                # Optional title string before closing ')'
                q = close_paren
                while q < n and line[q] != ")":
                    q += 1
                if q >= n:
                    i += 1
                    continue
                close_paren = q
            elif close_paren >= n or line[close_paren] != ")":
                i += 1
                continue

        # Handle linked image `[![alt](img)](href)` cleanly: emit link with alt as anchor,
        # and also emit the nested image separately.
        if not is_img and label_raw.strip().startswith("!["):
            nested = _scan_inline_md_links(label_raw)
            img_alts = [lbl for nested_img, lbl, _ in nested if nested_img]
            for nested_img, n_lbl, n_dest in nested:
                if nested_img:
                    out.append((True, n_lbl, n_dest))
            anchor = strip_inline_markup(img_alts[0]) if img_alts else strip_inline_markup(label_raw)
            out.append((False, anchor, dest))
        else:
            out.append((is_img, strip_inline_markup(label_raw), dest))
        i = close_paren + 1
    return out


def extract_markdown_links_and_images(
    md: str,
    *,
    base_url: str = "",
) -> tuple[list[LinkRef], list[ImageRef]]:
    """Extract links and images from Markdown, skipping fenced and inline code spans."""
    masked = mask_markdown_code(md)
    lines = masked.splitlines()

    # Pass 1: collect reference link definitions `[id]: url`.
    ref_defs: dict[str, str] = {}
    for line in lines:
        rm = _REF_DEF_RE.match(line)
        if rm:
            key = normalize_ws(rm.group(1)).lower()
            dest = (rm.group(2) or rm.group(3) or "").strip()
            if key and dest:
                ref_defs[key] = dest

    links: list[LinkRef] = []
    images: list[ImageRef] = []
    heading = ""

    for line in lines:
        if _REF_DEF_RE.match(line):
            continue
        hm = _ATX_RE.match(line)
        if hm:
            heading = normalize_heading(hm.group(2))
            continue

        # Inline `[text](url)` and `![alt](url)`
        for is_img, label, raw_url in _scan_inline_md_links(line):
            if not raw_url:
                continue
            resolved = _resolve_url(raw_url, base_url)
            if is_img:
                images.append(
                    ImageRef(
                        section_heading=heading,
                        alt_text=label,
                        raw_src=raw_url,
                        resolved_src=resolved,
                        srcset=(),
                    )
                )
            else:
                links.append(
                    LinkRef(
                        section_heading=heading,
                        anchor_text=label,
                        raw_url=raw_url,
                        resolved_url=resolved,
                        fragment=_split_fragment(resolved),
                        is_relative=_is_relative_url(raw_url),
                        is_presigned=is_presigned_url(resolved),
                    )
                )

        # Reference links `[text][id]`
        for rm in _MD_REF_LINK_RE.finditer(line):
            is_img = bool(rm.group(1))
            label = strip_inline_markup(rm.group(2))
            ref_id = normalize_ws(rm.group(3) or rm.group(2)).lower()
            raw_url = ref_defs.get(ref_id)
            if not raw_url:
                continue
            resolved = _resolve_url(raw_url, base_url)
            if is_img:
                images.append(
                    ImageRef(
                        section_heading=heading,
                        alt_text=label,
                        raw_src=raw_url,
                        resolved_src=resolved,
                        srcset=(),
                    )
                )
            else:
                links.append(
                    LinkRef(
                        section_heading=heading,
                        anchor_text=label,
                        raw_url=raw_url,
                        resolved_url=resolved,
                        fragment=_split_fragment(resolved),
                        is_relative=_is_relative_url(raw_url),
                        is_presigned=is_presigned_url(resolved),
                    )
                )

        # Autolinks `<https://...>`
        for am in _AUTOLINK_RE.finditer(line):
            raw_url = am.group(1).strip()
            resolved = _resolve_url(raw_url, base_url)
            links.append(
                LinkRef(
                    section_heading=heading,
                    anchor_text=raw_url,
                    raw_url=raw_url,
                    resolved_url=resolved,
                    fragment=_split_fragment(resolved),
                    is_relative=_is_relative_url(raw_url),
                    is_presigned=is_presigned_url(resolved),
                )
            )

    return (links, images)


def extract_links_and_images(
    doc: str,
    *,
    base_url: str = "",
    fmt: str = "auto",
) -> tuple[list[LinkRef], list[ImageRef], str]:
    """Extract (links, images, base_href_detected) from HTML or Markdown."""
    if fmt == "auto":
        fmt = "html" if detect_is_html(doc) else "markdown"
    if fmt == "html":
        return extract_html_links_and_images(doc, base_url=base_url)
    if fmt == "markdown":
        links, images = extract_markdown_links_and_images(doc, base_url=base_url)
        return (links, images, "")
    raise ValueError(f"unsupported link format: {fmt}")


def _link_key_exact(link: LinkRef) -> tuple[str, str, str]:
    return (link.section_heading, link.anchor_text, link.resolved_url)


def _link_key_no_tracking(link: LinkRef) -> tuple[str, str, str]:
    clean_url, _ = _strip_tracking_params(link.resolved_url)
    return (link.section_heading, link.anchor_text, clean_url)


def _fragment_key(link: LinkRef) -> tuple[str, str, str, str]:
    """Measure fragment identity independently of changes to the query."""
    target = urlsplit(link.resolved_url)
    return (link.section_heading, link.anchor_text,
            urlunsplit((target.scheme, target.netloc, target.path, "", "")), link.fragment)


def _tracking_removed(gold: Sequence[LinkRef], predicted: Sequence[LinkRef]) -> int:
    """Count hygiene credit only for retained, navigationally equivalent links."""
    tracked: dict[tuple[str, str, str], list[int]] = collections.defaultdict(list)
    for link in predicted:
        tracked[_link_key_no_tracking(link)].append(_count_tracking_params(link.resolved_url))
    # Consume exact matches first so dropping a tracked duplicate earns no credit.
    for options in tracked.values():
        options.sort()
    removed = 0
    for link in sorted(gold, key=lambda item: _count_tracking_params(item.resolved_url)):
        choices = tracked[_link_key_no_tracking(link)]
        if choices:
            count = _count_tracking_params(link.resolved_url)
            chosen = count if count in choices else choices[0]
            choices.remove(chosen)
            removed += max(0, count - chosen)
    return removed


def _score_images(gold_imgs: Sequence[ImageRef], pred_imgs: Sequence[ImageRef]) -> dict[str, Any]:
    g_keys = [(i.section_heading, i.alt_text, i.resolved_src) for i in gold_imgs]
    p_keys = [(i.section_heading, i.alt_text, i.resolved_src) for i in pred_imgs]
    tp, gn, pn, prec, rec, f1 = multiset_prf(g_keys, p_keys)

    # Also measure whether pred selected any valid resolved candidate (`src` OR `srcset`).
    any_hits = 0
    if gold_imgs and pred_imgs:
        unmatched_p = collections.Counter(p_keys)
        for g in gold_imgs:
            candidates = {g.resolved_src} | {c.resolved_url for c in g.srcset if c.resolved_url}
            for cand_url in sorted(candidates):
                ck = (g.section_heading, g.alt_text, cand_url)
                if unmatched_p[ck] > 0:
                    unmatched_p[ck] -= 1
                    any_hits += 1
                    break
    _, _, any_f1 = prf_from_counts(any_hits, gn, pn)

    # Srcset scored separately on candidate (resolved_url, descriptor) tuples.
    g_srcset_items: list[tuple[str, str, str, str]] = []
    p_srcset_items: list[tuple[str, str, str, str]] = []
    for img in gold_imgs:
        for cand in img.srcset:
            g_srcset_items.append((img.section_heading, img.alt_text, cand.resolved_url, cand.descriptor))
    for img in pred_imgs:
        for cand in img.srcset:
            p_srcset_items.append((img.section_heading, img.alt_text, cand.resolved_url, cand.descriptor))
    if g_srcset_items or p_srcset_items:
        _, _, _, ss_prec, ss_rec, ss_f1 = multiset_prf(g_srcset_items, p_srcset_items)
    else:
        ss_prec = ss_rec = ss_f1 = 1.0

    return {
        "gold_image_count": gn,
        "pred_image_count": pn,
        "matched_image_count": tp,
        "image_precision": round(prec, 6),
        "image_recall": round(rec, 6),
        "image_f1": round(f1, 6),
        "image_src_or_srcset_f1": round(any_f1, 6),
        "gold_srcset_candidate_count": len(g_srcset_items),
        "pred_srcset_candidate_count": len(p_srcset_items),
        "srcset_resolution_f1": round(ss_f1, 6),
        "srcset_precision": round(ss_prec, 6),
        "srcset_recall": round(ss_rec, 6),
    }


def _score_link_pair_subset(
    gold_subset: Sequence[LinkRef],
    pred_links: Sequence[LinkRef],
) -> tuple[int, int, float]:
    """Return (matched_count, gold_count, recall_rate) matching exact contextual keys."""
    if not gold_subset:
        return (0, 0, 1.0)
    pc = collections.Counter(_link_key_exact(p) for p in pred_links)
    hits = 0
    for g in gold_subset:
        k = _link_key_exact(g)
        if pc[k] > 0:
            pc[k] -= 1
            hits += 1
    return (hits, len(gold_subset), hits / len(gold_subset))


def score_link_documents(
    gold_doc: str,
    pred_doc: str,
    *,
    base_url: str = "",
    gold_format: str = "auto",
    pred_format: str = "auto",
) -> dict[str, Any]:
    """Score contextual links, tracking hygiene, presigned integrity, and images separately."""
    g_links, g_imgs, base_href = extract_links_and_images(gold_doc, base_url=base_url, fmt=gold_format)
    # Use the gold HTML's effective `<base href>` as the reference base if pred is Markdown
    # (Markdown has no `<base href>` tag; URLs in pred Markdown should already be resolved!).
    pred_base = base_url if pred_format != "html" and not detect_is_html(pred_doc) else base_url
    p_links, p_imgs, pred_base_href = extract_links_and_images(pred_doc, base_url=pred_base, fmt=pred_format)
    return score_link_and_image_lists(
        g_links,
        p_links,
        g_imgs,
        p_imgs,
        base_href_detected=base_href or pred_base_href,
    )


def score_link_and_image_lists(
    gold_links: Sequence[LinkRef],
    pred_links: Sequence[LinkRef],
    gold_images: Sequence[ImageRef] = (),
    pred_images: Sequence[ImageRef] = (),
    *,
    base_href_detected: str = "",
) -> dict[str, Any]:
    """Score pre-extracted LinkRef/ImageRef sequences."""
    all_urls = [l.resolved_url for l in gold_links] + [l.resolved_url for l in pred_links]
    for image in (*gold_images, *pred_images):
        all_urls.append(image.resolved_src)
        all_urls.extend(item.resolved_url for item in image.srcset)
    custody_ok, custody_violations = verify_presigned_custody(all_urls)

    # Primary tool-neutral fidelity metric: exact contextual href preservation.
    tp_exact, g_n, p_n, exact_prec, exact_rec, exact_f1 = multiset_prf(
        (_link_key_exact(l) for l in gold_links),
        (_link_key_exact(l) for l in pred_links),
    )

    # Separate canonical non-tracking view + tracking hygiene preference metric.
    _, _, _, nt_prec, nt_rec, nt_f1 = multiset_prf(
        (_link_key_no_tracking(l) for l in gold_links),
        (_link_key_no_tracking(l) for l in pred_links),
    )
    gold_tracking_params = sum(_count_tracking_params(l.resolved_url) for l in gold_links)
    pred_tracking_params = sum(_count_tracking_params(l.resolved_url) for l in pred_links)
    tracking_stripped_rate = (
        _tracking_removed(gold_links, pred_links) / gold_tracking_params
        if gold_tracking_params > 0
        else None
    )

    # Sub-slice checks: relative URLs, fragments, and synthetic presigned URLs.
    rel_gold = [l for l in gold_links if l.is_relative]
    rel_hits, rel_n, rel_acc = _score_link_pair_subset(rel_gold, pred_links)

    frag_gold = [l for l in gold_links if l.fragment]
    _, frag_n, frag_f1_rec = _score_link_pair_subset(frag_gold, pred_links)
    frag_pred = [l for l in pred_links if l.fragment]
    frag_hits, _, _, frag_prec, frag_rec, frag_f1 = multiset_prf(
        (_fragment_key(l) for l in frag_gold),
        (_fragment_key(l) for l in frag_pred),
    )

    presigned_gold = [l for l in gold_links if l.is_presigned]
    presigned_pred = [l for l in pred_links if l.is_presigned]
    ps_hits, ps_gn, ps_pn, ps_prec, ps_rec, ps_f1 = multiset_prf(
        ((l.section_heading, l.anchor_text, l.resolved_url) for l in presigned_gold),
        ((l.section_heading, l.anchor_text, l.resolved_url) for l in presigned_pred),
    )

    # Bipartite diagnosis of section-heading swaps vs URL mismatches.
    section_swap_count = 0
    if gold_links and pred_links and tp_exact < max(g_n, p_n):
        unmatched_g = list((collections.Counter(_link_key_exact(l) for l in gold_links) - collections.Counter(_link_key_exact(l) for l in pred_links)).elements())
        unmatched_p = list((collections.Counter(_link_key_exact(l) for l in pred_links) - collections.Counter(_link_key_exact(l) for l in gold_links)).elements())
        p_by_anchor_url = collections.Counter((a, u) for _, a, u in unmatched_p)
        for h, a, u in unmatched_g:
            if p_by_anchor_url[(a, u)] > 0:
                p_by_anchor_url[(a, u)] -= 1
                section_swap_count += 1

    # Also run optimal Hungarian match for diagnostic heading/anchor/url partial scores.
    link_pair_scores: list[float] = []
    if gold_links and pred_links:
        w = [
            [
                (1.0 if g.resolved_url == p.resolved_url else 0.0) * 0.5
                + (1.0 if g.anchor_text == p.anchor_text else 0.0) * 0.25
                + (1.0 if g.section_heading == p.section_heading else 0.0) * 0.25
                for p in pred_links
            ]
            for g in gold_links
        ]
        for _, _, wt in hungarian_max_weight(w, min_weight=0.25):
            link_pair_scores.append(wt)

    return {
        "base_href_detected": base_href_detected,
        "gold_link_count": g_n,
        "pred_link_count": p_n,
        "matched_exact_link_count": tp_exact,
        "exact_href_precision": round(exact_prec, 6),
        "exact_href_recall": round(exact_rec, 6),
        "exact_href_f1": round(exact_f1, 6),
        "navigation_f1": round(nt_f1, 6),
        "section_swap_count": section_swap_count,
        "relative_gold_count": rel_n,
        "relative_resolved_hits": rel_hits,
        "relative_resolution_accuracy": round(rel_acc, 6),
        "fragment_gold_count": frag_n,
        "fragment_pred_count": len(frag_pred),
        "fragment_hits": frag_hits,
        "fragment_precision": round(frag_prec, 6),
        "fragment_recall": round(frag_rec, 6),
        "fragment_preservation_f1": round(frag_f1, 6),
        "fragment_exact_recall": round(frag_f1_rec, 6),
        "presigned_gold_count": ps_gn,
        "presigned_pred_count": ps_pn,
        "presigned_hits": ps_hits,
        "presigned_integrity_precision": round(ps_prec, 6),
        "presigned_integrity_recall": round(ps_rec, 6),
        "presigned_integrity_f1": round(ps_f1, 6),
        "presigned_custody_ok": custody_ok,
        "presigned_custody_violations": custody_violations,
        "tracking_hygiene": {
            "preference_metric_only": True,
            "gold_tracking_param_count": gold_tracking_params,
            "pred_tracking_param_count": pred_tracking_params,
            "tracking_stripped_rate": round(tracking_stripped_rate, 6) if tracking_stripped_rate is not None else None,
            "canonical_non_tracking_precision": round(nt_prec, 6),
            "canonical_non_tracking_recall": round(nt_rec, 6),
            "canonical_non_tracking_f1": round(nt_f1, 6),
        },
        "images": _score_images(gold_images, pred_images),
        "mean_paired_affinity": round(sum(link_pair_scores) / max(g_n, p_n, 1), 6) if (g_n or p_n) else 1.0,
    }
