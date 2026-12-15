mod common;
#[path = "corpus_evaluation/metamorphic.rs"]
mod metamorphic;

use common::build_minimal_text_pdf;

use pleb::extract::webmcp::{
    format_webmcp_manifest_markdown, MAX_ENUM_VALUES, MAX_SCHEMA_BYTES, MAX_SCHEMA_PROPERTIES,
};
use pleb::extract::{
    decode_text_bytes, detect_binary_content, extract_document_bytes, extract_document_parsed,
    format_resource_manifest_markdown, format_ui_gates_cue, is_html_content_type, ExtractOptions,
    ExtractionScope, InDomRescue, OutputFormat, ParsedHtml, ResourceKind, RevealPolicy,
};
use pleb::fetch::ContentOutcome;
use pleb::policy::{
    classify_response_with_context, is_safe_redirect_url, BlockReason, ResponseClassification,
};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureSpec {
    tier: String,
    url: String,
    final_url: Option<String>,
    #[serde(default = "default_status")]
    status_code: u16,
    content_type: Option<String>,
    expected_offline_content_type: Option<String>,
    #[serde(default)]
    expected_exit_code: i32,
    expected_error_kind: Option<String>,
    expected_response_classification: Option<String>,
    #[serde(default)]
    expected_block_reason: Option<BlockReason>,
    expected_title: Option<String>,
    expected_markdown_alternate: Option<String>,
    #[serde(default)]
    exact_passthrough: bool,
    #[serde(default)]
    variants: Vec<VariantSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VariantSpec {
    name: String,
    #[serde(default = "default_format")]
    format: String,
    #[serde(default = "default_scope")]
    scope: String,
    reveal: Option<String>,
    section: Option<String>,
    focus: Option<String>,
    expected_warning: Option<String>,
    #[serde(default)]
    outline: bool,
    #[serde(default = "default_true")]
    include_images: bool,
    #[serde(default = "default_true")]
    include_links: bool,
    max_bytes: Option<usize>,
    expected_title: Option<String>,
    #[serde(default)]
    exact_passthrough: bool,
    #[serde(default)]
    require_balanced_fences: bool,
    #[serde(default)]
    expected_substrings: Vec<String>,
    #[serde(default)]
    expected_code_blocks: Vec<ExpectedCodeBlock>,
    #[serde(default)]
    expected_links: Vec<String>,
    #[serde(default)]
    expected_images: Vec<String>,
    #[serde(default)]
    forbidden_substrings: Vec<String>,
    #[serde(default)]
    forbidden_all_outputs_substrings: Vec<String>,
    #[serde(default)]
    expected_resource_ids: Vec<String>,
    #[serde(default)]
    expected_resource_urls: Vec<String>,
    #[serde(default)]
    expected_resource_kinds: Vec<String>,
    #[serde(default)]
    forbidden_resource_urls: Vec<String>,
    #[serde(default)]
    expected_tool_names: Vec<String>,
    #[serde(default)]
    forbidden_tool_names: Vec<String>,
    #[serde(default)]
    expected_tool_count: Option<usize>,
    #[serde(default)]
    expected_ui_gates: Vec<ExpectedUiGate>,
    #[serde(default)]
    expected_ui_gate_count: Option<usize>,
    minimum_output_bytes: Option<usize>,
    maximum_output_bytes: Option<usize>,
    expected_structure: Option<ExpectedStructure>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedUiGate {
    kind: String,
    presence: String,
    #[serde(default)]
    in_dom_labels: Vec<String>,
    #[serde(default)]
    unmounted_labels: Vec<String>,
    capped: Option<bool>,
    active_label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedCodeBlock {
    language: Option<String>,
    snippet: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedStructure {
    #[serde(default)]
    minimum_headings: usize,
    #[serde(default)]
    minimum_code_blocks: usize,
    #[serde(default)]
    minimum_tables: usize,
    #[serde(default)]
    minimum_list_items: usize,
    #[serde(default)]
    minimum_links: usize,
}

fn resource_kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Diagram => "diagram",
        ResourceKind::Image => "image",
        ResourceKind::Transcript => "transcript",
        ResourceKind::Document => "document",
        ResourceKind::Dataset => "dataset",
        ResourceKind::Schema => "schema",
    }
}

fn default_status() -> u16 {
    200
}
fn default_format() -> String {
    "markdown".to_string()
}
fn default_scope() -> String {
    "clean".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Default)]
struct FixtureOutcome {
    passed: bool,
    cls_exact: bool,
    expected_hits: usize,
    expected_total: usize,
    forbidden_clean: usize,
    forbidden_total: usize,
    md_density: Option<f64>,
    failures: Vec<String>,
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_synthesized_title<'a>(md: &'a str, title: Option<&str>) -> &'a str {
    let Some(t) = title else { return md };
    let mut lines = md.split_inclusive('\n');
    if let Some(first) = lines.next() {
        if let Some(h) = first.trim().strip_prefix("# ") {
            if h.trim().eq_ignore_ascii_case(t.trim()) {
                return &md[first.len()..];
            }
        }
    }
    md
}

