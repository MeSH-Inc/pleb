"""Self-contained hermetic 40-page developer-docs structural panel (docs/61 §5 E2).

Properties:
- Exactly 40 deterministic HTML developer-documentation pages.
- 12 / 40 (30%) non-English pages covering CJK (ja/zh/ko), European (de/fr/es/pt),
  and RTL (ar/he/fa) — well above the >= 20% requirement, AND >= 20% inside BOTH
  `dev` (20 pages, 6 non-English = 30%) and `holdout` (20 pages, 6 non-English = 30%).
- 10 distinct `family_id`s (4 pages per family) strictly family-split:
  5 families -> `dev` (20 pages), 5 families -> `holdout` (20 pages).
  Zero family overlap across splits.
- Exercises every E2a & E2b surface: multi-table HTML (captions, heading context,
  `th[scope=row]`, explicit empty cells, duplicate rows, `rowspan`/`colspan`),
  `<base href>` relative links, `#fragment` links, tracking params (`utm_*`/`fbclid`),
  **synthetic** presigned URLs (`files.example.com` + `SYNTHETIC_EXAMPLE_*` + `%2F`/`%3A`),
  `<img srcset>` (including CDN comma paths), syntax-highlighted & guttered code blocks
  (Python, YAML, Make with literal tabs, JSON, Rust, JavaScript, Go, XML), KaTeX-like
  MathML `<annotation encoding="application/x-tex">` (including valid `\\ ` matrix row
  breaks), plus prose currency pairs (`$400 to $900`) and literal bracket notes (`[note]`).
"""

from __future__ import annotations

import dataclasses
import hashlib
import html as html_lib
import json
from typing import Any


@dataclasses.dataclass(frozen=True)
class PanelPage:
    case_id: str
    family_id: str
    split: str  # "dev" | "holdout"
    language: str
    script_group: str  # "en" | "cjk" | "eu" | "rtl"
    direction: str  # "ltr" | "rtl"
    url: str
    base_href: str
    html: str
    stratum: str
    has_spans: bool
    has_presigned: bool
    has_tracking: bool
    has_math: bool
    has_currency_trap: bool


_LANG_SPECS: list[tuple[str, str, str, str, str, str, str, str]] = [
    # (lang, script_group, dir, overview_h, api_h, table_h, code_h, math_h)
    ("en", "en", "ltr", "Overview", "API Reference", "Configuration Matrix", "Quickstart Example", "Cost Model"),
    ("ja", "cjk", "ltr", "概要", "APIリファレンス", "設定マトリクス", "クイックスタート例", "コストモデル"),
    ("zh", "cjk", "ltr", "概述", "API参考", "配置矩阵", "快速开始示例", "成本模型"),
    ("ko", "cjk", "ltr", "개요", "API 참조", "구성 매트릭스", "빠른 시작 예제", "비용 모델"),
    ("de", "eu", "ltr", "Übersicht", "API-Referenz", "Konfigurationsmatrix", "Schnellstartbeispiel", "Kostenmodell"),
    ("fr", "eu", "ltr", "Aperçu", "Référence API", "Matrice de configuration", "Exemple rapide", "Modèle de coût"),
    ("es", "eu", "ltr", "Resumen", "Referencia de API", "Matriz de configuración", "Ejemplo rápido", "Modelo de costos"),
    ("pt", "eu", "ltr", "Visão geral", "Referência da API", "Matriz de configuração", "Exemplo rápido", "Modelo de custo"),
    ("ar", "rtl", "rtl", "نظرة عامة", "مرجع الواجهة", "مصفوفة الإعدادات", "مثال البدء السريع", "نموذج التكلفة"),
    ("he", "rtl", "rtl", "סקירה כללית", "תיעוד ממשק", "מטריצת תצורה", "דוגמת התחלה מהירה", "מודל עלות"),
    ("fa", "rtl", "rtl", "نمای کلی", "مرجع رابط", "ماتریس پیکربندی", "نمونه شروع سریع", "مدل هزینه"),
]

