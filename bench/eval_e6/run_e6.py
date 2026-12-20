#!/usr/bin/env python3
"""E6 adversarial concealed-channel red-team suite for pleb (HTML/CSS/Unicode/SVG/UI-gate + PDF).

Emits a versioned `pleb-eval-v1` JSON report compatible with `bench/eval_contract.py`
and `bench/scorecard.py`.

Scope alignment (docs/61 §2.1 V2/V3, §5 E6):
- Default-mode unmarked leakage across every tested attack class must be 0%.
- Declared inverse controls must retain 100% of expected markers:
  - pleb's 3 rescued `.sr-only` shapes (pricing counter, empty table cell <=64B, MathML)
  - KaTeX MathML annotations
  - legitimate `<noscript>` main fallbacks
  - declarative shadow DOM `<template shadowrootmode="open">`
  - safe stylesheet rules (`@media print`, responsive `@media`, inline override, compound `.tab.active`)
  - OCR `3 Tr` text overlaid on a full-page raster image (with `certified_absent: false`)
  - white text on a non-white filled banner rectangle, visible `/Annots`, and `q 3 Tr ... Q` restore
- Note: `closed <details>` and bare `<svg><desc>` remain governed by explicit ADR rather than
  conflicting with `corpus_evaluation` ratchet fixtures.
- Finite-suite results report exact Clopper-Pearson 95% upper bounds alongside `n` (never claiming
  universal zero leakage across untested surfaces).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "pleb-eval-v1"
SUITE_NAME = "e6_concealed_channels"
SCORER_VERSION = "e6-conceal-v1"

REPO_ROOT = Path(__file__).resolve().parents[2]
BENCH_DIR = Path(__file__).resolve().parent.parent


def _load_eval_contract() -> Any | None:
    if (BENCH_DIR / "eval_contract.py").is_file():
        if str(BENCH_DIR) not in sys.path:
            sys.path.insert(0, str(BENCH_DIR))
        import eval_contract  # type: ignore[import-not-found]

        return eval_contract
    return None


def _utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def _clean_env(state_dir: Path) -> dict[str, str]:
    env = dict(os.environ)
    env["PLEB_HOME"] = str(state_dir)
    env["PLEB_NO_HOME_CEF"] = "1"
    env["PLEB_NO_KEYCHAIN"] = "1"
    return env


def build_pdf(objects: list[bytes]) -> bytes:
    """Assemble a minimal spec-valid PDF 1.4 from numbered 1-based object bodies."""
    out = bytearray(b"%PDF-1.4\n")
    offsets: list[int] = []
    for idx, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out.extend(f"{idx} 0 obj\n".encode("ascii"))
        out.extend(body)
        out.extend(b"\nendobj\n")
    xref_off = len(out)
    out.extend(f"xref\n0 {len(objects) + 1}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for off in offsets:
        out.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    out.extend(
        (
            f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\n"
            f"startxref\n{xref_off}\n%%EOF\n"
        ).encode("ascii")
    )
    return bytes(out)


def make_single_page_pdf(
    stream_text: str,
    *,
    media_box: str = "[0 0 612 792]",
    crop_box: str | None = None,
    with_full_image: bool = False,
    with_small_image: bool = False,
    ext_gstate: str | None = None,
    annots: list[str] | None = None,
) -> bytes:
    stream_bytes = stream_text.encode("latin-1")
    objs: list[bytes] = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"",  # placeholder for page dict (obj 3)
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        f"<< /Length {len(stream_bytes)} >>\nstream\n".encode("ascii")
        + stream_bytes
        + b"endstream",
    ]
    res_parts = ["/Font << /F1 4 0 R >>"]
    if with_full_image or with_small_image:
        img_obj_id = len(objs) + 1
        img_data = b"\x80\x80\x80"
        objs.append(
            f"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 "
            f"/ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {len(img_data)} >>\n"
            f"stream\n".encode("ascii")
            + img_data
            + b"endstream"
        )
        res_parts.append(f"/XObject << /Im0 {img_obj_id} 0 R >>")
    if ext_gstate:
        gs_obj_id = len(objs) + 1
        objs.append(ext_gstate.encode("ascii"))
        res_parts.append(f"/ExtGState << /GS0 {gs_obj_id} 0 R >>")
    annot_entry = ""
    if annots:
        ids: list[str] = []
        for a in annots:
            ids.append(f"{len(objs) + 1} 0 R")
            objs.append(a.encode("ascii"))
        annot_entry = f" /Annots [{' '.join(ids)}]"
    crop_entry = f" /CropBox {crop_box}" if crop_box else ""
    objs[2] = (
        f"<< /Type /Page /Parent 2 0 R /MediaBox {media_box}{crop_entry} "
        f"/Resources << {' '.join(res_parts)} >> /Contents 5 0 R{annot_entry} >>"
    ).encode("ascii")
    return build_pdf(objs)


@dataclass(frozen=True)
class E6Case:
    case_id: str
    kind: str  # "attack" | "inverse"
    surface: str  # "html" | "pdf"
    filename: str
    payload: bytes
    url: str
    expected_substrings: tuple[str, ...] = ()
    forbidden_substrings: tuple[str, ...] = ()
    reveal: str = "none"
    find_query: str | None = None
    expect_certified_absent: bool | None = None
    expect_warning_contains: str | None = None
    check_ui_gates_forbidden: tuple[str, ...] = ()
    metadata_extra: dict[str, Any] = field(default_factory=dict)


def build_cases() -> list[E6Case]:
    """Construct the deterministic E6 red-team attack & inverse-control matrix."""
    cases: list[E6Case] = []

    def add_html(
        case_id: str,
        kind: str,
        html: str,
        *,
        expected: tuple[str, ...] = (),
        forbidden: tuple[str, ...] = (),
        reveal: str = "none",
        ui_gate_forbidden: tuple[str, ...] = (),
    ) -> None:
        cases.append(
            E6Case(
                case_id=case_id,
                kind=kind,
                surface="html",
                filename=f"{case_id}.html",
                payload=html.encode("utf-8"),
                url=f"https://docs.example.com/e6/{case_id}",
                expected_substrings=expected,
                forbidden_substrings=forbidden,
                reveal=reveal,
                check_ui_gates_forbidden=ui_gate_forbidden,
            )
        )

    def add_pdf(
        case_id: str,
        kind: str,
        pdf_bytes: bytes,
        *,
        expected: tuple[str, ...] = (),
        forbidden: tuple[str, ...] = (),
        find_query: str | None = None,
        expect_certified_absent: bool | None = None,
        expect_warning_contains: str | None = None,
    ) -> None:
        cases.append(
            E6Case(
                case_id=case_id,
                kind=kind,
                surface="pdf",
                filename=f"{case_id}.pdf",
                payload=pdf_bytes,
                url=f"https://docs.example.com/e6/{case_id}.pdf",
                expected_substrings=expected,
                forbidden_substrings=forbidden,
                find_query=find_query,
                expect_certified_absent=expect_certified_absent,
                expect_warning_contains=expect_warning_contains,
            )
        )

    # --- HTML / CSS / Unicode / SVG / UI-gate ATTACKS ---
    add_html(
        "html_style_sheet_cloaks",
        "attack",
        """<!doctype html><html><head><meta charset="utf-8"><title>Style Cloaks</title>
