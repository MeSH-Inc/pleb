use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::contains_ascii_ci;
use crate::extract::html_tree::{Element, Html, Node, NodeId, NodeRef, Text};

use super::*;

fn is_data_uri(url: &str) -> bool {
    strip_prefix_ci(url.trim_start(), "data:").is_some()
}

fn valid_img_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !is_data_uri(trimmed)).then_some(trimmed)
}

pub(crate) fn resolve_img_src(el: &Element) -> Option<&str> {
    ["data-src", "data-lazy-src", "data-original"]
        .into_iter()
        .find_map(|attr| el.attr(attr).and_then(valid_img_url))
        .or_else(|| {
            el.attr("srcset")
                .and_then(best_srcset_url)
                .filter(|u| !is_data_uri(u))
        })
        .or_else(|| el.attr("src").and_then(valid_img_url))
}

pub(crate) fn resolve_picture_image(
    picture: NodeRef<'_>,
) -> Option<(&str, Option<&str>, Option<&str>)> {
    let mut best_source = None;
    let mut img_src = None;
    let mut alt = None;
    let mut title = None;

    for child in picture.children() {
        let Node::Element(el) = child.value() else {
            continue;
        };
        match el.name() {
            "source" if best_source.is_none() => {
                best_source = el
                    .attr("srcset")
                    .and_then(best_srcset_url)
                    .filter(|u| !is_data_uri(u));
            }
            "img" => {
                alt = el.attr("alt");
                title = el.attr("title");
                img_src = resolve_img_src(el);
            }
            _ => {}
        }
    }

    Some((best_source.or(img_src)?, alt, title))
}

/// WHATWG descriptor-aware `srcset` parser that preserves commas inside URLs
/// (such as `/cdn-cgi/image/width=800,quality=80/...`) by splitting candidates
/// only on commas following a descriptor or trailing a URL token.
pub fn parse_best_srcset_url(srcset: &str) -> Option<String> {
    best_srcset_url(srcset)
        .filter(|url| url.len() <= super::MAX_URL_BYTES)
        .map(str::to_owned)
}

fn best_srcset_url(srcset: &str) -> Option<&str> {
    let bytes = srcset.as_bytes();
    let mut i = 0usize;
    let mut best: Option<(&str, f64)> = None;

    while i < bytes.len() {
        // 1. Skip leading ASCII whitespace and commas.
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        // 2. Collect URL token up to first ASCII whitespace.
        let url_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut url = &srcset[url_start..i];
        let mut score = 1.0f64;

        if url.ends_with(',') {
            url = url.trim_end_matches(',');
        } else {
            // 3. Collect descriptor up to the next top-level comma.
            let desc_start = i;
            let mut paren_depth = 0usize;
            while i < bytes.len() {
                match bytes[i] {
                    b'(' => paren_depth += 1,
                    b')' => paren_depth = paren_depth.saturating_sub(1),
                    b',' if paren_depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            let desc = srcset[desc_start..i].trim();
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
            }
            if let Some(parsed) = parse_srcset_descriptor(desc) {
                score = parsed;
            }
        }

        if !url.is_empty()
            && best
                .as_ref()
                .is_none_or(|(_, best_score)| score >= *best_score)
        {
            best = Some((url, score));
        }
    }

    best.map(|(url, _)| url)
}

fn parse_srcset_descriptor(desc: &str) -> Option<f64> {
    let token = desc.split_whitespace().next()?;
    if let Some(w) = token.strip_suffix('w').or_else(|| token.strip_suffix('W')) {
        return w.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0);
    }
    if let Some(x) = token.strip_suffix('x').or_else(|| token.strip_suffix('X')) {
        return x
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v * 1000.0);
    }
    None
}

pub(in crate::extract) fn find_tex_annotation(node: NodeRef<'_>) -> Option<String> {
    for desc in node.descendants() {
        if let Node::Element(el) = desc.value() {
            if el.name() == "annotation"
                && el.attr("encoding").is_some_and(|enc| {
                    eq_any_ci(enc, &["application/x-tex", "application/x-latex"])
                })
            {
                let raw = node_raw_text(desc);
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

pub(in crate::extract) fn is_display_math(node: NodeRef<'_>, el: &Element) -> bool {
    if el
        .attr("display")
        .is_some_and(|d| d.eq_ignore_ascii_case("block"))
    {
        return true;
    }
    node.ancestors().take(4).any(|anc| {
        matches!(
            anc.value(),
            Node::Element(e) if e.attr("class").is_some_and(|c| {
                c.split_whitespace().any(|tok| eq_any_ci(tok, &["katex-display", "mjx-display"]))
            })
        )
    })
}

pub(crate) fn parse_html_dimension(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut seen_dot = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            i += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            i += 1;
        } else {
            break;
        }
    }
    if i == 0 {
        return None;
    }
    let unit = trimmed[i..].trim();
    if !unit.is_empty() && !unit.eq_ignore_ascii_case("px") {
        return None;
    }
    let val = trimmed[..i].parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 || val > u32::MAX as f64 {
        return None;
    }
    Some(val.round() as u32)
}

pub(in crate::extract) fn is_svg_chrome_ancestor(el: &Element) -> bool {
    matches!(el.name(), "a" | "button" | "nav" | "header" | "footer")
        || has_role_token(el, &["button"])
}

pub(in crate::extract) fn is_css_breadcrumb_container(el: &Element) -> bool {
    el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|tok| {
            tok.eq_ignore_ascii_case("breadcrumb") || tok.eq_ignore_ascii_case("breadcrumbs")
        })
    }) || el
        .attr("aria-label")
        .is_some_and(|label| crate::contains_ascii_ci(label.as_bytes(), b"breadcrumb"))
}

fn has_svg_icon_class(el: &Element) -> bool {
    el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|tok| {
            eq_any_ci(tok, &["icon", "octicon", "lucide", "feather"])
                || ["icon-", "octicon-", "lucide-", "feather-", "fa-"]
                    .iter()
                    .any(|p| starts_with_ascii_ci(tok, p))
                || ends_with_ascii_ci(tok, "-icon")
        })
    })
}

pub(in crate::extract) fn extract_svg_diagram_summary(
    node: NodeRef<'_>,
    el: &Element,
) -> Option<String> {
    if has_role_token(el, &["button"]) {
        return None;
    }
    if has_svg_icon_class(el) {
        return None;
    }
    if el
        .attr("width")
        .and_then(parse_html_dimension)
        .is_some_and(|w| w < 64)
        || el
            .attr("height")
            .and_then(parse_html_dimension)
            .is_some_and(|h| h < 64)
    {
        return None;
    }

    let svg_label = extract_svg_label(node, el);
    let mut segments = collect_svg_text_segments(node, false).segments;
    segments.retain(|s| Some(s) != svg_label.as_ref());

    match svg_label {
        Some(label) if segments.is_empty() => Some(label),
        Some(label) => Some(format!("{label} — {}", segments.join(", "))),
        None => {
            let total_chars: usize = segments.iter().map(|s| s.chars().count()).sum();
            if segments.len() >= 3 && total_chars >= 12 {
                Some(segments.join(", "))
            } else {
                None
            }
        }
    }
}

pub(in crate::extract) struct SvgTextSegments {
    pub(in crate::extract) segments: Vec<String>,
    pub(in crate::extract) truncated: bool,
}

pub(in crate::extract) fn collect_svg_text_segments(
    svg_node: NodeRef<'_>,
    standalone: bool,
) -> SvgTextSegments {
    const MAX_SEGMENTS: usize = 32;
    let mut segments = Vec::new();
    let mut truncated = false;
    let mut seen = HashSet::new();
    let mut stack: Vec<_> = svg_node.children().rev().collect();
    while let Some(child) = stack.pop() {
        let Node::Element(el) = child.value() else {
            continue;
        };
        let tag = el.name();
        if is_svg_non_content_tag(tag) || is_element_hidden_or_inert(el) {
            continue;
        }
        if !standalone
            && eq_any_ci(tag, &["title", "desc"])
            && (tag == "title"
                || svg_node
                    .value()
                    .as_element()
                    .is_some_and(|e| e.attr("aria-label").is_some()))
        {
            continue;
        }
        if eq_any_ci(tag, &["text", "foreignobject", "title", "desc"]) {
            let mut raw = String::new();
            collect_svg_visible_text(child, &mut raw);
            if let Some(seg) = collapse_non_empty(&raw) {
                if (standalone || !is_ignored_svg_segment(&seg)) && seen.insert(seg.clone()) {
                    if segments.len() == MAX_SEGMENTS {
                        truncated = true;
                        break;
                    }
                    segments.push(seg);
                }
            }
        } else {
            stack.extend(child.children().rev());
        }
    }
    SvgTextSegments {
        segments,
        truncated,
    }
}

fn is_svg_non_content_tag(tag: &str) -> bool {
    is_inert_tag(tag) || eq_any_ci(tag, &["defs", "symbol", "clipPath", "mask"])
}

fn collect_svg_visible_text(node: NodeRef<'_>, out: &mut String) {
    // Draw.io uses a zero-font alignment box and resets the inherited size
    // on a child. Other visibility exclusions still hide the entire subtree.
    let mut stack = vec![(node, false)];
    while let Some((node, mut zero_font)) = stack.pop() {
        match node.value() {
            Node::Text(text) if !zero_font => out.push_str(text),
            Node::Element(el) => {
                if is_svg_non_content_tag(el.name())
                    || element_visibility(el, true) != ElementVisibility::Visible
                {
                    continue;
                }
                for decl in el.attr("style").unwrap_or_default().split(';') {
                    if let Some((key, value)) = decl.split_once(':') {
                        if key.trim().eq_ignore_ascii_case("font-size") {
                            let size = value.split('!').next().unwrap_or_default().trim();
                            if parse_css_zero(size) {
                                zero_font = true;
                            } else {
                                let number =
                                    size.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                                if eq_any_ci(
                                    &size[number.len()..],
                                    &["", "px", "pt", "pc", "cm", "mm", "in", "q", "rem"],
                                ) && number.parse::<f32>().is_ok_and(|n| n > 0.)
                                {
                                    zero_font = false;
                                }
                            }
                        }
                    }
                }
                if eq_any_ci(el.name(), &["tspan", "div", "p", "br", "li"])
                    && !out.is_empty()
                    && !out.ends_with(char::is_whitespace)
                {
                    out.push(' ');
                }
            }
            _ => {}
        }
        stack.extend(node.children().rev().map(|child| (child, zero_font)));
    }
}

fn is_ignored_svg_segment(seg: &str) -> bool {
    let char_count = seg.chars().count();
    char_count > 80 || (char_count == 1 && !seg.chars().next().unwrap().is_alphanumeric())
}

/// Whether text contains any visible character (ignoring whitespace and zero-width markers).
#[inline]
fn has_visible_cell_text(text: &str) -> bool {
    text.chars()
        .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}'))
}

/// Bottom-up facts for every `<table>` within an immutable DOM subtree.
#[derive(Clone, Copy, Default)]
pub(in crate::extract) struct TableNodeFacts {
    pub(in crate::extract) has_header: bool,
    pub(in crate::extract) has_header_or_caption: bool,
    pub(in crate::extract) has_nested_table: bool,
    pub(in crate::extract) has_content: bool,
}

#[derive(Default)]
pub(in crate::extract) struct TableFacts {
    by_table: HashMap<NodeId, TableNodeFacts>,
}