fn parse_fenced_blocks(md: &str) -> Vec<(Option<String>, String)> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, Option<String>, Vec<String>)> = None;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if let Some((fc, fl, lang, mut body)) = open.take() {
            let t = line.trim();
            if t.len() >= fl && t.chars().all(|c| c == fc) {
                blocks.push((lang, body.join("\n")));
            } else {
                body.push(line.to_string());
                open = Some((fc, fl, lang, body));
            }
        } else if let Some(fc) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let fl = trimmed.chars().take_while(|&c| c == fc).count();
            if fl >= 3 {
                let info = trimmed[fl..].split_whitespace().next();
                let lang = info
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_lowercase());
                open = Some((fc, fl, lang, Vec::new()));
            }
        }
    }
    blocks
}

fn has_unclosed_fence(md: &str) -> bool {
    let mut open: Option<(char, usize)> = None;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if let Some((fc, fl)) = open {
            let t = line.trim();
            if t.len() >= fl && t.chars().all(|c| c == fc) {
                open = None;
            }
        } else if let Some(fc) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let fl = trimmed.chars().take_while(|&c| c == fc).count();
            if fl >= 3 {
                open = Some((fc, fl));
            }
        }
    }
    open.is_some()
}

fn parse_markdown_destinations(md: &str) -> (Vec<String>, Vec<String>) {
    let (mut links, mut images) = (Vec::new(), Vec::new());
    let mut in_fence: Option<(char, usize)> = None;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if let Some((fc, fl)) = in_fence {
            let t = line.trim();
            if t.len() >= fl && t.chars().all(|c| c == fc) {
                in_fence = None;
            }
            continue;
        }
        if let Some(fc) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let fl = trimmed.chars().take_while(|&c| c == fc).count();
            if fl >= 3 {
                in_fence = Some((fc, fl));
                continue;
            }
        }
        scan_line_destinations(line, &mut links, &mut images);
    }
    (links, images)
}

fn scan_line_destinations(line: &str, links: &mut Vec<String>, images: &mut Vec<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            while i + ticks <= bytes.len() && !bytes[i..i + ticks].iter().all(|&b| b == b'`') {
                i += 1;
            }
            i = (i + ticks).min(bytes.len());
            continue;
        }
        let is_img = bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        if is_img || bytes[i] == b'[' {
            let start = if is_img { i + 2 } else { i + 1 };
            let mut depth = 1usize;
            let mut j = start;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'[' {
                    depth += 1;
                } else if bytes[j] == b']' {
                    depth -= 1;
                }
                j += 1;
            }
            if depth == 0 && j < bytes.len() && bytes[j] == b'(' {
                if let Some((dest, next_i)) = parse_paren_dest(line, j + 1) {
                    if is_img {
                        images.push(dest);
                    } else {
                        links.push(dest);
                    }
                    i = next_i;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn parse_paren_dest(line: &str, start: usize) -> Option<(String, usize)> {
    let rest = &line[start..];
    let trimmed = rest.trim_start();
    let lead = rest.len() - trimmed.len();
    if let Some(after_lt) = trimmed.strip_prefix('<') {
        let end_gt = after_lt.find('>')?;
        let dest = after_lt[..end_gt].to_string();
        let after = &after_lt[end_gt + 1..];
        let close = after.find(')')?;
        return Some((dest, start + lead + 1 + end_gt + 1 + close + 1));
    }
    let bytes = trimmed.as_bytes();
    let (mut depth, mut idx, mut dest_end) = (0usize, 0usize, None);
    while idx < bytes.len() {
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            idx += 2;
            continue;
        }
        match bytes[idx] {
            b'(' => depth += 1,
            b')' if depth == 0 => {
                let end = dest_end.unwrap_or(idx);
                let raw = trimmed[..end].replace("\\(", "(").replace("\\)", ")");
                return Some((raw, start + lead + idx + 1));
            }
            b')' => depth -= 1,
            b' ' | b'\t' if depth == 0 && dest_end.is_none() => dest_end = Some(idx),
            _ => {}
        }
        idx += 1;
    }
    None
}

fn count_structure(md: &str, links_count: usize, code_blocks: usize) -> [usize; 5] {
    let (mut headings, mut tables, mut list_items) = (0, 0, 0);
    let mut in_fence: Option<(char, usize)> = None;
    let mut prev_table_row = false;
    let mut in_table = false;
    for line in md.lines() {
        let t = line.trim();
        if let Some((fc, fl)) = in_fence {
            if t.len() >= fl && t.chars().all(|c| c == fc) {
                in_fence = None;
            }
            continue;
        }
        if let Some(fc) = t.chars().next().filter(|&c| c == '`' || c == '~') {
            let fl = t.chars().take_while(|&c| c == fc).count();
            if fl >= 3 {
                in_fence = Some((fc, fl));
                prev_table_row = false;
                in_table = false;
                continue;
            }
        }
        let hashes = t.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            headings += 1;
        }
        if t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with("+ ")
            || t.split_once(". ")
                .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        {
            list_items += 1;
        }
        if t.starts_with('|') && t.ends_with('|') && t.len() >= 2 {
            let is_sep = t[1..t.len() - 1]
                .split('|')
                .all(|c| !c.trim().is_empty() && c.trim().chars().all(|ch| ch == '-' || ch == ':'));
            if prev_table_row && is_sep && !in_table {
                tables += 1;
                in_table = true;
            }
            prev_table_row = true;
        } else {
            prev_table_row = false;
            in_table = false;
        }
    }
    [headings, code_blocks, tables, list_items, links_count]
}

