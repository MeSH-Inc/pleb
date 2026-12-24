use std::collections::{HashMap, HashSet};

use crate::contains_ascii_ci;
use crate::extract::html_tree::{Element, Node, NodeId, NodeRef};

use super::*;

fn is_data_uri(url: &str) -> bool {
    strip_prefix_ci(url.trim_start(), "data:").is_some()
}

fn valid_img_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !is_data_uri(trimmed)).then(|| trimmed.to_string())
}

pub(crate) fn resolve_img_src(el: &Element) -> Option<String> {
    ["data-src", "data-lazy-src", "data-original"]
        .into_iter()
        .find_map(|attr| el.attr(attr).and_then(valid_img_url))
        .or_else(|| {
            el.attr("srcset")
                .and_then(parse_best_srcset_url)
                .filter(|u| !is_data_uri(u))
        })
        .or_else(|| el.attr("src").and_then(valid_img_url))
}

pub(crate) fn resolve_picture_image(
    picture: NodeRef<'_>,
) -> Option<(String, Option<String>, Option<String>)> {
    let mut best_source: Option<String> = None;
    let mut img_src: Option<String> = None;
    let mut alt: Option<String> = None;
    let mut title: Option<String> = None;

    for child in picture.children() {
        let Node::Element(el) = child.value() else {
            continue;
        };
        match el.name() {
            "source" if best_source.is_none() => {
                best_source = el
                    .attr("srcset")
                    .and_then(parse_best_srcset_url)
                    .filter(|u| !is_data_uri(u));
            }
            "img" => {
                alt = el.attr("alt").map(str::to_string);
                title = el.attr("title").map(str::to_string);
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
    let bytes = srcset.as_bytes();
    let mut i = 0usize;
    let mut best: Option<(String, f64)> = None;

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
            best = Some((url.to_string(), score));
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
    let mut segments = collect_svg_text_segments(node, false);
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

pub(in crate::extract) fn collect_svg_text_segments(
    svg_node: NodeRef<'_>,
    standalone: bool,
) -> Vec<String> {
    const MAX_SEGMENTS: usize = 32;
    let mut segments = Vec::new();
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
                    segments.push(seg);
                    if segments.len() == MAX_SEGMENTS {
                        break;
                    }
                }
            }
        } else {
            stack.extend(child.children().rev());
        }
    }
    segments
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
        let text = collect_svg_text_segments(node,false).join(", ");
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
            "svg" if !collect_svg_text_segments(node, false).is_empty() => return None,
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
                if !collect_svg_text_segments(n, false).is_empty() {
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
                if !collect_td_math_cell(td, &mut row_math) {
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

fn collect_td_math_cell(root: NodeRef<'_>, out: &mut Vec<String>) -> bool {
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
                    let Some(tex) = find_tex_annotation(node) else {
                        return false;
                    };
                    out.push(tex);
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

pub(super) fn collect_plain_text(
    root: NodeRef<'_>,
    in_interactive: bool,
    in_math_only: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    hints: &RenderHints,
    out: &mut String,
) {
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

    let mut outer: Vec<String> = Vec::new();
    let mut table_facts: Option<TableFacts> = None;
    let mut stack = vec![Step::Enter {
        node: root,
        in_interactive,
        in_math_only,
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
                    if let Some(tex) = find_tex_annotation(node) {
                        if !out.is_empty() && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                        out.push('$');
                        out.push_str(&tex);
                        out.push('$');
                        continue;
                    }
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
                    collect_pre_code_text(node, out);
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

pub(super) fn normalize_plain_text(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed.to_string());
        }
    }

    while lines.last().is_some_and(String::is_empty) {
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
            if json_ld_is_paid_flag(map.get("isAccessibleForFree")) {
                *is_paid = true;
            }
            if let Some(has_part) = map.get("hasPart") {
                match has_part {
                    serde_json::Value::Object(part) => {
                        if json_ld_is_paid_flag(part.get("isAccessibleForFree")) {
                            *is_paid = true;
                        }
                    }
                    serde_json::Value::Array(parts) => {
                        for part in parts.iter().take(16) {
                            if let Some(part_obj) = part.as_object() {
                                if json_ld_is_paid_flag(part_obj.get("isAccessibleForFree")) {
                                    *is_paid = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if json_ld_is_excluded_type(map) {
                return;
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