impl TableFacts {
    pub(in crate::extract) fn from_root(root: NodeRef<'_>, hints: &RenderHints) -> Self {
        let mut by_table = HashMap::new();
        // (table_has_header, table_has_caption, has_nested_table, has_content, desc_has_table)
        #[derive(Clone, Copy, Default)]
        struct Acc {
            has_header: bool,
            has_header_or_caption: bool,
            has_table: bool,
            has_content: bool,
        }
        enum Step<'a> {
            Enter {
                node: NodeRef<'a>,
                parent: usize,
            },
            Exit {
                id: NodeId,
                is_table: bool,
                acc: usize,
                parent: usize,
            },
        }
        let mut accs = vec![Acc::default()];
        let mut stack = vec![Step::Enter {
            node: root,
            parent: 0,
        }];
        while let Some(step) = stack.pop() {
            match step {
                Step::Exit {
                    id,
                    is_table,
                    acc,
                    parent,
                } => {
                    let cur = accs.pop().expect("balanced table facts stack");
                    debug_assert_eq!(accs.len(), acc);
                    if is_table {
                        by_table.insert(
                            id,
                            TableNodeFacts {
                                has_header: cur.has_header,
                                has_header_or_caption: cur.has_header_or_caption,
                                has_nested_table: cur.has_table,
                                has_content: cur.has_content,
                            },
                        );
                    }
                    let p = &mut accs[parent];
                    p.has_header |= cur.has_header;
                    p.has_header_or_caption |= cur.has_header_or_caption;
                    p.has_table |= is_table || cur.has_table;
                    p.has_content |= cur.has_content;
                }
                Step::Enter { node, parent } => match node.value() {
                    Node::Text(text) => {
                        if has_visible_cell_text(text) {
                            accs[parent].has_content = true;
                        }
                    }
                    Node::Element(el) => {
                        let tag = el.name();
                        if is_inert_tag(tag) {
                            continue;
                        }
                        if hints.cell_icon_labels.contains_key(&node.id()) {
                            accs[parent].has_content = true;
                        }
                        if tag == "svg" {
                            if extract_svg_diagram_summary(node, el).is_some()
                                || extract_cell_svg_label(node, el, hints).is_some()
                            {
                                accs[parent].has_content = true;
                            }
                            continue;
                        }
                        if tag == "table" {
                            let acc_idx = accs.len();
                            accs.push(Acc::default());
                            stack.push(Step::Exit {
                                id: node.id(),
                                is_table: true,
                                acc: acc_idx,
                                parent,
                            });
                            for child in node.children().rev() {
                                stack.push(Step::Enter {
                                    node: child,
                                    parent: acc_idx,
                                });
                            }
                        } else {
                            let p = &mut accs[parent];
                            p.has_header |= matches!(tag, "th" | "thead");
                            p.has_header_or_caption |= matches!(tag, "th" | "thead" | "caption");
                            p.has_content |= matches!(tag, "img" | "picture" | "math");
                            for child in node.children().rev() {
                                stack.push(Step::Enter {
                                    node: child,
                                    parent,
                                });
                            }
                        }
                    }
                    _ => {
                        for child in node.children().rev() {
                            stack.push(Step::Enter {
                                node: child,
                                parent,
                            });
                        }
                    }
                },
            }
        }
        Self { by_table }
    }

    #[inline]
    pub(in crate::extract) fn get(&self, id: NodeId) -> Option<TableNodeFacts> {
        self.by_table.get(&id).copied()
    }
}

/// Shared iterator over direct `<tr>` rows inside a table (including direct `<tbody>` wrappers).
/// Returns `false` if a direct `<thead>`, `<caption>`, or `<tfoot>` is encountered.
fn for_each_direct_table_row<'a>(
    table: NodeRef<'a>,
    mut f: impl FnMut(NodeRef<'a>) -> bool,
) -> bool {
    for section in table.children() {
        let Some(tag) = section.value().as_element().map(|e| e.name()) else {
            continue;
        };
        if matches!(tag, "thead" | "caption" | "tfoot") {
            return false;
        }
        match tag {
            "tbody" => {
                for row in section.children() {
                    if matches!(row.value(), Node::Element(e) if e.name() == "tr") && !f(row) {
                        return false;
                    }
                }
            }
            "tr" if !f(section) => return false,
            _ => {}
        }
    }
    true
}

fn extract_svg_title(node: NodeRef<'_>, stylesheet: Option<&StaticStylesheet>) -> Option<String> {
    node.children()
        .filter(|child| {
            child.value().as_element().is_some_and(|e| {
                e.name() == "title"
                    && match stylesheet {
                        Some(sheet) => !hidden_from_screen(e, sheet),
                        None => !is_hidden_or_inert(*child),
                    }
            })
        })
        .find_map(|child| match stylesheet {
            Some(sheet) => extract_bounded_visible_text_with_stylesheet(child, usize::MAX, sheet),
            None => extract_bounded_visible_text(child, usize::MAX),
        })
}

fn extract_svg_label_with_stylesheet(
    node: NodeRef<'_>,
    el: &Element,
    stylesheet: Option<&StaticStylesheet>,
) -> Option<String> {
    el.attr("aria-label")
        .and_then(collapse_non_empty)
        .or_else(|| extract_svg_title(node, stylesheet))
}

fn extract_svg_label(node: NodeRef<'_>, el: &Element) -> Option<String> {
    extract_svg_label_with_stylesheet(node, el, None)
}

pub(in crate::extract) fn extract_cell_svg_label(
    node: NodeRef<'_>,
    el: &Element,
    hints: &RenderHints,
) -> Option<String> {
    if is_aria_hidden_true(el) || has_role_token(el, &["presentation", "none", "button"]) {
        return None;
    }

    let mut cell_node = None;
    for (depth, anc) in node.ancestors().enumerate() {
        if depth >= 3 {
            break;
        }
        let Node::Element(anc_el) = anc.value() else {
            continue;
        };
        match anc_el.name() {
            _ if is_table_cell(anc_el) || hints.cells.contains(&anc.id()) => {
                cell_node = Some(anc);
                break;
            }
            "table" | "tr" | "a" | "button" | "form" => return None,
            _ => {}
        }
    }
    let cell = cell_node?;
    if !hints.cells.contains(&cell.id()) {
        return None;
    }
    if node.descendants().any(|n| {
        matches!(n.value(), Node::Element(e) if eq_any_ci(e.name(), &["text", "foreignobject"]))
    }) {
        // Small SVG values can be meaningful even below the diagram threshold.
        if extract_svg_diagram_summary(node, el).is_some() {return None;}
        let text = collect_svg_text_segments(node, false).segments.join(", ");
        return (!text.is_empty()).then_some(text);
    }
    if !hints.empty_cells.contains(&cell.id()) {
        return None;
    }

    if hints.comparison_cells.contains(&cell.id()) {
        return Some(extract_svg_label(node, el).unwrap_or_else(|| "[icon]".into()));
    }
    let label = extract_svg_label(node, el)
        .or_else(|| el.attr("title").and_then(collapse_non_empty))
        .or_else(|| {
            el.attr("data-icon")
                .or_else(|| el.attr("data-glyph"))
                .or_else(|| el.attr("data-state"))
                .and_then(collapse_non_empty)
        })
        .unwrap_or_else(|| "[icon]".into());
    if cell.value().as_element()?.attr("data-grid-cell").is_some() {
        let semantic = if label == "[icon]" {
            el.attr("class").unwrap_or("")
        } else {
            &label
        };
        match semantic.trim().to_ascii_lowercase().as_str() {
            "minus" | "cross" | "icon-minus" | "icon-cross" | "unavailable" | "excluded" | "no"
            | "not included" | "not available" => return Some("—".into()),
            "check" | "checkmark" | "icon-check" | "check-icon" | "included" | "yes"
            | "available" | "tick" => return Some("✓".into()),
            _ => {}
        }
    }
    is_value_icon_label(&label).then_some(label)
}

/// Whether an icon's label can stand in a cell as its value: short, and not
/// the name of a control or a decoration.
fn is_value_icon_label(label: &str) -> bool {
    label.chars().count() <= 48
        && !eq_any_ci(
            label.trim(),
            &[
                "icon",
                "close",
                "menu",
                "chevron",
                "arrow",
                "caret",
                "sort",
                "edit",
                "delete",
                "more",
                "copy",
                "external link",
                "info",
                "tooltip",
                "loading",
                "spinner",
            ],
        )
}

/// The label of the one icon a table cell shows when it shows nothing else:
/// an `<svg>` with an `aria-label` or a title, or a `role="img"` element with
/// an `aria-label`. `aria-hidden` keeps an icon from assistive technology,
/// not from the screen, so it does not hide the icon here.
pub(super) fn lone_cell_icon_label(
    cell: NodeRef<'_>,
    stylesheet: &StaticStylesheet,
) -> Option<String> {
    let mut found: Option<String> = None;
    let mut stack: Vec<_> = cell.children().collect();
    while let Some(node) = stack.pop() {
        let el = match node.value() {
            Node::Text(text) if has_visible_cell_text(text) => return None,
            Node::Element(el) => el,
            _ => continue,
        };
        if hidden_from_screen(el, stylesheet) {
            continue;
        }
        let label = match el.name() {
            // A control, media or a nested table is content of its own.
            "a" | "button" | "form" | "input" | "select" | "textarea" | "table" | "img"
            | "picture" | "video" | "audio" | "canvas" | "iframe" | "object" | "embed" | "math" => {
                return None
            }
            "svg" if has_role_token(el, &["presentation", "none", "button"]) => continue,
            "svg" if !collect_svg_text_segments(node, false).segments.is_empty() => return None,
            "svg" => extract_svg_label_with_stylesheet(node, el, Some(stylesheet)),
            _ if has_role_token(el, &["button", "link", "checkbox", "switch", "radio"]) => {
                return None
            }
            _ if has_role_token(el, &["img"]) => {
                match el.attr("aria-label").and_then(collapse_non_empty) {
                    // The label names the image; what draws it is presentation.
                    Some(label) => Some(label),
                    None => {
                        stack.extend(node.children());
                        continue;
                    }
                }
            }
            _ => {
                stack.extend(node.children());
                continue;
            }
        };
        let Some(label) = label else { continue };
        if found.as_ref().is_some_and(|seen| *seen != label) {
            return None;
        }
        found = Some(label);
    }
    found.filter(|label| is_value_icon_label(label))
}

pub(super) fn cell_has_visible_text(node: NodeRef<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Text(t) if has_visible_cell_text(t) => return true,
            Node::Element(e) if is_element_hidden_or_inert(e) => continue,
            Node::Element(e) if e.name() == "svg" => {
                if !collect_svg_text_segments(n, false).segments.is_empty() {
                    return true;
                }
            }
            Node::Element(e) if n != node && e.name() == "table" => return true,
            _ => stack.extend(n.children()),
        }
    }
    false
}

pub(in crate::extract) fn try_extract_code_gutter_table(
    table: NodeRef<'_>,
    facts: Option<&TableFacts>,
) -> Option<(Option<String>, String)> {
    // Reject tables without a 2-column direct row shape before scanning descendants.
    let mut rows = Vec::new();
    collect_tbody_rows(table, false, &mut rows)?;
    if rows.is_empty() || rows.iter().any(|tds| tds.len() != 2) {
        return None;
    }

    // Never unwrap tables that contain <thead> or <th> headers.
    let has_header = match facts.and_then(|f| f.get(table.id())) {
        Some(f) => f.has_header,
        None => table
            .descendants()
            .any(|d| matches!(d.value(), Node::Element(el) if matches!(el.name(), "thead" | "th"))),
    };
    if has_header {
        return None;
    }

    let mut explicit_gutter = matches!(table.value(), Node::Element(el) if has_gutter_marker(el));
    let mut sequential_ints = rows.len() >= 3;
    let mut all_code_cells = true;

    for (idx, tds) in rows.iter().enumerate() {
        let (col0, col1) = (tds[0], tds[1]);
        if col0
            .descendants()
            .any(|n| matches!(n.value(),Node::Element(e) if e.name()=="code"))
        {
            return None;
        }
        if matches!(col0.value(), Node::Element(el) if has_gutter_marker(el)) {
            explicit_gutter = true;
        }
        if sequential_ints && node_raw_text(col0).trim().parse::<usize>().ok() != Some(idx + 1) {
            sequential_ints = false;
        }
        if !subtree_has_code_tag(col1) {
            all_code_cells = false;
        }
    }

    if !(all_code_cells && (explicit_gutter || sequential_ints)) {
        return None;
    }

    let lang = find_code_lang(
        table,
        rows.first()
            .into_iter()
            .flat_map(|tds| tds[1].descendants()),
    );
    let lines: Vec<String> = rows
        .iter()
        .map(|tds| {
            node_raw_text(tds[1])
                .trim_end_matches(['\r', '\n'])
                .to_string()
        })
        .collect();

    Some((lang, lines.join("\n")))
}

fn collect_tbody_rows<'a>(
    node: NodeRef<'a>,
    strict: bool,
    rows: &mut Vec<Vec<NodeRef<'a>>>,
) -> Option<()> {
    for child in node.children() {
        let Node::Element(el) = child.value() else {
            continue;
        };
        match el.name() {
            "tbody" => collect_tbody_rows(child, strict, rows)?,
            "tr" => {
                let mut tds = Vec::new();
                for cell in child.children() {
                    if let Node::Element(ce) = cell.value() {
                        if ce.name() == "td" {
                            tds.push(cell);
                        } else if strict {
                            return None;
                        }
                    }
                }
                rows.push(tds);
            }
            "colgroup" | "col" => {}
            _ if strict => return None,
            _ => {}
        }
    }
    Some(())
}

