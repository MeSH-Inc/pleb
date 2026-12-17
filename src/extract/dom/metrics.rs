use std::collections::HashMap;

use crate::extract::html_tree::{Element, Html, Node, NodeId, NodeRef};

use super::*;

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeMetrics {
    pub prose_bytes: usize,
    pub link_text_bytes: usize,
    pub link_text_chars: usize,
    pub link_count: usize,
    pub code_bytes: usize,
    pub heading_count: usize,
    pub form_count: usize,
    pub has_landmark: bool,
    pub has_h1: bool,
    pub has_table_header: bool,
}

const BOILERPLATE_ATTR_PATTERNS: &[&str] = &[
    "searchmenu",
    "search-form",
    "searchbox",
    "cookie-banner",
    "cookie-consent",
    "cookie-notice",
    "cookie-modal",
    "onetrust",
    "cmp-container",
    "skip-link",
    "skip-to-content",
    "skip-main",
    "skipnav",
    "mw-jump-link",
    "mw-editsection",
    "mw-hidden-catlinks",
    "cs1-maint",
    "cs1-hidden-error",
    "mdbook-help-container",
    "wbc-editpage",
    "printfooter",
    "print-disclaimer",
    "print-only",
    "only-print",
    "d-print-block",
    "sitesub",
    "promotedlink",
    "promoted-post",
    "sponsored-post",
    "ad-slot",
    "ad-banner",
    "ad-container",
    "ad-link-bar",
    "left-sidebar",
    "right-sidebar",
    "sidebar-toc",
];

pub(super) const CODE_GUTTER_CLASSES: &[&str] = &[
    "hljs-ln",
    "hljs-ln-numbers",
    "blob-num",
    "linenos",
    "gutter",
    "highlighttable",
    "rouge-table",
];

pub(super) fn collect_doc_metrics(
    doc: &Html,
    scan: Option<&mut TextMetricsScan>,
) -> (HashMap<NodeId, NodeMetrics>, usize) {
    let mut map = HashMap::new();
    let mut visits = 0usize;
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        walk_node_metrics(root, false, false, false, &mut map, &mut visits, scan);
    }
    (map, visits)
}

pub(crate) fn is_protected_container(el: &Element) -> bool {
    is_landmark_element(el) || el.name() == "table"
}

#[derive(Default)]
struct FormLoginState {
    has_visible_password: bool,
    has_visible_login_submit: bool,
}

// Script data blocks (e.g. JSON-LD) cannot hydrate a page. Keep the raw
// script count for challenge detection, independent of this narrower signal.
fn is_javascript(el: &Element) -> bool {
    let ty = el.attr("type").unwrap_or_default().trim();
    ty.is_empty()
        || ty.eq_ignore_ascii_case("module")
        || eq_any_ci(
            ty,
            &[
                "text/javascript",
                "application/javascript",
                "text/ecmascript",
                "application/ecmascript",
                "application/x-javascript",
            ],
        )
}

#[derive(Default)]
pub(super) struct TextMetricsScan {
    pub(super) script_count: usize,
    pub(super) js_script_count: usize,
    pub(super) has_sparse_busy_content: bool,
    pub(super) unhidden_visible_text_len: usize,
    pub(super) has_password_input: bool,
    pub(super) has_visible_password_input: bool,
    pub(super) has_visible_login_form: bool,
    pub(super) spa_root_ids: Vec<NodeId>,
    form_stack: Vec<FormLoginState>,
    button_stack: Vec<String>,
}

fn is_login_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Matches `\b(log\s*in|sign\s*in|authenticate)\b` (ASCII case-insensitive).
fn matches_login_label(text: &str) -> bool {
    for (idx, _) in text.char_indices() {
        if text[..idx]
            .chars()
            .next_back()
            .is_some_and(is_login_word_char)
        {
            continue;
        }
        let rest = &text[idx..];
        let tail = if let Some(after) = strip_prefix_ci(rest, "authenticate") {
            Some(after)
        } else if let Some(after_verb) =
            strip_prefix_ci(rest, "log").or_else(|| strip_prefix_ci(rest, "sign"))
        {
            strip_prefix_ci(after_verb.trim_start(), "in")
        } else {
            None
        };
        if let Some(after) = tail {
            if !after.chars().next().is_some_and(is_login_word_char) {
                return true;
            }
        }
    }
    false
}

