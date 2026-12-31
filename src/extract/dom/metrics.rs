use std::collections::HashMap;

use crate::extract::html_tree::{Element, Html, Node, NodeId, NodeRef};

use super::component_styles::IN_COMPONENT;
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

pub(crate) const BOILERPLATE_ROLES: &[&str] = &[
    "navigation",
    "search",
    "banner",
    "contentinfo",
    "complementary",
    "menu",
    "menubar",
    "tooltip",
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

const MAX_HYDRATION_SCAN_BYTES: usize = 512 * 1024;
const MIN_HYDRATION_JS_SCRIPT_BYTES: usize = 8 * 1024;
const MIN_NEXT_DATA_BYTES: usize = 4 * 1024;
const HYDRATION_STATE_ASSIGNMENTS: &[&str] = &[
    "window.initData",
    "window.__INITIAL_STATE__",
    "window.__PRELOADED_STATE__",
    "window.__APOLLO_STATE__",
    "window.__NUXT__",
    "window.__REMIX_CONTEXT__",
    "window.__remixContext",
    "window.__SERVER_DATA__",
    "window.__APP_STATE__",
    "window.__PAGE_DATA__",
    "window.__BOOTSTRAP__",
    "window.__STATE__",
    "window.__DATA__",
];

#[inline]
fn is_json_object_or_array_assignment(text: &str, marker: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = marker.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = text[offset..].find(marker) {
        let pos = offset + rel + needle.len();
        let rest = &bytes[pos..];
        let trimmed = rest
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map_or(&[][..], |idx| &rest[idx..]);
        if let Some(after_eq) = trimmed.strip_prefix(b"=") {
            // Skip `==` / `===` comparisons; accept object, array, or JSON.parse assignments.
            if !after_eq.starts_with(b"=") {
                let rhs = after_eq
                    .iter()
                    .position(|b| !b.is_ascii_whitespace())
                    .map_or(&[][..], |idx| &after_eq[idx..]);
                if rhs.starts_with(b"{") || rhs.starts_with(b"[") || rhs.starts_with(b"JSON.parse(")
                {
                    return true;
                }
            }
        }
        offset = pos;
    }
    false
}

/// Returns `(hydration_bytes, is_next_data)` when an inline `<script>` carries
/// an explicit client-side hydration state payload (never generic JS/analytics).
fn script_hydration_state_bytes(node: NodeRef<'_>, el: &Element, is_js: bool) -> (usize, bool) {
    if el.attr("src").is_some() {
        return (0, false);
    }
    let ty = el.attr("type").unwrap_or_default().trim();
    let is_next_data =
        el.attr("id") == Some("__NEXT_DATA__") && ty.eq_ignore_ascii_case("application/json");
    if !is_js && !is_next_data {
        return (0, false);
    }
    let mut total_bytes = 0usize;
    for child in node.children() {
        if let Node::Text(text) = child.value() {
            total_bytes = total_bytes.saturating_add(text.len());
        }
    }
    if is_next_data {
        return if total_bytes >= MIN_NEXT_DATA_BYTES {
            (total_bytes, true)
        } else {
            (0, false)
        };
    }
    if total_bytes < 64 {
        return (0, false);
    }
    let mut combined = String::with_capacity(total_bytes.min(MAX_HYDRATION_SCAN_BYTES));
    for child in node.children() {
        if let Node::Text(text) = child.value() {
            let rem = MAX_HYDRATION_SCAN_BYTES.saturating_sub(combined.len());
            if rem == 0 {
                break;
            }
            combined.push_str(&text[..crate::extract::floor_char_boundary(text, rem)]);
        }
    }
    if combined.contains("self.__next_f.push(") {
        return (total_bytes, false);
    }
    if total_bytes >= MIN_HYDRATION_JS_SCRIPT_BYTES
        && HYDRATION_STATE_ASSIGNMENTS
            .iter()
            .any(|marker| is_json_object_or_array_assignment(&combined, marker))
    {
        return (total_bytes, false);
    }
    (0, false)
}

#[inline]
fn is_skeleton_busy_container(el: &Element) -> bool {
    if !matches!(el.name(), "div" | "section") {
        return false;
    }
    if el
        .attr("data-skeleton")
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("false"))
        || el.attr("data-skeleton-id").is_some()
    {
        return true;
    }
    el.classes().any(|cls| {
        let lower = cls.to_ascii_lowercase();
        lower.contains("skeleton") || lower.contains("shimmer")
    })
}

#[inline]
fn has_reactive_text_binding(el: &Element) -> bool {
    ["x-text", "v-text", "ng-bind", "x-html", "v-html"]
        .iter()
        .any(|attr| el.attr(attr).is_some_and(|v| !v.trim().is_empty()))
}

#[inline]
fn is_custom_element_tag(tag: &str) -> bool {
    tag.contains('-') && tag.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
}

#[inline]
fn is_custom_skeleton_element_tag(tag: &str) -> bool {
    tag.ends_with("-skeleton") || tag.contains("-skeleton-") || tag.ends_with("-shimmer")
}

#[inline]
fn is_decorative_custom_element_tag(tag: &str) -> bool {
    [
        "-icon", "-svg", "-logo", "-badge", "-divider", "-spacer", "-avatar", "-glyph",
    ]
    .iter()
    .any(|suffix| tag.ends_with(suffix))
}

#[derive(Default)]
pub(super) struct TextMetricsScan {
    body_id: Option<NodeId>,
    pub(super) body_metrics: NodeMetrics,
    pub(super) has_empty_spa_root: bool,
    pub(super) script_count: usize,
    pub(super) js_script_count: usize,
    pub(super) has_sparse_busy_content: bool,
    pub(super) has_plain_busy_skeleton: bool,
    pub(super) sparse_plain_busy_count: usize,
    pub(super) reactive_binding_total: usize,
    pub(super) reactive_binding_empty: usize,
    pub(super) hydration_state_bytes: usize,
    pub(super) has_large_next_data: bool,
    pub(super) unhidden_visible_text_len: usize,
    pub(super) non_chrome_visible_text_len: usize,
    pub(super) empty_custom_element_count: usize,
    pub(super) has_custom_skeleton_element: bool,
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

    #[derive(Clone, Copy, Default)]
    struct Ctx {
        in_link: bool,
        in_code: bool,
        in_hidden: bool,
        in_chrome: bool,
        in_login_excluded: bool,
        in_reactive_excluded: bool,
        in_plain_busy: bool,
        acc_idx: usize,
    }

    enum Step<'a> {
        Enter(NodeRef<'a>, Ctx),
        Exit {
            node_id: NodeId,
            acc_idx: usize,
            parent_idx: usize,
            flags: u8, // bit 0: form, bit 1: button, bit 2: spa_root, bit 3: reactive_binding, bit 4: plain_skeleton_busy, bit 5: custom_element, bit 6: custom_skeleton
            busy_start: Option<usize>,
            plain_busy_start: Option<usize>,
        },
    }