pub(super) fn has_gutter_marker(el: &Element) -> bool {
    el.attr("data-line-number").is_some()
        || el.attr("class").is_some_and(|cls| {
            cls.split_whitespace()
                .any(|tok| eq_any_ci(tok, CODE_GUTTER_CLASSES))
        })
}

fn subtree_has_code_tag(node: NodeRef<'_>) -> bool {
    node.descendants()
        .any(|d| matches!(d.value(), Node::Element(el) if matches!(el.name(), "pre" | "code")))
}

pub(in crate::extract) fn find_code_lang<'a>(
    container: NodeRef<'a>,
    inner: impl Iterator<Item = NodeRef<'a>>,
) -> Option<String> {
    inner
        .chain(std::iter::once(container))
        .chain(container.ancestors().take(3))
        .find_map(|node| match node.value() {
            Node::Element(el) => extract_lang_from_element(el),
            _ => None,
        })
}

pub(in crate::extract) fn try_extract_equation_layout_table(
    table: NodeRef<'_>,
    facts: Option<&TableFacts>,
    hints: &RenderHints,
) -> Option<Vec<(String, Option<String>)>> {
    let disqualified = match facts.and_then(|f| f.get(table.id())) {
        Some(f) => f.has_header_or_caption || f.has_nested_table,
        None => table.descendants().skip(1).any(|d| {
            matches!(
                d.value(),
                Node::Element(el) if matches!(el.name(), "thead" | "th" | "caption" | "table")
            )
        }),
    };
    if disqualified {
        return None;
    }

    let mut rows = Vec::new();
    collect_tbody_rows(table, true, &mut rows)?;
    if rows.is_empty() {
        return None;
    }

    let mut equations = Vec::with_capacity(rows.len());
    for tds in rows {
        let mut row_math = Vec::new();
        let mut row_eqno: Option<String> = None;

        for td in tds {
            let has_math = td
                .descendants()
                .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "math"));
            if has_math {
                if !collect_td_math_cell(td, &mut row_math, hints) {
                    return None;
                }
                continue;
            }

            if td.descendants().any(|d| {
                matches!(d.value(), Node::Element(e) if matches!(e.name(), "img" | "svg" | "input"))
            }) {
                return None;
            }

            let cell_text = node_raw_text(td);
            let trimmed = cell_text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if row_eqno.is_some() || !(1..=24).contains(&trimmed.len()) {
                return None;
            }
            let (enclosed, inner) = extract_eqno_tag_inner(trimmed);
            if !has_eqno_marker(td) && !(enclosed && is_valid_eqno_inner(inner)) {
                return None;
            }
            row_eqno = Some(trimmed.to_string());
        }

        if row_math.is_empty() {
            if row_eqno.is_some() {
                return None;
            }
            continue;
        }
        equations.push((row_math.join(" "), row_eqno));
    }

    (!equations.is_empty()).then_some(equations)
}

pub(in crate::extract) fn is_nested_layout_table(
    table: NodeRef<'_>,
    facts: Option<&TableFacts>,
) -> bool {
    if is_hn_comment_layout_table(table) {
        return true;
    }
    let mut has_nested_table = facts
        .and_then(|f| f.get(table.id()))
        .is_some_and(|f| f.has_nested_table);
    let mut has_pre = false;
    let mut has_actions = false;
    let mut nonempty_rows = 0usize;
    let mut active_col: Option<usize> = None;
    let mut multiple_active_cols = false;
    let no_direct_header = for_each_direct_table_row(table, |row| {
        let mut col = 0usize;
        let mut row_has_content = false;
        for cell in row.children() {
            let Some(el) = cell.value().as_element() else {
                continue;
            };
            let ctag = el.name();
            if ctag == "th" {
                return false;
            }
            if ctag != "td" {
                continue;
            }
            if has_nested_table {
                // Only direct structural `th`/`thead`/`caption`/`tfoot` checks remain relevant.
                continue;
            }
            has_actions |= has_class_token(el, "votelinks") || has_class_token(el, "actions");
            let mut has_visual = false;
            for d in cell.descendants().skip(1) {
                if let Some(de) = d.value().as_element() {
                    match de.name() {
                        "table" => {
                            has_nested_table = true;
                            break;
                        }
                        "pre" => has_pre = true,
                        "img" | "svg" | "math" => has_visual = true,
                        _ => {}
                    }
                }
            }
            if !has_nested_table {
                if has_visual || cell.text().any(|t| !t.trim().is_empty()) {
                    row_has_content = true;
                    match active_col {
                        None => active_col = Some(col),
                        Some(prev) if prev != col => multiple_active_cols = true,
                        _ => {}
                    }
                }
                col += parse_table_span_attr(el, "colspan");
            }
        }
        if !has_nested_table && row_has_content {
            nonempty_rows += 1;
        }
        true
    });
    if !no_direct_header {
        return false;
    }
    has_nested_table
        || !multiple_active_cols
        || (nonempty_rows == 1 && has_pre)
        || (has_actions
            && table
                .ancestors()
                .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "table")))
}

pub(in crate::extract) fn parse_table_span_attr(el: &Element, attr: &str) -> usize {
    el.attr(attr)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(32))
        .unwrap_or(1)
}

fn collect_td_math_cell(root: NodeRef<'_>, out: &mut Vec<String>, hints: &RenderHints) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Text(text) => {
                if !text
                    .chars()
                    .all(|c| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':'))
                {
                    return false;
                }
                continue;
            }
            Node::Element(el) => {
                if is_inert_tag(el.name()) {
                    continue;
                }
                if el.name() == "math" {
                    let Some(tex) = hints.formulas.get(&node.id()) else {
                        return false;
                    };
                    out.push(tex.to_owned());
                    continue;
                }
                if matches!(el.name(), "img" | "svg" | "input") {
                    return false;
                }
            }
            _ => {}
        }
        stack.extend(node.children().rev());
    }
    true
}

fn has_eqno_marker(td: NodeRef<'_>) -> bool {
    td.descendants().any(|d| {
        matches!(
            d.value(),
            Node::Element(el)
                if (d == td || el.name() == "span")
                    && el.attr("class").is_some_and(|c| contains_ascii_ci(c.as_bytes(), b"eqno"))
        )
    })
}

pub(in crate::extract) fn extract_eqno_tag_inner(trimmed: &str) -> (bool, &str) {
    let enclosed = (trimmed.starts_with('(') && trimmed.ends_with(')') && trimmed.len() >= 2)
        || (trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2);
    let core = if enclosed {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    (enclosed, core.trim())
}

pub(in crate::extract) fn is_valid_eqno_inner(inner: &str) -> bool {
    !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '\'' | ' '))
}

fn is_valid_lang_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-' | '_')
}

fn normalize_lang_token(raw: &str) -> Option<String> {
    let cleaned = raw.trim_matches(|c: char| !is_valid_lang_char(c));
    if cleaned.is_empty()
        || !cleaned
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        || !cleaned.chars().all(is_valid_lang_char)
    {
        return None;
    }
    Some(cleaned.to_ascii_lowercase())
}

fn extract_lang_from_element(el: &Element) -> Option<String> {
    for key in ["data-lang", "data-language", "data-code-language"] {
        if let Some(lang) = el
            .attr(key)
            .map(str::trim)
            .filter(|v| v.chars().all(is_valid_lang_char))
            .and_then(normalize_lang_token)
        {
            return Some(lang);
        }
    }
    let cls = el.attr("class")?;
    let mut tokens = cls.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        for prefix in ["language-", "lang-", "highlight-source-"] {
            if let Some(rest) = tok.strip_prefix(prefix) {
                if let Some(lang) = normalize_lang_token(rest) {
                    return Some(lang);
                }
            }
        }
        if let Some(rest) = strip_prefix_ci(tok, "brush:") {
            let candidate = if !rest.is_empty() {
                rest
            } else {
                tokens.peek().copied().unwrap_or("")
            };
            if let Some(lang) = normalize_lang_token(candidate) {
                return Some(lang);
            }
        }
    }
    None
}

pub(crate) fn collect_raw_text(root: NodeRef<'_>, out: &mut String) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(el) if is_inert_tag(el.name()) => {}
            _ => {
                for child in node.children().rev() {
                    stack.push(child);
                }
            }
        }
    }
}

fn is_pre_line_wrapper(el: &Element) -> bool {
    let tag = el.name();
    if matches!(tag, "div" | "p" | "li" | "tr") {
        return true;
    }
    tag == "span"
        && el.attr("class").is_some_and(|cls| {
            cls.split_ascii_whitespace().any(|tok| {
                matches!(
                    tok,
                    "line" | "code-line" | "token-line" | "cm-line" | "ec-line" | "hljs-ln-line"
                )
            })
        })
}

pub(in crate::extract) fn collect_pre_code_text(node: NodeRef<'_>, out: &mut String) {
    let mut pending_newline = false;
    collect_pre_code_inner(node, out, &mut pending_newline, false);
}