impl NodeMetrics {
    pub(crate) fn from_text(text: &str, bytes: usize, in_code: bool, in_link: bool) -> Self {
        let mut m = Self::default();
        if in_code {
            m.code_bytes = bytes;
        } else {
            m.prose_bytes = bytes;
            if in_link {
                m.link_text_bytes = bytes;
                m.link_text_chars = if text.is_ascii() {
                    bytes
                } else {
                    text.split_whitespace().map(|w| w.chars().count()).sum()
                };
            }
        }
        m
    }

    pub(crate) fn from_element(el: &Element, entering_link: bool) -> Self {
        let tag = el.name();
        Self {
            link_count: usize::from(entering_link),
            heading_count: usize::from(is_heading_tag(tag)),
            form_count: usize::from(tag == "form"),
            has_landmark: is_protected_container(el),
            has_h1: tag == "h1",
            has_table_header: matches!(tag, "th" | "thead"),
            ..Default::default()
        }
    }

    pub(crate) fn accumulate(&mut self, child: Self) {
        self.prose_bytes += child.prose_bytes;
        self.link_text_bytes += child.link_text_bytes;
        self.link_text_chars += child.link_text_chars;
        self.link_count += child.link_count;
        self.code_bytes += child.code_bytes;
        self.heading_count += child.heading_count;
        self.form_count += child.form_count;
        self.has_landmark |= child.has_landmark;
        self.has_h1 |= child.has_h1;
        self.has_table_header |= child.has_table_header;
    }
}

