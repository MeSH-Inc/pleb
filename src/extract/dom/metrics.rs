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

pub(super) fn collect_doc_metrics(doc: &Html) -> (HashMap<NodeId, NodeMetrics>, usize) {
    let mut map = HashMap::new();
    let mut visits = 0usize;
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        walk_node_metrics(root, Some(&mut map), &mut visits, None);
    }
    (map, visits)
}

pub(super) fn collect_text_metrics(doc: &Html, body_id: NodeId) -> TextMetricsScan {
    let mut scan = TextMetricsScan {
        body_id: Some(body_id),
        ..Default::default()
    };
    let mut visits = 0usize;
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        walk_node_metrics(root, None, &mut visits, Some(&mut scan));
    }
    scan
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
    body_id: Option<NodeId>,
    pub(super) body_metrics: NodeMetrics,
    pub(super) has_empty_spa_root: bool,
    pub(super) script_count: usize,
    pub(super) js_script_count: usize,
    pub(super) has_sparse_busy_content: bool,
    pub(super) unhidden_visible_text_len: usize,
    pub(super) has_password_input: bool,
    pub(super) has_visible_password_input: bool,
    pub(super) has_visible_login_form: bool,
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
    mut map: Option<&mut HashMap<NodeId, NodeMetrics>>,
    visits: &mut usize,
    mut scan: Option<&mut TextMetricsScan>,
) {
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
            is_spa_root: bool,
        },
    }

    let mut accumulators: Vec<NodeMetrics> = vec![NodeMetrics::default()];
    let mut stack: Vec<Step<'_>> = vec![Step::Enter {
        node: root,
        in_link: false,
        in_code: false,
        in_hidden: false,
        in_login_excluded: false,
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
                is_spa_root,
            } => {
                let acc = accumulators.pop().expect("balanced metrics accumulator");
                debug_assert_eq!(accumulators.len(), acc_idx);
                if let Some(s) = scan.as_deref_mut() {
                    if s.body_id == Some(node_id) {
                        s.body_metrics = acc;
                    }
                    if is_spa_root && acc.prose_bytes + acc.code_bytes < 50 {
                        s.has_empty_spa_root = true;
                    }
                    // Count only visible bytes within this container. Neither
                    // surrounding navigation nor a hidden drawer proves readiness.
                    if let Some(start) = busy_start {
                        s.has_sparse_busy_content |=
                            s.unhidden_visible_text_len - start < 200 && acc.code_bytes == 0;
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
                if let Some(m) = map.as_deref_mut() {
                    m.insert(node_id, acc);
                }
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
                        let mut is_spa_root_el = false;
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
                            is_spa_root_el = is_spa_root(el);
                            // Only a content container can hold up acquisition.
                            // Ignore controls, hidden panels and site navigation.
                            if !child_in_login_excluded
                                && is_aria_busy_true(el)
                                && (is_spa_root_el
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
                            is_spa_root: is_spa_root_el,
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
}

#[inline]
fn is_aria_busy_true(el: &Element) -> bool {
    el.attr("aria-busy")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// Trimmed ASCII case-insensitive check for `aria-hidden="true"`.
#[inline]
pub(crate) fn is_aria_hidden_true(el: &Element) -> bool {
    el.attr("aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

pub(crate) fn classify_element_visibility(el: &Element) -> ElementVisibility {
    element_visibility(el, false)
}

pub(super) fn element_visibility(el: &Element, inherit_font: bool) -> ElementVisibility {
    if is_inert_tag(el.name()) || (el.name() == "dialog" && el.attr("open").is_none()) {
        return ElementVisibility::HardExcluded;
    }

    let style_vis = el
        .attr("style")
        .map(|s| style_visibility(el, s, inherit_font));
    if style_vis == Some(ElementVisibility::HardExcluded) {
        return ElementVisibility::HardExcluded;
    }

    let class_attr = el.attr("class");
    if class_attr.is_some_and(has_sr_only_class) {
        return ElementVisibility::HardExcluded;
    }

    if el.attr("inert").is_some()
        || el.attr("hidden").is_some()
        || is_aria_hidden_true(el)
        || style_vis == Some(ElementVisibility::StructuralDisclosureHidden)
        || (class_attr.is_some_and(has_disclosure_hidden_class) && !warning_class(el))
        || hidden_warning(el)
    {
        return ElementVisibility::StructuralDisclosureHidden;
    }

    ElementVisibility::Visible
}

/// Whether CSS, a hiding class or the `hidden` attribute closes the element.
/// `aria-hidden` alone only keeps it from assistive technology.
pub(crate) fn is_closed_block(el: &Element, stylesheet: &StaticStylesheet) -> bool {
    el.attr("hidden").is_some()
        || stylesheet.structurally_hides(el)
        || el.attr("style").is_some_and(|style| {
            style_visibility(el, style, false) == ElementVisibility::StructuralDisclosureHidden
        })
        || (el.attr("class").is_some_and(has_disclosure_hidden_class) && !warning_class(el))
}

/// Whether the element is off the screen: closed or cloaked by CSS, a class
/// or an attribute, or visually hidden. `aria-hidden` alone is not.
pub(super) fn hidden_from_screen(el: &Element, stylesheet: &StaticStylesheet) -> bool {
    match element_visibility(el, false) {
        ElementVisibility::HardExcluded => true,
        ElementVisibility::StructuralDisclosureHidden
            if is_closed_block(el, stylesheet)
                || el.attr("inert").is_some()
                || hidden_warning(el) =>
        {
            true
        }
        _ => stylesheet
            .classify_element(el, false)
            .is_some_and(|visibility| visibility != ElementVisibility::Visible),
    }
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

pub(super) fn style_visibility(el: &Element, style: &str, inherit_font: bool) -> ElementVisibility {
    let mut state = CssDeclState::default();
    state.apply_inline(style);
    state.visibility(inherit_font, paints_text(el))
}

/// `color` paints an element's own text. Embedded media draws none, so a
/// transparent or background-matching colour hides nothing there.
fn paints_text(el: &Element) -> bool {
    !matches!(
        el.name(),
        "img" | "picture" | "video" | "audio" | "canvas" | "iframe" | "embed" | "object"
    )
}

const MAX_STYLE_TOTAL_BYTES: usize = 128 * 1024;
const MAX_STYLE_RULES: usize = 512;
const MAX_MEDIA_NESTING: u8 = 4;
const MAX_STYLE_SELECTORS_PER_RULE: usize = 16;
const MAX_STYLE_DECL_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
struct CssColor {
    r: u8,
    g: u8,
    b: u8,
    a_milli: u16, // 0..=1000
}

impl CssColor {
    const fn rgba(r: u8, g: u8, b: u8, a_milli: u16) -> Self {
        Self { r, g, b, a_milli }
    }

    fn is_opaque(self) -> bool {
        self.a_milli >= 990
    }

    fn is_transparent(self) -> bool {
        self.a_milli <= 10
    }

    fn visually_matches(self, other: Self) -> bool {
        self.is_opaque()
            && other.is_opaque()
            && self.r.abs_diff(other.r) <= 8
            && self.g.abs_diff(other.g) <= 8
            && self.b.abs_diff(other.b) <= 8
    }
}

fn parse_css_channel(tok: &str) -> Option<u8> {
    let t = tok.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let v = pct.trim().parse::<f32>().ok()?;
        v.is_finite()
            .then(|| ((v / 100.0).clamp(0.0, 1.0) * 255.0).round() as u8)
    } else {
        let v = t.parse::<f32>().ok()?;
        v.is_finite().then(|| v.clamp(0.0, 255.0).round() as u8)
    }
}

fn parse_css_alpha(tok: &str) -> Option<u16> {
    let t = tok.trim();
    let v = if let Some(pct) = t.strip_suffix('%') {
        pct.trim().parse::<f32>().ok()? / 100.0
    } else {
        t.parse::<f32>().ok()?
    };
    v.is_finite()
        .then(|| (v.clamp(0.0, 1.0) * 1000.0).round() as u16)
}

fn parse_css_color(raw: &str) -> Option<CssColor> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        return match b.len() {
            3 => {
                let r = crate::hex_nibble(b[0])? * 17;
                let g = crate::hex_nibble(b[1])? * 17;
                let bl = crate::hex_nibble(b[2])? * 17;
                Some(CssColor::rgba(r, g, bl, 1000))
            }
            4 => {
                let r = crate::hex_nibble(b[0])? * 17;
                let g = crate::hex_nibble(b[1])? * 17;
                let bl = crate::hex_nibble(b[2])? * 17;
                let a = ((crate::hex_nibble(b[3])? * 17) as f32 / 255.0 * 1000.0).round() as u16;
                Some(CssColor::rgba(r, g, bl, a))
            }
            6 => {
                let r = crate::hex_nibble(b[0])? * 16 + crate::hex_nibble(b[1])?;
                let g = crate::hex_nibble(b[2])? * 16 + crate::hex_nibble(b[3])?;
                let bl = crate::hex_nibble(b[4])? * 16 + crate::hex_nibble(b[5])?;
                Some(CssColor::rgba(r, g, bl, 1000))
            }
            8 => {
                let r = crate::hex_nibble(b[0])? * 16 + crate::hex_nibble(b[1])?;
                let g = crate::hex_nibble(b[2])? * 16 + crate::hex_nibble(b[3])?;
                let bl = crate::hex_nibble(b[4])? * 16 + crate::hex_nibble(b[5])?;
                let a = ((crate::hex_nibble(b[6])? * 16 + crate::hex_nibble(b[7])?) as f32 / 255.0
                    * 1000.0)
                    .round() as u16;
                Some(CssColor::rgba(r, g, bl, a))
            }
            _ => None,
        };
    }
    if let Some(inner) = strip_prefix_ci(s, "rgb(")
        .or_else(|| strip_prefix_ci(s, "rgba("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let (rgb_part, slash_alpha) = match inner.split_once('/') {
            Some((l, r)) => (l, Some(r)),
            None => (inner, None),
        };
        let parts: Vec<&str> = if rgb_part.contains(',') {
            rgb_part.split(',').collect()
        } else {
            rgb_part.split_ascii_whitespace().collect()
        };
        if parts.len() < 3 || parts.len() > 4 {
            return None;
        }
        let r = parse_css_channel(parts[0])?;
        let g = parse_css_channel(parts[1])?;
        let bl = parse_css_channel(parts[2])?;
        let a = if let Some(alpha_tok) = slash_alpha.or_else(|| parts.get(3).copied()) {
            parse_css_alpha(alpha_tok)?
        } else {
            1000
        };
        return Some(CssColor::rgba(r, g, bl, a));
    }
    match s.to_ascii_lowercase().as_str() {
        "transparent" => Some(CssColor::rgba(0, 0, 0, 0)),
        "white" | "ivory" | "snow" | "ghostwhite" => Some(CssColor::rgba(255, 255, 255, 1000)),
        "whitesmoke" => Some(CssColor::rgba(245, 245, 245, 1000)),
        "black" => Some(CssColor::rgba(0, 0, 0, 1000)),
        "red" => Some(CssColor::rgba(255, 0, 0, 1000)),
        "green" => Some(CssColor::rgba(0, 128, 0, 1000)),
        "lime" => Some(CssColor::rgba(0, 255, 0, 1000)),
        "blue" => Some(CssColor::rgba(0, 0, 255, 1000)),
        "navy" => Some(CssColor::rgba(0, 0, 128, 1000)),
        "yellow" => Some(CssColor::rgba(255, 255, 0, 1000)),
        "cyan" | "aqua" => Some(CssColor::rgba(0, 255, 255, 1000)),
        "magenta" | "fuchsia" => Some(CssColor::rgba(255, 0, 255, 1000)),
        "gray" | "grey" => Some(CssColor::rgba(128, 128, 128, 1000)),
        "silver" => Some(CssColor::rgba(192, 192, 192, 1000)),
        "lightgray" | "lightgrey" => Some(CssColor::rgba(211, 211, 211, 1000)),
        "darkgray" | "darkgrey" => Some(CssColor::rgba(169, 169, 169, 1000)),
        "dimgray" | "dimgrey" => Some(CssColor::rgba(105, 105, 105, 1000)),
        "gainsboro" => Some(CssColor::rgba(220, 220, 220, 1000)),
        "maroon" => Some(CssColor::rgba(128, 0, 0, 1000)),
        "olive" => Some(CssColor::rgba(128, 128, 0, 1000)),
        "purple" => Some(CssColor::rgba(128, 0, 128, 1000)),
        "teal" => Some(CssColor::rgba(0, 128, 128, 1000)),
        "orange" => Some(CssColor::rgba(255, 165, 0, 1000)),
        "beige" => Some(CssColor::rgba(245, 245, 220, 1000)),
        "linen" => Some(CssColor::rgba(250, 240, 230, 1000)),
        "aliceblue" => Some(CssColor::rgba(240, 248, 255, 1000)),
        _ => None,
    }
}

fn parse_transform_hides(val: &str) -> bool {
    enum TransformKind {
        Scale,
        ScaleAxis,
        Matrix,
    }
    let bytes = val.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        let name = &bytes[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let args_start = i + 1;
        let mut depth = 1usize;
        i += 1;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            break;
        }
        let kind = if name.eq_ignore_ascii_case(b"scale") || name.eq_ignore_ascii_case(b"scale3d") {
            TransformKind::Scale
        } else if name.eq_ignore_ascii_case(b"scaleX") || name.eq_ignore_ascii_case(b"scaleY") {
            TransformKind::ScaleAxis
        } else if name.eq_ignore_ascii_case(b"matrix") {
            TransformKind::Matrix
        } else {
            continue;
        };
        let mut nums = bytes[args_start..i - 1]
            .split(|&b| b == b',')
            .filter_map(|part| {
                let s = std::str::from_utf8(part).ok()?.trim();
                let v = s.parse::<f32>().ok()?;
                v.is_finite().then_some(v)
            });
        match kind {
            TransformKind::Scale => {
                if nums.next().is_some_and(|x| x == 0.0) || nums.next().is_some_and(|y| y == 0.0) {
                    return true;
                }
            }
            TransformKind::ScaleAxis => {
                if nums.next().is_some_and(|v| v == 0.0) {
                    return true;
                }
            }
            TransformKind::Matrix => {
                let mut m = [0.0f32; 6];
                let mut count = 0usize;
                for v in nums {
                    if count == 6 {
                        count = 7;
                        break;
                    }
                    m[count] = v;
                    count += 1;
                }
                if count == 6 && ((m[0] == 0.0 && m[1] == 0.0) || (m[2] == 0.0 && m[3] == 0.0)) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_zero_clip_rect(val: &str) -> bool {
    strip_prefix_ci(val, "rect(")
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
        })
}

#[derive(Clone, Copy, Default)]
struct CssSlot<T> {
    value: Option<T>,
    important: bool,
}

impl<T> CssSlot<T> {
    fn set(&mut self, value: T, important: bool) {
        if important || !self.important {
            self.value = Some(value);
            self.important = important;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct CssDeclState {
    display_none: CssSlot<bool>,
    vis_hidden: CssSlot<bool>,
    opacity_zero: CssSlot<bool>,
    font_size_zero: CssSlot<bool>,
    text_indent_offscreen: CssSlot<bool>,
    clip_zero: CssSlot<bool>,
    clip_path_zero: CssSlot<bool>,
    transform_hidden: CssSlot<bool>,
    overflow_hidden: CssSlot<bool>,
    overflow_x_hidden: CssSlot<bool>,
    overflow_y_hidden: CssSlot<bool>,
    width_zero: CssSlot<bool>,
    max_width_zero: CssSlot<bool>,
    height_zero: CssSlot<bool>,
    max_height_zero: CssSlot<bool>,
    positioned: CssSlot<bool>,
    left_offscreen: CssSlot<bool>,
    top_offscreen: CssSlot<bool>,
    fg_color: CssSlot<Option<CssColor>>,
    bg_color: CssSlot<Option<CssColor>>,
    bg_clip_text: CssSlot<bool>,
}

#[derive(Clone, Copy)]
enum CssDecl {
    DisplayNone(bool),
    VisHidden(bool),
    OpacityZero(bool),
    FontSizeZero(bool),
    TextIndentOffscreen(bool),
    ClipZero(bool),
    ClipPathZero(bool),
    TransformHidden(bool),
    OverflowHidden(bool),
    OverflowXHidden(bool),
    OverflowYHidden(bool),
    WidthZero(bool),
    MaxWidthZero(bool),
    HeightZero(bool),
    MaxHeightZero(bool),
    Positioned(bool),
    LeftOffscreen(bool),
    TopOffscreen(bool),
    FgColor(Option<CssColor>),
    BgColor(Option<CssColor>),
    BgClipText(bool),
}

fn parse_css_decl(prop: &str, val: &str) -> Option<CssDecl> {
    if prop.eq_ignore_ascii_case("display") {
        Some(CssDecl::DisplayNone(val.eq_ignore_ascii_case("none")))
    } else if prop.eq_ignore_ascii_case("visibility") {
        Some(CssDecl::VisHidden(eq_any_ci(val, &["hidden", "collapse"])))
    } else if prop.eq_ignore_ascii_case("opacity") {
        Some(CssDecl::OpacityZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("font-size") {
        Some(CssDecl::FontSizeZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("text-indent") {
        Some(CssDecl::TextIndentOffscreen(is_offscreen_px(val)))
    } else if prop.eq_ignore_ascii_case("clip") {
        Some(CssDecl::ClipZero(is_zero_clip_rect(val)))
    } else if prop.eq_ignore_ascii_case("clip-path") {
        Some(CssDecl::ClipPathZero(
            ["inset(50%", "inset(100%", "circle(0"]
                .iter()
                .any(|p| strip_prefix_ci(val, p).is_some()),
        ))
    } else if prop.eq_ignore_ascii_case("transform") {
        Some(CssDecl::TransformHidden(parse_transform_hides(val)))
    } else if prop.eq_ignore_ascii_case("overflow") {
        Some(CssDecl::OverflowHidden(val.eq_ignore_ascii_case("hidden")))
    } else if prop.eq_ignore_ascii_case("overflow-x") {
        Some(CssDecl::OverflowXHidden(val.eq_ignore_ascii_case("hidden")))
    } else if prop.eq_ignore_ascii_case("overflow-y") {
        Some(CssDecl::OverflowYHidden(val.eq_ignore_ascii_case("hidden")))
    } else if prop.eq_ignore_ascii_case("width") {
        Some(CssDecl::WidthZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("max-width") {
        Some(CssDecl::MaxWidthZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("height") {
        Some(CssDecl::HeightZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("max-height") {
        Some(CssDecl::MaxHeightZero(parse_css_zero(val)))
    } else if prop.eq_ignore_ascii_case("position") {
        Some(CssDecl::Positioned(eq_any_ci(val, &["absolute", "fixed"])))
    } else if prop.eq_ignore_ascii_case("left") {
        Some(CssDecl::LeftOffscreen(is_offscreen_px(val)))
    } else if prop.eq_ignore_ascii_case("top") {
        Some(CssDecl::TopOffscreen(is_offscreen_px(val)))
    } else if prop.eq_ignore_ascii_case("color") {
        Some(CssDecl::FgColor(parse_css_color(val)))
    } else if prop.eq_ignore_ascii_case("background-color")
        || prop.eq_ignore_ascii_case("background")
    {
        // For `background`, non-solid values (gradient/image/shorthand) produce `None`,
        // resetting any previously known flat background color.
        Some(CssDecl::BgColor(parse_css_color(val)))
    } else if eq_any_ci(prop, &["background-clip", "-webkit-background-clip"]) {
        Some(CssDecl::BgClipText(val.eq_ignore_ascii_case("text")))
    } else {
        None
    }
}

impl CssDeclState {
    fn apply_parsed(&mut self, decl: CssDecl, imp: bool) {
        match decl {
            CssDecl::DisplayNone(v) => self.display_none.set(v, imp),
            CssDecl::VisHidden(v) => self.vis_hidden.set(v, imp),
            CssDecl::OpacityZero(v) => self.opacity_zero.set(v, imp),
            CssDecl::FontSizeZero(v) => self.font_size_zero.set(v, imp),
            CssDecl::TextIndentOffscreen(v) => self.text_indent_offscreen.set(v, imp),
            CssDecl::ClipZero(v) => self.clip_zero.set(v, imp),
            CssDecl::ClipPathZero(v) => self.clip_path_zero.set(v, imp),
            CssDecl::TransformHidden(v) => self.transform_hidden.set(v, imp),
            CssDecl::OverflowHidden(h) => {
                self.overflow_hidden.set(h, imp);
                self.overflow_x_hidden.set(h, imp);
                self.overflow_y_hidden.set(h, imp);
            }
            CssDecl::OverflowXHidden(v) => self.overflow_x_hidden.set(v, imp),
            CssDecl::OverflowYHidden(v) => self.overflow_y_hidden.set(v, imp),
            CssDecl::WidthZero(v) => self.width_zero.set(v, imp),
            CssDecl::MaxWidthZero(v) => self.max_width_zero.set(v, imp),
            CssDecl::HeightZero(v) => self.height_zero.set(v, imp),
            CssDecl::MaxHeightZero(v) => self.max_height_zero.set(v, imp),
            CssDecl::Positioned(v) => self.positioned.set(v, imp),
            CssDecl::LeftOffscreen(v) => self.left_offscreen.set(v, imp),
            CssDecl::TopOffscreen(v) => self.top_offscreen.set(v, imp),
            CssDecl::FgColor(v) => self.fg_color.set(v, imp),
            CssDecl::BgColor(v) => self.bg_color.set(v, imp),
            CssDecl::BgClipText(v) => self.bg_clip_text.set(v, imp),
        }
    }

    fn apply_decl(&mut self, prop: &str, raw_val: &str, force_important: bool) {
        let (val, val_imp) = css_priority(raw_val);
        let imp = force_important || val_imp;
        if let Some(decl) = parse_css_decl(prop, val) {
            self.apply_parsed(decl, imp);
        }
    }

    fn apply_inline(&mut self, style: &str) {
        for decl in style.split(';') {
            if let Some((prop, raw)) = decl.split_once(':') {
                self.apply_decl(prop.trim(), raw.trim(), false);
            }
        }
    }

    fn visibility(self, inherit_font: bool, paints_text: bool) -> ElementVisibility {
        let fg = self.fg_color.value.flatten();
        let bg = self.bg_color.value.flatten();
        let bg_clip_text = self.bg_clip_text.value.unwrap_or(false);
        let color_cloaked = paints_text
            && fg.is_some_and(|f| {
                (f.is_transparent() && !bg_clip_text) || bg.is_some_and(|b| f.visually_matches(b))
            });

        let overflow = self.overflow_hidden.value.unwrap_or(false)
            || self.overflow_x_hidden.value.unwrap_or(false)
            || self.overflow_y_hidden.value.unwrap_or(false);
        let zero_width =
            self.width_zero.value.unwrap_or(false) || self.max_width_zero.value.unwrap_or(false);
        let zero_height =
            self.height_zero.value.unwrap_or(false) || self.max_height_zero.value.unwrap_or(false);
        let positioned = self.positioned.value.unwrap_or(false);
        let offscreen =
            self.left_offscreen.value.unwrap_or(false) || self.top_offscreen.value.unwrap_or(false);

        let hard = self.opacity_zero.value.unwrap_or(false)
            || (!inherit_font && self.font_size_zero.value.unwrap_or(false))
            || self.text_indent_offscreen.value.unwrap_or(false)
            || self.clip_zero.value.unwrap_or(false)
            || self.clip_path_zero.value.unwrap_or(false)
            || self.transform_hidden.value.unwrap_or(false)
            || color_cloaked
            || (overflow && zero_width)
            || (positioned && offscreen);
        if hard {
            return ElementVisibility::HardExcluded;
        }
        let structural = self.display_none.value.unwrap_or(false)
            || self.vis_hidden.value.unwrap_or(false)
            || (overflow && zero_height);
        if structural {
            ElementVisibility::StructuralDisclosureHidden
        } else {
            ElementVisibility::Visible
        }
    }
}

#[derive(Clone)]
struct SimpleSelector {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    specificity: (u16, u16, u16),
}

impl SimpleSelector {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty()
            || s.bytes().any(|b| {
                matches!(
                    b,
                    b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'+' | b'~' | b':' | b'[' | b']' | b'*'
                )
            })
        {
            return None;
        }
        let mut tag: Option<String> = None;
        let mut id: Option<String> = None;
        let mut classes: Vec<String> = Vec::new();
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let marker = bytes[i];
            if marker == b'#' || marker == b'.' {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'#' && bytes[i] != b'.' {
                    i += 1;
                }
                let ident = &s[start..i];
                if ident.is_empty() {
                    return None;
                }
                if marker == b'#' {
                    id = Some(ident.to_string());
                } else {
                    classes.push(ident.to_string());
                }
            } else {
                if tag.is_some() || id.is_some() || !classes.is_empty() {
                    return None;
                }
                let start = i;
                while i < bytes.len() && bytes[i] != b'#' && bytes[i] != b'.' {
                    i += 1;
                }
                let ident = &s[start..i];
                if ident.is_empty() {
                    return None;
                }
                tag = Some(ident.to_ascii_lowercase());
            }
        }
        // Only track explicit class/id selectors (skip bare tag selectors like `body`).
        if id.is_none() && classes.is_empty() {
            return None;
        }
        let specificity = (
            u16::from(id.is_some()),
            classes.len() as u16,
            u16::from(tag.is_some()),
        );
        Some(Self {
            tag,
            id,
            classes,
            specificity,
        })
    }

    fn matches(&self, el: &Element) -> bool {
        if let Some(ref t) = self.tag {
            if !el.name().eq_ignore_ascii_case(t) {
                return false;
            }
        }
        if let Some(ref id) = self.id {
            if el.attr("id") != Some(id.as_str()) {
                return false;
            }
        }
        if self.classes.len() <= 8 {
            self.classes
                .iter()
                .all(|cls| el.classes().any(|c| c == cls.as_str()))
        } else {
            let present: std::collections::HashSet<&str> = el.classes().collect();
            self.classes
                .iter()
                .all(|cls| present.contains(cls.as_str()))
        }
    }
}

struct StyleRule {
    selector: SimpleSelector,
    decls_idx: usize,
}

/// The screen the static stylesheet is read for: the size pleb's own browser renders at.
const SCREEN_WIDTH_PX: f32 = 1920.0;
const SCREEN_HEIGHT_PX: f32 = 1080.0;

/// True when every part holds, false when one fails, `None` when the rest hold but one is undecided.
fn all_hold(parts: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut undecided = false;
    for part in parts {
        match part {
            Some(false) => return Some(false),
            None => undecided = true,
            Some(true) => {}
        }
    }
    (!undecided).then_some(true)
}

#[inline]
fn combine_and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

#[inline]
fn combine_or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy, Default)]
struct MediaFrame {
    negate: bool,
    or_acc: Option<Option<bool>>,
    and_acc: Option<Option<bool>>,
    expect_term: bool,
}

impl MediaFrame {
    fn new(negate: bool) -> Self {
        Self {
            negate,
            or_acc: None,
            and_acc: None,
            expect_term: true,
        }
    }

    fn push_value(&mut self, val: Option<bool>) {
        self.and_acc = Some(match self.and_acc {
            None => val,
            Some(acc) => combine_and(acc, val),
        });
        self.expect_term = false;
    }

    fn push_or(&mut self) {
        let branch = self.and_acc.take().unwrap_or(Some(true));
        self.or_acc = Some(match self.or_acc {
            None => branch,
            Some(acc) => combine_or(acc, branch),
        });
        self.expect_term = true;
    }

    fn finish(mut self) -> Option<bool> {
        let val = if self.expect_term && (self.and_acc.is_some() || self.or_acc.is_some()) {
            // Trailing `and`/`or` without a term matches an empty branch -> None (unknown).
            None
        } else {
            let tail = self.and_acc.take().unwrap_or(Some(true));
            match self.or_acc {
                None => tail,
                Some(acc) => combine_or(acc, tail),
            }
        };
        if self.negate {
            val.map(|held| !held)
        } else {
            val
        }
    }
}

/// Skip ASCII whitespace starting at `i`.
#[inline]
fn skip_ascii_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// If `bytes[i..]` starts with ASCII keyword `kw` (case-insensitive) followed by ASCII
/// whitespace, return the index after the whitespace.
fn match_media_kw(bytes: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let head = bytes.get(i..i + kw.len())?;
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    let after = i + kw.len();
    if bytes.get(after).is_some_and(u8::is_ascii_whitespace) {
        Some(skip_ascii_ws(bytes, after))
    } else {
        None
    }
}

/// Whether an `@media` prelude holds on that screen. `None` when it turns on a
/// feature this reader does not model (hover, colour scheme, motion and so on).
///
/// Evaluated iteratively with an explicit heap-backed stack so adversarial deeply
/// nested parentheses cannot overflow the native call stack.
fn media_query_matches(prelude: &str) -> Option<bool> {
    let lower = prelude.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = skip_ascii_ws(bytes, 0);
    let mut comma_acc: Option<Option<bool>> = None;

    let start_query = |idx: &mut usize| -> MediaFrame {
        *idx = skip_ascii_ws(bytes, *idx);
        if let Some(next) = match_media_kw(bytes, *idx, b"not") {
            *idx = next;
            MediaFrame::new(true)
        } else if let Some(next) = match_media_kw(bytes, *idx, b"only") {
            *idx = next;
            MediaFrame::new(false)
        } else {
            MediaFrame::new(false)
        }
    };

    let mut stack = vec![start_query(&mut i)];
    let mut invalid = false;

    while i < bytes.len() {
        i = skip_ascii_ws(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b',' if stack.len() == 1 => {
                let finished = stack.pop().unwrap().finish();
                comma_acc = Some(match comma_acc {
                    None => finished,
                    Some(acc) => combine_or(acc, finished),
                });
                i += 1;
                stack.push(start_query(&mut i));
            }
            b'(' => {
                let inner_start = skip_ascii_ws(bytes, i + 1);
                if inner_start < bytes.len() && bytes[inner_start] == b'(' {
                    stack.push(MediaFrame::new(false));
                    i = inner_start;
                } else if let Some(after_not) = match_media_kw(bytes, inner_start, b"not") {
                    stack.push(MediaFrame::new(true));
                    i = after_not;
                } else {
                    // Leaf media feature / range expression: scan to matching `)`.
                    let mut depth = 1usize;
                    let mut j = i + 1;
                    while j < bytes.len() && depth > 0 {
                        match bytes[j] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                    if depth != 0 {
                        invalid = true;
                        break;
                    }
                    let feature = lower[i + 1..j - 1].trim();
                    let val = media_feature(feature);
                    stack.last_mut().unwrap().push_value(val);
                    i = j;
                }
            }
            b')' => {
                if stack.len() <= 1 {
                    invalid = true;
                    break;
                }
                let val = stack.pop().unwrap().finish();
                stack.last_mut().unwrap().push_value(val);
                i += 1;
            }
            _ => {
                let top = stack.last_mut().unwrap();
                if !top.expect_term {
                    if let Some(next) = match_media_kw(bytes, i, b"or") {
                        top.push_or();
                        i = next;
                        continue;
                    }
                    if let Some(next) = match_media_kw(bytes, i, b"and") {
                        top.expect_term = true;
                        i = next;
                        continue;
                    }
                }
                // Bare media type token (terminated by whitespace, `(`, `)`, or `,`).
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'(' | b')' | b',')
                {
                    i += 1;
                }
                let tok = &lower[start..i];
                let val = match tok {
                    "" | "all" | "screen" => Some(true),
                    "print" | "speech" | "tty" | "tv" | "projection" | "handheld" | "braille"
                    | "embossed" | "aural" => Some(false),
                    _ => None,
                };
                top.push_value(val);
            }
        }
    }

    if invalid {
        // Still drain any completed comma branches? Match original: unmatched paren -> None.
        let cur = None;
        return match comma_acc {
            None => cur,
            Some(acc) => combine_or(acc, cur),
        };
    }

    // Any unclosed `(` leaves extra frames on the stack -> unmatched -> None.
    let final_query = if stack.len() == 1 {
        stack.pop().unwrap().finish()
    } else {
        None
    };
    match comma_acc {
        None => final_query,
        Some(acc) => combine_or(acc, final_query),
    }
}

fn media_feature(feature: &str) -> Option<bool> {
    if feature.contains(['<', '>', '=']) {
        return media_range(feature);
    }
    let Some((name, value)) = feature.split_once(':') else {
        return screen_dimension(feature.trim()).map(|size| size > 0.0);
    };
    let (name, value) = (name.trim(), value.trim());
    if name == "orientation" {
        let landscape = SCREEN_WIDTH_PX >= SCREEN_HEIGHT_PX;
        return match value {
            "landscape" => Some(landscape),
            "portrait" => Some(!landscape),
            _ => None,
        };
    }
    let (op, name) = if let Some(name) = name.strip_prefix("min-") {
        (">=", name)
    } else if let Some(name) = name.strip_prefix("max-") {
        ("<=", name)
    } else {
        ("=", name)
    };
    compare_px(screen_dimension(name)?, op, css_length_px(value)?)
}

/// Range syntax: `width >= 64rem`, `64rem <= width`, `400px <= width <= 700px`.
fn media_range(feature: &str) -> Option<bool> {
    let (mut operands, mut ops, mut rest) = (Vec::new(), Vec::new(), feature);
    while let Some(at) = rest.find(['<', '>', '=']) {
        operands.push(rest[..at].trim());
        let len = 1 + usize::from(rest[at + 1..].starts_with('='));
        ops.push(&rest[at..at + len]);
        rest = &rest[at + len..];
    }
    operands.push(rest.trim());
    all_hold(ops.iter().enumerate().map(|(i, op)| {
        // One side names the screen dimension and the other is a length.
        let (left, right) = (operands[i], operands[i + 1]);
        match (screen_dimension(left), screen_dimension(right)) {
            (Some(screen), None) => compare_px(screen, op, css_length_px(right)?),
            (None, Some(screen)) => compare_px(css_length_px(left)?, op, screen),
            _ => None,
        }
    }))
}

fn screen_dimension(name: &str) -> Option<f32> {
    match name {
        "width" | "device-width" => Some(SCREEN_WIDTH_PX),
        "height" | "device-height" => Some(SCREEN_HEIGHT_PX),
        _ => None,
    }
}

fn css_length_px(value: &str) -> Option<f32> {
    let unit_at = value
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(value.len());
    let number: f32 = value[..unit_at].trim().parse().ok()?;
    let scale = match &value[unit_at..] {
        "px" => 1.0,
        "em" | "rem" => 16.0,
        "" if number == 0.0 => 1.0,
        _ => return None,
    };
    number.is_finite().then_some(number * scale)
}

fn compare_px(left: f32, op: &str, right: f32) -> Option<bool> {
    match op {
        "<" => Some(left < right),
        "<=" => Some(left <= right),
        ">" => Some(left > right),
        ">=" => Some(left >= right),
        "=" => Some(left == right),
        _ => None,
    }
}

/// Bounded, strictly static class/id stylesheet rule index extracted from active `<style>` blocks.
///
/// `@media` blocks whose condition holds on the screen above take part like any other rule, so a
/// mobile-first sheet that hides an element and shows it again on wide screens reads as a desktop
/// browser shows it. Blocks that do not hold, blocks that turn on an unmodelled feature, other
/// conditional `@`-rules (`@supports`, `@container`, `@layer`, `@keyframes`, etc.), pseudo-class
/// selectors, attribute selectors, combinators, and bare tag selectors are skipped.
#[derive(Default)]
pub(crate) struct StaticStylesheet {
    rules: Vec<StyleRule>,
    decl_blocks: Vec<Vec<(CssDecl, bool)>>,
    by_class: HashMap<String, Vec<usize>>,
    by_id: HashMap<String, Vec<usize>>,
}

const _: () = assert!(MAX_STYLE_RULES <= 64 * 8);

fn strip_css_comments(input: &str, budget: &mut usize) -> String {
    let take = input.len().min(*budget);
    let slice = &input[..crate::extract::floor_char_boundary(input, take)];
    *budget = budget.saturating_sub(slice.len());
    let mut out = String::with_capacity(slice.len());
    let bytes = slice.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
        } else {
            let ch = slice[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

impl StaticStylesheet {
    /// The sheet for a scope that removes hidden content; empty for full scope, which keeps it.
    pub(crate) fn for_scope(doc: &Html, mode: ExtractionScope) -> Self {
        if matches!(mode, ExtractionScope::Clean | ExtractionScope::Article) {
            Self::from_doc(doc)
        } else {
            Self::default()
        }
    }

    fn from_doc(doc: &Html) -> Self {
        let mut sheet = Self::default();
        let mut budget = MAX_STYLE_TOTAL_BYTES;
        for (node, el) in doc.elements() {
            if budget == 0 || sheet.rules.len() >= MAX_STYLE_RULES {
                break;
            }
            if el.name() != "style" {
                continue;
            }
            if node.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| matches!(e.name(), "template" | "noscript" | "svg"))
            }) {
                continue;
            }
            let mut raw = String::new();
            for child in node.children() {
                if let Some(t) = child.value().as_text() {
                    let remaining = budget.saturating_sub(raw.len());
                    if remaining == 0 {
                        break;
                    }
                    let take = crate::extract::floor_char_boundary(t, t.len().min(remaining));
                    raw.push_str(&t[..take]);
                    if raw.len() >= budget {
                        break;
                    }
                }
            }
            let cleaned = strip_css_comments(&raw, &mut budget);
            sheet.parse_sheet(&cleaned, 0);
        }
        sheet
    }

    fn parse_sheet(&mut self, css: &str, media_nesting: u8) {
        let bytes = css.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && self.rules.len() < MAX_STYLE_RULES {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            // Read `@media` blocks that hold on the screen; skip every other @-rule.
            if bytes[i] == b'@' {
                let prelude_start = i;
                while i < bytes.len() && bytes[i] != b'{' && bytes[i] != b';' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b';' {
                    i += 1;
                } else if i < bytes.len() && bytes[i] == b'{' {
                    let prelude = &css[prelude_start..i];
                    let body_start = i + 1;
                    let mut depth = 1usize;
                    i += 1;
                    while i < bytes.len() && depth > 0 {
                        match bytes[i] {
                            b'{' => depth += 1,
                            b'}' => depth -= 1,
                            _ => {}
                        }
                        i += 1;
                    }
                    if depth == 0
                        && media_nesting < MAX_MEDIA_NESTING
                        && strip_prefix_ci(prelude, "@media")
                            .is_some_and(|query| media_query_matches(query) == Some(true))
                    {
                        self.parse_sheet(&css[body_start..i - 1], media_nesting + 1);
                    }
                }
                continue;
            }
            let sel_start = i;
            while i < bytes.len() && bytes[i] != b'{' {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let sel_str = &css[sel_start..i];
            let body_start = i + 1;
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                break;
            }
            let body = &css[body_start..i - 1];
            let bounded_body = &body
                [..crate::extract::floor_char_boundary(body, body.len().min(MAX_STYLE_DECL_BYTES))];
            let mut decls = Vec::new();
            for item in bounded_body.split(';') {
                if let Some((k, v)) = item.split_once(':') {
                    let (val, imp) = css_priority(v.trim());
                    if let Some(decl) = parse_css_decl(k.trim(), val) {
                        decls.push((decl, imp));
                    }
                }
            }
            if decls.is_empty() {
                continue;
            }
            let mut decls_idx = None;
            for raw_sel in sel_str.split(',').take(MAX_STYLE_SELECTORS_PER_RULE) {
                if self.rules.len() >= MAX_STYLE_RULES {
                    break;
                }
                let Some(selector) = SimpleSelector::parse(raw_sel) else {
                    continue;
                };
                let block_idx = *decls_idx.get_or_insert_with(|| {
                    let next = self.decl_blocks.len();
                    self.decl_blocks.push(std::mem::take(&mut decls));
                    next
                });
                let idx = self.rules.len();
                // Index each selector under ONE necessary key: ID if present, else first class.
                if let Some(ref id) = selector.id {
                    self.by_id.entry(id.clone()).or_default().push(idx);
                } else if let Some(first_cls) = selector.classes.first() {
                    self.by_class
                        .entry(first_cls.clone())
                        .or_default()
                        .push(idx);
                }
                self.rules.push(StyleRule {
                    selector,
                    decls_idx: block_idx,
                });
            }
        }
    }

    /// Whether the sheet takes the element out of the page the way a closed
    /// panel is (`display: none`, `visibility: hidden`, a clipped zero height).
    pub(crate) fn structurally_hides(&self, el: &Element) -> bool {
        self.classify_element(el, false) == Some(ElementVisibility::StructuralDisclosureHidden)
    }

    pub(super) fn classify_element(
        &self,
        el: &Element,
        inherit_font: bool,
    ) -> Option<ElementVisibility> {
        if self.by_class.is_empty() && self.by_id.is_empty() {
            return None;
        }
        let mut seen = [0u64; 8];
        let mut matched: Vec<usize> = Vec::new();
        let mut consider = |idxs: &[usize]| {
            for &idx in idxs {
                let word = idx >> 6;
                let bit = 1u64 << (idx & 63);
                if seen[word] & bit == 0 {
                    seen[word] |= bit;
                    if self.rules[idx].selector.matches(el) {
                        matched.push(idx);
                    }
                }
            }
        };
        if let Some(id) = el.attr("id") {
            if let Some(idxs) = self.by_id.get(id) {
                consider(idxs);
            }
        }
        for cls in el.classes() {
            if let Some(idxs) = self.by_class.get(cls) {
                consider(idxs);
            }
        }
        if matched.is_empty() {
            return None;
        }
        matched.sort_unstable_by_key(|&i| (self.rules[i].selector.specificity, i));
        let mut state = CssDeclState::default();
        // One sorted stylesheet pass + one inline pass (`CssSlot::set` enforces `!important`).
        for &i in &matched {
            for &(decl, imp) in &self.decl_blocks[self.rules[i].decls_idx] {
                state.apply_parsed(decl, imp);
            }
        }
        if let Some(inline) = el.attr("style") {
            state.apply_inline(inline);
        }
        Some(state.visibility(inherit_font, paints_text(el)))
    }
}

/// Extract sanitized visible text within `node` up to `max_bytes`, skipping all non-visible
/// subtrees and halting traversal as soon as `max_bytes` is reached.
pub(crate) fn extract_bounded_visible_text(node: NodeRef<'_>, max_bytes: usize) -> Option<String> {
    let mut out = String::with_capacity(max_bytes.min(128));
    walk_bounded_visible_text(node, max_bytes, &mut out, None, |_| false);
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Stylesheet-aware variant of [`extract_bounded_visible_text`] that also excludes descendants
/// hidden by active static `<style>` rules.
pub(crate) fn extract_bounded_visible_text_with_stylesheet(
    node: NodeRef<'_>,
    max_bytes: usize,
    stylesheet: &StaticStylesheet,
) -> Option<String> {
    let mut out = String::with_capacity(max_bytes.min(128));
    walk_bounded_visible_text(node, max_bytes, &mut out, Some(stylesheet), |_| false);
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(super) fn walk_bounded_visible_text(
    root: NodeRef<'_>,
    max_bytes: usize,
    out: &mut String,
    stylesheet: Option<&StaticStylesheet>,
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
                if skip(el)
                    || classify_element_visibility(el) != ElementVisibility::Visible
                    || stylesheet.is_some_and(|sheet| {
                        sheet
                            .classify_element(el, false)
                            .is_some_and(|v| v != ElementVisibility::Visible)
                    })
                {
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
    const FIRST: u32 = {
        let mut mask = 0;
        let mut i = 0;
        while i < BOILERPLATE_ATTR_PATTERNS.len() {
            let first = BOILERPLATE_ATTR_PATTERNS[i].as_bytes()[0];
            assert!(first.is_ascii_lowercase());
            mask |= 1 << (first - b'a');
            i += 1;
        }
        mask
    };
    let bytes = val.as_bytes();
    let mut in_word = false;
    for (i, &byte) in bytes.iter().enumerate() {
        let starts_word = !in_word && byte.is_ascii_alphabetic();
        in_word = byte.is_ascii_alphanumeric();
        let lower = byte | 0x20;
        if starts_word
            && FIRST & (1 << (lower - b'a')) != 0
            && BOILERPLATE_ATTR_PATTERNS.iter().any(|pat| {
                pat.as_bytes()[0] == lower
                    && bytes[i..]
                        .get(..pat.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(pat.as_bytes()))
            })
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod boilerplate_equivalence {
    use super::*;
    #[test]
    fn one_pass_matches_pattern_loop() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let glue = [
            "", " ", "-", "_", "9", "x", "é", "K", "\n", "[", "`", "{", "@",
        ];
        let mut hits = 0;
        for _ in 0..400_000 {
            let mut text = String::new();
            for _ in 0..1 + next(4) {
                text.push_str(glue[next(glue.len())]);
                let pat = BOILERPLATE_ATTR_PATTERNS[next(BOILERPLATE_ATTR_PATTERNS.len())];
                let cut = if next(3) == 0 {
                    pat.len()
                } else {
                    next(pat.len() + 1)
                };
                for c in pat[..cut].chars() {
                    text.push(if next(4) == 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    });
                }
            }
            let old = BOILERPLATE_ATTR_PATTERNS
                .iter()
                .any(|p| contains_word_prefix_ci(&text, p));
            hits += usize::from(old);
            assert_eq!(has_boilerplate_pattern(&text), old, "{text:?}");
        }
        assert!(hits > 50_000 && hits < 390_000, "{hits}");
    }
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

#[cfg(test)]
mod media_query_tests {
    use super::media_query_matches;

    #[test]
    fn media_queries_are_decided_for_the_screen_pleb_renders_at() {
        for (prelude, expected) in [
            ("", Some(true)),
            (" screen", Some(true)),
            (" ALL", Some(true)),
            (" print", Some(false)),
            (" not print", Some(true)),
            (" only screen and (min-width: 48em)", Some(true)),
            ("(min-width:52.5rem)", Some(true)),
            (" (max-width: 600px)", Some(false)),
            (" (min-width: 99999px)", Some(false)),
            (" (width >= 64rem)", Some(true)),
            (" (width < 768px)", Some(false)),
            (" (1920px = width)", Some(true)),
            (" (400px <= width <= 3000px)", Some(true)),
            (" (400px <= width <= 700px)", Some(false)),
            (" (min-height: 1081px)", Some(false)),
            (" (max-device-width: 480px)", Some(false)),
            (" (orientation: landscape)", Some(true)),
            (" (orientation: portrait)", Some(false)),
            (" (width)", Some(true)),
            (" print, (min-width: 1px)", Some(true)),
            (" (min-width: 1px) and (max-width: 2px)", Some(false)),
            (" (min-width: 1px) or (hover: hover)", Some(true)),
            (" not (min-width: 1px)", Some(false)),
            (" screen and (not (max-width: 600px))", Some(true)),
            (" ((min-width: 1px) and (max-width: 99999px))", Some(true)),
            // Undecided: the feature is not modelled, or the length has no fixed size.
            (" (hover: hover)", None),
            (" (prefers-reduced-motion: reduce)", None),
            (" not (prefers-color-scheme: dark)", None),
            (" (min-width: 50vw)", None),
            (" (min-width: calc(1px + 1em))", None),
            (" (width == 1920px)", None),
            (" screen and (hover: hover)", None),
            (" hologram", None),
            // A part that fails settles it whatever an undecided part says.
            (" print and (hover: hover)", Some(false)),
            (" (hover: hover) and (max-width: 10px)", Some(false)),
        ] {
            assert_eq!(media_query_matches(prelude), expected, "{prelude:?}");
        }
    }

    #[test]
    fn deeply_nested_media_query_parens_do_not_overflow_stack() {
        let depth = 600usize;
        let mut query = String::with_capacity(depth * 2 + 24);
        for _ in 0..depth {
            query.push('(');
        }
        query.push_str("min-width: 1px");
        for _ in 0..depth {
            query.push(')');
        }
        assert_eq!(media_query_matches(&query), Some(true));

        let mut negated = String::with_capacity(depth * 6 + 24);
        for _ in 0..depth {
            negated.push_str("(not ");
        }
        negated.push_str("print");
        for _ in 0..depth {
            negated.push(')');
        }
        // Even number of negations around `print` (false) stays false.
        assert_eq!(media_query_matches(&negated), Some(false));

        // Odd number of negations flips false -> true.
        assert_eq!(media_query_matches(&format!("(not {negated})")), Some(true));

        // Unbalanced parentheses yield None.
        assert_eq!(media_query_matches("((min-width: 1px)"), None);
        assert_eq!(media_query_matches("(min-width: 1px))"), None);
    }

    #[test]
    fn parse_transform_hides_handles_non_ascii_without_panic() {
        assert!(!super::parse_transform_hides("é"));
        assert!(!super::parse_transform_hides("é rotate(45deg)"));
        assert!(super::parse_transform_hides("é scale(0)"));
        assert!(super::parse_transform_hides("scale3d(1, 0, 1)"));
        assert!(super::parse_transform_hides("matrix(0, 0, 0, 1, 0, 0)"));
        assert!(!super::parse_transform_hides("matrix(0, 0, 0, 1, 0, 0, 1)"));
        assert!(!super::parse_transform_hides("matrix(1, 0, 0, 1, 0, 0)"));
    }

    #[test]
    fn collapsed_cascade_matches_four_pass_reference() {
        use super::*;
        use crate::extract::html_tree::Html;

        fn reference_classify(sheet: &StaticStylesheet, el: &Element) -> Option<ElementVisibility> {
            let mut matched: Vec<usize> = (0..sheet.rules.len())
                .filter(|&i| sheet.rules[i].selector.matches(el))
                .collect();
            if matched.is_empty() {
                return None;
            }
            matched.sort_by_key(|&i| (sheet.rules[i].selector.specificity, i));
            let mut state = CssDeclState::default();
            for &i in &matched {
                for &(decl, imp) in &sheet.decl_blocks[sheet.rules[i].decls_idx] {
                    if !imp {
                        state.apply_parsed(decl, false);
                    }
                }
            }
            if let Some(inline) = el.attr("style") {
                for d in inline.split(';') {
                    if let Some((p, r)) = d.split_once(':') {
                        let (_, imp) = css_priority(r.trim());
                        if !imp {
                            state.apply_decl(p.trim(), r.trim(), false);
                        }
                    }
                }
            }
            for &i in &matched {
                for &(decl, imp) in &sheet.decl_blocks[sheet.rules[i].decls_idx] {
                    if imp {
                        state.apply_parsed(decl, true);
                    }
                }
            }
            if let Some(inline) = el.attr("style") {
                for d in inline.split(';') {
                    if let Some((p, r)) = d.split_once(':') {
                        let (_, imp) = css_priority(r.trim());
                        if imp {
                            state.apply_decl(p.trim(), r.trim(), true);
                        }
                    }
                }
            }
            Some(state.visibility(false, paints_text(el)))
        }

        let cases = [
            // Specificity, order, !important, inline overrides
            "<style>.a{display:none}#x{display:block}</style><div id=x class=a></div>",
            "<style>.a{display:none !important}#x{display:block}</style><div id=x class=a></div>",
            "<style>.a{display:none !important}#x{display:block !important}</style><div id=x class=a></div>",
            "<style>.a{display:none !important}</style><div class=a style='display:block'></div>",
            "<style>.a{display:none !important}</style><div class=a style='display:block !important'></div>",
            "<style>.a{display:none}</style><div class=a style='display:block'></div>",
            "<style>.a{display:block}.a.a{display:none}</style><div class=a></div>",
            // Background reset semantics across stylesheet and inline
            "<style>.a{color:#fff;background-color:#fff}</style><div class=a></div>",
            "<style>.a{color:#fff;background-color:#fff}.b{background:url(x.png)}</style><div class='a b'></div>",
            "<style>.a{color:#fff;background-color:#fff !important}.b{background:url(x.png)}</style><div class='a b'></div>",
            "<style>.a{color:#fff;background:url(x.png) !important}</style><div class=a style='background-color:#fff'></div>",
            "<style>.a{color:#fff;background-color:#fff}</style><div class=a style='background:linear-gradient(red,blue)'></div>",
            "<style>.a{color:#fff;background-color:#fff !important}</style><div class=a style='background:linear-gradient(red,blue)'></div>",
            // Inline !important before inline normal
            "<style>.a{display:block}</style><div class=a style='display:none !important;display:block'></div>",
            // Duplicate class tokens on element
            "<style>.a{display:none}</style><div class='a a a'></div>",
        ];

        for html in cases {
            let doc = Html::parse_document(html);
            let sheet = StaticStylesheet::from_doc(&doc);
            let (node, el) = doc
                .elements()
                .find(|(_, e)| e.name() == "div")
                .expect("test div");
            let _ = node;
            assert_eq!(
                sheet.classify_element(el, false),
                reference_classify(&sheet, el),
                "{html}"
            );
        }
        // Verify background reset actually clears cloaked white-on-white.
        let doc = Html::parse_document(
            "<style>.a{color:#fff;background-color:#fff}.b{background:url(x.png)}</style><div class='a b'></div>",
        );
        let sheet = StaticStylesheet::from_doc(&doc);
        let el = doc.elements().find(|(_, e)| e.name() == "div").unwrap().1;
        assert_eq!(
            sheet.classify_element(el, false),
            Some(ElementVisibility::Visible)
        );
    }
}