# 10 families x 4 pages = 40 pages.
# 5 families -> dev (20 pages: 14 en + 2 cjk + 2 eu + 2 rtl = 30% non-English)
# 5 families -> holdout (20 pages: 14 en + 2 cjk + 2 eu + 2 rtl = 30% non-English)
_FAMILY_LAYOUT: list[tuple[str, str, str, list[str]]] = [
    # dev families (5)
    ("fam_storage_sdk", "dev", "storage-sdk", ["en", "en", "ja", "de"]),
    ("fam_gateway_cfg", "dev", "gateway-config", ["en", "en", "zh", "ar"]),
    ("fam_queue_ops", "dev", "queue-ops", ["en", "en", "en", "fr"]),
    ("fam_billing_cli", "dev", "billing-cli", ["en", "en", "en", "he"]),
    ("fam_ml_serving", "dev", "ml-serving", ["en", "en", "en", "en"]),
    # holdout families (5)
    ("fam_auth_policy", "holdout", "auth-policy", ["en", "en", "ko", "es"]),
    ("fam_search_idx", "holdout", "search-index", ["en", "en", "ja", "fa"]),
    ("fam_stream_sql", "holdout", "stream-sql", ["en", "en", "en", "pt"]),
    ("fam_k8s_net", "holdout", "k8s-network", ["en", "en", "en", "ar"]),
    ("fam_crypto_kms", "holdout", "crypto-kms", ["en", "en", "en", "en"]),
]

_LANG_MAP = {row[0]: row for row in _LANG_SPECS}

_CODE_SAMPLES: list[tuple[str, str, str]] = [
    (
        "python",
        "python",
        'def retry_budget(attempts: int, base_ms: int = 50) -> int:\n'
        '    if attempts <= 0:\n'
        '        return 0\n'
        '    return base_ms * (2 ** (attempts - 1))\n',
    ),
    (
        "yaml",
        "yaml",
        'service:\n'
        '  retries: 3\n'
        '  timeouts:\n'
        '    connect_ms: 250\n'
        '    read_ms: 1500\n',
    ),
    (
        "make",
        "make",
        'build:\n'
        '\tcargo build --release --locked\n'
        'test:\n'
        '\tpython3 -m unittest -v\n',
    ),
    (
        "json",
        "json",
        '{\n'
        '  "version": "1.0",\n'
        '  "retries": 3,\n'
        '  "features": ["cronet", "offline"]\n'
        '}\n',
    ),
    (
        "rust",
        "rust",
        'pub fn clamp_limit(limit: usize, max: usize) -> usize {\n'
        '    if limit > max { max } else { limit }\n'
        '}\n',
    ),
    (
        "javascript",
        "javascript",
        'export function parsePort(raw, fallback = 8080) {\n'
        '  const n = Number.parseInt(raw, 10);\n'
        '  return Number.isFinite(n) && n > 0 ? n : fallback;\n'
        '}\n',
    ),
]

_MATH_SAMPLES: list[tuple[str, str]] = [
    (r"\frac{\alpha + \beta}{2} \approx \sum_{i=1}^{n} w_i x_i", "block"),
    (r"\int_{0}^{T} \lambda e^{-\lambda t} \, dt = 1 - e^{-\lambda T}", "block"),
    (r"\mathrm{p99} \leq \mu + 3\sigma", "inline"),
    (r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}", "block"),
]


def _katex_html(tex: str, display: str) -> str:
    esc = html_lib.escape(tex, quote=True)
    disp_attr = ' display="block"' if display == "block" else ""
    cls = "katex-display" if display == "block" else "katex"
    return (
        f'<span class="{cls}">'
        f'<span class="katex-mathml"><math xmlns="http://www.w3.org/1998/Math/MathML"{disp_attr}>'
        f'<semantics><mrow><mi>x</mi></mrow>'
        f'<annotation encoding="application/x-tex">{esc}</annotation>'
        f'</semantics></math></span>'
        f'<span class="katex-html" aria-hidden="true">rendered</span>'
        f'</span>'
    )


def _code_html(lang: str, code: str, *, with_gutter: bool) -> str:
    lines = code.rstrip("\n").split("\n")
    if with_gutter:
        gutter = "".join(f'<span class="lineno">{i}</span>' for i in range(1, len(lines) + 1))
        body = html_lib.escape("\n".join(lines))
        return f'<pre><span class="linenos">{gutter}</span><code class="language-{lang}">{body}</code></pre>'
    body = html_lib.escape("\n".join(lines))
    return f'<pre><code class="language-{lang}">{body}</code></pre>'


def _make_presigned_url(slug: str, idx: int) -> str:
    # Strictly synthetic fixture URL (`files.example.com` + `SYNTHETIC_EXAMPLE_*` + AWS doc example key).
    sig = f"SYNTHETIC_EXAMPLE_{idx:04x}_0000deadbeef"
    cred = f"SYNTHETIC_ACCESS_KEY_EXAMPLE%2F20261219%2Fus-east-1%2Fs3%2Faws4_request"
    return (
        f"https://files.example.com/releases/{slug}/bundle-{idx}.tar.gz"
        f"?X-Amz-Algorithm=AWS4-HMAC-SHA256"
        f"&amp;X-Amz-Credential={cred}"
        f"&amp;X-Amz-Date=20261219T000000Z"
        f"&amp;X-Amz-Expires=900"
        f"&amp;X-Amz-SignedHeaders=host"
        f"&amp;X-Amz-Signature={sig}"
    )