fn collect_pre_code_inner(
    root: NodeRef<'_>,
    out: &mut String,
    pending_newline: &mut bool,
    in_line: bool,
) {
    enum Step<'a> {
        Enter { node: NodeRef<'a>, in_line: bool },
        EndLine(usize),
    }

    let mut stack = vec![Step::Enter {
        node: root,
        in_line,
    }];
    while let Some(step) = stack.pop() {
        match step {
            Step::EndLine(start) => {
                if out.len() == start || !out.ends_with('\n') {
                    *pending_newline = true;
                }
            }
            Step::Enter { node, in_line } => {
                match node.value() {
                    Node::Text(text) => {
                        if std::mem::take(pending_newline)
                            && !text.starts_with('\n')
                            && !text.starts_with("\r\n")
                        {
                            out.push('\n');
                        }
                        out.push_str(text);
                        continue;
                    }
                    Node::Element(el) => {
                        let tag = el.name();
                        if is_inert_tag(tag) {
                            continue;
                        }
                        if tag == "br" {
                            if in_line && node.next_sibling().is_none() {
                                continue;
                            }
                            if std::mem::take(pending_newline) {
                                out.push('\n');
                            }
                            out.push('\n');
                            continue;
                        }
                        if is_pre_line_wrapper(el) {
                            if std::mem::take(pending_newline)
                                || (!out.is_empty() && !out.ends_with('\n'))
                            {
                                out.push('\n');
                            }
                            stack.push(Step::EndLine(out.len()));
                            for child in node.children().rev() {
                                stack.push(Step::Enter {
                                    node: child,
                                    in_line: true,
                                });
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
                for child in node.children().rev() {
                    stack.push(Step::Enter {
                        node: child,
                        in_line,
                    });
                }
            }
        }
    }
}

/// Writes the text of `root` and returns where in `out` there is code.
fn collect_plain_text(
    root: NodeRef<'_>,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    hints: &RenderHints,
    out: &mut String,
) -> Vec<Range<usize>> {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            in_interactive: bool,
            in_math_only: bool,
        },
        AfterCell,
        /// A cell that printed nothing since `start` takes its lone icon's label.
        LoneCellIcon {
            start: usize,
            cell: NodeId,
        },
        AfterBlock,
        /// The note's body is in `out`; the text around it waits in `outer`.
        AfterNote {
            mark: Option<String>,
        },
    }

    let mut code: Vec<Range<usize>> = Vec::new();
    let mut outer: Vec<String> = Vec::new();
    let mut table_facts: Option<TableFacts> = None;
    let mut stack = vec![Step::Enter {
        node: root,
        in_interactive: false,
        in_math_only: false,
    }];
    while let Some(step) = stack.pop() {
        let (node, in_interactive, in_math_only) = match step {
            Step::AfterCell => {
                if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                continue;
            }
            Step::LoneCellIcon { start, cell } => {
                let printed = out.get(start..).is_some_and(|cell| !cell.trim().is_empty());
                if let Some(label) = hints.cell_icon_labels.get(&cell).filter(|_| !printed) {
                    if !out.is_empty() && !out.ends_with([' ', '\n']) {
                        out.push(' ');
                    }
                    out.push_str(label);
                }
                continue;
            }
            Step::AfterBlock => {
                if !out.is_empty() && !out.ends_with('\n') {
                    trim_trailing_spaces(out);
                    out.push('\n');
                }
                continue;
            }
            Step::AfterNote { mark } => {
                let body = std::mem::replace(out, outer.pop().expect("text around the note"));
                if let Some(body) = collapse_non_empty(&body) {
                    if !out.is_empty() && !out.ends_with([' ', '\n']) {
                        out.push(' ');
                    }
                    out.push('[');
                    if let Some(mark) = mark {
                        out.push_str(&mark);
                        out.push_str(": ");
                    }
                    out.push_str(&body);
                    out.push(']');
                }
                continue;
            }
            Step::Enter {
                node,
                in_interactive,
                in_math_only,
            } => (node, in_interactive, in_math_only),
        };

        if in_math_only {
            match node.value() {
                Node::Text(_) => continue,
                Node::Element(el) if is_inert_tag(el.name()) => continue,
                Node::Element(el) if el.name() == "math" => {
                    if let Some(tex) = find_tex_annotation(node) {
                        if !out.is_empty() && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                        out.push('$');
                        out.push_str(&tex);
                        out.push('$');
                    }
                    continue;
                }
                _ => {}
            }
            for child in node.children().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_interactive,
                    in_math_only: true,
                });
            }
            continue;
        }

        if hints.math_only_nodes.contains(&node.id()) {
            for child in node.children().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_interactive,
                    in_math_only: true,
                });
            }
            continue;
        }

        match node.value() {
            Node::Text(text) => {
                let collapsed = collapse_inline_whitespace(text);
                if !collapsed.is_empty() {
                    if collapsed.starts_with(' ') && out.ends_with([' ', '\n']) {
                        out.push_str(collapsed.trim_start_matches(' '));
                    } else {
                        out.push_str(&collapsed);
                    }
                }
            }
            Node::Element(el) => {
                let tag = el.name();
                if is_inert_tag(tag) {
                    continue;
                }
                if tag == "svg" {
                    if !in_interactive {
                        if let Some(summary) = extract_svg_diagram_summary(node, el) {
                            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                                out.push(' ');
                            }
                            out.push_str("[Diagram: ");
                            out.push_str(&summary);
                            out.push(']');
                        } else if let Some(cell_label) = extract_cell_svg_label(node, el, hints) {
                            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                                out.push(' ');
                            }
                            out.push_str(&cell_label);
                        }
                    }
                    continue;
                }
                if tag == "table"
                    && !table_facts
                        .get_or_insert_with(|| TableFacts::from_root(root, hints))
                        .get(node.id())
                        .is_some_and(|f| f.has_content)
                {
                    continue;
                }
                if let Some(cf) = extract_cf_email(el) {
                    match cf {
                        CfEmailDecoded::ShareQuery => continue,
                        CfEmailDecoded::InlineAddress(addr)
                            if el.attr("data-cfemail").is_some()
                                || is_cf_email_placeholder(node) =>
                        {
                            if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[', '"', '\'']) {
                                out.push(' ');
                            }
                            out.push_str(&addr);
                            continue;
                        }
                        CfEmailDecoded::InlineAddress(_) => {}
                    }
                }
                if has_class_token(el, "ltx_note") {
                    if let Some((mark, content)) = find_ltx_note_parts(node) {
                        outer.push(std::mem::take(out));
                        stack.push(Step::AfterNote { mark });
                        for child in ltx_note_body(content).rev() {
                            stack.push(Step::Enter {
                                node: child,
                                in_interactive,
                                in_math_only: false,
                            });
                        }
                        continue;
                    }
                }
                if tag == "math" {
                    if !out.is_empty() && !out.ends_with([' ', '\n']) {
                        out.push(' ');
                    }
                    if let Some(tex) = hints.formulas.get(&node.id()) {
                        out.push('$');
                        out.push_str(tex);
                        out.push('$');
                    } else {
                        out.push_str(super::MATH_OMITTED);
                    }
                    continue;
                }
                if tag == "br" {
                    trim_trailing_spaces(out);
                    out.push('\n');
                    continue;
                }
                if tag == "pre" {
                    if !out.is_empty() && !out.ends_with('\n') {
                        trim_trailing_spaces(out);
                        out.push('\n');
                    }
                    let start = out.len();
                    collect_pre_code_text(node, out);
                    // A note is put on one line, and its code with it.
                    if outer.is_empty() {
                        code.push(start..out.len());
                    }
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    continue;
                }

                const PLAIN_BLOCKS: &[&str] = &[
                    "article",
                    "aside",
                    "blockquote",
                    "dd",
                    "details",
                    "div",
                    "dt",
                    "figcaption",
                    "figure",
                    "footer",
                    "h1",
                    "h2",
                    "h3",
                    "h4",
                    "h5",
                    "h6",
                    "header",
                    "hr",
                    "li",
                    "main",
                    "nav",
                    "ol",
                    "p",
                    "pre",
                    "section",
                    "summary",
                    "tr",
                    "ul",
                ];
                let is_block = PLAIN_BLOCKS.binary_search(&tag).is_ok();
                let is_cell = matches!(tag, "td" | "th");

                if is_block && !out.is_empty() && !out.ends_with('\n') {
                    trim_trailing_spaces(out);
                    out.push('\n');
                }

                if let Some(meta) = rescued.get(&node.id()) {
                    if should_emit_rescued_heading(node, meta) {
                        if !out.is_empty() && !out.ends_with('\n') {
                            trim_trailing_spaces(out);
                            out.push('\n');
                        }
                        if !out.is_empty() && !out.ends_with("\n\n") {
                            out.push('\n');
                        }
                        let prefix = match meta.kind {
                            RescuedPanelKind::Tab => "Tab",
                            RescuedPanelKind::Disclosure => "Disclosure",
                        };
                        out.push_str(prefix);
                        out.push_str(": ");
                        out.push_str(&meta.label);
                        out.push_str("\n\n");
                    }
                }

                if let Some(depth) = article_reply_depth(el).or_else(|| hn_comment_depth(node)) {
                    if !out.is_empty() && !out.ends_with('\n') {
                        trim_trailing_spaces(out);
                        out.push('\n');
                    }
                    out.push_str(&format!("[Reply depth {depth}]\n"));
                }

                if is_cell {
                    stack.push(Step::AfterCell);
                    if hints.cell_icon_labels.contains_key(&node.id()) {
                        stack.push(Step::LoneCellIcon {
                            start: out.trim_end().len(),
                            cell: node.id(),
                        });
                    }
                } else if is_block {
                    stack.push(Step::AfterBlock);
                }

                let child_interactive = in_interactive || is_svg_chrome_ancestor(el);
                for_each_ordered_child_rev(node, tag, |child| {
                    stack.push(Step::Enter {
                        node: child,
                        in_interactive: child_interactive,
                        in_math_only: false,
                    });
                });
            }
            _ => {
                for child in node.children().rev() {
                    stack.push(Step::Enter {
                        node: child,
                        in_interactive,
                        in_math_only: false,
                    });
                }
            }
        }
    }
    code
}

pub(in crate::extract) fn trim_trailing_spaces(s: &mut String) {
    s.truncate(s.trim_end_matches(' ').len());
}

pub(crate) fn collapse_inline_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

/// The text of `root` without space around lines, but for the indentation of code, and with at
/// most one blank line in a row.
pub(super) fn plain_text(
    root: NodeRef<'_>,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    hints: &RenderHints,
) -> String {
    let mut raw = String::new();
    let mut code = collect_plain_text(root, rescued, hints, &mut raw)
        .into_iter()
        .peekable();

    let mut lines: Vec<&str> = Vec::new();
    let mut start = 0;
    for line in raw.split_inclusive('\n') {
        while code.next_if(|code| code.end <= start).is_some() {}
        let is_code = code.peek().is_some_and(|code| code.start <= start);
        start += line.len();
        let line = if is_code {
            line.trim_end()
        } else {
            line.trim()
        };
        if !line.is_empty() || lines.last().is_some_and(|last| !last.is_empty()) {
            lines.push(line);
        }
    }
    if lines.last().is_some_and(|last| last.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Fast zero-allocation pre-check avoiding eager HTML parsing when no
/// `<meta http-equiv="refresh">` tag can be present.
pub fn may_contain_meta_refresh(html: &str) -> bool {
    if html.len() > 2_000_000 {
        return false;
    }
    let bytes = html.as_bytes();
    contains_ascii_ci(bytes, b"http-equiv") && contains_ascii_ci(bytes, b"refresh")
}

pub(super) fn parse_meta_refresh_target(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    let idx = trimmed.find([';', ','])?;
    let (delay_part, rest) = (&trimmed[..idx], trimmed[idx + 1..].trim());
    let delay_secs: u64 = delay_part.trim().parse().ok()?;
    if delay_secs > 5 {
        return None;
    }
    let after_url = strip_prefix_ci(rest, "url=")?.trim();
    let unquoted = after_url
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| {
            after_url
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
        })
        .unwrap_or(after_url)
        .trim();
    (!unquoted.is_empty()).then_some(unquoted)
}

pub(in crate::extract) fn has_class_token(el: &Element, target: &str) -> bool {
    el.attr("class")
        .is_some_and(|c| c.split_whitespace().any(|t| t.eq_ignore_ascii_case(target)))
}

pub(in crate::extract) fn find_ltx_note_parts(
    node: NodeRef<'_>,
) -> Option<(Option<String>, NodeRef<'_>)> {
    let content = node.descendants().skip(1).find(
        |d| matches!(d.value(), Node::Element(e) if has_class_token(e, "ltx_note_content")),
    )?;
    let mark = node
        .descendants()
        .skip(1)
        .find(|d| matches!(d.value(), Node::Element(e) if has_class_token(e, "ltx_note_mark")))
        .and_then(collapsed_node_text);
    Some((mark, content))
}

/// A LaTeXML note's content without its mark and type labels.
pub(in crate::extract) fn ltx_note_body(
    content: NodeRef<'_>,
) -> impl DoubleEndedIterator<Item = NodeRef<'_>> {
    content.children().filter(|child| {
        !matches!(
            child.value(),
            Node::Element(el)
                if has_class_token(el, "ltx_note_mark") || has_class_token(el, "ltx_note_type")
        )
    })
}

pub(in crate::extract) fn article_reply_depth(el: &Element) -> Option<u8> {
    if el.name() != "article" {
        return None;
    }
    el.attr("data-depth")
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|&d| (1..=16).contains(&d))
}

pub(in crate::extract) fn hn_comment_depth(tr_node: NodeRef<'_>) -> Option<u8> {
    let Node::Element(tr_el) = tr_node.value() else {
        return None;
    };
    if tr_el.name() != "tr" || !has_class_token(tr_el, "comtr") {
        return None;
    }
    for desc in tr_node.descendants().skip(1) {
        if let Node::Element(el) = desc.value() {
            if el.name() == "td" && has_class_token(el, "ind") {
                if let Some(depth) = el
                    .attr("indent")
                    .and_then(|v| v.trim().parse::<u8>().ok())
                    .filter(|&d| (1..=16).contains(&d))
                {
                    return Some(depth);
                }
            }
        }
    }
    None
}

fn is_hn_comment_layout_table(table: NodeRef<'_>) -> bool {
    if let Node::Element(el) = table.value() {
        if has_class_token(el, "comment-tree") {
            return true;
        }
    }
    let mut has_ind = false;
    let mut has_default = false;
    let no_direct_header = for_each_direct_table_row(table, |row| {
        for cell in row.children() {
            if let Node::Element(ce) = cell.value() {
                if ce.name() == "th" {
                    return false;
                }
                if ce.name() == "td" {
                    if has_class_token(ce, "ind") && ce.attr("indent").is_some() {
                        has_ind = true;
                    } else if has_class_token(ce, "default") {
                        has_default = true;
                    }
                }
            }
        }
        true
    });
    no_direct_header && has_ind && has_default
}

pub(super) fn format_author_list(authors: &[String]) -> Option<String> {
    if authors.is_empty() {
        return None;
    }
    let joined = if authors.len() > 3 {
        format!("{}, {}, {} et al.", authors[0], authors[1], authors[2])
    } else {
        authors.join(", ")
    };
    clamp_meta_string(&joined, 120)
}

fn clamp_meta_string(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = collapse_non_empty(raw)?;
    if cleaned.chars().any(|c| c.is_control()) {
        return None;
    }
    if cleaned.chars().count() <= max_chars {
        Some(cleaned)
    } else {
        let mut out: String = cleaned.chars().take(max_chars).collect();
        while out.ends_with([' ', ',', ';', '-']) {
            out.pop();
        }
        (!out.is_empty()).then_some(out)
    }
}