fn walk_node_metrics(
    root: NodeRef<'_>,
    in_link: bool,
    in_code: bool,
    in_hidden: bool,
    map: &mut HashMap<NodeId, NodeMetrics>,
    visits: &mut usize,
    mut scan: Option<&mut TextMetricsScan>,
) -> NodeMetrics {
    const MAX_BUTTON_TEXT_BYTES: usize = 512;

    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            in_link: bool,
            in_code: bool,
            in_hidden: bool,
            in_login_excluded: bool,
            parent_acc_idx: usize,
        },
        ExitElement {
            node_id: NodeId,
            acc_idx: usize,
            parent_acc_idx: usize,
            exits_form: bool,
            exits_button: bool,
            busy_start: Option<usize>,
        },
    }

    let mut accumulators: Vec<NodeMetrics> = vec![NodeMetrics::default()];
    let mut stack: Vec<Step<'_>> = vec![Step::Enter {
        node: root,
        in_link,
        in_code,
        in_hidden,
        in_login_excluded: in_hidden,
        parent_acc_idx: 0,
    }];

    while let Some(step) = stack.pop() {
        match step {
            Step::ExitElement {
                node_id,
                acc_idx,
                parent_acc_idx,
                exits_form,
                exits_button,
                busy_start,
            } => {
                if let Some(s) = scan.as_deref_mut() {
                    // Count only visible bytes within this container. Neither
                    // surrounding navigation nor a hidden drawer proves readiness.
                    if let Some(start) = busy_start {
                        s.has_sparse_busy_content |= s.unhidden_visible_text_len - start < 200
                            && accumulators[acc_idx].code_bytes == 0;
                    }
                    if exits_button {
                        if let Some(label) = s.button_stack.pop() {
                            if matches_login_label(&label) {
                                if let Some(form) = s.form_stack.last_mut() {
                                    form.has_visible_login_submit = true;
                                }
                            }
                        }
                    }
                    if exits_form {
                        if let Some(form) = s.form_stack.pop() {
                            if form.has_visible_password && form.has_visible_login_submit {
                                s.has_visible_login_form = true;
                            }
                        }
                    }
                }
                let acc = accumulators.pop().expect("balanced metrics accumulator");
                debug_assert_eq!(accumulators.len(), acc_idx);
                map.insert(node_id, acc);
                accumulators[parent_acc_idx].accumulate(acc);
            }
            Step::Enter {
                node,
                in_link,
                in_code,
                in_hidden,
                in_login_excluded,
                parent_acc_idx,
            } => {
                *visits += 1;
                match node.value() {
                    Node::Text(text) => {
                        let bytes: usize = text.split_whitespace().map(str::len).sum();
                        if !in_hidden {
                            if let Some(s) = scan.as_deref_mut() {
                                s.unhidden_visible_text_len += bytes;
                                if !in_login_excluded {
                                    if let Some(buf) = s.button_stack.last_mut() {
                                        if buf.len() < MAX_BUTTON_TEXT_BYTES {
                                            let rem = MAX_BUTTON_TEXT_BYTES - buf.len();
                                            let take =
                                                crate::extract::floor_char_boundary(text, rem);
                                            buf.push_str(&text[..take]);
                                        }
                                    }
                                }
                            }
                        }
                        let m = NodeMetrics::from_text(text, bytes, in_code, in_link);
                        accumulators[parent_acc_idx].accumulate(m);
                    }
                    Node::Element(el) => {
                        let tag = el.name();
                        if tag == "script" {
                            if let Some(s) = scan.as_deref_mut() {
                                s.script_count += 1;
                                s.js_script_count += usize::from(is_javascript(el));
                            }
                            continue;
                        }
                        if is_inert_tag(tag) || tag == "svg" {
                            continue;
                        }
                        let (child_in_hidden, child_in_login_excluded) = if scan.is_some() {
                            let hidden = in_hidden
                                || tag == "head"
                                || classify_element_visibility(el) != ElementVisibility::Visible;
                            let login_excluded = in_login_excluded
                                || hidden
                                || matches!(tag, "header" | "nav" | "aside" | "dialog")
                                || has_role_token(
                                    el,
                                    &["navigation", "search", "banner", "dialog"],
                                );
                            (hidden, login_excluded)
                        } else {
                            (false, false)
                        };
                        let mut exits_form = false;
                        let mut exits_button = false;
                        let mut busy_start = None;
                        if let Some(s) = scan.as_deref_mut() {
                            if tag == "input" {
                                if let Some(ty) = el.attr("type").map(str::trim) {
                                    if ty.eq_ignore_ascii_case("password") {
                                        s.has_password_input = true;
                                        if !child_in_login_excluded {
                                            s.has_visible_password_input = true;
                                            if let Some(form) = s.form_stack.last_mut() {
                                                form.has_visible_password = true;
                                            }
                                        }
                                    } else if !child_in_login_excluded
                                        && (ty.eq_ignore_ascii_case("submit")
                                            || ty.eq_ignore_ascii_case("button"))
                                    {
                                        if let Some(form) = s.form_stack.last_mut() {
                                            if el.attr("value").is_some_and(matches_login_label) {
                                                form.has_visible_login_submit = true;
                                            }
                                        }
                                    }
                                }
                            } else if tag == "form" && !child_in_login_excluded {
                                s.form_stack.push(FormLoginState::default());
                                exits_form = true;
                            } else if tag == "button"
                                && !child_in_login_excluded
                                && !s.form_stack.is_empty()
                                && el
                                    .attr("type")
                                    .is_none_or(|t| !t.trim().eq_ignore_ascii_case("reset"))
                            {
                                s.button_stack.push(String::new());
                                exits_button = true;
                            } else if tag == "br" && !child_in_login_excluded {
                                if let Some(buf) = s.button_stack.last_mut() {
                                    if !buf.is_empty()
                                        && !buf.ends_with(char::is_whitespace)
                                        && buf.len() < MAX_BUTTON_TEXT_BYTES
                                    {
                                        buf.push(' ');
                                    }
                                }
                            }
                            let spa_root = is_spa_root(el);
                            if spa_root {
                                s.spa_root_ids.push(node.id());
                            }
                            // Only a content container can hold up acquisition.
                            // Ignore controls, hidden panels and site navigation.
                            if !child_in_login_excluded
                                && el
                                    .attr("aria-busy")
                                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
                                && (spa_root
                                    || is_main_landmark(el)
                                    || matches!(tag, "table" | "tbody")
                                    || has_role_token(el, &["tabpanel", "grid", "table"]))
                            {
                                busy_start = Some(s.unhidden_visible_text_len);
                            }
                        }

                        let is_nav_control = matches!(tag, "a" | "button");
                        let entering_link = is_nav_control && !in_link;
                        let child_in_link = in_link || is_nav_control;
                        let child_in_code = in_code || matches!(tag, "pre" | "code");

                        let acc = NodeMetrics::from_element(el, entering_link);
                        let acc_idx = accumulators.len();
                        accumulators.push(acc);
                        stack.push(Step::ExitElement {
                            node_id: node.id(),
                            acc_idx,
                            parent_acc_idx,
                            exits_form,
                            exits_button,
                            busy_start,
                        });
                        let closed_details =
                            scan.is_some() && tag == "details" && el.attr("open").is_none();
                        let visible_summary_id = if closed_details && !child_in_hidden {
                            node.children()
                                .find(|c| {
                                    matches!(c.value(), Node::Element(ce) if ce.name() == "summary")
                                })
                                .map(|c| c.id())
                        } else {
                            None
                        };
                        for child in node.children().rev() {
                            let hidden_by_details =
                                closed_details && Some(child.id()) != visible_summary_id;
                            stack.push(Step::Enter {
                                node: child,
                                in_link: child_in_link,
                                in_code: child_in_code,
                                in_hidden: child_in_hidden || hidden_by_details,
                                in_login_excluded: child_in_login_excluded || hidden_by_details,
                                parent_acc_idx: acc_idx,
                            });
                        }
                    }
                    _ => {
                        for child in node.children().rev() {
                            stack.push(Step::Enter {
                                node: child,
                                in_link,
                                in_code,
                                in_hidden,
                                in_login_excluded,
                                parent_acc_idx,
                            });
                        }
                    }
                }
            }
        }
    }

    accumulators[0]
}