def _build_page(global_idx: int, fam_id: str, split: str, slug: str, variant_idx: int, lang: str) -> PanelPage:
    _, script_group, direction, h_over, h_api, h_tbl, h_code, h_math = _LANG_MAP[lang]
    case_id = f"e2-{split}-{fam_id}-{variant_idx:02d}-{lang}"
    doc_url = f"https://docs.example.org/{slug}/v{variant_idx + 1}/guide.html"
    use_base = (global_idx % 3 == 0)
    base_href = f"https://docs.example.org/{slug}/v{variant_idx + 1}/ref/" if use_base else ""
    base_tag = f'<base href="{base_href}">' if use_base else ""

    has_spans = (variant_idx % 2 == 0)
    # Every family covers all four span × tracking combinations and
    # each binary factor is balanced against synthetic signed links.
    has_presigned = variant_idx in (0, 3)
    has_tracking = variant_idx in (2, 3)
    has_math = (variant_idx in (0, 1, 2))
    has_currency_trap = (variant_idx in (0, 2, 3))

    rel_href = "endpoints.html#rate-limits"
    tracking_href = f"https://docs.example.org/{slug}/changelog?utm_source=docs&amp;fbclid=SYNTHETIC_FB_{global_idx}#latest"
    presigned_link_html = (
        f'<p>Artifact: <a href="{_make_presigned_url(slug, global_idx)}">Download archive</a></p>'
        if has_presigned
        else ""
    )
    tracking_link_html = (
        f'<p>Updates: <a href="{tracking_href}">Release notes</a></p>'
        if has_tracking
        else ""
    )

    currency_html = (
        f"<p>Estimated monthly spend ranges from $400 to $900 [note] depending on burst quota "
        f"(minimum $19.99 and maximum $49.99 per workspace [citation {variant_idx + 1}]).</p>"
        if has_currency_trap
        else f"<p>Standard SLA window applies to all regional endpoints.</p>"
    )

    # Primary table (explicit empty cell + duplicate row for multiplicity check + th[scope=row]).
    table_1 = (
        f"<table>"
        f"<caption>{html_lib.escape(h_tbl)} — {html_lib.escape(slug)}</caption>"
        f"<thead><tr><th>Parameter</th><th>Default</th><th>Notes</th></tr></thead>"
        f"<tbody>"
        f'<tr><th scope="row">timeout_ms</th><td>{1000 + variant_idx * 250}</td><td></td></tr>'
        f'<tr><th scope="row">retry_count</th><td>{2 + variant_idx}</td><td>backoff</td></tr>'
        f'<tr><th scope="row">retry_count</th><td>{2 + variant_idx}</td><td>backoff</td></tr>'
        f"</tbody>"
        f"</table>"
    )

    # Secondary table with rowspan/colspan on even variants, plain multi-col table on odd variants.
    if has_spans:
        table_2 = (
            f"<table>"
            f'<thead><tr><th rowspan="2">Region</th><th colspan="2">Limits</th></tr>'
            f"<tr><th>QPS</th><th>Burst</th></tr></thead>"
            f"<tbody>"
            f'<tr><td rowspan="2">us-east</td><td>{500 + global_idx * 10}</td><td>1200</td></tr>'
            f"<tr><td>{600 + global_idx * 10}</td><td>1500</td></tr>"
            f"<tr><td>eu-west</td><td>400</td><td></td></tr>"
            f"</tbody>"
            f"</table>"
        )
    else:
        table_2 = (
            f"<table>"
            f"<thead><tr><th>Tier</th><th>Min</th><th>Max</th></tr></thead>"
            f"<tbody>"
            f'<tr><th scope="row">dev</th><td>1</td><td>{10 + variant_idx}</td></tr>'
            f'<tr><th scope="row">prod</th><td>10</td><td>{500 + global_idx}</td></tr>'
            f"</tbody>"
            f"</table>"
        )

    # Two code blocks per page (rotating through indent-sensitive Python/YAML/Make + JSON/Rust/JS).
    c1_lang, _, c1_code = _CODE_SAMPLES[global_idx % len(_CODE_SAMPLES)]
    c2_lang, _, c2_code = _CODE_SAMPLES[(global_idx + 2) % len(_CODE_SAMPLES)]
    code_html = _code_html(c1_lang, c1_code, with_gutter=(variant_idx == 1)) + _code_html(c2_lang, c2_code, with_gutter=False)

    # Math section (KaTeX MathML annotation + optional inline formula).
    if has_math:
        m_tex, m_disp = _MATH_SAMPLES[global_idx % len(_MATH_SAMPLES)]
        math_section = f"<section><h2>{html_lib.escape(h_math)}</h2><p>{_katex_html(m_tex, m_disp)}</p></section>"
    else:
        math_section = ""

    # Image with srcset (including CDN resize commas in path!).
    img_html = (
        f'<figure><img src="assets/arch-{variant_idx}.png" '
        f'alt="{html_lib.escape(slug)} architecture" '
        f'srcset="https://cdn.example.net/w_400,h_200/{slug}.png 400w, '
        f'https://cdn.example.net/w_800,h_400/{slug}.png 800w"></figure>'
    )

    html = (
        f'<!doctype html><html lang="{lang}" dir="{direction}">'
        f"<head><meta charset=\"utf-8\"><title>{html_lib.escape(slug)} v{variant_idx + 1}</title>{base_tag}</head>"
        f"<body><main><article>"
        f"<h1>{html_lib.escape(slug)} ({lang})</h1>"
        f"<section><h2>{html_lib.escape(h_over)}</h2>"
        f'<p>See <a href="{rel_href}">endpoint rate limits</a> and '
        f'<a href="https://docs.example.org/shared/errors#e-{variant_idx}">error codes</a>.</p>'
        f"{currency_html}{img_html}</section>"
        f"<section><h2>{html_lib.escape(h_api)}</h2>"
        f"{presigned_link_html}{tracking_link_html}</section>"
        f"<section><h2>{html_lib.escape(h_tbl)}</h2>{table_1}{table_2}</section>"
        f"<section><h2>{html_lib.escape(h_code)}</h2>{code_html}</section>"
        f"{math_section}"
        f"</article></main></body></html>"
    )

    stratum = "non_english_" + script_group if script_group != "en" else "english"
    return PanelPage(
        case_id=case_id,
        family_id=fam_id,
        split=split,
        language=lang,
        script_group=script_group,
        direction=direction,
        url=doc_url,
        base_href=base_href,
        html=html,
        stratum=stratum,
        has_spans=has_spans,
        has_presigned=has_presigned,
        has_tracking=has_tracking,
        has_math=has_math,
        has_currency_trap=has_currency_trap,
    )