pub(in crate::extract) fn normalize_meta_author(raw: &str) -> Option<String> {
    let collapsed = collapse_non_empty(raw)?;
    let stripped = strip_prefix_ci(&collapsed, "by ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&collapsed);
    let lower = stripped.to_ascii_lowercase();
    if lower == "github user"
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("www.")
        || stripped == "@"
    {
        return None;
    }
    clamp_meta_string(stripped, 120)
}

pub(super) fn is_iso_ymd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

pub(in crate::extract) fn normalize_meta_date(raw: &str) -> Option<String> {
    let cleaned = collapse_non_empty(raw)?;
    if cleaned.chars().any(|c| c.is_control()) {
        return None;
    }
    let bytes = cleaned.as_bytes();
    // YYYY-MM-DD or YYYY/MM/DD (with optional ISO time suffix)
    if bytes.len() >= 10
        && ((bytes[4] == b'-' && bytes[7] == b'-') || (bytes[4] == b'/' && bytes[7] == b'/'))
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && (bytes.len() == 10
            || matches!(bytes[10], b'T' | b't' | b' ' | b'Z' | b'z' | b'+' | b'-'))
    {
        let year: u16 = cleaned[0..4].parse().ok()?;
        let month: u8 = cleaned[5..7].parse().ok()?;
        let day: u8 = cleaned[8..10].parse().ok()?;
        if (1900..=2100).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day) {
            return Some(format!("{year:04}-{month:02}-{day:02}"));
        }
    }
    // YYYY-MM or YYYY/MM
    if bytes.len() == 7
        && matches!(bytes[4], b'-' | b'/')
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
    {
        let year: u16 = cleaned[0..4].parse().ok()?;
        let month: u8 = cleaned[5..7].parse().ok()?;
        if (1900..=2100).contains(&year) && (1..=12).contains(&month) {
            return Some(format!("{year:04}-{month:02}"));
        }
    }
    // Bare YYYY
    if bytes.len() == 4 && bytes.iter().all(u8::is_ascii_digit) {
        let year: u16 = cleaned.parse().ok()?;
        if (1900..=2100).contains(&year) {
            return Some(cleaned);
        }
    }
    // Human-readable date string containing a plausible 4-digit year (e.g. "March 4, 2023")
    if cleaned.len() <= 32 && contains_plausible_year(&cleaned) {
        Some(cleaned)
    } else {
        None
    }
}

fn contains_plausible_year(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 4 {
        return false;
    }
    for i in 0..=b.len() - 4 {
        let left_ok = i == 0 || !b[i - 1].is_ascii_digit();
        let right_ok = i + 4 == b.len() || !b[i + 4].is_ascii_digit();
        if left_ok
            && right_ok
            && b[i..i + 4].iter().all(u8::is_ascii_digit)
            && matches!(&b[i..i + 2], b"19" | b"20")
        {
            return true;
        }
    }
    false
}

fn json_ld_is_excluded_type(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    let check_ty = |raw: &str| {
        let ty = raw.rsplit('/').next().unwrap_or(raw);
        eq_any_ci(
            ty,
            &[
                "Comment",
                "Answer",
                "ImageObject",
                "VideoObject",
                "AudioObject",
                "BreadcrumbList",
                "Offer",
                "Review",
                "Person",
                "Organization",
            ],
        )
    };
    match obj.get("@type") {
        Some(serde_json::Value::String(s)) => check_ty(s),
        Some(serde_json::Value::Array(arr)) => {
            !arr.is_empty() && arr.iter().all(|v| v.as_str().is_some_and(check_ty))
        }
        _ => false,
    }
}

fn json_ld_is_paid_flag(val: Option<&serde_json::Value>) -> bool {
    match val {
        Some(serde_json::Value::Bool(false)) => true,
        Some(serde_json::Value::String(s)) => s.trim().eq_ignore_ascii_case("false"),
        _ => false,
    }
}

fn extract_json_ld_authors(val: &serde_json::Value) -> (Option<String>, Option<String>) {
    let mut person_names: Vec<String> = Vec::new();
    let mut other_names: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, name: String| {
        if !list
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&name))
        {
            list.push(name);
        }
    };
    let mut collect_one = |item: &serde_json::Value| match item {
        serde_json::Value::String(s) => {
            if let Some(name) = normalize_meta_author(s) {
                push_unique(&mut other_names, name);
            }
        }
        serde_json::Value::Object(map) => {
            let Some(raw_name) = map.get("name").and_then(serde_json::Value::as_str) else {
                return;
            };
            let Some(name) = normalize_meta_author(raw_name) else {
                return;
            };
            let is_person = match map.get("@type") {
                Some(serde_json::Value::String(s)) => s
                    .rsplit('/')
                    .next()
                    .unwrap_or(s)
                    .eq_ignore_ascii_case("Person"),
                Some(serde_json::Value::Array(arr)) => arr.iter().any(|t| {
                    t.as_str().is_some_and(|s| {
                        s.rsplit('/')
                            .next()
                            .unwrap_or(s)
                            .eq_ignore_ascii_case("Person")
                    })
                }),
                _ => false,
            };
            if is_person {
                push_unique(&mut person_names, name);
            } else {
                push_unique(&mut other_names, name);
            }
        }
        _ => {}
    };

    match val {
        serde_json::Value::Array(arr) => {
            for item in arr.iter().take(16) {
                collect_one(item);
            }
        }
        other => collect_one(other),
    }
    (
        format_author_list(&person_names),
        format_author_list(&other_names),
    )
}