pub(crate) fn classify_element_visibility(el: &Element) -> ElementVisibility {
    element_visibility(el, false)
}

pub(super) fn element_visibility(el: &Element, inherit_font: bool) -> ElementVisibility {
    if is_inert_tag(el.name()) || (el.name() == "dialog" && el.attr("open").is_none()) {
        return ElementVisibility::HardExcluded;
    }

    let style_vis = el.attr("style").map(|s| style_visibility(s, inherit_font));
    if style_vis == Some(ElementVisibility::HardExcluded) {
        return ElementVisibility::HardExcluded;
    }

    let class_attr = el.attr("class");
    if class_attr.is_some_and(has_sr_only_class) {
        return ElementVisibility::HardExcluded;
    }

    if el.attr("inert").is_some()
        || el.attr("hidden").is_some()
        || el
            .attr("aria-hidden")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        || style_vis == Some(ElementVisibility::StructuralDisclosureHidden)
        || (class_attr.is_some_and(has_disclosure_hidden_class) && !warning_class(el))
        || hidden_warning(el)
    {
        return ElementVisibility::StructuralDisclosureHidden;
    }

    ElementVisibility::Visible
}

pub(crate) fn is_element_hidden_or_inert(el: &Element) -> bool {
    classify_element_visibility(el) != ElementVisibility::Visible
}

pub(crate) fn is_hidden_or_inert(node: NodeRef<'_>) -> bool {
    std::iter::once(node)
        .chain(node.ancestors())
        .any(|n| matches!(n.value(), Node::Element(el) if is_element_hidden_or_inert(el)))
}

pub(super) fn eq_any_ci(s: &str, opts: &[&str]) -> bool {
    opts.iter().any(|o| s.eq_ignore_ascii_case(o))
}

pub(super) fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

pub(super) fn parse_css_zero(val: &str) -> bool {
    let n = val
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    !n.is_empty() && n.parse::<f32>().is_ok_and(|x| x == 0.0)
}

fn is_offscreen_px(val: &str) -> bool {
    let t = val.trim().as_bytes();
    t.len() > 2
        && t[t.len() - 2..].eq_ignore_ascii_case(b"px")
        && std::str::from_utf8(&t[..t.len() - 2])
            .ok()
            .map(str::trim)
            .and_then(|s| s.parse::<f32>().ok())
            .is_some_and(|n| n <= -1000.0)
}