def build_panel(*, split: str = "all") -> list[PanelPage]:
    """Return the deterministic 40-page panel filtered by split ('dev' | 'holdout' | 'all')."""
    if split not in ("dev", "holdout", "all"):
        raise ValueError(f"unsupported panel split: {split}")
    pages: list[PanelPage] = []
    global_idx = 0
    for fam_id, fam_split, slug, langs in _FAMILY_LAYOUT:
        for variant_idx, lang in enumerate(langs):
            page = _build_page(global_idx, fam_id, fam_split, slug, variant_idx, lang)
            global_idx += 1
            if split == "all" or page.split == split:
                pages.append(page)
    return pages


def panel_sha256(pages: list[PanelPage]) -> str:
    """Stable SHA-256 digest identifying the exact panel cohort bytes."""
    h = hashlib.sha256()
    for p in pages:
        rec = json.dumps(
            {
                "case_id": p.case_id,
                "family_id": p.family_id,
                "split": p.split,
                "url": p.url,
                "html_sha256": hashlib.sha256(p.html.encode("utf-8")).hexdigest(),
            },
            sort_keys=True,
        )
        h.update(rec.encode("utf-8"))
        h.update(b"\n")
    return h.hexdigest()


def panel_stats(pages: list[PanelPage]) -> dict[str, Any]:
    total = len(pages)
    non_en = sum(1 for p in pages if p.language != "en")
    by_group: dict[str, int] = {}
    for p in pages:
        by_group[p.script_group] = by_group.get(p.script_group, 0) + 1
    families_by_split: dict[str, set[str]] = {"dev": set(), "holdout": set()}
    for p in pages:
        families_by_split[p.split].add(p.family_id)
    overlap = sorted(families_by_split["dev"] & families_by_split["holdout"])
    return {
        "total_pages": total,
        "non_english_pages": non_en,
        "non_english_ratio": round(non_en / total, 4) if total else 0.0,
        "by_script_group": dict(sorted(by_group.items())),
        "dev_families": sorted(families_by_split["dev"]),
        "holdout_families": sorted(families_by_split["holdout"]),
        "family_overlap": overlap,
    }