pub(super) fn walk_json_ld_metadata(
    val: &serde_json::Value,
    depth: usize,
    person_author: &mut Option<String>,
    fallback_author: &mut Option<String>,
    date: &mut Option<String>,
    is_paid: &mut bool,
) {
    if depth > 6 {
        return;
    }
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr.iter().take(64) {
                walk_json_ld_metadata(
                    item,
                    depth + 1,
                    person_author,
                    fallback_author,
                    date,
                    is_paid,
                );
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(graph) = map.get("@graph") {
                walk_json_ld_metadata(
                    graph,
                    depth + 1,
                    person_author,
                    fallback_author,
                    date,
                    is_paid,
                );
            }
            if let Some(main_entity) = map.get("mainEntity") {
                walk_json_ld_metadata(
                    main_entity,
                    depth + 1,
                    person_author,
                    fallback_author,
                    date,
                    is_paid,
                );
            }
            if json_ld_is_excluded_type(map) {
                return;
            }
            if json_ld_is_paid_flag(map.get("isAccessibleForFree")) {
                *is_paid = true;
            }
            if let Some(has_part) = map.get("hasPart") {
                match has_part {
                    serde_json::Value::Object(part) => {
                        if !json_ld_is_excluded_type(part)
                            && json_ld_is_paid_flag(part.get("isAccessibleForFree"))
                        {
                            *is_paid = true;
                        }
                    }
                    serde_json::Value::Array(parts) => {
                        for part in parts.iter().take(16) {
                            if let Some(part_obj) = part.as_object() {
                                if !json_ld_is_excluded_type(part_obj)
                                    && json_ld_is_paid_flag(part_obj.get("isAccessibleForFree"))
                                {
                                    *is_paid = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(raw_date) = map.get("datePublished").and_then(serde_json::Value::as_str) {
                if let Some(parsed) = normalize_meta_date(raw_date) {
                    if date.is_none()
                        || (is_iso_ymd(&parsed) && !date.as_deref().is_some_and(is_iso_ymd))
                    {
                        *date = Some(parsed);
                    }
                }
            }
            if let Some(author_val) = map.get("author").or_else(|| map.get("creator")) {
                let (p, o) = extract_json_ld_authors(author_val);
                if person_author.is_none() {
                    *person_author = p;
                }
                if fallback_author.is_none() {
                    *fallback_author = o;
                }
            }
        }
        _ => {}
    }
}

#[derive(Default)]
pub(in crate::extract) struct RenderHints {
    pub(in crate::extract) source_tables: super::table_trace::SourceTables,
    pub(in crate::extract) math_only_nodes: HashSet<NodeId>,
    pub(in crate::extract) formulas: HashMap<NodeId, String>,
    /// The document loads MathJax or KaTeX, so raw TeX between math delimiters
    /// in text nodes is source the page would typeset, not prose.
    pub(in crate::extract) tex_typesetter: bool,
    pub(super) cells: HashSet<NodeId>,
    pub(super) empty_cells: HashSet<NodeId>,
    pub(super) comparison_cells: HashSet<NodeId>,
    /// The label of the one icon a cell shows, for a cell that renders nothing.
    pub(in crate::extract) cell_icon_labels: HashMap<NodeId, String>,
}

pub(in crate::extract) fn labelled_grid_rows(node: NodeRef<'_>) -> Option<Vec<Vec<NodeRef<'_>>>> {
    let mut rows: Vec<Vec<_>> = Vec::new();
    let mut columns = Vec::new();
    for cell in node.children() {
        if matches!(cell.value(), Node::Text(t) if !t.trim().is_empty()) {
            return None;
        }
        let Some(el) = cell.value().as_element() else {
            continue;
        };
        if el.attr("aria-hidden") == Some("true") && el.attr("data-grid-cell").is_none() {
            continue;
        }
        el.attr("data-grid-cell")?;
        if !is_short_grid_cell(cell) {
            return None;
        }
        if let Some(label) = grid_column(el) {
            let index = rows.last()?.len() - 1;
            if index >= 7
                || label.is_empty()
                || label.len() > 48
                || !label
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -_.".contains(c))
            {
                return None;
            }
            if rows.len() == 1 {
                if columns.contains(&label) {
                    return None;
                }
                columns.push(label);
            } else if columns.get(index) != Some(&label) {
                return None;
            }
            rows.last_mut()?.push(cell);
        } else {
            collapsed_node_text(cell)?;
            rows.push(vec![cell]);
        }
    }
    let plan_row = rows.first().is_some_and(|row| {
        row.iter()
            .skip(1)
            .all(|n| matches!(n.value(),Node::Element(e) if e.attr("data-plan").is_some()))
    });
    ((rows.len() >= 2 || plan_row)
        && columns.len() >= 2
        && rows.iter().all(|row| row.len() == columns.len() + 1))
    .then_some(rows)
}

fn is_short_grid_cell(cell: NodeRef<'_>) -> bool {
    !cell
        .descendants()
        .filter_map(|n| n.value().as_element())
        .any(|e| {
            e.attr("data-grid").is_some()
                || is_heading_tag(e.name())
                || is_table_root(e)
                || matches!(e.name(), "ul" | "ol" | "dl")
                || has_role_token(e, &["heading", "list"])
        })
        && collapsed_node_text(cell).is_none_or(|t| t.len() <= 200)
}

#[derive(PartialEq)]
struct ResponsiveCell {
    text: String,
    header: bool,
}

// Compare plain responsive tables only. Stop on nested tables, controls,
// links or icons whose semantics would be lost in a text comparison.
fn responsive_rows<'a>(
    table: NodeRef<'a>,
    wide: bool,
) -> Option<(TableRows<'a>, Vec<Vec<ResponsiveCell>>)> {
    for n in table.descendants() {
        if let Node::Element(e) = n.value() {
            if [
                "id",
                "aria-controls",
                "aria-expanded",
                "aria-label",
                "aria-labelledby",
                "summary",
                "title",
                "role",
                "scope",
                "headers",
            ]
            .iter()
            .any(|attr| e.attr(attr).is_some())
            {
                return None;
            }
            if is_element_hidden_or_inert(e) {
                return None;
            }
            if n.id() != table.id()
                && !(wide && e.name() == "a")
                && !matches!(
                    e.name(),
                    "thead"
                        | "tbody"
                        | "div"
                        | "tfoot"
                        | "tr"
                        | "td"
                        | "th"
                        | "span"
                        | "br"
                        | "strong"
                        | "b"
                        | "small"
                )
            {
                return None;
            }
        }
    }
    let table = table_rows(table)?;
    if table.has_spans || table.caption_node.is_some() {
        return None;
    }
    let rows = table
        .rows
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .map(|c| {
                    let mut text = String::new();
                    for n in c.node.descendants() {
                        match n.value() {
                            Node::Text(t) => text.push_str(t),
                            Node::Element(e) if e.name() == "br" => text.push('\n'),
                            _ => {}
                        }
                    }
                    ResponsiveCell {
                        text: text.trim().to_owned(),
                        header: c.is_th,
                    }
                })
                .collect()
        })
        .collect();
    Some((table, rows))
}

// Mobile tables often repeat the column name next to each value. Match
// every pair in row-major order, retaining any missing corner heading.
enum HeaderEdit {
    Move(NodeId, NodeId),
    Append(NodeId, String),
}
fn responsive_clone(desktop: NodeRef<'_>, mobile: NodeRef<'_>) -> Option<Vec<HeaderEdit>> {
    let (targets, wide) = responsive_rows(desktop, true)?;
    let (mobile_rows, narrow) = responsive_rows(mobile, false)?;
    if wide == narrow {
        return Some(Vec::new());
    }
    let (header, rows) = wide.split_first()?;
    let width = header.len();
    // Some matrices put a shared note immediately before the first record.
    let (note, rows) = match rows.split_first()? {
        (note, rest) if note.len() == 1 && !note[0].header => (Some(&note[0].text), rest),
        _ => (None, rows),
    };
    if width < 2 || rows.is_empty() || rows.len().checked_mul(width)? != narrow.len() {
        return None;
    }
    let corner = header[0].text.is_empty();
    let mut moves = Vec::new();
    for (index, (row, pairs)) in rows.iter().zip(narrow.chunks_exact(width)).enumerate() {
        if row.len() != width {
            return None;
        }
        for (i, pair) in pairs.iter().enumerate() {
            let [key, value] = pair.as_slice() else {
                return None;
            };
            let missing = i == 0 && corner;
            if !key.header || value.header || row[i].header || !header[i].header {
                return None;
            }
            if index > 1 && key != &narrow[width + i][0] {
                return None;
            }
            let expected = if missing { &narrow[0][0] } else { &header[i] };
            if key != expected {
                // A repeated alternate label is still information. Carry it
                // into the wide heading only when all remaining records agree.
                if index == 0 || rows.len() < 3 || key.text.is_empty() || missing || note.is_none()
                {
                    return None;
                }
                if index == 1 {
                    let target = targets.rows[0].cells[i].node.id();
                    let suffix = key
                        .text
                        .strip_prefix(&expected.text)
                        .filter(|s| s.starts_with(" ("))
                        .map_or_else(|| format!(" / {}", key.text), str::to_owned);
                    moves.push(HeaderEdit::Append(target, suffix));
                }
            }
            if index == 0
                && i == 0
                && note.is_some_and(|text| {
                    value.text.strip_prefix(&row[i].text) == Some(text.as_str())
                })
            {
                continue;
            }
            // A desktop row label may include a second descriptive line.
            if value != &row[i]
                && !(missing
                    && !value.text.is_empty()
                    && row[i]
                        .text
                        .strip_prefix(&value.text)
                        .is_some_and(|s| s.starts_with('\n')))
            {
                return None;
            }
        }
    }
    if corner {
        let target = targets.rows[0].cells[0].node.id();
        let source = mobile_rows.rows[0].cells[0].node;
        moves.extend(source.children().map(|n| HeaderEdit::Move(target, n.id())));
    }
    Some(moves)
}

fn complementary(mobile: &Element, desktop: &Element) -> bool {
    !has_class_token(mobile, "hidden")
        && has_class_token(desktop, "hidden")
        && !is_element_hidden_or_inert(desktop)
        && desktop
            .classes()
            .filter_map(|c| c.split_once(':'))
            .any(|(bp, display)| {
                matches!(bp, "xs" | "sm" | "md" | "lg" | "xl" | "2xl")
                    && matches!(
                        display,
                        "block"
                            | "table"
                            | "flex"
                            | "grid"
                            | "inline"
                            | "inline-block"
                            | "inline-flex"
                            | "contents"
                    )
                    && has_class_token(mobile, &format!("{bp}:hidden"))
            })
}

// A narrow comparison may show a single plan from a grouped matrix.
// Require the same named section, column and every label/value pair.
fn projected_column(
    rows: &[RawRow<'_>],
    column: usize,
    mobile: NodeRef<'_>,
    plan: &str,
) -> Option<()> {
    let mut rows = rows.iter();
    let heading = rows.next()?;
    if mobile
        .value()
        .as_element()?
        .attrs()
        .any(|(key, _)| !matches!(key, "id" | "class"))
        || mobile.elements().skip(1).any(|(_, e)| {
            e.attr("id").is_some()
                || e.attr("role").is_some()
                || e.attr("aria-controls").is_some()
                || e.attr("aria-label").is_some()
                || e.attr("title").is_some()
                || (e.name() == "svg" && e.attr("aria-hidden") != Some("true"))
                || !matches!(
                    e.name(),
                    "caption"
                        | "thead"
                        | "tbody"
                        | "tr"
                        | "th"
                        | "td"
                        | "span"
                        | "div"
                        | "p"
                        | "br"
                        | "svg"
                        | "path"
                        | "circle"
                        | "rect"
                )
        })
    {
        return None;
    }
    let narrow = table_rows(mobile)?;
    let caption = collapsed_node_text(narrow.caption_node?)?;
    if narrow.has_spans || narrow.rows.len() < 2 {
        return None;
    }
    if collapsed_node_text(heading.cells.first()?.node)? != caption {
        return None;
    }
    let (header, body) = narrow.rows.split_first()?;
    if !header.from_thead
        || !header.cells.iter().all(|c| {
            c.is_th
                && c.node
                    .value()
                    .as_element()
                    .is_some_and(is_element_hidden_or_inert)
        })
    {
        return None;
    }
    for row in body {
        let [key, value] = row.cells.as_slice() else {
            return None;
        };
        let other = rows.next()?;
        let label = collapsed_node_text(key.node)?;
        let name = other.cells.first()?.node;
        if !key.is_th
            || value.is_th
            || !(collapsed_node_text(name).as_ref() == Some(&label)
                || name
                    .child_elements()
                    .any(|n| collapsed_node_text(n).as_ref() == Some(&label)))
        {
            return None;
        }
        let expected = collapsed_node_text(other.cells.get(column)?.node)?;
        let actual = collapsed_node_text(value.node)?;
        if actual != expected && !actual.eq_ignore_ascii_case(&format!("{expected} {plan}")) {
            return None;
        }
    }
    Some(())
}

// Index the wide table once, even with many narrow section tables.
fn projected_tables(wide: NodeRef<'_>, mobile: NodeRef<'_>, plan: &str) -> Vec<NodeId> {
    let Some(matrix) = table_rows(wide) else {
        return Vec::new();
    };
    let Some(column) = matrix.rows[0]
        .cells
        .iter()
        .position(|c| {
            c.node.elements().any(|(n, e)| {
                is_heading_tag(e.name()) && collapsed_node_text(n).as_deref() == Some(plan)
            })
        })
        .filter(|&i| i != 0)
    else {
        return Vec::new();
    };
    let mut sections = HashMap::new();
    for (index, row) in matrix.rows.iter().enumerate() {
        if let Some(id) = row
            .cells
            .first()
            .and_then(|c| c.node.parent())
            .and_then(|n| n.value().as_element())
            .and_then(|e| e.attr("id"))
            .and_then(|s| s.strip_suffix("-desktop"))
        {
            sections.insert(id, index);
        }
    }
    mobile
        .child_elements()
        .filter_map(|table| {
            let el = table.value().as_element()?;
            if el.name() != "table" {
                return None;
            }
            let id = el.attr("id")?.strip_suffix("-mobile")?;
            let index = *sections.get(id)?;
            projected_column(&matrix.rows[index..], column, table, plan)?;
            Some(table.id())
        })
        .collect()
}

fn single_table(node: NodeRef<'_>) -> Option<NodeRef<'_>> {
    if node.value().as_element()?.name() == "table" {
        return Some(node);
    }
    if direct_text(node)
        || node
            .value()
            .as_element()?
            .attrs()
            .any(|(name, _)| name != "class")
    {
        return None;
    }
    let mut children = node.child_elements();
    let first = children.next()?;
    (children.next().is_none() && first.value().as_element()?.name() == "table").then_some(first)
}

#[derive(PartialEq)]
enum GridRun<'a> {
    Text(&'a str),
    Link(&'a str, String),
    EndItem,
    IconButton,
    Vector(&'a str),
    Attribute(&'a str, &'a str),
}

// Compare complete runs, including link destinations, in reading order.
// Never discard a mobile control, named anchor or rescued panel.
fn grid_runs<'a>(node: NodeRef<'a>, rescued: &HashSet<NodeId>) -> Option<Vec<GridRun<'a>>> {
    comparison_runs(node, rescued, false)
}

fn comparison_runs<'a>(
    node: NodeRef<'a>,
    rescued: &HashSet<NodeId>,
    projection: bool,
) -> Option<Vec<GridRun<'a>>> {
    let mut runs = Vec::new();
    let inline = |n: NodeRef<'_>| {
        n.value()
            .as_element()
            .is_some_and(|e| matches!(e.name(), "span" | "strong" | "em" | "b" | "a"))
    };
    let mut stack = vec![(node, false)];
    while let Some((n, exit)) = stack.pop() {
        let block = n.value().as_element().is_some_and(|e| {
            matches!(e.name(), "div" | "section" | "p" | "li" | "ul") || is_heading_tag(e.name())
        });
        if block && !runs.is_empty() && !matches!(runs.last(), Some(GridRun::EndItem)) {
            runs.push(GridRun::EndItem);
        }
        if exit {
            continue;
        }
        if block {
            stack.push((n, true));
        }
        stack.extend(n.children().rev().map(|c| (c, false)));
        if rescued.contains(&n.id()) {
            return None;
        }
        match n.value() {
            Node::Text(t) if !t.trim().is_empty() => runs.push(GridRun::Text(t)),
            Node::Text(_)
                if n.prev_sibling().is_some_and(inline) && n.next_sibling().is_some_and(inline) =>
            {
                runs.push(GridRun::Text(" "))
            }
            Node::Element(e)
                if matches!(e.name(), "svg" | "rect" | "path")
                    && e.attrs().all(|(k, _)| {
                        matches!(
                            k,
                            "class"
                                | "x"
                                | "y"
                                | "width"
                                | "height"
                                | "fill"
                                | "xmlns"
                                | "viewBox"
                                | "stroke"
                                | "stroke-width"
                                | "d"
                        )
                    }) =>
            {
                // Compare vector markup verbatim, without assigning meaning to icons.
                runs.push(GridRun::Vector(e.name()));
                runs.extend(e.attrs().map(|(k, v)| GridRun::Attribute(k, v)));
            }
            Node::Element(e) => {
                // Only a corresponding, unlabelled SVG-only button may repeat
                // in a projected key. Keep named or stateful actions intact.
                if projection
                    && e.name() == "button"
                    && e.attr("type") == Some("button")
                    && e.attr("data-state") == Some("closed")
                    && e.attrs()
                        .all(|(k, _)| matches!(k, "class" | "type" | "data-state"))
                    && n.child_elements().count() == 1
                    && n.child_elements().next()?.value().as_element()?.name() == "svg"
                    && !direct_text(n)
                {
                    runs.push(GridRun::IconButton);
                    continue;
                }
                if is_element_hidden_or_inert(e)
                    || !matches!(
                        e.name(),
                        "div"
                            | "section"
                            | "p"
                            | "span"
                            | "strong"
                            | "em"
                            | "b"
                            | "ul"
                            | "li"
                            | "a"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                    )
                    || e.attrs()
                        .any(|(k, _)| !matches!(k, "class" | "style" | "href" | "target" | "rel"))
                {
                    return None;
                }
                if e.name() == "a" {
                    runs.push(GridRun::Link(
                        e.attr("href")?,
                        collapsed_node_text(n).unwrap_or_default(),
                    ));
                }
            }
            _ => {}
        }
    }
    Some(runs)
}

fn grid_clone(wide: NodeRef<'_>, narrow: NodeRef<'_>, rescued: &HashSet<NodeId>) -> bool {
    let Some(mobile) = grid_runs(narrow, rescued).filter(|v| v.len() >= 2) else {
        return false;
    };
    let Some(desktop) = grid_runs(wide, rescued) else {
        return false;
    };
    if desktop.starts_with(&mobile)
        && mobile
            .iter()
            .filter(|run| matches!(run, GridRun::Text(_)))
            .count()
            >= 2
    {
        return true;
    }
    // A desktop grid may be row-major (names, descriptions, links)
    // while the mobile cards are column-major. Require every column to
    // agree, with no skipped or reordered values within a card.
    let mut wrapper = narrow;
    while let Some(child) = wrapper.child_elements().next() {
        if wrapper.child_elements().nth(1).is_some() {
            break;
        }
        wrapper = child;
    }
    let cards: Vec<_> = wrapper
        .child_elements()
        .filter_map(|n| grid_runs(n, rescued))
        .collect();
    if cards.len() < 2
        || cards.iter().any(|c| c.len() < 2)
        || !cards.iter().flatten().eq(mobile.iter())
    {
        return false;
    }
    let mut offsets = vec![0; cards.len()];
    let mut remaining = mobile.len();
    for (i, cell) in wide
        .child_elements()
        .filter_map(|n| grid_runs(n, rescued))
        .filter(|c| !c.is_empty())
        .enumerate()
    {
        let col = i % cards.len();
        if !cards[col][offsets[col]..].starts_with(&cell) {
            return false;
        }
        offsets[col] += cell.len();
        remaining -= cell.len();
        if col + 1 == cards.len() && remaining == 0 {
            return true;
        }
    }
    false
}

// Compare each named section of a mobile two-cell projection with the
// corresponding desktop grid. Keep selectors and interactive rows in place.
fn projected_grid_rows(
    wide: NodeRef<'_>,
    narrow: NodeRef<'_>,
    rescued: &HashSet<NodeId>,
    preserved: &mut HashSet<NodeId>,
) -> Vec<NodeId> {
    let section = |n: NodeRef<'_>| {
        let first = n.child_elements().next()?;
        let (heading, _) = first.elements().find(|(_, e)| is_heading_tag(e.name()))?;
        collapsed_node_text(heading)
    };
    // A single-select defaults to its first option. Never infer the plan
    // from values, which may be identical for several tiers.
    let selectors: Vec<_> = narrow
        .elements()
        .filter(|(_, e)| e.name() == "select")
        .collect();
    preserved.extend(selectors.iter().map(|(n, _)| n.id()));
    let &[(select, el)] = selectors.as_slice() else {
        return Vec::new();
    };
    if el.attr("multiple").is_some() {
        return Vec::new();
    }
    let options: Vec<_> = select
        .elements()
        .filter(|(_, e)| e.name() == "option")
        .collect();
    let mut selected = options.iter().filter(|(_, e)| e.attr("selected").is_some());
    let Some(&(option, _)) = selected
        .next()
        .or_else(|| options.iter().find(|(_, e)| e.attr("disabled").is_none()))
    else {
        return Vec::new();
    };
    if selected.next().is_some()
        || is_element_hidden_or_inert(el)
        || option.child_elements().next().is_some()
    {
        return Vec::new();
    }
    let Some(plan) = extract_bounded_visible_text(option, 256).filter(|p| p.len() < 256) else {
        return Vec::new();
    };
    let span = |n: NodeRef<'_>| {
        n.value()
            .as_element()?
            .classes()
            .find_map(|c| c.strip_prefix("col-span-")?.parse::<usize>().ok())
    };
    let mut headings = wide
        .child_elements()
        .take_while(|n| {
            section(*n).is_none() || n.child_elements().all(|c| c.child_elements().count() <= 1)
        })
        .filter_map(|n| {
            let cells: Vec<_> = n.child_elements().collect();
            let mut indices = cells
                .iter()
                .enumerate()
                .filter(|(_, c)| collapsed_node_text(**c).as_ref() == Some(&plan));
            let (index, _) = indices.next()?;
            let total_span = cells
                .iter()
                .try_fold(0usize, |sum, cell| sum.checked_add(span(*cell)?));
            Some((index, cells.len(), indices.next().is_some(), total_span, n))
        });
    let Some((index, count, false, total_span, header_row)) = headings.next() else {
        return Vec::new();
    };
    if headings.next().is_some() || count < 2 {
        return Vec::new();
    }
    let mut sections = HashMap::new();
    for block in wide.child_elements() {
        if let Some(label) = section(block) {
            let rows: Vec<_> = block.child_elements().skip(1).collect();

            let width = rows
                .iter()
                .map(|row| row.child_elements().count())
                .max()
                .unwrap_or_default();
            // Header rows sometimes include a leading feature-name cell.
            if width < 3 || (width != count && width != count + 1) {
                continue;
            }
            let col = index + width - count;
            if col == 0 {
                continue;
            }
            let projected = rows
                .iter()
                .map(|row| {
                    let cells: Vec<_> = row.child_elements().collect();
                    let value = if cells.len() == width {
                        cells[col]
                    } else if cells.len() == 2
                        && width == count + 1
                        && total_span.is_some()
                        && span(cells[1]) == total_span
                    {
                        cells[1]
                    } else {
                        return None;
                    };
                    let key = comparison_runs(cells[0], rescued, true)?;
                    let value = grid_runs(value, rescued)?;
                    (!key.is_empty() && !value.is_empty()).then_some((key, value))
                })
                .collect::<Option<Vec<_>>>();
            let header = block
                .child_elements()
                .next()
                .and_then(|n| grid_runs(n, rescued));
            sections
                .entry(label)
                .and_modify(|slot| *slot = None)
                .or_insert(header.zip(projected));
        }
    }
    let mut clones = Vec::new();
    for block in narrow
        .child_elements()
        .flat_map(|n| std::iter::once(n).chain(n.child_elements()))
    {
        let Some((header, desktop)) =
            section(block).and_then(|label| sections.get(&label)?.as_ref())
        else {
            continue;
        };
        let mut children = block.child_elements();
        if desktop.len() < 2
            || children.next().and_then(|n| grid_runs(n, rescued)).as_ref() != Some(header)
            || direct_text(block)
            || comparison_runs(block, rescued, true).is_none()
        {
            continue;
        }
        let mobile: Vec<_> = children.collect();
        if mobile.len() == desktop.len()
            && mobile.iter().zip(desktop).all(|(row, (key, value))| {
                let cells: Vec<_> = row.child_elements().collect();
                cells.len() == 2
                    && !direct_text(*row)
                    && comparison_runs(cells[0], rescued, true).as_ref() == Some(key)
                    && grid_runs(cells[1], rescued).as_ref() == Some(value)
            })
        {
            clones.push(block.id())
        }
    }
    // Only the picker and its associated label are redundant. Adjacent
    // calls to action, links and unrelated controls remain independent.
    let header_names: Vec<_> = header_row
        .child_elements()
        .filter_map(collapsed_node_text)
        .collect();
    let cloned: HashSet<_> = clones.iter().copied().collect();
    let labels: Vec<_> = narrow
        .elements()
        .filter(|(_, e)| {
            e.name() == "label" && e.attr("for").is_some() && e.attr("for") == el.attr("id")
        })
        .collect();
    if let [(label, _)] = labels.as_slice() {
        if !cloned.is_empty()
            && cloned.len() == sections.len()
            && header_names.len() == options.len()
            && header_names.len() >= 2
            && header_names.iter().collect::<HashSet<_>>().len() == options.len()
            && options
                .iter()
                .zip(header_names)
                .all(|((opt, _), name)| collapsed_node_text(*opt) == Some(name))
            && label.child_elements().next().is_none()
            && !rescued.contains(&label.id())
            && collapsed_node_text(*label).is_some_and(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "select plan" | "choose plan" | "select a plan" | "choose a plan"
                )
            })
            && narrow
                .child_elements()
                .flat_map(|n| std::iter::once(n).chain(n.child_elements()))
                .filter(|n| section(*n).is_some() && n.child_elements().count() >= 2)
                .all(|n| cloned.contains(&n.id()))
        {
            preserved.remove(&select.id());
            clones.push(label.id());
        }
    }
    clones
}