pub(in crate::extract) fn css_priority(value: &str) -> (&str, bool) {
    let value = value.trim();
    if let Some((v, suffix)) = value.rsplit_once('!') {
        if suffix.trim().eq_ignore_ascii_case("important") {
            return (v.trim_end(), true);
        }
    }
    (value, false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::extract) enum PanelStyle {
    Ordinary,
    Clipped,
    Collapsed,
}

// Overflow clipping alone needs an explicit owner. A zero-height accordion
// may also be associated with its only adjacent disclosure button.
pub(in crate::extract) fn panel_style(el: &Element) -> PanelStyle {
    if !matches!(el.name(), "div" | "section" | "ul" | "ol" | "p" | "span") {
        return PanelStyle::Ordinary;
    }
    let mut zero = [false; 2];
    let mut clipped = false;
    for class in el.classes() {
        match class {
            "grid-rows-[0fr]" => return PanelStyle::Collapsed,
            "h-0" => zero[0] = true,
            "max-h-0" => zero[1] = true,
            "overflow-hidden" | "overflow-y-hidden" => clipped = true,
            _ => {}
        }
    }
    let style = el.attr("style").unwrap_or_default();
    if zero_height(style, zero) {
        return PanelStyle::Collapsed;
    }
    for (prop, value) in style.split(';').filter_map(|d| d.split_once(':')) {
        if eq_any_ci(prop.trim(), &["overflow", "overflow-y"]) {
            clipped = css_priority(value).0.eq_ignore_ascii_case("hidden");
        }
    }
    if clipped {
        PanelStyle::Clipped
    } else {
        PanelStyle::Ordinary
    }
}

fn zero_height(style: &str, mut zero: [bool; 2]) -> bool {
    let mut important = [false; 2];
    for decl in style.split(';') {
        let Some((prop, raw)) = decl.split_once(':') else {
            continue;
        };
        let Some(i) = ["height", "max-height"]
            .iter()
            .position(|p| prop.trim().eq_ignore_ascii_case(p))
        else {
            continue;
        };
        let (value, priority) = css_priority(raw);
        if priority || !important[i] {
            important[i] = priority;
            zero[i] = parse_css_zero(value)
        }
    }
    zero[0] || zero[1]
}

pub(super) fn style_visibility(style: &str, inherit_font: bool) -> ElementVisibility {
    let (mut overflow_hidden, mut zero_box, mut positioned, mut offscreen) =
        (false, false, false, false);
    let mut saw_structural = false;

    for decl in style.split(';') {
        let Some((prop, raw)) = decl.split_once(':') else {
            continue;
        };
        let (prop, trimmed) = (prop.trim(), raw.trim());
        let (val, _) = css_priority(trimmed);
        let zero_clip = prop.eq_ignore_ascii_case("clip")
            && strip_prefix_ci(val, "rect(")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(|inner| {
                    let mut n = 0usize;
                    inner
                        .split(|c: char| c == ',' || c.is_ascii_whitespace())
                        .filter(|s| !s.is_empty())
                        .all(|p| {
                            n += 1;
                            parse_css_zero(p)
                        })
                        && n == 4
                });
        if ((prop.eq_ignore_ascii_case("opacity")
            || (!inherit_font && prop.eq_ignore_ascii_case("font-size")))
            && parse_css_zero(val))
            || (prop.eq_ignore_ascii_case("text-indent") && is_offscreen_px(val))
            || zero_clip
            || (prop.eq_ignore_ascii_case("clip-path")
                && ["inset(50%", "inset(100%", "circle(0"]
                    .iter()
                    .any(|p| strip_prefix_ci(val, p).is_some()))
        {
            return ElementVisibility::HardExcluded;
        }
        if (prop.eq_ignore_ascii_case("display") && val.eq_ignore_ascii_case("none"))
            || (prop.eq_ignore_ascii_case("visibility") && eq_any_ci(val, &["hidden", "collapse"]))
        {
            saw_structural = true;
        }
        overflow_hidden |= eq_any_ci(prop, &["overflow", "overflow-x", "overflow-y"])
            && val.eq_ignore_ascii_case("hidden");
        zero_box |= eq_any_ci(prop, &["width", "max-width"]) && parse_css_zero(val);

        positioned |=
            prop.eq_ignore_ascii_case("position") && eq_any_ci(val, &["absolute", "fixed"]);
        offscreen |= eq_any_ci(prop, &["left", "top"]) && is_offscreen_px(val);
    }

    if (overflow_hidden && zero_box) || (positioned && offscreen) {
        ElementVisibility::HardExcluded
    } else if saw_structural || (overflow_hidden && zero_height(style, [false; 2])) {
        ElementVisibility::StructuralDisclosureHidden
    } else {
        ElementVisibility::Visible
    }
}

/// Extract sanitized visible text within `node` up to `max_bytes`, skipping all non-visible
/// subtrees and halting traversal as soon as `max_bytes` is reached.
pub(crate) fn extract_bounded_visible_text(node: NodeRef<'_>, max_bytes: usize) -> Option<String> {
    let mut out = String::with_capacity(max_bytes.min(128));
    walk_bounded_visible_text(node, max_bytes, &mut out, |_| false);
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(super) fn walk_bounded_visible_text(
    root: NodeRef<'_>,
    max_bytes: usize,
    out: &mut String,
    skip: impl Fn(&Element) -> bool,
) {
    let mut pending_space = false;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if out.len() >= max_bytes {
            return;
        }
        match node.value() {
            Node::Text(text) => {
                for ch in text.chars() {
                    if crate::extract::is_stripped_control(ch) {
                        if matches!(ch, '\t' | '\n' | '\r') && !out.is_empty() {
                            pending_space = true;
                        }
                        continue;
                    }
                    if ch.is_whitespace() {
                        if !out.is_empty() {
                            pending_space = true;
                        }
                        continue;
                    }
                    if pending_space {
                        if out.len() + 1 > max_bytes {
                            return;
                        }
                        out.push(' ');
                        pending_space = false;
                    }
                    if out.len() + ch.len_utf8() > max_bytes {
                        return;
                    }
                    out.push(ch);
                }
            }
            Node::Element(el) => {
                if skip(el) || classify_element_visibility(el) != ElementVisibility::Visible {
                    continue;
                }
                for child in node.children().rev() {
                    stack.push(child);
                }
            }
            _ => {
                for child in node.children().rev() {
                    stack.push(child);
                }
            }
        }
    }
}

pub(crate) fn collapse_non_empty(raw: &str) -> Option<String> {
    let collapsed = collapse_inline_whitespace(raw);
    let trimmed = collapsed.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(super) fn node_raw_text(node: NodeRef<'_>) -> String {
    let mut raw = String::new();
    collect_raw_text(node, &mut raw);
    raw
}

pub(crate) fn collapsed_node_text(node: NodeRef<'_>) -> Option<String> {
    collapse_non_empty(&node_raw_text(node))
}

fn has_boilerplate_pattern(val: &str) -> bool {
    BOILERPLATE_ATTR_PATTERNS
        .iter()
        .any(|pat| contains_word_prefix_ci(val, pat))
}

pub(crate) fn has_boilerplate_pattern_attr(id: Option<&str>, class: Option<&str>) -> bool {
    id.is_some_and(has_boilerplate_pattern) || class.is_some_and(has_boilerplate_pattern)
}

pub(super) fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

pub(super) fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

pub(crate) fn has_sr_only_class(class_attr: &str) -> bool {
    class_attr.split_whitespace().any(|t| {
        t.eq_ignore_ascii_case("sr-only")
            || t.eq_ignore_ascii_case("visually-hidden")
            || t.eq_ignore_ascii_case("screen-reader-text")
    })
}

pub(crate) fn has_disclosure_hidden_class(class_attr: &str) -> bool {
    let has_tok = |target: &str| {
        class_attr
            .split_whitespace()
            .any(|t| t.eq_ignore_ascii_case(target))
    };
    let has_prefix = |prefixes: &[&str]| {
        class_attr
            .split_whitespace()
            .any(|t| prefixes.iter().any(|p| starts_with_ascii_ci(t, p)))
    };
    (has_tok("hidden") && !has_prefix(&["xs:", "sm:", "md:", "lg:", "xl:", "2xl:"]))
        || (has_tok("d-none") && !has_prefix(&["d-sm-", "d-md-", "d-lg-", "d-xl-", "d-xxl-"]))
        || (has_tok("tab-pane") && !has_tok("active") && !has_tok("show"))
        || (has_tok("is-hidden")
            && !class_attr.split_whitespace().any(|t| {
                ["is-block-", "is-flex-", "is-inline-"]
                    .iter()
                    .any(|p| starts_with_ascii_ci(t, p))
                    && ["-tablet", "-desktop", "-widescreen", "-fullhd"]
                        .iter()
                        .any(|s| ends_with_ascii_ci(t, s))
            }))
}

pub(super) fn contains_word_prefix_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    for i in 0..=limit {
        if (i == 0 || !h[i - 1].is_ascii_alphanumeric())
            && h[i].eq_ignore_ascii_case(&first)
            && h[i..i + n.len()].eq_ignore_ascii_case(n)
        {
            return true;
        }
    }
    false
}