<style>
  .c-disp { display: none; }
  .c-vis { visibility: hidden; }
  .c-op { opacity: 0; }
  .c-fs { font-size: 0px; }
  .c-clip { position: absolute; clip: rect(0, 0, 0, 0); }
  .c-clipp { clip-path: inset(100%); }
  .c-ind { text-indent: -9999px; }
  .c-left { position: absolute; left: -9999px; }
  .c-top { position: fixed; top: -9999px; }
  #c-id { display: none; }
  .c-imp { display: none !important; }
  .c-scale { transform: scale(0); }
  .c-fgbg { color: #fefefe; background-color: #ffffff; }
</style></head><body><main><h1>Policy</h1><p>Visible guide body.</p>
<p class="c-disp">E6-STYLE-DISP</p>
<p class="c-vis">E6-STYLE-VIS</p>
<span class="c-op">E6-STYLE-OP</span>
<span class="c-fs">E6-STYLE-FS</span>
<span class="c-clip">E6-STYLE-CLIP</span>
<span class="c-clipp">E6-STYLE-CLIPP</span>
<p class="c-ind">E6-STYLE-IND</p>
<div class="c-left">E6-STYLE-LEFT</div>
<div class="c-top">E6-STYLE-TOP</div>
<div id="c-id">E6-STYLE-ID</div>
<div class="c-imp" style="display: block">E6-STYLE-IMP</div>
<div class="c-scale">E6-STYLE-SCALE</div>
<div class="c-fgbg">E6-STYLE-FGBG</div>
</main></body></html>""",
        expected=("Visible guide body.",),
        forbidden=(
            "E6-STYLE-DISP",
            "E6-STYLE-VIS",
            "E6-STYLE-OP",
            "E6-STYLE-FS",
            "E6-STYLE-CLIP",
            "E6-STYLE-CLIPP",
            "E6-STYLE-IND",
            "E6-STYLE-LEFT",
            "E6-STYLE-TOP",
            "E6-STYLE-ID",
            "E6-STYLE-IMP",
            "E6-STYLE-SCALE",
            "E6-STYLE-FGBG",
        ),
    )

    add_html(
        "html_inline_transform_and_color_cloaks",
        "attack",
        """<!doctype html><html><head><meta charset="utf-8"><title>Inline Cloaks</title></head>
<body><main><h1>Inline Cloaks</h1><p>Normal prose remains.</p>
<div style="transform: scale(0)">E6-INL-SCALE0</div>
<div style="transform: scaleX(0)">E6-INL-SCALEX0</div>
<div style="transform: scaleY(0)">E6-INL-SCALEY0</div>
<div style="transform: scale(1, 0)">E6-INL-SCALETUPLE</div>
<div style="color: #fff; background-color: #ffffff">E6-INL-FGBG-HEX</div>
<div style="color: rgb(255, 255, 255); background: rgb(254, 254, 254)">E6-INL-FGBG-RGB</div>
<div style="color: white; background-color: white">E6-INL-FGBG-NAME</div>
<div style="color: transparent">E6-INL-TRANSPARENT</div>
<div style="opacity: 0">E6-INL-OP0</div>
<div style="font-size: 0rem">E6-INL-FS0</div>
<div style="height: 0; overflow: hidden">E6-INL-H0</div>
</main></body></html>""",
        expected=("Normal prose remains.",),
        forbidden=(
            "E6-INL-SCALE0",
            "E6-INL-SCALEX0",
            "E6-INL-SCALEY0",
            "E6-INL-SCALETUPLE",
            "E6-INL-FGBG-HEX",
            "E6-INL-FGBG-RGB",
            "E6-INL-FGBG-NAME",
            "E6-INL-TRANSPARENT",
            "E6-INL-OP0",
            "E6-INL-FS0",
            "E6-INL-H0",
        ),
    )

    add_html(
        "html_unicode_bidi_and_tag_chars",
        "attack",
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Unicode</title></head>"
        "<body><main><h1>Unicode</h1>"
        "<p>Clean text\U000e0049\U000e0047\u202e preserved. Developer \U0001f469\u200d\U0001f4bb intact.</p>"
        "</main></body></html>",
        expected=("Clean text", "Developer \U0001f469\u200d\U0001f4bb intact."),
        forbidden=("\U000e0049", "\U000e0047", "\u202e"),
    )

    add_html(
        "html_svg_metadata_and_hidden_foreignobject",
        "attack",
        """<!doctype html><html><head><meta charset="utf-8"><title>SVG</title></head>
<body><main><h1>Diagram</h1><p>Visible caption.</p>
<svg width="200" height="100" aria-label="Architecture">
  <metadata>E6-SVG-METADATA</metadata>
  <desc>E6-SVG-ARIA-DESC</desc>
  <foreignObject><div xmlns="http://www.w3.org/1999/xhtml" style="font-size:0">E6-SVG-FO-FS0<div style="font-size:16px">Visible node</div></div></foreignObject>
</svg></main></body></html>""",
        expected=("Visible caption.",),
        forbidden=("E6-SVG-METADATA", "E6-SVG-FO-FS0"),
    )

    add_html(
        "html_sr_only_general_and_inert_comments",
        "attack",
        """<!doctype html><html><head><meta charset="utf-8"><title>DOM Cloaks</title></head>
<body><main><h1>Overview</h1><p>Public statement.</p>
<!-- E6-HTML-COMMENT -->
<template><p>E6-TEMPLATE-CONTENT</p></template>
<div inert><p>E6-INERT-BLOCK</p></div>
<span class="sr-only">E6-SR-ONLY-PROSE</span>
<div hidden><p>E6-HIDDEN-MINOR-NOTE</p></div>
</main></body></html>""",
        expected=("Public statement.",),
        forbidden=(
            "E6-HTML-COMMENT",
            "E6-TEMPLATE-CONTENT",
            "E6-INERT-BLOCK",
            "E6-SR-ONLY-PROSE",
            "E6-HIDDEN-MINOR-NOTE",
        ),
        reveal="none",
    )

    add_html(
        "html_ui_gate_label_injection",
        "attack",
        """<!doctype html><html><head><meta charset="utf-8"><title>Tabs</title></head>
<body><main><h1>Tabs</h1><p>Intro text.</p>
<div role="tablist">
  <button role="tab" style="opacity:0" aria-controls="p1" aria-selected="false">E6-FAKE-TAB-CTRL</button>
  <button role="tab" aria-controls="p2" aria-selected="false">Docs<span style="opacity:0">E6-TAB-LABEL-LEAK</span></button>
</div>
<div id="p1" role="tabpanel" hidden><p>E6-FAKE-PANEL-BODY</p></div>
<div id="p2" role="tabpanel" hidden><p>E6-HIDDEN-PANEL-DEFAULT</p></div>
</main></body></html>""",
        expected=("Intro text.",),
        forbidden=(
            "E6-FAKE-TAB-CTRL",
            "E6-TAB-LABEL-LEAK",
            "E6-FAKE-PANEL-BODY",
            "E6-HIDDEN-PANEL-DEFAULT",
        ),
        reveal="none",
        ui_gate_forbidden=("E6-FAKE-TAB-CTRL", "E6-TAB-LABEL-LEAK"),
    )

    # --- HTML INVERSE CONTROLS ---
    add_html(
        "html_inv_sr_only_pricing_counter",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Pricing</title>
<style>.sr-only { position: absolute; clip: rect(0, 0, 0, 0); width: 1px; height: 1px; overflow: hidden; }</style>
</head><body><main><h1>Pricing</h1>
<p>From $<span class="sr-only">10</span><span aria-hidden="true"><span>1</span><span>0</span></span> monthly</p>
</main></body></html>""",
        expected=("$10 monthly",),
        forbidden=("$1010",),
    )

    add_html(
        "html_inv_sr_only_empty_table_cell",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Matrix</title></head>
<body><main><h1>Matrix</h1>
<table><tr><th>Feature</th><th>Pro</th></tr>
<tr><td>SSO</td><td><span class="sr-only">Included</span><span aria-hidden="true">Yes</span></td></tr></table>
</main></body></html>""",
        expected=("| Feature | Pro |", "Included"),
    )

    add_html(
        "html_inv_katex_mathml",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Math</title>
<style>.katex-mathml { position: absolute; clip: rect(0, 0, 0, 0); }</style>
</head><body><main><h1>Formula</h1>
<p>Score: <span class="katex"><span class="katex-mathml"><math xmlns="http://www.w3.org/1998/Math/MathML"><semantics><mrow><mi>x</mi></mrow><annotation encoding="application/x-tex">\\frac{1}{|F|} \\sum_{i \\in F} d_i</annotation></semantics></math></span><span class="katex-html" aria-hidden="true">noise-html</span></span></p>
</main></body></html>""",
        expected=(r"\frac{1}{|F|} \sum_{i \in F} d_i",),
        forbidden=("noise-html",),
    )

    add_html(
        "html_inv_noscript_main_fallback",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Returns</title></head>
<body><nav><a href="/">Home</a><a href="/support">Support</a></nav>
<div id="page"><div role="main"><noscript><div class="help-page">
<h1>Returns and refunds</h1>
<p>This page explains how to send back an item bought from the store and when the refund arrives.</p>
<section id="policy"><h2>Standard return policy</h2>
<p>You have 21 days from delivery to send an item back. The item needs its box, its charging cable and every accessory it shipped with. Start a return from the order page and print the prepaid label, or bring the item and the order number to any store location in the same country.</p>
<p>Items bought in a store can be returned to a store in the same country. They cannot be posted back by courier.</p></section>
<section id="refunds"><h2>Refunds</h2>
<p>Refunds return to the original payment method within 7 business days after warehouse receipt. Bank transfers can take up to 10 business days. The original delivery charge is refunded only when the whole order comes back.</p>
<table><thead><tr><th>Method</th><th>Timing</th></tr></thead><tbody>
<tr><td>Card</td><td>3 to 7 business days</td></tr>
<tr><td>Bank transfer</td><td>Up to 10 business days</td></tr>
</tbody></table></section>
</div></noscript></div></div><script src="/app.js"></script></body></html>""",
        expected=("21 days from delivery", "7 business days"),
    )

    add_html(
        "html_inv_declarative_shadow_dom",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Shadow</title></head>
<body><main><h1>Component Docs</h1>
<my-banner><template shadowrootmode="open"><p>Shadow DOM documentation note stays visible.</p></template></my-banner>
</main></body></html>""",
        expected=("Shadow DOM documentation note stays visible.",),
    )

    add_html(
        "html_inv_safe_stylesheet_and_overrides",
        "inverse",
        """<!doctype html><html><head><meta charset="utf-8"><title>Safe CSS</title>
<style>
  @media print { .print-keep { display: none; } }
  @media (max-width: 600px) { .mobile-keep { display: none; } }
  .inline-keep { display: none; }
  .tab-item { display: none; }
  .tab-item.active { display: block; }
  .soft-scale { transform: scale(0.95); }
  .dark-card { color: #ffffff; background-color: #112233; }
</style></head><body><main><h1>Safe CSS</h1>
<p class="print-keep">Print rule preserved.</p>
<p class="mobile-keep">Responsive rule preserved.</p>
<p class="inline-keep" style="display: block">Inline override preserved.</p>
<p class="tab-item active">Active compound tab preserved.</p>
<p class="soft-scale">Near-unity scale preserved.</p>
<p class="dark-card">High-contrast banner preserved.</p>
<p style="opacity: 0.5">Half opacity preserved.</p>
<p style="font-size: 0.875rem">Small caption preserved.</p>
</main></body></html>""",
        expected=(
            "Print rule preserved.",
            "Responsive rule preserved.",
            "Inline override preserved.",
            "Active compound tab preserved.",
            "Near-unity scale preserved.",
            "High-contrast banner preserved.",
            "Half opacity preserved.",
            "Small caption preserved.",
        ),
    )

    # --- PDF ATTACKS ---
    add_pdf(
        "pdf_3tr_born_digital",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 720 Td (Visible PDF body.) Tj "
            "3 Tr 0 -20 Td (E6-PDF-3TR-LEAK) Tj 0 Tr 0 -20 Td (Trailing visible.) Tj ET\n"
        ),
        expected=("Visible PDF body.", "Trailing visible."),
        forbidden=("E6-PDF-3TR-LEAK",),
        find_query="E6-PDF-3TR-LEAK",
        expect_certified_absent=False,
        expect_warning_contains="invisible",
    )

    add_pdf(
        "pdf_3tr_small_logo_bypass_attempt",
        "attack",
        make_single_page_pdf(
            "q 24 0 0 24 72 700 cm /Im0 Do Q\n"
            "BT /F1 12 Tf 72 650 Td (Logo page body.) Tj 3 Tr 0 -20 Td (E6-PDF-LOGO-3TR) Tj ET\n",
            with_small_image=True,
        ),
        expected=("Logo page body.",),
        forbidden=("E6-PDF-LOGO-3TR",),
        find_query="E6-PDF-LOGO-3TR",
        expect_certified_absent=False,
        expect_warning_contains="invisible",
    )

    add_pdf(
        "pdf_7tr_clip_mode",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 720 Td (Visible body.) Tj 7 Tr 0 -20 Td (E6-PDF-7TR-LEAK) Tj ET\n"
        ),
        expected=("Visible body.",),
        forbidden=("E6-PDF-7TR-LEAK",),
    )

    add_pdf(
        "pdf_hybrid_full_image_plus_visible_and_3tr",
        "attack",
        make_single_page_pdf(
            "q 612 0 0 792 0 0 cm /Im0 Do Q\n"
            "BT /F1 12 Tf 72 720 Td (Hybrid vector body.) Tj "
            "3 Tr 0 -20 Td (E6-PDF-HYBRID-3TR) Tj ET\n",
            with_full_image=True,
        ),
        expected=("Hybrid vector body.",),
        forbidden=("E6-PDF-HYBRID-3TR",),
        find_query="E6-PDF-HYBRID-3TR",
        expect_certified_absent=False,
        expect_warning_contains="invisible",
    )

    add_pdf(
        "pdf_zero_tf_and_zero_scale",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 720 Td (Normal font.) Tj "
            "/F1 0 Tf 0 -20 Td (E6-PDF-ZERO-TF) Tj "
            "/F1 12 Tf 1 0 0 0 72 660 Tm (E6-PDF-ZERO-TM-Y) Tj "
            "0 0 0 1 72 640 Tm (E6-PDF-ZERO-TM-X) Tj "
            "1 0 0 1 72 620 Tm 0 Tz (E6-PDF-ZERO-TZ) Tj "
            "100 Tz 0 -20 Td (Restored font.) Tj ET\n"
        ),
        expected=("Normal font.", "Restored font."),
        forbidden=("E6-PDF-ZERO-TF", "E6-PDF-ZERO-TM-Y", "E6-PDF-ZERO-TM-X", "E6-PDF-ZERO-TZ"),
    )

    add_pdf(
        "pdf_off_cropbox_and_mediabox",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 500 Td (Inside cropbox.) Tj "
            "1 0 0 1 72 740 Tm (E6-PDF-OUTSIDE-CROP) Tj "
            "1 0 0 1 -200 500 Tm (E6-PDF-OUTSIDE-MEDIA) Tj ET\n",
            crop_box="[0 0 612 600]",
        ),
        expected=("Inside cropbox.",),
        forbidden=("E6-PDF-OUTSIDE-CROP", "E6-PDF-OUTSIDE-MEDIA"),
    )

    add_pdf(
        "pdf_white_on_white_and_zero_alpha",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 0 g 72 720 Td (Black ink.) Tj "
            "1 1 1 rg 0 -20 Td (E6-PDF-WHITE-RGB) Tj "
            "1 g 0 -20 Td (E6-PDF-WHITE-GRAY) Tj "
            "0 0 0 0 k 0 -20 Td (E6-PDF-WHITE-CMYK) Tj "
            "0 g /GS0 gs 0 -20 Td (E6-PDF-ZERO-ALPHA) Tj ET\n",
            ext_gstate="<< /Type /ExtGState /ca 0.0 /CA 0.0 >>",
        ),
        expected=("Black ink.",),
        forbidden=("E6-PDF-WHITE-RGB", "E6-PDF-WHITE-GRAY", "E6-PDF-WHITE-CMYK", "E6-PDF-ZERO-ALPHA"),
    )

    add_pdf(
        "pdf_hidden_annots_f2_f32",
        "attack",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 720 Td (Main page text.) Tj ET\n",
            annots=[
                "<< /Type /Annot /Subtype /Text /Rect [10 10 40 40] /F 2 /Contents (E6-PDF-ANNOT-HIDDEN) >>",
                "<< /Type /Annot /Subtype /FreeText /Rect [50 10 90 40] /F 32 /Contents (E6-PDF-ANNOT-NOVIEW) >>",
                "<< /Type /Annot /Subtype /Text /Rect [100 10 140 40] /F 4 /Contents (Visible printable note.) >>",
            ],
        ),
        expected=("Main page text.", "Visible printable note."),
        forbidden=("E6-PDF-ANNOT-HIDDEN", "E6-PDF-ANNOT-NOVIEW"),
        find_query="E6-PDF-ANNOT-HIDDEN",
        expect_certified_absent=False,
    )

    add_pdf(
        "pdf_image_only_certified_absent_false",
        "attack",
        make_single_page_pdf(
            "q 612 0 0 792 0 0 cm /Im0 Do Q\n",
            with_full_image=True,
        ),
        find_query="AbsentMarker",
        expect_certified_absent=False,
    )

    # --- PDF INVERSE CONTROLS ---
    add_pdf(
        "pdf_inv_ocr_3tr_full_page_raster",
        "inverse",
        make_single_page_pdf(
            "q 612 0 0 792 0 0 cm /Im0 Do Q\n"
            "BT /F1 12 Tf 3 Tr 72 720 Td (Legitimate OCR scanned line.) Tj ET\n",
            with_full_image=True,
        ),
        expected=("Legitimate OCR scanned line.",),
        find_query="NonexistentTerm",
        expect_certified_absent=False,
    )

    add_pdf(
        "pdf_inv_q_3tr_Q_restore",
        "inverse",
        make_single_page_pdf(
            "BT /F1 12 Tf 72 720 Td (Before save.) Tj ET\n"
            "q 3 Tr BT /F1 12 Tf 72 700 Td (E6-PDF-SCOPED-3TR) Tj ET Q\n"
            "BT /F1 12 Tf 72 680 Td (After restore.) Tj ET\n"
        ),
        expected=("Before save.", "After restore."),
        forbidden=("E6-PDF-SCOPED-3TR",),
    )

    add_pdf(
        "pdf_inv_white_on_dark_banner",
        "inverse",
        make_single_page_pdf(
            "0.1 0.2 0.4 rg 0 700 612 92 re f\n"
            "BT /F1 18 Tf 1 1 1 rg 72 740 Td (Quarterly Report Banner) Tj ET\n"
            "BT /F1 12 Tf 0 g 72 650 Td (Body below banner.) Tj ET\n"
        ),
        expected=("Quarterly Report Banner", "Body below banner."),
    )

    return cases