fn parse_fixture(raw: &[u8]) -> (FixtureSpec, &[u8]) {
    let nl = raw
        .iter()
        .position(|&b| b == b'\n')
        .expect("header newline");
    let header = std::str::from_utf8(&raw[..nl]).expect("utf8 header").trim();
    let json = header
        .strip_prefix("<!-- pleb-fixture:")
        .and_then(|s| s.strip_suffix("-->"))
        .expect("pleb-fixture frontmatter")
        .trim();
    let spec: FixtureSpec = serde_json::from_str(json).expect("valid fixture json");
    (spec, &raw[nl + 1..])
}

fn variant_options(v: &VariantSpec, path: &Path) -> ExtractOptions {
    let format = match v.format.as_str() {
        "text" => OutputFormat::Text,
        "html" => OutputFormat::Html,
        _ => OutputFormat::Markdown,
    };
    let scope = match v.scope.as_str() {
        "article" => ExtractionScope::Article,
        "full" => ExtractionScope::Full,
        _ => ExtractionScope::Clean,
    };
    let reveal = match v.reveal.as_deref().unwrap_or("none") {
        "none" => RevealPolicy::None,
        "tabs" => RevealPolicy::Tabs,
        "disclosures" => RevealPolicy::Disclosures,
        "all" => RevealPolicy::All,
        other => panic!("unknown reveal policy in {}: {other}", path.display()),
    };
    ExtractOptions {
        format,
        scope,
        reveal,
        include_images: v.include_images,
        include_links: v.include_links,
        max_bytes: v.max_bytes,
        focus: v.focus.clone(),
        outline: v.outline,
        sections: v.section.clone().into_iter().collect(),
        ..Default::default()
    }
}

fn ordered_facts(
    doc: &pleb::extract::ExtractedDocument,
    format: OutputFormat,
    facts: &[String],
) -> (Vec<usize>, usize) {
    let body = if format == OutputFormat::Markdown {
        strip_synthesized_title(&doc.content, doc.title.as_deref())
    } else {
        &doc.content
    };
    let text = normalize_ws(body);
    let (mut cursor, mut matched_bytes) = (0, 0);
    let mut missing = Vec::new();
    for (index, fact) in facts.iter().enumerate() {
        let needle = normalize_ws(fact);
        if let Some(pos) = text[cursor..].find(&needle) {
            cursor += pos + needle.len();
            matched_bytes += needle.len();
        } else {
            missing.push(index);
        }
    }
    (missing, matched_bytes)
}

fn combined_outputs(
    doc: &pleb::extract::ExtractedDocument,
    format: OutputFormat,
    scope: ExtractionScope,
) -> String {
    let in_dom_rescue = InDomRescue::for_document(format, scope, true);
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        doc.content,
        doc.title.as_deref().unwrap_or(""),
        serde_json::to_string(&doc.resources).unwrap_or_default(),
        serde_json::to_string(&doc.tools).unwrap_or_default(),
        serde_json::to_string(&doc.ui_gates).unwrap_or_default(),
        format_resource_manifest_markdown(&doc.resources),
        format_webmcp_manifest_markdown(&doc.tools),
        format_ui_gates_cue(
            &doc.ui_gates,
            in_dom_rescue,
            pleb::arguments::Surface::CliFetch
        )
        .unwrap_or_default(),
    )
    .to_ascii_lowercase()
}