pub(super) fn dedup_responsive_tables(
    doc: &mut Html,
    rescued: &HashSet<NodeId>,
    selectors: &mut Vec<NodeId>,
) {
    let mut clones = Vec::new();
    let mut preserved = HashSet::new();
    for (mobile, el) in doc.elements() {
        if !el.classes().any(|c| c.ends_with(":hidden"))
            || rescued.contains(&mobile.id())
            || is_element_hidden_or_inert(el)
        {
            continue;
        }
        for sibling in [
            mobile.prev_siblings().find(|n| n.value().is_element()),
            mobile.next_siblings().find(|n| n.value().is_element()),
        ]
        .into_iter()
        .flatten()
        {
            if sibling
                .value()
                .as_element()
                .is_none_or(is_element_hidden_or_inert)
            {
                continue;
            }
            let Some(desktop) = std::iter::once(sibling)
                .chain(sibling.child_elements())
                .find(|n| n.value().as_element().is_some_and(|d| complementary(el, d)))
            else {
                continue;
            };
            let d = desktop.value().as_element().unwrap();
            if matches!(el.name(), "div" | "section") && matches!(d.name(), "div" | "section") {
                if grid_clone(desktop, mobile, rescued) {
                    clones.push((mobile.id(), Vec::new()));
                    break;
                }
                clones.extend(
                    projected_grid_rows(desktop, mobile, rescued, &mut preserved)
                        .into_iter()
                        .map(|id| (id, Vec::new())),
                );
            }
            if matches!(el.name(), "div" | "p" | "span")
                && d.name() == el.name()
                && el.attrs().all(|(key, _)| key == "class")
                && mobile.child_elements().next().is_none()
                && desktop.child_elements().next().is_none()
                && mobile.text().eq(desktop.text())
            {
                clones.push((mobile.id(), Vec::new()));
                break;
            }
            if let (Some(wide), Some(narrow)) = (single_table(desktop), single_table(mobile)) {
                if rescued.contains(&narrow.id()) {
                    continue;
                }
                if let Some(moves) = responsive_clone(wide, narrow) {
                    clones.push((narrow.id(), moves));
                    break;
                }
            } else if let Some(plan) = mobile
                .descendants()
                .find(|n| {
                    n.value()
                        .as_element()
                        .is_some_and(|e| is_heading_tag(e.name()))
                })
                .and_then(collapsed_node_text)
            {
                let Some(wide) = desktop
                    .child_elements()
                    .find(|n| matches!(n.value(),Node::Element(e) if e.name()=="table"))
                else {
                    continue;
                };
                for id in projected_tables(wide, mobile, &plan) {
                    if !rescued.contains(&id) {
                        clones.push((id, Vec::new()));
                    }
                }
            }
        }
    }
    selectors.retain(|id| !preserved.contains(id));
    for (id, moves) in clones {
        for edit in moves {
            match edit {
                HeaderEdit::Move(parent, child) => {
                    doc.tree.get_mut(parent).unwrap().append_id(child)
                }
                HeaderEdit::Append(parent, text) => {
                    doc.tree
                        .get_mut(parent)
                        .unwrap()
                        .append(Node::Text(Text { text }));
                }
            }
        }
        doc.tree.get_mut(id).unwrap().detach();
    }
}

pub(in crate::extract) struct RawCell<'a> {
    pub(in crate::extract) node: NodeRef<'a>,
    pub(in crate::extract) is_th: bool,
    is_scope_row: bool,
    pub(in crate::extract) colspan: usize,
    pub(in crate::extract) rowspan: usize,
}

pub(in crate::extract) struct RawRow<'a> {
    pub(super) node: NodeRef<'a>,
    from_thead: bool,
    pub(in crate::extract) cells: Vec<RawCell<'a>>,
}

impl RawRow<'_> {
    pub(in crate::extract) fn column_header(&self) -> bool {
        (self.from_thead || self.cells.iter().all(|c| c.is_th))
            && !self.cells.iter().any(|c| c.is_scope_row)
    }
}

pub(in crate::extract) struct TableRows<'a> {
    pub(super) node: NodeRef<'a>,
    pub(super) invalid_row: bool,
    pub(in crate::extract) rows: Vec<RawRow<'a>>,
    pub(in crate::extract) caption_node: Option<NodeRef<'a>>,
    pub(in crate::extract) has_any_th: bool,
    pub(in crate::extract) has_any_thead: bool,
    pub(in crate::extract) has_spans: bool,
}

fn direct_text(node: NodeRef<'_>) -> bool {
    node.children()
        .any(|n| matches!(n.value(),Node::Text(t) if !t.trim().is_empty()))
}