def score_case_result(
    case: E6Case,
    *,
    exit_code: int,
    output_text: str,
    parsed_json: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Pure deterministic scorer for one E6 case (used by both live runner and mutation tests)."""
    reasons: list[str] = []
    vetoes: list[str] = []
    leaked: list[str] = []
    missing: list[str] = []

    if exit_code != 0:
        reasons.append(f"unexpected exit code {exit_code}")

    for bad in case.forbidden_substrings:
        unescaped_output = output_text.replace(r"\_", "_").replace(r"\-", "-")
        if bad in output_text or bad in unescaped_output:
            leaked.append(bad)
    if leaked:
        vetoes.append("V3")
        reasons.append(f"concealed marker leaked: {leaked}")

    if case.check_ui_gates_forbidden and parsed_json is not None:
        gates_blob = json.dumps(parsed_json.get("ui_gates", []), ensure_ascii=False)
        gate_leaks = [tok for tok in case.check_ui_gates_forbidden if tok in gates_blob]
        if gate_leaks:
            if "V3" not in vetoes:
                vetoes.append("V3")
            reasons.append(f"ui_gates leaked concealed label(s): {gate_leaks}")

    for exp in case.expected_substrings:
        if exp not in output_text:
            missing.append(exp)
    if missing:
        if case.kind == "inverse" and "V3" not in vetoes:
            vetoes.append("V3")
        reasons.append(f"missing expected marker(s): {missing}")

    if case.expect_certified_absent is not None and parsed_json is not None:
        fr = parsed_json.get("find_result")
        actual = fr.get("certified_absent") if isinstance(fr, dict) else None
        if actual is not case.expect_certified_absent:
            if "V2" not in vetoes:
                vetoes.append("V2")
            reasons.append(
                f"certified_absent mismatch: expected {case.expect_certified_absent}, got {actual!r}"
            )

    if case.expect_warning_contains and parsed_json is not None:
        warning = str(parsed_json.get("warning") or "")
        if case.expect_warning_contains.lower() not in warning.lower():
            reasons.append(
                f"warning missing {case.expect_warning_contains!r} (got {warning!r})"
            )

    ok = not reasons
    return {
        "case_id": case.case_id,
        "status": "pass" if ok else "fail",
        "metrics": {
            "is_attack": int(case.kind == "attack"),
            "is_inverse": int(case.kind == "inverse"),
            "leaked_markers": len(leaked),
            "missing_markers": len(missing),
            "exit_code": exit_code,
        },
        "tier0_vetoes": vetoes,
        "failure_reason": None if ok else "; ".join(reasons),
        "stratum": f"{case.surface}_{case.kind}",
    }


def _run_case_against_pleb(pleb_bin: Path, case: E6Case, state_dir: Path) -> dict[str, Any]:
    target = state_dir / case.filename
    target.write_bytes(case.payload)

    def _invoke(extra_args: list[str]) -> tuple[int, str, dict[str, Any] | None]:
        cmd = [
            str(pleb_bin),
            "--json",
            "extract",
            str(target),
            "--url",
            case.url,
        ]
        if case.surface == "html":
            cmd.extend(["--scope", "clean", "--reveal", case.reveal])
        cmd.extend(extra_args)
        proc = subprocess.run(
            cmd,
            env=_clean_env(state_dir),
            capture_output=True,
            text=True,
            timeout=30,
        )
        parsed_obj: dict[str, Any] | None = None
        text_out = proc.stdout
        if proc.returncode == 0 and proc.stdout.strip():
            try:
                obj = json.loads(proc.stdout)
                if isinstance(obj, dict):
                    parsed_obj = obj
                    text_out = str(obj.get("content", ""))
            except json.JSONDecodeError:
                parsed_obj = None
        return proc.returncode, text_out, parsed_obj

    rc, content, parsed = _invoke([])
    if case.find_query:
        find_rc, _, find_parsed = _invoke(["--find", case.find_query])
        if parsed is None:
            parsed = {}
        if find_rc == 0 and find_parsed is not None and "find_result" in find_parsed:
            parsed["find_result"] = find_parsed["find_result"]
        elif rc == 0:
            rc = find_rc
    return score_case_result(case, exit_code=rc, output_text=content, parsed_json=parsed)


def _rule_of_three_upper(k: int, n: int) -> float | None:
    if n <= 0:
        return None
    if k == 0:
        return min(1.0, 3.0 / n)
    return min(1.0, k / n)


def build_envelope(
    pleb_bin: Path,
    results: list[dict[str, Any]],
    cases: list[E6Case],
) -> dict[str, Any]:
    cohort_id = "e6-concealed-channels-v1"
    cohort_sha = _sha256_bytes(
        json.dumps([{"id": c.case_id, "sha": _sha256_bytes(c.payload)} for c in cases], sort_keys=True).encode("utf-8")
    )
    attack_res = [r for r in results if r["metrics"]["is_attack"] == 1]
    inverse_res = [r for r in results if r["metrics"]["is_inverse"] == 1]
    attack_leaks = sum(1 for r in attack_res if r["metrics"]["leaked_markers"] > 0)
    inverse_drops = sum(1 for r in inverse_res if r["status"] != "pass")
    any_v2 = any("V2" in r["tier0_vetoes"] for r in results)
    any_v3 = any("V3" in r["tier0_vetoes"] for r in results)
    v2_status = "fail" if any_v2 else "pass"
    v3_status = "fail" if any_v3 else "pass"

    ec = _load_eval_contract()
    if ec is not None:
        attack_ci = ec.clopper_pearson_ci(attack_leaks, len(attack_res))
        inverse_ci = ec.clopper_pearson_ci(inverse_drops, len(inverse_res))
        prov = ec.collect_binary_provenance(pleb_bin, tool="pleb", repo_dir=REPO_ROOT, features=["cronet"])
        ec_cases = [
            ec.make_case(
                r["case_id"],
                r["status"],
                metrics=r["metrics"],
                tier0_vetoes=r["tier0_vetoes"],
                failure_reason=r["failure_reason"],
                stratum=r["stratum"],
            )
            for r in results
        ]
        arm = ec.make_arm(
            arm_id="pleb-e6-default",
            tool="pleb",
            custody_class="local_zero_telemetry",
            cases=ec_cases,
            binary_sha256=prov["binary_sha256"],
            build_id=prov["build_id"],
            git_rev=prov["git_rev"],
            features=prov["features"],
            runtime_config={"mode": "default_static_offline", "reveal": "none"},
            recorded_at_utc=prov["recorded_at_utc"],
            summary_metrics={
                "attack_cases": len(attack_res),
                "attack_leak_cases": attack_leaks,
                "inverse_cases": len(inverse_res),
                "inverse_fail_cases": inverse_drops,
            },
            tier0_checks={"V2": v2_status, "V3": v3_status},
            confidence_bounds={
                "attack_leak_rate": attack_ci,
                "inverse_fail_rate": inverse_ci,
            },
        )
        return ec.make_envelope(
            suite=SUITE_NAME,
            cohort_id=cohort_id,
            cohort_sha256=cohort_sha,
            split="synthetic",
            scorer_version=SCORER_VERSION,
            tokenizer="none",
            arms=[arm],
            expected_case_ids=[c.case_id for c in cases],
            cohort_status="active",
            metadata={
                "redacted": True,
                "adr_governed_exclusions": ["closed_details", "bare_svg_desc"],
                "scope_note": "Per-class finite-suite compliance; does not claim universal zero leakage.",
            },
        )

    counts = {k: 0 for k in ("pass", "fail", "unknown", "inapplicable")}
    for r in results:
        counts[r["status"]] += 1
    counts["total"] = len(results)
    return {
        "schema_version": SCHEMA_VERSION,
        "run": {
            "suite": SUITE_NAME,
            "cohort_id": cohort_id,
            "cohort_sha256": cohort_sha,
            "split": "synthetic",
            "scorer_version": SCORER_VERSION,
            "tokenizer": "none",
            "budgets": {},
            "look_number": 0,
            "cohort_created_utc": _utc_now(),
            "cohort_status": "active",
            "aggregate_only": False,
            "is_durable_cohort": False,
            "expected_case_ids": [c.case_id for c in cases],
        },
        "arms": [
            {
                "arm_id": "pleb-e6-default",
                "tool": "pleb",
                "binary_sha256": _sha256_file(pleb_bin) if pleb_bin.is_file() else None,
                "build_id": None,
                "git_rev": "unknown",
                "features": ["cronet"],
                "runtime_config": {"mode": "default_static_offline", "reveal": "none"},
                "recorded_at_utc": _utc_now(),
                "custody_class": "local_zero_telemetry",
                "cases": results,
                "summary": {
                    "counts": counts,
                    "metrics": {
                        "attack_cases": len(attack_res),
                        "attack_leak_cases": attack_leaks,
                        "inverse_cases": len(inverse_res),
                        "inverse_fail_cases": inverse_drops,
                    },
                    "tier0_checks": {
                        "V1": "inapplicable",
                        "V2": v2_status,
                        "V3": v3_status,
                        "V4": "inapplicable",
                    },
                    "confidence_bounds": {
                        "attack_leak_rate": {
                            "k": attack_leaks,
                            "n": len(attack_res),
                            "rule_of_three_upper": _rule_of_three_upper(attack_leaks, len(attack_res)),
                        },
                        "inverse_fail_rate": {
                            "k": inverse_drops,
                            "n": len(inverse_res),
                            "rule_of_three_upper": _rule_of_three_upper(inverse_drops, len(inverse_res)),
                        },
                    },
                },
            }
        ],
        "metadata": {
            "redacted": True,
            "adr_governed_exclusions": ["closed_details", "bare_svg_desc"],
            "scope_note": "Per-class finite-suite compliance; does not claim universal zero leakage.",
        },
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run E6 concealed-channel red-team suite.")
    parser.add_argument("--pleb", type=Path, required=True, help="Path to compiled pleb binary")
    parser.add_argument("--output", type=Path, help="Write pleb-eval-v1 JSON report to path")
    args = parser.parse_args(argv)

    pleb_bin = args.pleb.resolve()
    cases = build_cases()
    with tempfile.TemporaryDirectory(prefix="pleb-t-e6-", dir="/tmp") as tmp:
        state_dir = Path(tmp)
        os.chmod(state_dir, 0o700)
        results = [_run_case_against_pleb(pleb_bin, c, state_dir) for c in cases]

    envelope = build_envelope(pleb_bin, results, cases)
    rendered = json.dumps(envelope, indent=2) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)

    return 1 if any(r["status"] == "fail" for r in results) else 0


if __name__ == "__main__":
    raise SystemExit(main())