    let mut accumulators = vec![NodeMetrics::default()];
    let mut stack = vec![Step::Enter(root, Ctx::default())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Exit {
                node_id,
                acc_idx,
                parent_idx,
                flags,
                busy_start,
                plain_busy_start,
            } => {
                let acc = accumulators.pop().expect("balanced metrics accumulator");
                debug_assert_eq!(accumulators.len(), acc_idx);
                if let Some(s) = scan.as_deref_mut() {
                    if s.body_id == Some(node_id) {
                        s.body_metrics = acc;
                    }
                    if flags & 4 != 0 && acc.prose_bytes + acc.code_bytes < 50 {
                        s.has_empty_spa_root = true;
                    }
                    if let Some(start) = busy_start {
                        let sparse =
                            s.unhidden_visible_text_len - start < 200 && acc.code_bytes == 0;
                        if flags & 16 != 0 {
                            s.has_plain_busy_skeleton |= sparse;
                        } else {
                            s.has_sparse_busy_content |= sparse;
                        }
                    }
                    if let Some(start) = plain_busy_start {
                        if s.unhidden_visible_text_len - start < 200 && acc.code_bytes == 0 {
                            s.sparse_plain_busy_count += 1;
                            if s.sparse_plain_busy_count >= 2 {
                                s.has_plain_busy_skeleton = true;
                            }
                        }
                    }
                    if flags & 8 != 0 {
                        s.reactive_binding_total += 1;
                        if acc.prose_bytes + acc.code_bytes == 0 {
                            s.reactive_binding_empty += 1;
                        }
                    }
                    if flags & 64 != 0 && acc.prose_bytes + acc.code_bytes == 0 {
                        s.has_custom_skeleton_element = true;
                        s.empty_custom_element_count += 1;
                    } else if flags & 32 != 0 && acc.prose_bytes + acc.code_bytes == 0 {
                        s.empty_custom_element_count += 1;
                    }
                    if flags & 2 != 0
                        && s.button_stack
                            .pop()
                            .is_some_and(|label| matches_login_label(&label))
                    {
                        if let Some(form) = s.form_stack.last_mut() {
                            form.has_visible_login_submit = true;
                        }
                    }
                    if flags & 1 != 0
                        && s.form_stack
                            .pop()
                            .is_some_and(|f| f.has_visible_password && f.has_visible_login_submit)
                    {
                        s.has_visible_login_form = true;
                    }
                }
                if let Some(m) = map.as_deref_mut() {
                    m.insert(node_id, acc);
                }
                accumulators[parent_idx].accumulate(acc);
            }
            Step::Enter(node, ctx) => {
                *visits += 1;
                match node.value() {
                    Node::Text(text) => {
                        let bytes: usize = text.split_whitespace().map(str::len).sum();
                        if !ctx.in_hidden {
                            if let Some(s) = scan.as_deref_mut() {
                                s.unhidden_visible_text_len += bytes;
                                if !ctx.in_chrome {
                                    s.non_chrome_visible_text_len += bytes;
                                }
                                if !ctx.in_login_excluded {
                                    if let Some(buf) = s.button_stack.last_mut() {
                                        let rem = MAX_BUTTON_TEXT_BYTES.saturating_sub(buf.len());
                                        if rem > 0 {
                                            buf.push_str(
                                                &text[..crate::extract::floor_char_boundary(
                                                    text, rem,
                                                )],
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        accumulators[ctx.acc_idx].accumulate(NodeMetrics::from_text(
                            text,
                            bytes,
                            ctx.in_code,
                            ctx.in_link,
                        ));
                    }
                    Node::Element(el) => {
                        let tag = el.name();
                        if tag == "script" {
                            if let Some(s) = scan.as_deref_mut() {
                                s.script_count += 1;
                                let is_js = is_javascript(el);
                                s.js_script_count += usize::from(is_js);
                                let (hyd_bytes, is_next_data) =
                                    script_hydration_state_bytes(node, el, is_js);
                                s.hydration_state_bytes =
                                    s.hydration_state_bytes.saturating_add(hyd_bytes);
                                s.has_large_next_data |= is_next_data;
                            }
                            continue;
                        }
                        if is_inert_tag(tag) || tag == "svg" {
                            continue;
                        }
                        let (child_hidden, child_chrome, child_login_excl, child_reactive_excl) =
                            if scan.is_some() {
                                let hidden = ctx.in_hidden
                                    || tag == "head"
                                    || classify_element_visibility(el)
                                        != ElementVisibility::Visible;
                                let chrome = ctx.in_chrome
                                    || matches!(
                                        tag,
                                        "header" | "nav" | "footer" | "aside" | "dialog"
                                    )
                                    || has_role_token(
                                        el,
                                        &[
                                            "navigation",
                                            "search",
                                            "banner",
                                            "contentinfo",
                                            "dialog",
                                        ],
                                    );
                                let excl = ctx.in_login_excluded
                                    || hidden
                                    || matches!(tag, "header" | "nav" | "aside" | "dialog")
                                    || has_role_token(
                                        el,
                                        &["navigation", "search", "banner", "dialog"],
                                    );
                                let react_excl = ctx.in_reactive_excluded
                                    || excl
                                    || ctx.in_code
                                    || tag == "footer"
                                    || has_role_token(el, &["contentinfo"]);
                                (hidden, chrome, excl, react_excl)
                            } else {
                                (false, false, false, false)
                            };
                        let (mut flags, mut busy_start, mut plain_busy_start) = (0u8, None, None);
                        let mut child_in_plain_busy = ctx.in_plain_busy;
                        if let Some(s) = scan.as_deref_mut() {
                            if tag == "input" {
                                if let Some(ty) = el.attr("type").map(str::trim) {
                                    if ty.eq_ignore_ascii_case("password") {
                                        s.has_password_input = true;
                                        if !child_login_excl {
                                            s.has_visible_password_input = true;
                                            if let Some(f) = s.form_stack.last_mut() {
                                                f.has_visible_password = true;
                                            }
                                        }
                                    } else if !child_login_excl
                                        && eq_any_ci(ty, &["submit", "button"])
                                        && el.attr("value").is_some_and(matches_login_label)
                                    {
                                        if let Some(f) = s.form_stack.last_mut() {
                                            f.has_visible_login_submit = true;
                                        }
                                    }
                                }
                            } else if tag == "form" && !child_login_excl {
                                s.form_stack.push(FormLoginState::default());
                                flags |= 1;
                            } else if tag == "button"
                                && !child_login_excl
                                && !s.form_stack.is_empty()
                                && el
                                    .attr("type")
                                    .is_none_or(|t| !t.trim().eq_ignore_ascii_case("reset"))
                            {
                                s.button_stack.push(String::new());
                                flags |= 2;
                            } else if tag == "br" && !child_login_excl {
                                if let Some(buf) = s.button_stack.last_mut() {
                                    if !buf.is_empty()
                                        && !buf.ends_with(char::is_whitespace)
                                        && buf.len() < MAX_BUTTON_TEXT_BYTES
                                    {
                                        buf.push(' ');
                                    }
                                }
                            }
                            let spa = is_spa_root(el);
                            flags |= u8::from(spa) << 2;
                            if !child_login_excl && !ctx.in_code && is_aria_busy_true(el) {
                                if spa
                                    || is_main_landmark(el)
                                    || matches!(tag, "table" | "tbody")
                                    || has_role_token(el, &["tabpanel", "grid", "table"])
                                {
                                    busy_start = Some(s.unhidden_visible_text_len);
                                } else if is_skeleton_busy_container(el) {
                                    busy_start = Some(s.unhidden_visible_text_len);
                                    flags |= 16;
                                } else if matches!(tag, "div" | "section") && !ctx.in_plain_busy {
                                    plain_busy_start = Some(s.unhidden_visible_text_len);
                                    child_in_plain_busy = true;
                                }
                            }
                            if !child_reactive_excl && has_reactive_text_binding(el) {
                                flags |= 8;
                            }
                            if !child_hidden
                                && !child_chrome
                                && !ctx.in_code
                                && is_custom_element_tag(tag)
                            {
                                if is_custom_skeleton_element_tag(tag) {
                                    flags |= 64;
                                } else if !is_decorative_custom_element_tag(tag) {
                                    flags |= 32;
                                }
                            }
                        }
                        let is_nav_control = matches!(tag, "a" | "button");
                        let acc_idx = accumulators.len();
                        accumulators.push(NodeMetrics::from_element(
                            el,
                            is_nav_control && !ctx.in_link,
                        ));
                        stack.push(Step::Exit {
                            node_id: node.id(),
                            acc_idx,
                            parent_idx: ctx.acc_idx,
                            flags,
                            busy_start,
                            plain_busy_start,
                        });
                        let closed_details =
                            scan.is_some() && tag == "details" && el.attr("open").is_none();
                        let summary_id = (closed_details && !child_hidden)
                            .then(|| {
                                node.children()
                                    .find(|c| {
                                        matches!(c.value(), Node::Element(ce) if ce.name() == "summary")
                                    })
                                    .map(|c| c.id())
                            })
                            .flatten();
                        for child in node.children().rev() {
                            let hidden_by_details =
                                closed_details && Some(child.id()) != summary_id;
                            stack.push(Step::Enter(
                                child,
                                Ctx {
                                    in_link: ctx.in_link || is_nav_control,
                                    in_code: ctx.in_code || matches!(tag, "pre" | "code"),
                                    in_hidden: child_hidden || hidden_by_details,
                                    in_chrome: child_chrome,
                                    in_login_excluded: child_login_excl || hidden_by_details,
                                    in_reactive_excluded: child_reactive_excl || hidden_by_details,
                                    in_plain_busy: child_in_plain_busy,
                                    acc_idx,
                                },
                            ));
                        }
                    }
                    _ => stack.extend(node.children().rev().map(|c| Step::Enter(c, ctx))),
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
        _ => stylesheet.hides(el),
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

pub(crate) fn has_any_role(el: &Element, roles: &[&str]) -> bool {
    has_role_token(el, roles)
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
    let mut state = CssDeclState::default();
    for class in el.classes() {
        match class {
            "grid-rows-[0fr]" => return PanelStyle::Collapsed,
            "h-0" => state.set_bool(BoolProp::HeightZero, true, false),
            "max-h-0" => state.set_bool(BoolProp::MaxHeightZero, true, false),
            "overflow-hidden" | "overflow-y-hidden" => {
                state.set_bool(BoolProp::OverflowYHidden, true, false)
            }
            _ => {}
        }
    }
    if let Some(style) = el.attr("style") {
        state.apply_inline(style);
    }
    if state.flag(BoolProp::HeightZero) || state.flag(BoolProp::MaxHeightZero) {
        PanelStyle::Collapsed
    } else if state.flag(BoolProp::OverflowYHidden) {
        PanelStyle::Clipped
    } else {
        PanelStyle::Ordinary
    }
}

pub(super) fn has_visible_display_or_visibility(style: &str) -> bool {
    let mut state = CssDeclState::default();
    state.apply_inline(style);
    (state.has(BoolProp::DisplayNone) && !state.flag(BoolProp::DisplayNone))
        || (state.has(BoolProp::VisHidden) && !state.flag(BoolProp::VisHidden))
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

// Sheets of a megabyte are common, and what shows an element again on wide screens is at their end.
const MAX_STYLE_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const MAX_STYLE_RULES: usize = 16 * 1024;
/// How many rules are tried on one element: those that have its ID or one of its classes. The most that was seen on real
/// pages is 86 for one class.
const MAX_RULES_PER_ELEMENT: usize = 512;
/// Those that cannot be read are tried on every element that a component hides.
const MAX_UNREAD_RULES: usize = 512;
const MAX_MEDIA_NESTING: u8 = 4;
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

fn parse_css_unit(tok: &str, max: f32) -> Option<f32> {
    let t = tok.trim();
    let v = match t.strip_suffix('%') {
        Some(pct) => pct.trim().parse::<f32>().ok()? / 100.0,
        None => t.parse::<f32>().ok()? / max,
    };
    v.is_finite().then(|| v.clamp(0.0, 1.0))
}

fn parse_css_channel(tok: &str) -> Option<u8> {
    parse_css_unit(tok, 255.0).map(|v| (v * 255.0).round() as u8)
}

fn parse_css_alpha(tok: &str) -> Option<u16> {
    parse_css_unit(tok, 1.0).map(|v| (v * 1000.0).round() as u16)
}

fn alpha_milli(byte: u8) -> u16 {
    (byte as f32 / 255.0 * 1000.0).round() as u16
}

fn parse_css_color(raw: &str) -> Option<CssColor> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix('#') {
        let b = hex.as_bytes();
        let nib = |i: usize| crate::hex_nibble(b[i]).map(|v| v * 17);
        let byt = |i: usize| crate::extract::url::hex_byte(b[i], b[i + 1]);
        let (r, g, bl, a) = match b.len() {
            3 => (nib(0)?, nib(1)?, nib(2)?, 1000),
            4 => (nib(0)?, nib(1)?, nib(2)?, alpha_milli(nib(3)?)),
            6 => (byt(0)?, byt(2)?, byt(4)?, 1000),
            8 => (byt(0)?, byt(2)?, byt(4)?, alpha_milli(byt(6)?)),
            _ => return None,
        };
        return Some(CssColor::rgba(r, g, bl, a));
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
    if s.eq_ignore_ascii_case("transparent") {
        return Some(CssColor::rgba(0, 0, 0, 0));
    }
    let rgb = match s.to_ascii_lowercase().as_str() {
        "white" | "ivory" | "snow" | "ghostwhite" => 0xff_ffff,
        "whitesmoke" => 0xf5_f5f5,
        "black" => 0x00_0000,
        "red" => 0xff_0000,
        "green" => 0x00_8000,
        "lime" => 0x00_ff00,
        "blue" => 0x00_00ff,
        "navy" => 0x00_0080,
        "yellow" => 0xff_ff00,
        "cyan" | "aqua" => 0x00_ffff,
        "magenta" | "fuchsia" => 0xff_00ff,
        "gray" | "grey" => 0x80_8080,
        "silver" => 0xc0_c0c0,
        "lightgray" | "lightgrey" => 0xd3_d3d3,
        "darkgray" | "darkgrey" => 0xa9_a9a9,
        "dimgray" | "dimgrey" => 0x69_6969,
        "gainsboro" => 0xdc_dcdc,
        "maroon" => 0x80_0000,
        "olive" => 0x80_8000,
        "purple" => 0x80_0080,
        "teal" => 0x00_8080,
        "orange" => 0xff_a500,
        "beige" => 0xf5_f5dc,
        "linen" => 0xfa_f0e6,
        "aliceblue" => 0xf0_f8ff,
        _ => return None,
    };
    Some(CssColor::rgba(
        (rgb >> 16) as u8,
        (rgb >> 8) as u8,
        rgb as u8,
        1000,
    ))
}

/// Return the index immediately after the matching `close` delimiter for `bytes[open_idx] == open`.
fn consume_balanced(bytes: &[u8], open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = open_idx + 1;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
        }
        i += 1;
    }
    (depth == 0).then_some(i)
}

fn parse_transform_hides(val: &str) -> bool {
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
        i = skip_ascii_ws(bytes, i);
        if i >= bytes.len() || bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let args_start = i + 1;
        let Some(end) = consume_balanced(bytes, i, b'(', b')') else {
            break;
        };
        i = end;
        let mut nums = bytes[args_start..end - 1]
            .split(|&b| b == b',')
            .filter_map(|part| {
                let v = std::str::from_utf8(part).ok()?.trim().parse::<f32>().ok()?;
                v.is_finite().then_some(v)
            });
        if name.eq_ignore_ascii_case(b"scale") || name.eq_ignore_ascii_case(b"scale3d") {
            if nums.next().is_some_and(|x| x == 0.0) || nums.next().is_some_and(|y| y == 0.0) {
                return true;
            }
        } else if name.eq_ignore_ascii_case(b"scaleX") || name.eq_ignore_ascii_case(b"scaleY") {
            if nums.next().is_some_and(|v| v == 0.0) {
                return true;
            }
        } else if name.eq_ignore_ascii_case(b"matrix") {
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

#[derive(Clone, Copy)]
#[repr(u8)]
enum BoolProp {
    DisplayNone,
    VisHidden,
    OpacityZero,
    FontSizeZero,
    TextIndentOffscreen,
    ClipZero,
    ClipPathZero,
    TransformHidden,
    OverflowHidden,
    OverflowXHidden,
    OverflowYHidden,
    WidthZero,
    MaxWidthZero,
    HeightZero,
    MaxHeightZero,
    Positioned,
    LeftOffscreen,
    TopOffscreen,
    BgClipText,
}

const fn prop_bit(p: BoolProp) -> u32 {
    1u32 << (p as u8)
}

const HARD_PROP_MASK: u32 = prop_bit(BoolProp::OpacityZero)
    | prop_bit(BoolProp::TextIndentOffscreen)
    | prop_bit(BoolProp::ClipZero)
    | prop_bit(BoolProp::ClipPathZero)
    | prop_bit(BoolProp::TransformHidden);

const STRUCT_PROP_MASK: u32 = prop_bit(BoolProp::DisplayNone) | prop_bit(BoolProp::VisHidden);

const SIZE_PROP_MASK: u32 = prop_bit(BoolProp::WidthZero)
    | prop_bit(BoolProp::MaxWidthZero)
    | prop_bit(BoolProp::HeightZero)
    | prop_bit(BoolProp::MaxHeightZero);

#[derive(Clone, Copy, Default)]
struct CssDeclState {
    bool_set: u32,
    bool_val: u32,
    bool_imp: u32,
    fg_color: CssSlot<Option<CssColor>>,
    bg_color: CssSlot<Option<CssColor>>,
}

#[derive(Clone, Copy)]
enum CssDecl {
    Bool(BoolProp, bool),
    FgColor(Option<CssColor>),
    BgColor(Option<CssColor>),
}

fn parse_css_decl(prop: &str, val: &str) -> Option<CssDecl> {
    use BoolProp::*;
    let bytes = prop.as_bytes();
    if bytes.len() > 24 || !bytes.is_ascii() {
        return None;
    }
    let mut lower = [0u8; 24];
    for (dst, &b) in lower.iter_mut().zip(bytes) {
        *dst = b.to_ascii_lowercase();
    }
    let name = std::str::from_utf8(&lower[..bytes.len()]).ok()?;
    let (kind, pred) = match name {
        "display" => (DisplayNone, val.eq_ignore_ascii_case("none")),
        "visibility" => (VisHidden, eq_any_ci(val, &["hidden", "collapse"])),
        "opacity" => (OpacityZero, parse_css_zero(val)),
        "font-size" => (FontSizeZero, parse_css_zero(val)),
        "text-indent" => (TextIndentOffscreen, is_offscreen_px(val)),
        "clip" => (ClipZero, is_zero_clip_rect(val)),
        "clip-path" => (
            ClipPathZero,
            ["inset(50%", "inset(100%", "circle(0"]
                .iter()
                .any(|p| strip_prefix_ci(val, p).is_some()),
        ),
        "transform" => (TransformHidden, parse_transform_hides(val)),
        "overflow" => (OverflowHidden, val.eq_ignore_ascii_case("hidden")),
        "overflow-x" => (OverflowXHidden, val.eq_ignore_ascii_case("hidden")),
        "overflow-y" => (OverflowYHidden, val.eq_ignore_ascii_case("hidden")),
        "width" => (WidthZero, parse_css_zero(val)),
        "max-width" => (MaxWidthZero, parse_css_zero(val)),
        "height" => (HeightZero, parse_css_zero(val)),
        "max-height" => (MaxHeightZero, parse_css_zero(val)),
        "position" => (Positioned, eq_any_ci(val, &["absolute", "fixed"])),
        "left" => (LeftOffscreen, is_offscreen_px(val)),
        "top" => (TopOffscreen, is_offscreen_px(val)),
        "background-clip" | "-webkit-background-clip" => {
            (BgClipText, val.eq_ignore_ascii_case("text"))
        }
        "color" => return Some(CssDecl::FgColor(parse_css_color(val))),
        // Non-solid `background` shorthands produce `None`, resetting any flat background color.
        "background-color" | "background" => return Some(CssDecl::BgColor(parse_css_color(val))),
        _ => return None,
    };
    Some(CssDecl::Bool(kind, pred))
}

impl CssDeclState {
    #[inline]
    fn set_bool(&mut self, prop: BoolProp, val: bool, imp: bool) {
        let bit = prop_bit(prop);
        if imp || self.bool_imp & bit == 0 {
            self.bool_set |= bit;
            if val {
                self.bool_val |= bit;
            } else {
                self.bool_val &= !bit;
            }
            if imp {
                self.bool_imp |= bit;
            }
        }
    }

    #[inline]
    fn has(self, prop: BoolProp) -> bool {
        self.bool_set & prop_bit(prop) != 0
    }

    #[inline]
    fn flag(self, prop: BoolProp) -> bool {
        self.bool_val & prop_bit(prop) != 0
    }

    fn apply_parsed(&mut self, decl: CssDecl, imp: bool) {
        match decl {
            CssDecl::Bool(BoolProp::OverflowHidden, h) => {
                for p in [
                    BoolProp::OverflowHidden,
                    BoolProp::OverflowXHidden,
                    BoolProp::OverflowYHidden,
                ] {
                    self.set_bool(p, h, imp);
                }
            }
            CssDecl::Bool(kind, v) => self.set_bool(kind, v, imp),
            CssDecl::FgColor(v) => self.fg_color.set(v, imp),
            CssDecl::BgColor(v) => self.bg_color.set(v, imp),
        }
    }

    fn apply_decl(&mut self, prop: &str, raw_val: &str, force_important: bool) {
        let (val, val_imp) = css_priority(raw_val);
        if let Some(decl) = parse_css_decl(prop, val) {
            self.apply_parsed(decl, force_important || val_imp);
        }
    }

    fn apply_inline(&mut self, style: &str) {
        for (prop, raw) in style.split(';').filter_map(|d| d.split_once(':')) {
            self.apply_decl(prop.trim(), raw.trim(), false);
        }
    }

    fn visibility(self, inherit_font: bool, paints_text: bool) -> ElementVisibility {
        let (fg, bg) = (self.fg_color.value.flatten(), self.bg_color.value.flatten());
        let color_cloaked = paints_text
            && fg.is_some_and(|f| {
                (f.is_transparent() && !self.flag(BoolProp::BgClipText))
                    || bg.is_some_and(|b| f.visually_matches(b))
            });
        let overflow = self.bool_val
            & (prop_bit(BoolProp::OverflowHidden)
                | prop_bit(BoolProp::OverflowXHidden)
                | prop_bit(BoolProp::OverflowYHidden))
            != 0;
        let zero_w =
            self.bool_val & (prop_bit(BoolProp::WidthZero) | prop_bit(BoolProp::MaxWidthZero)) != 0;
        let zero_h = self.bool_val
            & (prop_bit(BoolProp::HeightZero) | prop_bit(BoolProp::MaxHeightZero))
            != 0;
        let offscreen = self.bool_val
            & (prop_bit(BoolProp::LeftOffscreen) | prop_bit(BoolProp::TopOffscreen))
            != 0;
        if self.bool_val & HARD_PROP_MASK != 0
            || (!inherit_font && self.flag(BoolProp::FontSizeZero))
            || color_cloaked
            || (overflow && zero_w)
            || (self.flag(BoolProp::Positioned) && offscreen)
        {
            ElementVisibility::HardExcluded
        } else if self.bool_val & STRUCT_PROP_MASK != 0 || (overflow && zero_h) {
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

/// Splits at a separator that is not in brackets or behind a backslash.
fn split_outside_brackets(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let (mut open, mut escaped) = (0u32, false);
    text.split(move |c| {
        if std::mem::take(&mut escaped) {
            return false;
        }
        match c {
            '\\' => escaped = true,
            '(' | '[' => open += 1,
            ')' | ']' => open = open.saturating_sub(1),
            _ => {}
        }
        c == separator && open == 0
    })
}

/// The character that is written behind a backslash: the colon of `\:`, or the 2 of `\32 `.
fn read_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<char> {
    let (mut code, mut digits) = (0, 0);
    while let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) {
        if digits == 6 {
            break;
        }
        (code, digits) = (code * 16 + digit, digits + 1);
        chars.next();
    }
    if digits == 0 {
        return chars.next();
    }
    chars.next_if(char::is_ascii_whitespace);
    Some(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER))
}

/// The classes of an element, for [`SimpleSelector::matches`].
fn sorted_classes(el: &Element) -> Vec<&str> {
    let mut classes: Vec<&str> = el.classes().collect();
    classes.sort_unstable();
    classes.dedup();
    classes
}

impl SimpleSelector {
    /// Reads a selector that is nothing but names, with at least one class or ID.
    fn parse(raw: &str) -> Option<Self> {
        let (names, is_all) = Self::last_part(raw)?;
        let selector = Self::from_names(names)?;
        let has_key = selector.id.is_some() || !selector.classes.is_empty();
        (is_all && has_key).then_some(selector)
    }

    /// The element that a selector is about, without the conditions on it: `p.x` in `:host([open]) > p.x:not(.y)`.
    /// None if that is not an element of the component, or if somebody has to point at something first.
    fn subject(raw: &str) -> Option<Self> {
        if [":hover", ":focus", ":active"]
            .iter()
            .any(|state| raw.contains(state))
            && !raw.contains(":not(")
        {
            return None;
        }
        let (names, _) = Self::last_part(raw)?;
        // The first of the two colons of a pseudo-element has no name behind it.
        let is_elsewhere = |(kind, name): &(char, String)| {
            *kind == ':'
                && (matches!(name.as_str(), "" | "before" | "after") || name.starts_with("host"))
        };
        if names.iter().any(is_elsewhere) {
            return None;
        }
        Self::from_names(names)
    }

    /// The names in the last part of a selector, each with the character in front of it, and whether they are all there
    /// is to it. In `:host([open]) > p.x:not(.y)`, these are `p`, `.x` and `:not`, and there is more to it.
    fn last_part(raw: &str) -> Option<(Vec<(char, String)>, bool)> {
        let (mut names, mut is_all, mut open) = (vec![(' ', String::new())], true, 0u32);
        let mut chars = raw.trim().chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    let c = read_escape(&mut chars)?;
                    if open == 0 {
                        names.last_mut()?.1.push(c);
                    }
                }
                '(' | '[' => (open, is_all) = (open + 1, false),
                ')' | ']' => (open, is_all) = (open.saturating_sub(1), false),
                _ if open > 0 => {}
                '.' | '#' | ':' => {
                    is_all &= c != ':';
                    names.push((c, String::new()));
                }
                '>' | '+' | '~' | ' ' | '\t' | '\r' | '\n' | '\x0c' => {
                    (names, is_all) = (vec![(' ', String::new())], false);
                }
                _ => names.last_mut()?.1.push(c),
            }
        }
        (open == 0).then_some((names, is_all))
    }

    fn from_names(names: Vec<(char, String)>) -> Option<Self> {
        let mut selector = Self {
            tag: None,
            id: None,
            classes: Vec::new(),
            specificity: (0, 0, 0),
        };
        for (kind, name) in names {
            match kind {
                '.' | '#' if name.is_empty() => return None,
                '.' => selector.classes.push(name),
                '#' => selector.id = Some(name),
                ' ' if !matches!(name.as_str(), "" | "*") => {
                    selector.tag = Some(name.to_ascii_lowercase());
                }
                _ => {}
            }
        }
        selector.specificity = (
            u16::from(selector.id.is_some()),
            selector.classes.len() as u16,
            u16::from(selector.tag.is_some()),
        );
        Some(selector)
    }

    fn matches(&self, el: &Element, sorted_classes: &[&str]) -> bool {
        self.tag
            .as_ref()
            .is_none_or(|tag| el.name().eq_ignore_ascii_case(tag))
            && self
                .id
                .as_deref()
                .is_none_or(|id| el.attr("id") == Some(id))
            && self
                .classes
                .iter()
                .all(|class| sorted_classes.binary_search(&class.as_str()).is_ok())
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
    /// The brackets hold something that is no condition, so nobody knows whether they are true.
    unknown: bool,
}

impl MediaFrame {
    fn new(negate: bool) -> Self {
        Self {
            negate,
            or_acc: None,
            and_acc: None,
            expect_term: true,
            unknown: false,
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
        if self.unknown {
            return None;
        }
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

    let start_query = |idx: &mut usize| {
        *idx = skip_ascii_ws(bytes, *idx);
        if let Some(next) = match_media_kw(bytes, *idx, b"not") {
            *idx = next;
            MediaFrame::new(true)
        } else {
            if let Some(next) = match_media_kw(bytes, *idx, b"only") {
                *idx = next;
            }
            MediaFrame::new(false)
        }
    };

    let (mut stack, mut invalid) = (vec![start_query(&mut i)], false);
    while i < bytes.len() {
        i = skip_ascii_ws(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b',' if stack.len() == 1 => {
                let finished = stack.pop().unwrap().finish();
                comma_acc = Some(comma_acc.map_or(finished, |acc| combine_or(acc, finished)));
                i += 1;
                stack.push(start_query(&mut i));
            }
            // Only the whole list has commas. The word below would be empty and `i` stay here.
            b',' => {
                stack.last_mut().unwrap().unknown = true;
                i += 1;
            }
            b'(' => {
                let inner = skip_ascii_ws(bytes, i + 1);
                if inner < bytes.len() && bytes[inner] == b'(' {
                    stack.push(MediaFrame::new(false));
                    i = inner;
                } else if let Some(after_not) = match_media_kw(bytes, inner, b"not") {
                    stack.push(MediaFrame::new(true));
                    i = after_not;
                } else if let Some(end) = consume_balanced(bytes, i, b'(', b')') {
                    let val = media_feature(lower[i + 1..end - 1].trim());
                    stack.last_mut().unwrap().push_value(val);
                    i = end;
                } else {
                    invalid = true;
                    break;
                }
            }
            b')' if stack.len() > 1 => {
                let val = stack.pop().unwrap().finish();
                stack.last_mut().unwrap().push_value(val);
                i += 1;
            }
            b')' => {
                invalid = true;
                break;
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
                let start = i;
                let len = bytes[i..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b','))
                    .unwrap_or(bytes.len() - i);
                i += len;
                let val = match &lower[start..i] {
                    "" | "all" | "screen" => Some(true),
                    "print" | "speech" | "tty" | "tv" | "projection" | "handheld" | "braille"
                    | "embossed" | "aural" => Some(false),
                    _ => None,
                };
                top.push_value(val);
            }
        }
    }

    // Unbalanced parens leave extra frames on the stack or set `invalid`.
    let final_query = (!invalid && stack.len() == 1)
        .then(|| stack.pop().unwrap().finish())
        .flatten();
    comma_acc.map_or(final_query, |acc| combine_or(acc, final_query))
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
    /// Of a component: what rules with selectors that cannot be read here may show again.
    unread: Option<Vec<StyleRule>>,
}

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

    pub(in crate::extract) fn from_doc(doc: &Html) -> Self {
        Self::default().read(doc.tree.root())
    }

    /// The sheet of a shadow root. In components, selectors like `:host([open]) .panel` are the rule.
    pub(super) fn of_component(root: NodeRef<'_>) -> Self {
        let sheet = Self {
            unread: Some(Vec::new()),
            ..Self::default()
        };
        sheet.read(root)
    }

    fn read(self, root: NodeRef<'_>) -> Self {
        let mut sheet = self;
        let mut budget = MAX_STYLE_TOTAL_BYTES;
        let mut waiting: Vec<NodeRef<'_>> = root.children().rev().collect();
        while let Some(node) = waiting.pop() {
            if budget == 0 || sheet.rules.len() >= MAX_STYLE_RULES {
                break;
            }
            let name = node.value().as_element().map(Element::name);
            if name != Some("style") {
                // These have styles of their own, or none.
                if !matches!(name, Some("template" | "noscript" | "svg")) {
                    waiting.extend(node.children().rev());
                }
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
            i = skip_ascii_ws(bytes, i);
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
                    let Some(end) = consume_balanced(bytes, i, b'{', b'}') else {
                        break;
                    };
                    i = end;
                    if media_nesting < MAX_MEDIA_NESTING
                        && strip_prefix_ci(prelude, "@media")
                            .is_some_and(|query| media_query_matches(query) == Some(true))
                    {
                        self.parse_sheet(&css[body_start..end - 1], media_nesting + 1);
                    }
                }
                continue;
            }
            let sel_start = i;
            let Some(brace_off) = bytes[i..].iter().position(|&b| b == b'{') else {
                break;
            };
            i += brace_off;
            let sel_str = &css[sel_start..i];
            let body_start = i + 1;
            let Some(end) = consume_balanced(bytes, i, b'{', b'}') else {
                break;
            };
            i = end;
            let body = &css[body_start..end - 1];
            let bounded_body = &body
                [..crate::extract::floor_char_boundary(body, body.len().min(MAX_STYLE_DECL_BYTES))];
            let mut decls: Vec<_> = bounded_body
                .split(';')
                .filter_map(|item| {
                    let (k, v) = item.split_once(':')?;
                    let (val, imp) = css_priority(v.trim());
                    Some((parse_css_decl(k.trim(), val)?, imp))
                })
                .collect();
            if decls.is_empty() {
                continue;
            }
            let shows = decls
                .iter()
                .any(|(decl, _)| matches!(decl, CssDecl::Bool(_, false)));
            let mut decls_idx = None;
            for raw_sel in split_outside_brackets(sel_str, ',') {
                if self.rules.len() >= MAX_STYLE_RULES {
                    break;
                }
                let read = SimpleSelector::parse(raw_sel);
                let unread = match (&read, &self.unread) {
                    (None, Some(unread)) if shows && unread.len() < MAX_UNREAD_RULES => {
                        SimpleSelector::subject(raw_sel)
                    }
                    _ => None,
                };
                if read.is_none() && unread.is_none() {
                    continue;
                }
                let block_idx = *decls_idx.get_or_insert_with(|| {
                    let next = self.decl_blocks.len();
                    self.decl_blocks.push(std::mem::take(&mut decls));
                    next
                });
                let Some(selector) = read else {
                    if let (Some(rules), Some(selector)) = (&mut self.unread, unread) {
                        rules.push(StyleRule {
                            selector,
                            decls_idx: block_idx,
                        });
                    }
                    continue;
                };
                let idx = self.rules.len();
                // Index each selector under ONE necessary key: ID if present, else first class.
                let key = match (&selector.id, selector.classes.first()) {
                    (Some(id), _) => self.by_id.entry(id.clone()),
                    (None, Some(class)) => self.by_class.entry(class.clone()),
                    (None, None) => continue,
                };
                key.or_default().push(idx);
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

    /// Whether the sheet hides the element in any way.
    pub(in crate::extract) fn hides(&self, el: &Element) -> bool {
        self.classify_element(el, false)
            .is_some_and(|visibility| visibility != ElementVisibility::Visible)
    }

    /// A `style` that hides the element if the sheet of its component does. Where a rule that cannot be read here may
    /// show it again, the sheet does not hide it.
    pub(super) fn hiding_style(&self, el: &Element) -> Option<&'static str> {
        let mut state = self.state(el)?;
        // Slots have no box and custom elements are inline, unless the sheet has a `display` for them.
        if !state.has(BoolProp::DisplayNone) {
            if el.name() == "slot" {
                state.bool_val &= prop_bit(BoolProp::VisHidden);
            } else if el.name().contains('-') {
                state.bool_val &= !(SIZE_PROP_MASK | prop_bit(BoolProp::TransformHidden));
            }
        }
        // `font-size: 0` is for the gaps between inline blocks, which have a size of their own.
        let hiding = match state.visibility(true, paints_text(el)) {
            ElementVisibility::Visible => return None,
            ElementVisibility::StructuralDisclosureHidden => "display:none",
            ElementVisibility::HardExcluded => "opacity:0",
        };
        let classes = sorted_classes(el);
        for rule in self.unread.iter().flatten() {
            if rule.selector.matches(el, &classes) {
                for &(decl, imp) in &self.decl_blocks[rule.decls_idx] {
                    if matches!(decl, CssDecl::Bool(_, false)) {
                        state.apply_parsed(decl, imp);
                    }
                }
            }
        }
        (state.visibility(true, paints_text(el)) != ElementVisibility::Visible).then_some(hiding)
    }

    pub(super) fn classify_element(
        &self,
        el: &Element,
        inherit_font: bool,
    ) -> Option<ElementVisibility> {
        let state = self.state(el)?;
        Some(state.visibility(inherit_font, paints_text(el)))
    }

    /// What the rules for the element and its own `style` come to, if there are any such rules.
    fn state(&self, el: &Element) -> Option<CssDeclState> {
        if self.rules.is_empty() || el.attr(IN_COMPONENT).is_some() {
            return None;
        }
        let classes = sorted_classes(el);
        let of_id = el.attr("id").and_then(|id| self.by_id.get(id));
        let of_classes = classes.iter().filter_map(|class| self.by_class.get(*class));
        let mut matched: Vec<usize> = of_id
            .into_iter()
            .chain(of_classes)
            .flatten()
            .copied()
            .take(MAX_RULES_PER_ELEMENT)
            .filter(|&rule| self.rules[rule].selector.matches(el, &classes))
            .collect();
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
        Some(state)
    }
}

/// Extract sanitized visible text within `node` up to `max_bytes`, skipping all non-visible
/// subtrees and halting traversal as soon as `max_bytes` is reached.
pub(crate) fn extract_bounded_visible_text(node: NodeRef<'_>, max_bytes: usize) -> Option<String> {
    extract_bounded_visible_text_opt(node, max_bytes, None)
}

/// Stylesheet-aware variant of [`extract_bounded_visible_text`] that also excludes descendants
/// hidden by active static `<style>` rules.
pub(crate) fn extract_bounded_visible_text_with_stylesheet(
    node: NodeRef<'_>,
    max_bytes: usize,
    stylesheet: &StaticStylesheet,
) -> Option<String> {
    extract_bounded_visible_text_opt(node, max_bytes, Some(stylesheet))
}

fn extract_bounded_visible_text_opt(
    node: NodeRef<'_>,
    max_bytes: usize,
    stylesheet: Option<&StaticStylesheet>,
) -> Option<String> {
    let mut out = String::with_capacity(max_bytes.min(128));
    walk_bounded_visible_text(node, max_bytes, &mut out, stylesheet, |_| false);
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
                    if ch.is_whitespace()
                        || (crate::extract::is_stripped_control(ch)
                            && matches!(ch, '\t' | '\n' | '\r'))
                    {
                        pending_space |= !out.is_empty();
                    } else if !crate::extract::is_stripped_control(ch) {
                        let need = usize::from(pending_space) + ch.len_utf8();
                        if out.len() + need > max_bytes {
                            return;
                        }
                        if pending_space {
                            out.push(' ');
                            pending_space = false;
                        }
                        out.push(ch);
                    }
                }
            }
            Node::Element(el)
                if skip(el)
                    || classify_element_visibility(el) != ElementVisibility::Visible
                    || stylesheet.is_some_and(|sheet| {
                        sheet
                            .classify_element(el, false)
                            .is_some_and(|v| v != ElementVisibility::Visible)
                    }) => {}
            _ => stack.extend(node.children().rev()),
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

pub(super) const fn first_alpha_mask(patterns: &[&str]) -> u32 {
    let mut mask = 0u32;
    let mut i = 0;
    while i < patterns.len() {
        let first = patterns[i].as_bytes()[0];
        assert!(first.is_ascii_lowercase());
        mask |= 1 << (first - b'a');
        i += 1;
    }
    mask
}

pub(super) fn has_word_prefix_ci(val: &str, patterns: &[&str], first_mask: u32) -> bool {
    let bytes = val.as_bytes();
    let mut in_word = false;
    for (i, &byte) in bytes.iter().enumerate() {
        let starts_word = !in_word && byte.is_ascii_alphabetic();
        in_word = byte.is_ascii_alphanumeric();
        let lower = byte | 0x20;
        if starts_word
            && first_mask & (1 << (lower - b'a')) != 0
            && patterns.iter().any(|pat| {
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

fn has_boilerplate_pattern(val: &str) -> bool {
    const FIRST: u32 = first_alpha_mask(BOILERPLATE_ATTR_PATTERNS);
    has_word_prefix_ci(val, BOILERPLATE_ATTR_PATTERNS, FIRST)
}

#[cfg(test)]
mod boilerplate_equivalence {
    use super::*;

    fn contains_word_prefix_ci(haystack: &str, needle: &str) -> bool {
        let (h, n) = (haystack.as_bytes(), needle.as_bytes());
        if n.is_empty() || h.len() < n.len() {
            return false;
        }
        (0..=h.len() - n.len()).any(|i| {
            (i == 0 || !h[i - 1].is_ascii_alphanumeric())
                && h[i].eq_ignore_ascii_case(&n[0])
                && h[i..i + n.len()].eq_ignore_ascii_case(n)
        })
    }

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

/// From which width on the classes of a breakpoint count, in Tailwind and Bootstrap.
fn breakpoint_px(name: &str) -> Option<f32> {
    Some(match name {
        "xs" => 480.0,
        "sm" => 640.0,
        "md" => 768.0,
        "lg" => 1024.0,
        "xl" => 1280.0,
        "2xl" | "xxl" => 1536.0,
        _ => return None,
    })
}

/// Variants of Tailwind that are one word, but not about the width of something. All others are names that a site has
/// for its own breakpoints, such as `desktop`.
#[rustfmt::skip]
const STATE_VARIANTS: &[&str] = &[
    "active", "after", "autofill", "backdrop", "before", "checked", "dark", "default", "disabled", "empty", "enabled",
    "even", "file", "first", "focus", "hover", "indeterminate", "inert", "invalid", "landscape", "last", "light", "ltr",
    "marker", "noscript", "odd", "only", "open", "optional", "placeholder", "portrait", "print", "required", "rtl",
    "selection", "starting", "target", "valid", "visited",
];

/// From which width on a variant such as the `md` of `md:flex` counts. None if the screen is not that wide, or if it is
/// about something else. How wide a container is, nobody knows without a browser, so it is taken to be wide enough.
fn variant_px(variant: &str) -> Option<f32> {
    let is_word = |name: &str| name.bytes().all(|b| b.is_ascii_alphanumeric());
    let at_least = variant.strip_prefix("min-");
    let width = if let Some(px) = breakpoint_px(at_least.unwrap_or(variant)) {
        px
    } else if let Some(length) = at_least.and_then(|name| name.strip_prefix('[')) {
        css_length_px(length.trim_end_matches(']'))?
    } else if variant.starts_with('@') && !variant.starts_with("@max-")
        || is_word(variant) && !STATE_VARIANTS.contains(&variant)
    {
        SCREEN_WIDTH_PX
    } else {
        return None;
    };
    (width <= SCREEN_WIDTH_PX).then_some(width)
}

/// Whether a class shows an element, or hides it. None if it is not about that.
fn display_shows(value: &str) -> Option<bool> {
    match value {
        "hidden" | "none" => Some(false),
        "block" | "inline-block" | "inline" | "flex" | "inline-flex" | "grid" | "inline-grid"
        | "contents" | "flow-root" | "list-item" | "table" | "inline-table" | "table-row"
        | "table-cell" | "table-caption" | "table-row-group" => Some(true),
        _ => None,
    }
}

/// What classes like `md:flex` and `lg:hidden` of Tailwind or `d-md-flex` and `md:d-flex` of Bootstrap do on the screen,
/// and from which width on.
fn display_on_screen(class: &str) -> Option<(f32, bool)> {
    let bootstrap = class.strip_prefix("d-");
    if let Some((breakpoint, value)) = bootstrap.and_then(|rest| rest.split_once('-')) {
        return Some((breakpoint_px(breakpoint)?, display_shows(value)?));
    }
    let (mut width, mut last) = (None, "");
    for (i, part) in split_outside_brackets(class, ':').enumerate() {
        if i > 0 {
            width = Some(variant_px(last)?.max(width.unwrap_or(0.0)));
        }
        last = part;
    }
    let value = last.trim_matches('!');
    let shows = display_shows(value.strip_prefix("d-").unwrap_or(value))?;
    Some((width?, shows))
}

/// Whether the classes hide an element on a wide screen, as far as their names tell.
pub(crate) fn has_disclosure_hidden_class(class_attr: &str) -> bool {
    let any_tok = |pred: &dyn Fn(&str) -> bool| class_attr.split_whitespace().any(pred);
    let has_tok = |target: &str| any_tok(&|t| t.eq_ignore_ascii_case(target));
    // The rules for wider screens come later in a sheet, so they win.
    let is_shown_again = || {
        let displays = class_attr.split_whitespace().filter_map(display_on_screen);
        let widest = displays.max_by(|(a, _), (b, _)| a.total_cmp(b));
        widest.is_some_and(|(_, shows)| shows)
    };
    ((has_tok("hidden") || has_tok("d-none")) && !is_shown_again())
        || (has_tok("tab-pane") && !has_tok("active") && !has_tok("show"))
        || (has_tok("is-hidden")
            && !any_tok(&|t| {
                ["is-block-", "is-flex-", "is-inline-"]
                    .iter()
                    .any(|p| starts_with_ascii_ci(t, p))
                    && ["-tablet", "-desktop", "-widescreen", "-fullhd"]
                        .iter()
                        .any(|s| ends_with_ascii_ci(t, s))
            }))
}

#[cfg(test)]
mod wide_screen_tests {
    use super::super::super::html_tree::Html;
    use super::{has_disclosure_hidden_class, StaticStylesheet};

    fn hides(css: &str, class: &str) -> bool {
        let html = Html::parse_document(&format!("<style>{css}</style><p id=q class='{class}'>"));
        let sheet = StaticStylesheet::from_doc(&html);
        let mut elements = html.elements().map(|(_, element)| element);
        let paragraph = elements.find(|element| element.name() == "p");
        sheet.hides(paragraph.expect("it was just written"))
    }

    #[test]
    fn escaped_names_are_read() {
        let hidden = ".hidden{display:none}";
        for (css, class) in [
            (
                r"@media (min-width:48rem){.md\:block{display:block}}",
                "md:block",
            ),
            (
                r"@media (min-width:96rem){.\32xl\:block{display:block}}",
                "2xl:block",
            ),
            (
                r"@media (min-width:96rem){.\32 xl\:block{display:block}}",
                "2xl:block",
            ),
            (
                r"@media (min-width:96rem){.\000032xl\:block{display:block}}",
                "2xl:block",
            ),
            (r".min-\[9\.5px\]\:flex{display:flex}", "min-[9.5px]:flex"),
            (r".a,.\[a\,b\]\:flex{display:flex}", "[a,b]:flex"),
            (r".\@md\:block{display:block}", "@md:block"),
            (r"p.w-1\/2#q{display:block}", "w-1/2"),
            (r".gr\F6\DF e{display:block}", "größe"),
        ] {
            let css = format!("{hidden}{css}");
            assert!(!hides(&css, &format!("hidden {class}")), "{css}");
            assert!(hides(&css, "hidden"), "{css}");
        }
        // Each of these has more to it than its names.
        for css in [
            r".md\:block:hover{display:block}",
            r".x .md\:block{display:block}",
            r".md\:block>p{display:block}",
            r".md\:block[open]{display:block}",
            r"@media (max-width:48rem){.md\:block{display:block}}",
            r"@media print{.md\:block{display:block}}",
            r".md\:block\",
        ] {
            assert!(hides(&format!("{hidden}{css}"), "hidden md:block"), "{css}");
        }
        let css = r"@media (min-width:48rem){.md\:hidden{display:none}}";
        assert!(hides(css, "flex md:hidden"));
        assert!(!hides(css, "flex"));
    }

    #[test]
    fn large_sheets_are_read_to_the_end() {
        let many: String = (0..6_000)
            .map(|i| format!(r".w-{i}\/7{{width:{i}px;color:#{:06x}}}", i * 7))
            .collect();
        let css = format!(r".hidden{{display:none}}{many}.md\:block{{display:block}}");
        assert!(css.len() > 200_000);
        assert!(!hides(&css, "hidden md:block w-5999/7"));
        assert!(hides(&css, "hidden w-5999/7"));
    }

    #[test]
    fn class_names_say_what_is_hidden_on_a_wide_screen() {
        for class in [
            "hidden",
            "flex hidden",
            "HIDDEN",
            "hidden md:p-4",
            "hidden lg:hidden",
            "hidden sm:block xl:hidden",
            "hidden xl:hidden sm:block",
            "hidden max-md:block",
            "hidden sm:max-md:block",
            "hidden @max-md:block",
            "hidden min-[2000px]:block",
            "hidden group-hover:block",
            "hidden md:hover:block",
            "hidden data-[state=open]:block",
            "hidden [&_p]:block",
            "hidden dark:block",
            "hidden print:block",
            "hidden open:block",
            "d-none",
            "d-none d-lg-none",
            "d-none d-sm-block d-xl-none",
            "d-none d-print-block",
            "d-none print:d-block",
            "tab-pane",
            "is-hidden",
        ] {
            assert!(has_disclosure_hidden_class(class), "{class}");
        }
        for class in [
            "",
            "overflow-hidden",
            "lg:hidden",
            "hidden sm:block",
            "md:!flex hidden",
            "hidden md:flex!",
            "hidden xs:inline-flex",
            "hidden 3xl:grid",
            "hidden md:hidden lg:table-cell",
            "hidden sm:max-md:hidden md:contents",
            "hidden min-[900px]:flex",
            "hidden min-[56.25rem]:flex",
            "hidden @md:block",
            "hidden @min-[1024px]:flex",
            "hidden @3xl/stage:flex",
            "hidden desktop:block",
            "d-none d-md-block",
            "d-none d-xl-inline-flex d-sm-none",
            "d-none lg:d-flex",
            "tab-pane active",
            "is-hidden is-block-desktop",
        ] {
            assert!(!has_disclosure_hidden_class(class), "{class}");
        }
    }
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
            // Only the whole list has commas. In brackets, one makes that condition unknown.
            (" ((min-width: 1px), print)", None),
            (" ((max-width: 1px), print)", None),
            (" not ((max-width: 1px), print)", None),
            (" (not ((max-width: 1px), print))", None),
            (
                " ((min-width: 1px), print) and (max-width: 10px)",
                Some(false),
            ),
            (" ((min-width: 1px), print), screen", Some(true)),
            (" (((a),b),c)", None),
            (" ((a),,", None),
            (" (not ,x", None),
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
                .filter(|&i| sheet.rules[i].selector.matches(el, &sorted_classes(el)))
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