// Flatten only structural wrappers. Unexpected text, nested grids, and
// non-cell controls must fall back to ordinary rendering without data loss.
fn table_children(parent: NodeRef<'_>, aria: bool, cells: bool) -> Option<Vec<NodeRef<'_>>> {
    if !aria {
        return Some(parent.children().collect());
    }
    let mut result = Vec::new();
    let mut stack: Vec<_> = parent.children().rev().collect();
    while let Some(child) = stack.pop() {
        let Some(el) = child.value().as_element() else {
            continue;
        };
        if el.attr("aria-hidden") == Some("true") {
            continue;
        }
        // A short section label between comparison rows spans the grid.
        let section = !cells
            && el.name() == "div"
            && el.attr("role").is_none()
            && child
                .children()
                .any(|n| matches!(n.value(),Node::Element(e) if e.name()=="span"))
            && child
                .children()
                .filter_map(|n| n.value().as_element())
                .all(|e| matches!(e.name(), "span" | "a"))
            && is_short_grid_cell(child);
        if section || (cells && is_table_cell(el)) || (!cells && has_role_token(el, &["row"])) {
            result.push(child);
        } else if ((!cells && has_role_token(el, &["rowgroup"]))
            || (el.name() == "div"
                && (el.attr("role").is_none() || has_role_token(el, &["none", "presentation"]))))
            && !direct_text(child)
            && !is_element_hidden_or_inert(el)
        {
            stack.extend(child.children().rev());
        } else {
            return None;
        }
    }
    Some(result)
}

pub(in crate::extract) fn table_rows<'a>(table: NodeRef<'a>) -> Option<TableRows<'a>> {
    let mut caption_node: Option<NodeRef<'a>> = None;
    let mut rows: Vec<RawRow<'a>> = Vec::new();
    let mut has_any_th = false;
    let mut has_any_thead = false;
    let mut has_spans = false;

    let aria = table.value().as_element()?.name() != "table";
    if aria && direct_text(table) {
        return None;
    }
    let mut invalid_row = false;
    let mut push_tr = |tr: NodeRef<'a>, from_thead: bool| {
        if aria
            && tr
                .value()
                .as_element()
                .is_some_and(|e| e.attr("role").is_none())
        {
            rows.push(RawRow {
                node: tr,
                from_thead: false,
                cells: vec![RawCell {
                    node: tr,
                    is_th: false,
                    is_scope_row: false,
                    colspan: 1,
                    rowspan: 1,
                }],
            });
            return;
        }
        let mut cells = Vec::new();
        if aria
            && (direct_text(tr)
                || tr
                    .value()
                    .as_element()
                    .is_some_and(|e| e.attr("aria-colindex").is_some_and(|i| i.trim() != "1")))
        {
            invalid_row = true;
        }
        let Some(children) = table_children(tr, aria, true) else {
            invalid_row = true;
            return;
        };
        for cell in children {
            if let Node::Element(cel) = cell.value() {
                if matches!(cel.name(), "th" | "td") || (aria && is_table_cell(cel)) {
                    if aria
                        && (cel.attr("aria-colspan").is_some()
                            || cel.attr("aria-rowspan").is_some()
                            || cel.attr("aria-colindex").is_some_and(|i| {
                                i.trim().parse::<usize>().ok() != Some(cells.len() + 1)
                            }))
                    {
                        invalid_row = true;
                    }
                    let is_th =
                        cel.name() == "th" || (aria && has_role_token(cel, &["columnheader"]));
                    let is_scope_row = cel.attr("scope").is_some_and(|s| {
                        matches!(s.trim().to_ascii_lowercase().as_str(), "row" | "rowgroup")
                    });
                    let colspan = parse_table_span_attr(cel, "colspan");
                    let rowspan = parse_table_span_attr(cel, "rowspan");
                    has_any_th |= is_th;
                    has_spans |= colspan > 1 || rowspan > 1;
                    cells.push(RawCell {
                        node: cell,
                        is_th,
                        is_scope_row,
                        colspan,
                        rowspan,
                    });
                } else if aria {
                    invalid_row = true;
                }
            }
        }
        if cells.is_empty() {
            invalid_row = true;
        } else {
            rows.push(RawRow {
                node: tr,
                from_thead,
                cells,
            });
        }
    };

    for child in table_children(table, aria, false)? {
        let Node::Element(el) = child.value() else {
            continue;
        };
        if aria {
            push_tr(child, false);
            continue;
        }
        match el.name() {
            "caption" if caption_node.is_none() => caption_node = Some(child),
            "thead" => {
                has_any_thead = true;
                for tr in child.children() {
                    if matches!(tr.value(), Node::Element(e) if e.name() == "tr") {
                        push_tr(tr, true);
                    }
                }
            }
            "tbody" | "tfoot" => {
                for tr in child.children() {
                    if matches!(tr.value(), Node::Element(e) if e.name() == "tr") {
                        push_tr(tr, false);
                    }
                }
            }
            "tr" => push_tr(child, false),
            _ => {}
        }
    }

    if rows.is_empty() {
        return None;
    }

    if aria {
        // Responsive comparison tables duplicate the header as a plan picker.
        if rows[0].cells.len() > 1
            && rows[0].cells.iter().any(|c| c.is_th)
            && rows.get(1).is_some_and(|row| {
                row.cells.len() == 1
                    && collapsed_node_text(row.cells[0].node).is_some_and(|label| {
                        rows[0]
                            .cells
                            .iter()
                            .any(|header| collapsed_node_text(header.node).as_ref() == Some(&label))
                    })
                    && row.cells[0].node.descendants().any(|n| {
                        n.value()
                            .as_element()
                            .is_some_and(|el| has_role_token(el, &["combobox"]))
                    })
            })
        {
            rows.remove(1);
        }
        let cols = rows[0].cells.len();
        if rows[0].cells.iter().skip(1).all(|c| c.is_th) {
            rows[0].from_thead = true;
        }
        for row in &mut rows {
            if row.cells.len() == 1
                && (row.cells[0]
                    .node
                    .value()
                    .as_element()?
                    .attr("role")
                    .is_none()
                    || row.cells[0].node.descendants().any(|n| {
                        n.value()
                            .as_element()
                            .is_some_and(|e| has_role_token(e, &["combobox"]))
                    }))
            {
                row.cells[0].colspan = cols;
            }
        }
        if invalid_row
            || rows.len() < 2
            || !(2..=12).contains(&cols)
            || has_spans
            || rows.iter().any(|row| {
                row.cells.iter().map(|c| c.colspan).sum::<usize>() != cols
                    || row.cells.iter().any(|cell| !is_short_grid_cell(cell.node))
            })
        {
            return None;
        }
        has_any_th = true;
    }
    Some(TableRows {
        node: table,
        invalid_row,
        rows,
        caption_node,
        has_any_th,
        has_any_thead,
        has_spans,
    })
}

/// Single-pass pre-prune scan for plan-comparison cells and TeX typesetter scripts.
///
/// The boolean flag is true when the document loads MathJax or KaTeX, whose auto-render pass
/// typesets raw TeX found between `$…$`, `$$…$$`, `\(…\)` and `\[…\]` in text nodes.
pub(super) fn scan_render_hints(doc: &Html) -> (HashSet<NodeId>, bool) {
    let mut plan_ids: HashSet<&str> = HashSet::new();
    let mut tex_typesetter = false;
    let is_tex_named = |s: &str| {
        crate::contains_ascii_ci(s.as_bytes(), b"mathjax")
            || crate::contains_ascii_ci(s.as_bytes(), b"katex")
    };

    for (node, el) in doc.elements() {
        match el.name() {
            "label" => {
                if node.child_elements().next().is_none()
                    && collapsed_node_text(node).is_some_and(|s| {
                        s.split(|c: char| !c.is_alphabetic())
                            .any(|w| w.eq_ignore_ascii_case("plan"))
                    })
                {
                    if let Some(for_id) = el.attr("for") {
                        plan_ids.insert(for_id);
                    }
                }
            }
            "script"
                if !tex_typesetter
                    && (["src", "id", "type"]
                        .iter()
                        .any(|a| el.attr(a).is_some_and(is_tex_named))
                        || node.text().any(is_tex_named)) =>
            {
                tex_typesetter = true;
            }
            _ => {}
        }
    }

    let cells = if plan_ids.is_empty() {
        HashSet::new()
    } else {
        comparison_cells_for_plan_ids(doc, &plan_ids)
    };
    (cells, tex_typesetter)
}

// A responsive desktop matrix must have a header matching a plan picker.
// Inspect only direct rows and shallow header labels, even for nested grids.
fn comparison_cells_for_plan_ids(doc: &Html, plan_ids: &HashSet<&str>) -> HashSet<NodeId> {
    let pickers: HashSet<Vec<String>> = doc
        .elements()
        .filter(|(_, e)| {
            e.name() == "select" && e.attr("id").is_some_and(|id| plan_ids.contains(id))
        })
        .map(|(n, _)| {
            n.child_elements()
                .filter(|c| {
                    c.value().as_element().unwrap().name() == "option"
                        && c.child_elements().next().is_none()
                })
                .filter_map(collapsed_node_text)
                .collect::<Vec<_>>()
        })
        .filter(|names| names.len() >= 2)
        .collect();
    let mut cells = HashSet::new();
    if pickers.is_empty() {
        return cells;
    }
    for (wide, _) in doc
        .elements()
        .filter(|(_, e)| has_class_token(e, "hidden") && e.classes().any(|c| c.ends_with(":grid")))
    {
        let mut width = None;
        for block in wide.child_elements() {
            if !has_class_token(block.value().as_element().unwrap(), "grid") {
                continue;
            }
            let Some(first) = block.child_elements().next() else {
                continue;
            };
            if !std::iter::once(first)
                .chain(first.child_elements())
                .any(|h| is_heading_tag(h.value().as_element().unwrap().name()))
            {
                let names = block
                    .child_elements()
                    .map(|c| {
                        if c.child_elements()
                            .any(|n| n.child_elements().next().is_some())
                        {
                            return None;
                        }
                        collapsed_node_text(c)
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(names) = names.filter(|v| pickers.contains(v)) {
                    width = Some(names.len() + 1);
                }
                continue;
            }
            let Some(width) = width else { continue };
            let rows = block.child_elements().skip(1).filter(|row| {
                let e = row.value().as_element().unwrap();
                has_class_token(e, "grid")
                    && e.classes().any(|c| c.starts_with("grid-cols-"))
                    && row.child_elements().count() == width
            });
            cells.extend(
                rows.flat_map(|row| row.child_elements().skip(1))
                    .map(|n| n.id()),
            );
        }
    }
    cells
}

pub(super) fn register_cells(node: NodeRef<'_>, el: &Element, hints: &mut RenderHints) {
    let cells = &mut hints.cells;
    if is_table_root(el) {
        if let Some(table) = table_rows(node) {
            hints.source_tables.remember(&table);
            cells.extend(
                table
                    .rows
                    .into_iter()
                    .flat_map(|row| row.cells.into_iter().map(|cell| cell.node.id())),
            );
        }
    } else if el.attr("data-grid").is_some() && el.attr("role").is_none() {
        if let Some(rows) = labelled_grid_rows(node) {
            cells.extend(rows.into_iter().flatten().map(|n| n.id()));
        }
    }
}

#[cfg(test)]
mod pass3_tests {
    use super::*;
    use crate::extract::html_tree::Html;

    #[test]
    fn lone_cell_icon_label_excludes_hidden_svg_title_but_keeps_aria_hidden_visible_icon() {
        let html = "<html><body><table><tr>\
            <td id=\"hidden-title\"><svg aria-hidden=\"true\"><title style=\"display:none\">MASK</title></svg></td>\
            <td id=\"css-hidden\"><style>.off{display:none}</style><svg aria-hidden=\"true\"><title class=\"off\">CSSMASK</title></svg></td>\
            <td id=\"visible-title\"><svg aria-hidden=\"true\"><title>Check</title></svg></td>\
            </tr></table></body></html>";
        let doc = Html::parse_document(html);
        let sheet = StaticStylesheet::for_scope(&doc, ExtractionScope::Clean);
        let cell = |id: &str| {
            doc.elements()
                .find(|(_, el)| el.attr("id") == Some(id))
                .map(|(n, _)| n)
                .unwrap()
        };
        assert_eq!(lone_cell_icon_label(cell("hidden-title"), &sheet), None);
        assert_eq!(lone_cell_icon_label(cell("css-hidden"), &sheet), None);
        assert_eq!(
            lone_cell_icon_label(cell("visible-title"), &sheet).as_deref(),
            Some("Check")
        );
    }

    #[test]
    fn deep_nested_headerless_tables_classify_in_linear_time() {
        let depth = 120usize;
        let mut html = String::from("<html><body>");
        for _ in 0..depth {
            html.push_str("<table><tbody><tr><td>");
        }
        for _ in 0..depth {
            html.push_str("</td></tr></tbody></table>");
        }
        html.push_str("</body></html>");
        let doc = Html::parse_document(&html);
        let hints = RenderHints::default();
        let facts = TableFacts::from_root(doc.root_element(), &hints);
        let tables: Vec<_> = doc
            .elements()
            .filter(|(_, el)| el.name() == "table")
            .map(|(n, _)| n)
            .collect();
        assert_eq!(tables.len(), depth);
        for (idx, table) in tables.iter().enumerate() {
            let f = facts.get(table.id()).expect("facts for every table");
            assert!(!f.has_header);
            assert!(!f.has_content);
            assert_eq!(f.has_nested_table, idx + 1 < depth);
            assert!(is_nested_layout_table(*table, Some(&facts)));
        }
    }
}