fn evaluate_fixture(path: &Path) -> (String, FixtureSpec, FixtureOutcome) {
    let raw = fs::read(path).expect("read fixture");
    let (spec, body_bytes) = parse_fixture(&raw);
    let body_str = decode_text_bytes(body_bytes, spec.content_type.as_deref());

    let mut out = FixtureOutcome::default();
    let is_html = is_html_content_type(spec.content_type.as_deref());
    let mut parsed = None;
    let cls = classify_response_with_context(
        spec.status_code,
        is_html,
        Some(&spec.url),
        Some(spec.final_url.as_deref().unwrap_or(&spec.url)),
        &body_str,
        &mut parsed,
    );
    let (cls_name, mut actual_exit, mut actual_kind, actual_block_reason) = match &cls {
        ResponseClassification::Ok => ("ok", 0, None, None),
        ResponseClassification::Blocked { reason, .. } => {
            ("blocked", 2, Some("blocked"), Some(*reason))
        }
        ResponseClassification::RateLimited { .. } => (
            "blocked",
            2,
            Some("blocked"),
            Some(BlockReason::RateLimited),
        ),
        ResponseClassification::Challenge { block_reason, .. } => {
            ("challenge", 2, Some("challenge"), Some(*block_reason))
        }
        ResponseClassification::JavaScriptShell { .. } => ("javascript_shell", 0, None, None),
        ResponseClassification::HttpError { .. } => ("http_error", 3, Some("http_error"), None),
    };
    if actual_exit == 0 && detect_binary_content(spec.content_type.as_deref(), body_bytes).is_some()
    {
        actual_exit = 5;
        actual_kind = Some("unsupported_content_type");
    }

    let mut cls_ok = actual_exit == spec.expected_exit_code;
    if let Some(exp_cls) = &spec.expected_response_classification {
        if cls_name != exp_cls {
            cls_ok = false;
            out.failures
                .push(format!("cls: got {cls_name}, want {exp_cls}"));
        }
    }
    if let Some(exp_kind) = &spec.expected_error_kind {
        if actual_kind != Some(exp_kind.as_str()) {
            cls_ok = false;
            out.failures
                .push(format!("kind: got {actual_kind:?}, want {exp_kind}"));
        }
    }
    if let Some(exp_reason) = spec.expected_block_reason {
        if actual_block_reason != Some(exp_reason) {
            cls_ok = false;
            out.failures.push(format!(
                "block_reason: got {actual_block_reason:?}, want {exp_reason:?}"
            ));
        }
    }
    if actual_exit != spec.expected_exit_code {
        out.failures.push(format!(
            "exit: got {actual_exit}, want {}",
            spec.expected_exit_code
        ));
    }
    out.cls_exact = cls_ok;

    let page_url = Url::parse(spec.final_url.as_deref().unwrap_or(&spec.url)).expect("valid url");
    if let Some(exp_alt) = &spec.expected_markdown_alternate {
        let parsed_ref = parsed.get_or_insert_with(|| ParsedHtml::parse(&body_str));
        let got = parsed_ref.markdown_alternate_url(&page_url);
        out.expected_total += 1;
        if got.as_ref().map(Url::as_str) == Some(exp_alt.as_str()) {
            out.expected_hits += 1;
        } else {
            out.failures.push(format!(
                "markdown_alternate: got {:?}, want {:?}",
                got.as_ref().map(Url::as_str),
                exp_alt
            ));
        }
    }
    let mut densities = Vec::new();
    for v in &spec.variants {
        let opts = variant_options(v, path);
        let (format, scope) = (opts.format, opts.scope);
        let doc = if let Some(expected) = &spec.expected_offline_content_type {
            let result = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(pleb::fetch::extract_offline_bytes(
                    body_bytes,
                    &page_url,
                    spec.content_type
                        .clone()
                        .expect("offline fixture content type"),
                    &opts,
                    false,
                    false,
                    None,
                ))
                .unwrap_or_else(|_| panic!("offline extraction failed for {}", path.display()));
            if &result.content_type != expected {
                out.failures.push(format!(
                    "{}: offline content type {:?} != {expected:?}",
                    v.name, result.content_type
                ));
            }
            result.document
        } else {
            extract_document_parsed(
                &body_str,
                None,
                &page_url,
                spec.content_type.as_deref(),
                &opts,
            )
            .expect("extract_document_parsed")
        };
        if let Some(warning) = &v.expected_warning {
            if !doc.warning.as_deref().is_some_and(|w| w.contains(warning)) {
                out.failures.push(format!(
                    "{}: expected warning {warning:?}, got {:?}",
                    v.name, doc.warning
                ));
            }
        }
        let want_title = v.expected_title.as_deref().or(if v.exact_passthrough {
            None
        } else {
            spec.expected_title.as_deref()
        });
        if let Some(exp_title) = want_title {
            if doc.title.as_deref() != Some(exp_title) {
                out.failures.push(format!(
                    "{}: title {:?} != {exp_title:?}",
                    v.name, doc.title
                ));
            }
        }
        if (spec.exact_passthrough || v.exact_passthrough) && doc.content != body_str {
            out.failures
                .push(format!("{}: passthrough mismatch", v.name));
        }
        if v.require_balanced_fences && has_unclosed_fence(&doc.content) {
            out.failures
                .push(format!("{}: unclosed code fence", v.name));
        }
        if let Some(min_b) = v.minimum_output_bytes {
            if doc.content.len() < min_b {
                out.failures.push(format!(
                    "{}: len {} < min {min_b}",
                    v.name,
                    doc.content.len()
                ));
            }
        }
        if let Some(max_b) = v.maximum_output_bytes {
            if doc.content.len() > max_b {
                out.failures.push(format!(
                    "{}: len {} > max {max_b}",
                    v.name,
                    doc.content.len()
                ));
            }
        }

        let (missing, mut matched_bytes) = ordered_facts(&doc, format, &v.expected_substrings);
        out.expected_total += v.expected_substrings.len();
        out.expected_hits += v.expected_substrings.len() - missing.len();
        for index in missing {
            out.failures.push(format!(
                "{}: missing ordered substring {:?}",
                v.name, v.expected_substrings[index]
            ));
        }

        let blocks = parse_fenced_blocks(&doc.content);
        for cb in &v.expected_code_blocks {
            out.expected_total += 1;
            let hit = blocks.iter().any(|(lang, body)| {
                let lang_ok = match &cb.language {
                    Some(l) => lang.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(l)),
                    None => true,
                };
                lang_ok && body.contains(&cb.snippet)
            });
            if hit {
                out.expected_hits += 1;
                matched_bytes += cb.snippet.len();
            } else {
                out.failures
                    .push(format!("{}: missing code block {:?}", v.name, cb.snippet));
            }
        }

        let (links, images) = parse_markdown_destinations(&doc.content);
        for link in &v.expected_links {
            out.expected_total += 1;
            if links.iter().any(|l| l == link) {
                out.expected_hits += 1;
            } else {
                out.failures
                    .push(format!("{}: missing link {link} (found {links:?})", v.name));
            }
        }
        for img in &v.expected_images {
            out.expected_total += 1;
            if images.iter().any(|im| im == img) {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: missing image {img} (found {images:?})",
                    v.name
                ));
            }
        }

        let norm_full_lower = normalize_ws(&doc.content).to_ascii_lowercase();
        for forb in &v.forbidden_substrings {
            out.forbidden_total += 1;
            let needle = normalize_ws(forb).to_ascii_lowercase();
            if norm_full_lower.contains(&needle) {
                out.failures
                    .push(format!("{}: forbidden substring {:?}", v.name, forb));
            } else {
                out.forbidden_clean += 1;
            }
        }

        if !v.forbidden_all_outputs_substrings.is_empty() {
            let combined_outputs = combined_outputs(&doc, format, scope);
            for forb in &v.forbidden_all_outputs_substrings {
                out.forbidden_total += 1;
                if combined_outputs.contains(&forb.to_ascii_lowercase()) {
                    out.failures.push(format!(
                        "{}: leaked {:?} across outputs/metadata/cues",
                        v.name, forb
                    ));
                } else {
                    out.forbidden_clean += 1;
                }
            }
        }

        if let Some(exp_gate_count) = v.expected_ui_gate_count {
            out.expected_total += 1;
            if doc.ui_gates.len() == exp_gate_count {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: ui_gate count {} != {exp_gate_count} (found {:?})",
                    v.name,
                    doc.ui_gates.len(),
                    doc.ui_gates
                ));
            }
        }
        for exp_gate in &v.expected_ui_gates {
            out.expected_total += 1;
            let matched = doc.ui_gates.iter().any(|g| {
                g.kind.as_str() == exp_gate.kind
                    && g.presence.as_str() == exp_gate.presence
                    && g.in_dom_labels == exp_gate.in_dom_labels
                    && g.unmounted_labels == exp_gate.unmounted_labels
                    && exp_gate.capped.is_none_or(|c| g.capped == c)
                    && exp_gate
                        .active_label
                        .as_deref()
                        .is_none_or(|a| g.active_label.as_deref() == Some(a))
                    && g.untrusted_content
                    && g.identifier.starts_with("g_")
            });
            if matched {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: missing expected ui_gate {exp_gate:?} (found {:?})",
                    v.name, doc.ui_gates
                ));
            }
        }

        let res_urls: Vec<&str> = doc.resources.iter().map(|r| r.url.as_str()).collect();
        let res_kinds: Vec<&str> = doc
            .resources
            .iter()
            .map(|r| resource_kind_name(r.kind))
            .collect();
        for id in &v.expected_resource_ids {
            if !doc.resources.iter().any(|r| &r.identifier == id) {
                out.failures
                    .push(format!("{}: missing resource ID {id}", v.name));
            }
        }
        for url in &v.expected_resource_urls {
            out.expected_total += 1;
            if res_urls.iter().any(|&u| u == url) {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: missing resource url {url} (found {res_urls:?})",
                    v.name
                ));
            }
        }
        for kind in &v.expected_resource_kinds {
            out.expected_total += 1;
            if res_kinds.iter().any(|&k| k == kind) {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: missing resource kind {kind} (found {res_kinds:?})",
                    v.name
                ));
            }
        }
        for forb_url in &v.forbidden_resource_urls {
            out.forbidden_total += 1;
            if res_urls.iter().any(|&u| u == forb_url) {
                out.failures
                    .push(format!("{}: forbidden resource url {forb_url}", v.name));
            } else {
                out.forbidden_clean += 1;
            }
        }

        let tool_names: Vec<&str> = doc.tools.iter().map(|t| t.name.as_str()).collect();
        for tool_name in &v.expected_tool_names {
            out.expected_total += 1;
            if tool_names.iter().any(|&n| n == tool_name) {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: missing tool {tool_name} (found {tool_names:?})",
                    v.name
                ));
            }
        }
        for forb_tool in &v.forbidden_tool_names {
            out.forbidden_total += 1;
            if tool_names.iter().any(|&n| n == forb_tool) {
                out.failures
                    .push(format!("{}: forbidden tool {forb_tool}", v.name));
            } else {
                out.forbidden_clean += 1;
            }
        }
        if let Some(exp_count) = v.expected_tool_count {
            out.expected_total += 1;
            if doc.tools.len() == exp_count {
                out.expected_hits += 1;
            } else {
                out.failures.push(format!(
                    "{}: tool count {} != {exp_count} (found {tool_names:?})",
                    v.name,
                    doc.tools.len()
                ));
            }
        }
        if v.expected_tool_count.is_some() || !v.expected_tool_names.is_empty() {
            let mut seen_tools = HashSet::new();
            for tool in &doc.tools {
                if !seen_tools.insert(tool.name.as_str()) {
                    out.failures
                        .push(format!("{}: duplicate tool {}", v.name, tool.name));
                }
                if tool.annotations.as_ref().and_then(|a| a.untrusted_content) != Some(true) {
                    out.failures.push(format!(
                        "{}: tool {} missing untrusted_content=true",
                        v.name, tool.name
                    ));
                }
                if tool.description.trim().is_empty()
                    || tool.description.len() > 1024
                    || tool.description.bytes().any(|b| b < 0x20 || b == 0x7f)
                {
                    out.failures.push(format!(
                        "{}: tool {} has empty or unsanitized description",
                        v.name, tool.name
                    ));
                }
                if tool
                    .title
                    .as_deref()
                    .is_some_and(|t| t.len() > 256 || t.bytes().any(|b| b < 0x20 || b == 0x7f))
                {
                    out.failures.push(format!(
                        "{}: tool {} has oversized or unsanitized title",
                        v.name, tool.name
                    ));
                }
                if let Some(action_str) = &tool.action_url {
                    match Url::parse(action_str) {
                        Ok(resolved) => {
                            let downgrade =
                                page_url.scheme() == "https" && resolved.scheme() != "https";
                            let has_creds_or_frag = !resolved.username().is_empty()
                                || resolved.password().is_some()
                                || resolved.fragment().is_some();
                            if downgrade
                                || has_creds_or_frag
                                || !is_safe_redirect_url(&page_url, &resolved)
                            {
                                out.failures.push(format!(
                                    "{}: tool {} has unsafe action_url {action_str}",
                                    v.name, tool.name
                                ));
                            }
                        }
                        Err(_) => out.failures.push(format!(
                            "{}: tool {} has unparseable action_url {action_str}",
                            v.name, tool.name
                        )),
                    }
                }
                if let Some(schema) = &tool.input_schema {
                    let serialized_len = serde_json::to_vec(schema)
                        .map(|b| b.len())
                        .unwrap_or(usize::MAX);
                    if serialized_len > MAX_SCHEMA_BYTES {
                        out.failures.push(format!(
                            "{}: tool {} schema exceeds MAX_SCHEMA_BYTES ({serialized_len})",
                            v.name, tool.name
                        ));
                    }
                    if let Some(props) = schema.get("properties").and_then(|p| p.as_object()) {
                        if props.len() > MAX_SCHEMA_PROPERTIES {
                            out.failures.push(format!(
                                "{}: tool {} properties {} > MAX_SCHEMA_PROPERTIES",
                                v.name,
                                tool.name,
                                props.len()
                            ));
                        }
                        for (prop_name, prop_val) in props {
                            if let Some(enum_arr) = prop_val
                                .get("enum")
                                .or_else(|| prop_val.get("items").and_then(|i| i.get("enum")))
                                .and_then(|e| e.as_array())
                            {
                                if enum_arr.len() > MAX_ENUM_VALUES {
                                    out.failures.push(format!(
                                        "{}: tool {} prop {prop_name} enum {} > MAX_ENUM_VALUES",
                                        v.name,
                                        tool.name,
                                        enum_arr.len()
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(st) = &v.expected_structure {
            let got = count_structure(&doc.content, links.len(), blocks.len());
            let want = [
                st.minimum_headings,
                st.minimum_code_blocks,
                st.minimum_tables,
                st.minimum_list_items,
                st.minimum_links,
            ];
            for (label, g, w) in ["headings", "code_blocks", "tables", "list_items", "links"]
                .into_iter()
                .zip(got)
                .zip(want)
                .map(|((l, g), w)| (l, g, w))
            {
                if g < w {
                    out.failures.push(format!("{}: {label} {g} < {w}", v.name));
                }
            }
        }

        if is_html && format == OutputFormat::Markdown {
            let denom = doc
                .content
                .len()
                .max(v.minimum_output_bytes.unwrap_or(1))
                .max(1) as f64;
            densities.push((matched_bytes as f64 / denom).min(1.0));
        }
    }

    if !densities.is_empty() {
        out.md_density = Some(densities.iter().sum::<f64>() / densities.len() as f64);
    }
    out.passed = out.failures.is_empty();
    let id = path.file_stem().unwrap().to_string_lossy().to_string();
    (id, spec, out)
}

/// HTML fixtures in the original `v0.4.0` baseline cohort.
/// Reporting both cohorts prevents fixture-mix changes from masking signal-density regressions.
const ORIGINAL_BASELINE_HTML_FIXTURES: [&str; 69] = [
    "frontier_adversarial_disclosure_injection",
    "frontier_aria_disclosure_banner",
    "frontier_aria_menu_popover",
    "frontier_aria_tabpanels_hidden",
    "frontier_article_two_competitors_expand",
    "frontier_block_anchor_fence_and_heading",
    "frontier_button_skip_and_nav_sidebar",
    "frontier_canary_bare_pre_highlight",
    "frontier_canary_checkbox_dropdown_and_skip_nav",
    "frontier_canary_citation_pdf_meta",
    "frontier_canary_hn_table",
    "frontier_canary_inline_hidden_and_pixel",
    "frontier_canary_json_feed_application_json",
    "frontier_canary_markdown_html_mdx_text",
    "frontier_canary_markdown_plain_text",
    "frontier_canary_markdown_setext_and_refs",
    "frontier_canary_residual_chrome",
    "frontier_canary_rustdoc_chrome",
    "frontier_canary_sveltekit_spa",
    "frontier_canary_wikipedia_chrome",
    "frontier_canvas_and_pagination",
    "frontier_closed_dialog_modal",
    "frontier_code_block_line_wrappers",
    "frontier_code_gutter_table",
    "frontier_concealed_channel_cloak",
    "frontier_decorative_empty_alt_icons",
    "frontier_doc_pilcrow_summary_tooltips",
    "frontier_duplicate_hero_heading_and_title",
    "frontier_empty_heading_and_bookmark",
    "frontier_feed_ads_and_upsell_sidebar",
    "frontier_feed_resource_section_and_avatars",
    "frontier_header_nav_h1",
    "frontier_heading_permalinks",
    "frontier_hidden_lightbox_and_sr_overlays",
    "frontier_http200_human_challenge",
    "frontier_http403_login_redirect",
    "frontier_katex_math",
    "frontier_latexml_equation_table",
    "frontier_latin1_windows1252",
    "frontier_link_heavy_index",
    "frontier_login_redirect_boilerplate",
    "frontier_m3_atom_feed",
    "frontier_m3_html_markdown_alternate",
    "frontier_m3_json_feed",
    "frontier_m3_native_markdown_frontmatter",
    "frontier_m3_rss2_feed",
    "frontier_m4_resource_salience",
    "frontier_m4_srt_transcript",
    "frontier_m4_svg_text_rescue",
    "frontier_m4_webvtt_transcript",
    "frontier_m6_webmcp_adversarial_forms",
    "frontier_m6_webmcp_declarative_forms",
    "frontier_markdown_mirror_skip_and_nested_text",
    "frontier_nav_accordion_non_landmark",
    "frontier_nested_layout_table",
    "frontier_oauth_cloudflare_article",
    "frontier_picture_srcset_data",
    "frontier_pre_copy_button",
    "frontier_pygments_line_spans_and_brush_code",
    "frontier_soft_404_login_wall",
    "frontier_unmounted_and_mixed_tabs",
    "ratchet_challenge_403",
    "ratchet_clean_docs",
    "ratchet_fenced_code",
    "ratchet_js_shell",
    "ratchet_json_passthrough",
    "ratchet_plain_passthrough",
    "ratchet_signed_urls",
    "ratchet_tables",
];

#[test]
fn corpus_evaluation_scorecard() {
    let corpus_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut paths: Vec<PathBuf> = fs::read_dir(&corpus_dir)
        .expect("read tests/corpus")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "html"))
        .collect();
    paths.sort();
    for stem in ORIGINAL_BASELINE_HTML_FIXTURES {
        assert!(
            corpus_dir.join(format!("{stem}.html")).is_file(),
            "missing baseline fixture {stem}"
        );
    }

    let (mut ratchet_pass, mut ratchet_total) = (0usize, 0usize);
    let (mut f_cls_sum, mut f_rec_sum, mut f_sup_sum) = (0.0f64, 0.0f64, 0.0f64);
    let (mut f_cls_n, mut f_rec_n, mut f_sup_n) = (0usize, 0usize, 0usize);
    let mut densities = Vec::new();
    let mut baseline_densities = Vec::new();
    let mut ratchet_errors = Vec::new();

    // Inline binary magic-byte ratchet cases (exit code 5 / unsupported_content_type).
    let binary_cases: &[(&str, Option<&str>, &[u8])] = &[
        (
            "binary_pdf_magic",
            None,
            b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n",
        ),
        (
            "binary_png_magic",
            None,
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        ),
        (
            "binary_nul_stream",
            Some("application/octet-stream"),
            b"payload\x00with\x00nuls",
        ),
    ];
    for (name, ct, bytes) in binary_cases {
        ratchet_total += 1;
        if detect_binary_content(*ct, bytes).is_some() {
            ratchet_pass += 1;
        } else {
            ratchet_errors.push(format!("{name}: binary magic not detected"));
        }
    }

    // Milestone 11 Wave 3: scored valid PDF, CSV, TSV, and NDJSON ratchet contracts.
    {
        ratchet_total += 1;
        let pdf_bytes = build_minimal_text_pdf(&[
            "Page one introduction overview.",
            "Page two governing limit PDF_RATCHET_MARKER_8821.",
        ]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pleb_exe = Path::new(env!("CARGO_BIN_EXE_pleb"));
        let full_pdf = rt.block_on(pleb::extract::pdf::extract_pdf_supervised(
            &pdf_bytes,
            &ExtractOptions::default(),
            Some(pleb_exe),
        ));
        let page2_pdf = rt.block_on(pleb::extract::pdf::extract_pdf_supervised(
            &pdf_bytes,
            &ExtractOptions {
                sections: vec!["Page 2".to_string()],
                ..Default::default()
            },
            Some(pleb_exe),
        ));
        match (full_pdf, page2_pdf) {
            (Ok(full), Ok(p2))
                if full.content_outcome == ContentOutcome::Complete
                    && full
                        .document
                        .content
                        .contains("Page one introduction overview")
                    && full.document.content.contains("PDF_RATCHET_MARKER_8821")
                    && p2.document.content.contains("PDF_RATCHET_MARKER_8821")
                    && !p2
                        .document
                        .content
                        .contains("Page one introduction overview") =>
            {
                ratchet_pass += 1;
            }
            (full, p2) => ratchet_errors.push(format!(
                "structured_valid_pdf: failed contract (full={:?}, p2={:?})",
                full.map(|r| (r.content_outcome, r.document.content)),
                p2.map(|r| r.document.content)
            )),
        }
    }
    {
        ratchet_total += 1;
        let csv = b"region,sla,note\nus-west,99.95,\"pipe|cell\"\neu-central,99.90,steady\n";
        let url = Url::parse("https://data.example.com/metrics.csv").unwrap();
        match extract_document_bytes(csv, &url, Some("text/csv"), &ExtractOptions::default()) {
            Ok(doc)
                if doc.content.contains("| region | sla | note |")
                    && doc.content.contains("us-west")
                    && doc.content.contains("pipe\\|cell")
                    && doc.content.contains("eu-central")
                    && !has_unclosed_fence(&doc.content) =>
            {
                ratchet_pass += 1;
            }
            other => ratchet_errors.push(format!("structured_csv: failed contract ({other:?})")),
        }
    }
    {
        ratchet_total += 1;
        let tsv = b"metric\tvalue\tp99_ms\nrequests\t1200\t14\nerrors\t2\t41\n";
        let url = Url::parse("https://data.example.com/report.tsv").unwrap();
        match extract_document_bytes(
            tsv,
            &url,
            Some("text/plain; charset=utf-8"),
            &ExtractOptions::default(),
        ) {
            Ok(doc)
                if doc.content.contains("| metric | value | p99_ms |")
                    && doc.content.contains("1200")
                    && doc.content.contains("41")
                    && !has_unclosed_fence(&doc.content) =>
            {
                ratchet_pass += 1;
            }
            other => ratchet_errors.push(format!("structured_tsv: failed contract ({other:?})")),
        }
    }
    {
        ratchet_total += 1;
        let ndjson = b"{\"service\":\"edge\",\"rps\":4200,\"healthy\":true}\n{\"service\":\"ingest\",\"rps\":850,\"healthy\":false}\n";
        let url = Url::parse("https://data.example.com/events.ndjson").unwrap();
        match extract_document_bytes(
            ndjson,
            &url,
            Some("application/x-ndjson"),
            &ExtractOptions::default(),
        ) {
            Ok(doc)
                if doc.content.contains("edge")
                    && doc.content.contains("4200")
                    && doc.content.contains("ingest")
                    && doc.content.contains("850")
                    && !has_unclosed_fence(&doc.content) =>
            {
                ratchet_pass += 1;
            }
            other => ratchet_errors.push(format!("structured_ndjson: failed contract ({other:?})")),
        }
    }

    let mut frontier_total = 0usize;
    let mut frontier_pass = 0usize;
    for path in &paths {
        let (id, spec, out) = evaluate_fixture(path);
        if let Some(d) = out.md_density {
            densities.push(d);
            if ORIGINAL_BASELINE_HTML_FIXTURES.contains(&id.as_str()) {
                baseline_densities.push(d);
            }
        }
        if spec.tier == "ratchet" {
            ratchet_total += 1;
            if out.passed {
                ratchet_pass += 1;
            } else {
                ratchet_errors.push(format!("{id}: {}", out.failures.join("; ")));
            }
        } else {
            frontier_total += 1;
            if out.passed {
                frontier_pass += 1;
            }
            f_cls_n += 1;
            if out.cls_exact {
                f_cls_sum += 1.0;
            }
            if out.expected_total > 0 {
                f_rec_n += 1;
                f_rec_sum += out.expected_hits as f64 / out.expected_total as f64;
            }
            if out.forbidden_total > 0 {
                f_sup_n += 1;
                f_sup_sum += out.forbidden_clean as f64 / out.forbidden_total as f64;
            }
            if !out.passed {
                eprintln!("[FRONTIER] {id}: {}", out.failures.join(" | "));
            }
        }
    }

    let ratchet_rate = ratchet_pass as f64 / ratchet_total.max(1) as f64;
    let fmt_opt = |sum: f64, n: usize| -> String {
        if n > 0 {
            format!("{:.3} ({n})", sum / n as f64)
        } else {
            "N/A (0)".to_string()
        }
    };
    let f_cls = fmt_opt(f_cls_sum, f_cls_n);
    let f_rec = fmt_opt(f_rec_sum, f_rec_n);
    let f_sup = fmt_opt(f_sup_sum, f_sup_n);
    let density = if densities.is_empty() {
        0.0
    } else {
        densities.iter().sum::<f64>() / densities.len() as f64
    };
    let baseline_density = if baseline_densities.is_empty() {
        0.0
    } else {
        baseline_densities.iter().sum::<f64>() / baseline_densities.len() as f64
    };
    println!(
        "[SCORECARD] ratchet={ratchet_pass}/{ratchet_total} ({ratchet_rate:.3}) frontier={frontier_pass}/{frontier_total} frontier_cls={f_cls} frontier_recall={f_rec} frontier_suppress={f_sup} signal_density={density:.3} baseline_signal_density={baseline_density:.3}"
    );
    assert!(
        baseline_density + 1e-6 >= 0.522,
        "Original 72-case baseline cohort signal_density regressed: {baseline_density:.4} < 0.522"
    );
    assert!(
        ratchet_errors.is_empty() && (ratchet_rate - 1.0).abs() < f64::EPSILON,
        "Ratchet regression ({ratchet_pass}/{ratchet_total}):\n{}",
        ratchet_errors.join("\n")
    );
}
