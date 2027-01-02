use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

use crate::contains_ascii_ci;

use super::html_tree::{has_ancestor_tag, Element, Html, Node, NodeId, NodeRef};

use super::resources::{index_resources_in_subtree, ResourceDescriptor};
use super::ui_gates::UiGateDescriptor;
use super::url::{document_base, UrlBudget, MAX_URL_BYTES};
use super::{ExtractionScope, OutputFormat, RevealPolicy};
use disclosures::{finalize_ui_gates, plan_disclosures_and_gates, DisclosurePlan, GateNotes};

mod component_styles;
mod disclosures;
mod mathml;
mod media_and_tables;
pub(in crate::extract) use mathml::OMITTED as MATH_OMITTED;
mod metrics;
mod navigation;
pub(crate) use navigation::{Navigation, NavigationOutput};
mod prune;
mod repair;
mod root;
mod table_layout;
pub(in crate::extract) mod table_trace;
pub(in crate::extract) use table_layout::{layout_table, TableBudget, TableLayout};
#[cfg(test)]
mod tests;

pub(in crate::extract) use component_styles::settle as settle_component_styles;
pub(crate) use media_and_tables::*;
pub use media_and_tables::{may_contain_meta_refresh, parse_best_srcset_url};
pub use metrics::NodeMetrics;
pub(crate) use metrics::*;
pub(in crate::extract) use prune::*;
pub(crate) use root::*;
#[derive(Debug, Clone, Copy, Default)]
pub struct DomTextMetrics {
    pub visible_text_len: usize,
    pub unhidden_visible_text_len: usize,
    pub non_chrome_visible_text_len: usize,
    pub prose_bytes: usize,
    pub script_count: usize,
    pub js_script_count: usize,
    pub has_pending_content: bool,
    pub has_plain_busy_skeleton: bool,
    pub has_empty_spa_root: bool,
    pub empty_custom_element_count: usize,
    pub has_custom_skeleton_element: bool,
    pub reactive_binding_total: usize,
    pub reactive_binding_empty: usize,
    pub has_large_hydration_payload: bool,
    pub has_password_input: bool,
    pub has_visible_password_input: bool,
    pub has_visible_login_form: bool,
}

#[inline]
fn is_main_landmark(el: &Element) -> bool {
    el.name() == "main" || has_role_token(el, &["main"])
}

/// Unified structural visibility classification shared across pruning, disclosure rescue,
/// and UI-gate indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementVisibility {
    /// No structural hiding or hard exclusion signal on this element.
    Visible,
    /// Hidden solely by a recoverable disclosure mechanism (`[hidden]`, `[aria-hidden="true"]`,
    /// inline `display: none` / `visibility: hidden`, or `hidden`/`d-none`/`is-hidden` classes).
    StructuralDisclosureHidden,
    /// Disqualified from rescue, control eligibility, and visible text.
    HardExcluded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RescuedPanelKind {
    Tab,
    Disclosure,
}

#[derive(Debug, Clone)]
pub(crate) struct RescuedPanelMeta {
    pub(crate) kind: RescuedPanelKind,
    pub(crate) label: String,
    pub(crate) was_hidden: bool,
    pub(crate) heading_level: u8,
    /// Levels added to headings inside the panel so they nest under its own heading.
    pub(crate) inner_heading_shift: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentMetadata {
    pub author: Option<String>,
    pub published_date: Option<String>,
    pub is_paid_content: bool,
}

/// HTML document parsed once via `html5ever` into a compact arena for metrics,
/// link discovery, and pruned extraction.
#[derive(Clone)]
pub struct ParsedHtml {
    doc: Html,
    tree_rewritten: bool,
    shadow_roots_capped: bool,
    text_metrics_cache: OnceLock<DomTextMetrics>,
}

#[derive(Default)]
pub(super) struct RenderNotes {
    pub(super) gates: GateNotes,
    pub(super) urls_omitted: bool,
    pub(super) tables_clipped: bool,
    pub(super) math_omitted: bool,
    pub(super) structure: Option<super::structure::DocumentStructure>,
    pub(super) anchor_offset: Option<usize>,
    /// Whether the output was rendered with the anchor in it.
    pub(super) anchor_placed: bool,
}

/// One budget per projection, including any embedded HTML fragments.
#[derive(Default)]
pub(super) struct ExpansionBudget {
    pub(super) urls: UrlBudget,
    pub(super) resources: UrlBudget,
    tables: TableBudget,
}

impl ExpansionBudget {
    pub(super) fn note_limits(&self, document: &mut super::ExtractedDocument) {
        document.note_expansion_limits(
            self.urls.omitted() || self.resources.omitted(),
            self.tables.clipped(),
        );
    }
}

pub use crate::surface::LinkPriority;

fn inherited_priority(node: NodeRef<'_>, tag: &Element, parent: LinkPriority) -> LinkPriority {
    if parent == LinkPriority::Chrome {
        return parent;
    }
    if matches!(tag.name(), "nav" | "header" | "footer" | "menu")
        || has_role_token(
            tag,
            &["navigation", "menubar", "menu", "banner", "contentinfo"],
        )
        || [tag.attr("class"), tag.attr("id")]
            .into_iter()
            .flatten()
            .flat_map(str::split_ascii_whitespace)
            .any(|t| {
                eq_any_ci(
                    t,
                    &[
                        "navbar",
                        "nav-bar",
                        "topbar",
                        "top-bar",
                        "menu",
                        "mainmenu",
                        "main-menu",
                        "submenu",
                        "site-nav",
                        "topnav",
                        "nav",
                    ],
                )
            })
        || (tag.name() == "table" && navigation_table(node, true))
    {
        LinkPriority::Chrome
    } else if matches!(tag.name(), "main" | "article") || has_role_token(tag, &["main", "article"])
    {
        LinkPriority::Content
    } else {
        parent
    }
}

/// Chromium's built-in PDF viewer extension.
const PDF_VIEWER_EXTENSION: &str = "chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/";

/// Whether a rendered page is the frame in which Chromium shows a PDF: it has no text, and either
/// loads the viewer extension's stylesheet or embeds the document under an internal ID.
pub(crate) fn is_pdf_viewer(html: &str, parsed: &mut Option<ParsedHtml>) -> bool {
    (html.contains(PDF_VIEWER_EXTENSION) || contains_ascii_ci(html.as_bytes(), b"internalid"))
        && parsed
            .get_or_insert_with(|| ParsedHtml::parse(html))
            .is_pdf_viewer()
}

impl ParsedHtml {
    pub fn parse(html: &str) -> Self {
        Self::parse_with_source(html, |_| ()).0
    }

    /// Inspect the original markup before shadow and streaming rewrites,
    /// then pass the same tree on to navigation and extraction.
    pub(crate) fn parse_with_source<T>(html: &str, inspect: impl FnOnce(&Html) -> T) -> (Self, T) {
        let mut doc = Html::parse_document(html);
        let inspected = inspect(&doc);
        let mut tree_rewritten = false;
        let mut shadow_roots_capped = false;
        if contains_ascii_ci(html.as_bytes(), b"shadowrootmode") {
            shadow_roots_capped = unwrap_declarative_shadow_dom(&mut doc);
            tree_rewritten = true;
        }
        if html.contains("$RC(") || html.contains("$RS(") {
            resolve_react_streaming_ssr(&mut doc);
            tree_rewritten = true;
        }
        if tree_rewritten {
            // What was put into slots or placeholders may be deeper now.
            doc.limit_depth();
        }
        (
            Self {
                doc,
                tree_rewritten,
                shadow_roots_capped,
                text_metrics_cache: OnceLock::new(),
            },
            inspected,
        )
    }

    fn is_pdf_viewer(&self) -> bool {
        let elements = || {
            self.doc
                .root_element()
                .descendants()
                .filter_map(|node| node.value().as_element())
        };
        let shows_viewer = elements().any(|element| match element.name() {
            "link" => element
                .attr("href")
                .is_some_and(|href| href.starts_with(PDF_VIEWER_EXTENSION)),
            "embed" => {
                element.attr("internalid").is_some()
                    && element
                        .attr("type")
                        .is_some_and(|mime| mime.eq_ignore_ascii_case("application/pdf"))
            }
            _ => false,
        });
        shows_viewer
            && self
                .doc
                .root_element()
                .text()
                .all(|text| text.trim().is_empty())
    }

    /// Consumers of source markup must not observe nodes moved by shadow
    /// DOM expansion or React streaming recovery.
    pub(crate) fn original_document(&self) -> Option<&Html> {
        (!self.tree_rewritten).then_some(&self.doc)
    }

    pub(super) fn tree_rewritten(&self) -> bool {
        self.tree_rewritten
    }

    pub(super) fn shadow_roots_capped(&self) -> bool {
        self.shadow_roots_capped
    }

    pub(super) fn html(&self) -> &Html {
        &self.doc
    }

    pub(super) fn opening_masthead(&self) -> Option<String> {
        let heading = self
            .doc
            .root_element()
            .descendants()
            .find(|n| n.value().as_element().is_some_and(|e| e.name() == "h1"))?;
        let el = heading.value().as_element()?;
        let next = heading.next_siblings().find(|n| n.value().is_element())?;
        let article_kicker = has_class_token(el, "small")
            && heading
                .parent()
                .and_then(|p| p.value().as_element())
                .is_some_and(|p| p.name() == "article" || has_class_token(p, "article"));
        if next.value().as_element()?.name() != "h1"
            || !(article_kicker
                || has_class_token(el, "masthead")
                || has_class_token(el, "site-title"))
        {
            return None;
        }
        collapsed_node_text(heading)
    }

    pub fn title(&self) -> Option<String> {
        let (title_el, _) = self
            .doc
            .elements()
            .find(|&(node, el)| el.name() == "title" && has_ancestor_tag(node, "head"))?;
        collapsed_node_text(title_el)
    }

    /// Some saved HTML fragments put the document title outside the head.
    /// Never promote an embedded graphic or template title to page metadata.
    pub(crate) fn fallback_titles(&self) -> impl Iterator<Item = String> + '_ {
        self.doc.elements().filter_map(|(node, el)| {
            if el.name() != "title"
                || node.ancestors().any(|a| {
                    matches!(a.value(), Node::Fragment)
                        || a.value()
                            .as_element()
                            .is_some_and(|el| matches!(el.name(), "svg" | "math" | "template"))
                })
            {
                return None;
            }
            collapsed_node_text(node)
        })
    }

    /// Extract document provenance (`author`, normalized `published_date`) and structured
    /// paywall declaration (`isAccessibleForFree: false`) from HTML `<meta>` tags and JSON-LD.
    pub fn document_metadata(&self) -> DocumentMetadata {
        self.scan_head_and_metadata(false, false).1
    }

    /// Single-pass extraction of `<title>`, `DocumentMetadata` (`<meta>` + JSON-LD), and
    /// effective base URL (`<base href>`), avoiding repeated full-DOM element scans.
    pub(crate) fn extract_head_and_metadata(
        &self,
        page_url: &Url,
    ) -> (Option<String>, DocumentMetadata, Url) {
        let want_base = page_url.as_str() != super::url::OFFLINE_NO_BASE_URL;
        let (title, meta, base_href) = self.scan_head_and_metadata(true, want_base);
        let effective_base = document_base(page_url, base_href);
        (title, meta, effective_base)
    }

    fn scan_head_and_metadata(
        &self,
        want_title: bool,
        want_base: bool,
    ) -> (Option<String>, DocumentMetadata, Option<&str>) {
        let mut title_node: Option<NodeRef<'_>> = None;
        let mut saw_base_href = false;
        let mut base_href = None;

        let mut citation_authors: Vec<String> = Vec::new();
        let mut meta_authors: Vec<String> = Vec::new();
        let mut meta_date_primary: Option<String> = None;
        let mut meta_date_secondary: Option<String> = None;

        let mut ld_person_author: Option<String> = None;
        let mut ld_fallback_author: Option<String> = None;
        let mut ld_date: Option<String> = None;
        let mut is_paid_content = false;
        let mut scanned_scripts = 0usize;

        for (node, val) in self.doc.elements() {
            match val.name() {
                "title" if want_title && title_node.is_none() => {
                    if has_ancestor_tag(node, "head") {
                        title_node = Some(node);
                    }
                }
                "base" if want_base && !saw_base_href => {
                    if let Some(href) = val.attr("href") {
                        saw_base_href = true;
                        let trimmed = href.trim();
                        if !trimmed.is_empty() {
                            base_href = Some(trimmed);
                        }
                    }
                }
                "meta" => {
                    let Some(raw_content) =
                        val.attr("content").map(str::trim).filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if val
                        .attr("itemprop")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("isaccessibleforfree"))
                        && raw_content.eq_ignore_ascii_case("false")
                    {
                        is_paid_content = true;
                    }
                    let Some(key_raw) = val
                        .attr("name")
                        .or_else(|| val.attr("property"))
                        .map(str::trim)
                    else {
                        continue;
                    };
                    let mut key_buf = [0u8; 32];
                    if key_raw.is_empty() || key_raw.len() > key_buf.len() {
                        continue;
                    }
                    for (dst, &src) in key_buf.iter_mut().zip(key_raw.as_bytes()) {
                        *dst = src.to_ascii_lowercase();
                    }
                    match &key_buf[..key_raw.len()] {
                        b"citation_author" => {
                            if let Some(author) = normalize_meta_author(raw_content) {
                                if citation_authors.len() < 4
                                    && !citation_authors
                                        .iter()
                                        .any(|existing| existing.eq_ignore_ascii_case(&author))
                                {
                                    citation_authors.push(author);
                                }
                            }
                        }
                        b"author" | b"article:author" | b"dc.creator" | b"dcterms.creator"
                        | b"parsely-author" | b"byl" => {
                            if let Some(name) = normalize_meta_author(raw_content) {
                                if meta_authors.len() < 4
                                    && !meta_authors.iter().any(|v| v.eq_ignore_ascii_case(&name))
                                {
                                    meta_authors.push(name);
                                }
                            }
                        }
                        b"article:published_time"
                        | b"og:article:published_time"
                        | b"citation_publication_date"
                        | b"citation_date"
                        | b"citation_online_date"
                        | b"datepublished"
                        | b"publish-date"
                        | b"publish_date"
                        | b"pubdate"
                        | b"dc.date.issued"
                        | b"dcterms.issued"
                        | b"parsely-pub-date"
                        | b"sailthru.date" => {
                            if let Some(d) = normalize_meta_date(raw_content) {
                                if meta_date_primary.is_none()
                                    || (is_iso_ymd(&d)
                                        && !meta_date_primary.as_deref().is_some_and(is_iso_ymd))
                                {
                                    meta_date_primary = Some(d);
                                }
                            }
                        }
                        b"date" | b"dc.date" if meta_date_secondary.is_none() => {
                            meta_date_secondary = normalize_meta_date(raw_content);
                        }
                        b"article:content_tier" if raw_content.eq_ignore_ascii_case("locked") => {
                            is_paid_content = true;
                        }
                        _ => {}
                    }
                }
                "script" if scanned_scripts < 16 => {
                    let is_ld = val.attr("type").is_some_and(|ty| {
                        let t = ty.trim();
                        t.eq_ignore_ascii_case("application/ld+json")
                            || strip_prefix_ci(t, "application/ld+json;").is_some()
                    });
                    if !is_ld {
                        continue;
                    }
                    scanned_scripts += 1;
                    let mut raw = String::new();
                    let mut oversized = false;
                    for child in node.children() {
                        if let Node::Text(text) = child.value() {
                            if raw.len().saturating_add(text.len()) > 256 * 1024 {
                                oversized = true;
                                break;
                            }
                            raw.push_str(text);
                        }
                    }
                    let trimmed = raw.trim();
                    if oversized || trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        walk_json_ld_metadata(
                            &val,
                            0,
                            &mut ld_person_author,
                            &mut ld_fallback_author,
                            &mut ld_date,
                            &mut is_paid_content,
                        );
                    }
                }
                _ => {}
            }
        }

        let author = if !citation_authors.is_empty() {
            format_author_list(&citation_authors)
        } else {
            ld_person_author
                .or_else(|| format_author_list(&meta_authors))
                .or(ld_fallback_author)
        };

        let published_date = match (meta_date_primary, ld_date) {
            (Some(m), _) if is_iso_ymd(&m) => Some(m),
            (_, Some(l)) if is_iso_ymd(&l) => Some(l),
            (Some(m), _) => Some(m),
            (None, Some(l)) => Some(l),
            (None, None) => meta_date_secondary,
        };

        let title = title_node.and_then(collapsed_node_text);
        let meta = DocumentMetadata {
            author,
            published_date,
            is_paid_content,
        };
        (title, meta, base_href)
    }

    pub fn base_href(&self) -> Option<String> {
        self.raw_base_href()
            .filter(|value| value.len() <= MAX_URL_BYTES)
            .map(str::to_owned)
    }

    fn raw_base_href(&self) -> Option<&str> {
        self.doc
            .elements()
            .find_map(|(_, el)| (el.name() == "base").then(|| el.attr("href")).flatten())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn markdown_alternate_url(&self, page_url: &Url) -> Option<Url> {
        self.markdown_advertisement(page_url, false)
    }

    pub(crate) fn markdown_advertisement(&self, page_url: &Url, allow_self: bool) -> Option<Url> {
        let head = self
            .doc
            .elements()
            .find_map(|(node, el)| (el.name() == "head").then_some(node))?;
        let budget = UrlBudget::default();
        let mut base: Option<Url> = None;
        let mut is_discourse_generator = false;
        for (_, el) in head.elements() {
            let tag = el.name();
            if tag == "meta" && !is_discourse_generator {
                if el
                    .attr("name")
                    .is_some_and(|n| n.trim().eq_ignore_ascii_case("generator"))
                    && el
                        .attr("content")
                        .is_some_and(is_discourse_generator_content)
                {
                    is_discourse_generator = true;
                }
                continue;
            }
            if tag != "link" {
                continue;
            }
            let Some(rel) = el.attr("rel") else {
                continue;
            };
            if !rel
                .split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("alternate"))
                || !crate::policy::is_markdown_content_type(el.attr("type"))
            {
                continue;
            }
            let Some(href) = el.attr("href").map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let base_url = base.get_or_insert_with(|| self.effective_base_url(page_url));
            let Some(mut resolved) = budget.join(href, base_url) else {
                continue;
            };
            resolved.set_fragment(None);
            if (allow_self
                || resolved[..url::Position::AfterQuery] != page_url[..url::Position::AfterQuery])
                && crate::policy::is_safe_alternate_url(page_url, &resolved)
            {
                return Some(resolved);
            }
        }
        if is_discourse_generator {
            if let Some((topic_id, post_num)) = discourse_topic_target(page_url) {
                let mut candidate = page_url.clone();
                match post_num {
                    Some(post) if post > 1 => {
                        candidate.set_path(&format!("/raw/{topic_id}/{post}"));
                    }
                    _ => candidate.set_path(&format!("/raw/{topic_id}")),
                }
                candidate.set_query(None);
                candidate.set_fragment(None);
                if crate::policy::is_safe_alternate_url(page_url, &candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    pub fn meta_refresh_url(&self, page_url: &Url) -> Option<Url> {
        match self.inspect_meta_refresh(page_url) {
            Some(Ok(url)) => Some(url),
            _ => None,
        }
    }

    /// Inspects `<meta http-equiv="refresh">` targets, distinguishing safe followable
    /// redirects (`Ok(url)`) from credentialed userinfo redirects (`Err(())`) so callers
    /// can fail loud without leaking credentials or silently capturing a redirect stub.
    pub fn inspect_meta_refresh(&self, page_url: &Url) -> Option<Result<Url, ()>> {
        if self.text_metrics().visible_text_len >= 200 {
            return None;
        }
        let base = self.effective_base_url(page_url);
        let budget = UrlBudget::default();
        for (_, el) in self.doc.elements() {
            if el.name() != "meta" {
                continue;
            }
            let Some(equiv) = el.attr("http-equiv") else {
                continue;
            };
            if !equiv.trim().eq_ignore_ascii_case("refresh") {
                continue;
            }
            let Some(content) = el.attr("content") else {
                continue;
            };
            let Some(raw_target) = parse_meta_refresh_target(content) else {
                continue;
            };
            let Some(resolved) = budget.join(raw_target, &base) else {
                continue;
            };
            if resolved == *page_url {
                continue;
            }
            if matches!(resolved.scheme(), "http" | "https")
                && (!resolved.username().is_empty() || resolved.password().is_some())
            {
                return Some(Err(()));
            }
            if crate::policy::is_safe_subresource_url(page_url, &resolved) {
                return Some(Ok(resolved));
            }
        }
        None
    }

    pub fn effective_base_url(&self, page_url: &Url) -> Url {
        document_base(page_url, self.raw_base_href())
    }

    /// Compute bottom-up `NodeMetrics` in a single `O(N)` post-order pass over the DOM,
    /// returning `(metrics_by_node, visited_node_count)`.
    pub fn compute_node_metrics(&self) -> (HashMap<NodeId, NodeMetrics>, usize) {
        collect_doc_metrics(&self.doc)
    }

    pub fn text_metrics(&self) -> DomTextMetrics {
        *self
            .text_metrics_cache
            .get_or_init(|| self.compute_text_metrics())
    }

    pub(crate) fn visible_wall_text(&self) -> String {
        let mut text = String::new();
        if let Some(body) = self.doc.tree.get(body_or_root_id(&self.doc)) {
            walk_bounded_visible_text(body, 604, &mut text, None, |el| {
                matches!(
                    el.name(),
                    "nav" | "footer" | "aside" | "dialog" | "header" | "form" | "button" | "svg"
                ) || has_role_token(el, &["navigation", "search", "banner", "dialog"])
            });
        }
        text
    }

    pub(crate) fn visible_main_text(&self) -> Option<String> {
        let landmark = self
            .doc
            .elements()
            .filter(|&(_, el)| is_main_landmark(el))
            .chain(
                self.doc
                    .elements()
                    .filter(|&(_, el)| el.name() == "article"),
            )
            .find(|&(node, _)| !is_hidden_or_inert(node))?
            .0;
        let mut text = String::new();
        walk_bounded_visible_text(landmark, 4096, &mut text, None, |el| {
            matches!(el.name(), "nav" | "footer" | "aside" | "form" | "button")
                || has_role_token(el, &["navigation", "search", "banner"])
        });
        Some(text)
    }

    /// Detects an active hidden JavaScript/proof-of-work challenge form paired with scripts.
    ///
    /// Inspects parsed DOM `<form>` and `<input type="hidden" name="...">` elements so escaped
    /// code examples inside `<pre>`/`<code>` never trigger false positives.
    pub fn has_hidden_js_challenge_form(&self) -> bool {
        if self.text_metrics().script_count == 0 {
            return false;
        }
        const CHALLENGE_INPUT_NAMES: &[&str] = &[
            "js_challenge",
            "jsc_token",
            "jschl_vc",
            "jschl_answer",
            "pow_solution",
            "challenge_solution",
            "challenge_token",
        ];
        for (form, form_el) in self.doc.elements() {
            if form_el.name() != "form" {
                continue;
            }
            let form_hidden = form_el.attr("hidden").is_some()
                || form_el.attr("style").is_some_and(|style| {
                    style.split(';').any(|decl| {
                        decl.split_once(':').is_some_and(|(prop, val)| {
                            prop.trim().eq_ignore_ascii_case("display")
                                && val
                                    .split_whitespace()
                                    .next()
                                    .is_some_and(|v| v.eq_ignore_ascii_case("none"))
                        })
                    })
                });
            let mut hidden_input_count = 0usize;
            let mut has_solution_input = false;
            for (_, input_el) in form.elements() {
                if input_el.name() != "input"
                    || !input_el
                        .attr("type")
                        .is_some_and(|ty| ty.eq_ignore_ascii_case("hidden"))
                {
                    continue;
                }
                let Some(name) = input_el.attr("name").map(str::trim) else {
                    continue;
                };
                if name.is_empty() {
                    continue;
                }
                hidden_input_count += 1;
                if CHALLENGE_INPUT_NAMES
                    .iter()
                    .any(|candidate| name.eq_ignore_ascii_case(candidate))
                {
                    return true;
                }
                if name.eq_ignore_ascii_case("solution") {
                    has_solution_input = true;
                }
            }
            if form_hidden && has_solution_input && hidden_input_count >= 2 {
                return true;
            }
        }
        false
    }

    fn compute_text_metrics(&self) -> DomTextMetrics {
        let body_id = body_or_root_id(&self.doc);
        let scan = collect_text_metrics(&self.doc, body_id);
        let body_metrics = scan.body_metrics;
        let visible_text_len = body_metrics.prose_bytes + body_metrics.code_bytes;

        let has_large_hydration_payload = scan.hydration_state_bytes >= 4 * 1024
            && scan.hydration_state_bytes >= scan.unhidden_visible_text_len
            && (scan.has_large_next_data || scan.hydration_state_bytes >= 8 * 1024);

        DomTextMetrics {
            visible_text_len,
            has_pending_content: scan.js_script_count > 0 && scan.has_sparse_busy_content,
            has_plain_busy_skeleton: scan.js_script_count > 0 && scan.has_plain_busy_skeleton,
            js_script_count: scan.js_script_count,
            unhidden_visible_text_len: scan.unhidden_visible_text_len,
            non_chrome_visible_text_len: scan.non_chrome_visible_text_len,
            prose_bytes: body_metrics.prose_bytes,
            script_count: scan.script_count,
            has_empty_spa_root: scan.has_empty_spa_root,
            empty_custom_element_count: scan.empty_custom_element_count,
            has_custom_skeleton_element: scan.has_custom_skeleton_element,
            reactive_binding_total: scan.reactive_binding_total,
            reactive_binding_empty: scan.reactive_binding_empty,
            has_large_hydration_payload,
            has_password_input: scan.has_password_input,
            has_visible_password_input: scan.has_visible_password_input,
            has_visible_login_form: scan.has_visible_login_form,
        }
    }

    pub fn links(&self, page_url: &Url) -> Vec<Url> {
        self.links_with_titles(page_url)
            .into_iter()
            .map(|(url, _)| url)
            .collect()
    }

    pub fn links_with_titles(&self, page_url: &Url) -> Vec<(Url, Option<String>)> {
        self.navigation_links(page_url)
            .into_iter()
            .map(|(url, title, _)| (url, title))
            .collect()
    }

    pub(crate) fn navigation_links(
        &self,
        page_url: &Url,
    ) -> Vec<(Url, Option<String>, LinkPriority)> {
        self.navigation(page_url, Navigation::default()).links
    }

    pub(crate) fn navigation(&self, page_url: &Url, mut links: Navigation) -> NavigationOutput {
        let base = self.effective_base_url(page_url);
        let mut stack = vec![(self.doc.root_element(), LinkPriority::Normal)];
        while let Some((element, parent)) = stack.pop() {
            let Some(el) = element.value().as_element() else {
                continue;
            };
            let inherited = inherited_priority(element, el, parent);
            stack.extend(
                element
                    .children()
                    .rev()
                    .filter(|n| n.value().is_element())
                    .map(|n| (n, inherited)),
            );
            if el.name() != "a" {
                continue;
            }
            let Some(href) = el.attr("href") else {
                continue;
            };
            let trimmed = href.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let priority = if parent == LinkPriority::Normal && element.child_elements().any(|n| matches!(n.value(), Node::Element(e) if e.name()=="img" && has_class_token(e,"logo"))) {
                        LinkPriority::Chrome
                    } else { parent };
            links.add(trimmed, &base, priority, || {
                let visible = super::normalize_navigation_title_parts(element.text());
                // A publisher can distinguish identical links by edition in
                // the accessible name or tooltip. Only accept an expansion
                // retaining the whole visible label, never a replacement.
                [el.attr("aria-label"), el.attr("title")]
                    .into_iter()
                    .flatten()
                    .filter_map(super::normalize_navigation_title)
                    .find(|extra| {
                        visible.as_ref().is_none_or(|label| {
                            extra.len() > label.len()
                                && super::focus::literal_span(extra, label).is_some()
                        })
                    })
                    .or(visible)
            });
        }
        links.finish()
    }

    pub(crate) fn satisfies_reveal(&self, options: &super::ExtractOptions) -> bool {
        let mut doc = self.doc.clone();
        // Full scope skips gate discovery during rendering. Probe separately
        // so a missing panel can still request a browser.
        let scope = match options.scope {
            ExtractionScope::Full => ExtractionScope::Clean,
            scope => scope,
        };
        let (plan, _, _, survivors) = Self::prune_with_gates(
            &mut doc,
            scope,
            options.reveal,
            OutputFormat::Markdown,
            None,
        );
        plan.satisfies(options.reveal, &survivors)
    }

    /// Renders an uncapped `Clean` plain-text projection from a cloned tree so `Scope::Full`
    /// chrome does not mask a paywall-truncated teaser.
    pub(super) fn clean_plain_text_for_paywall_probe(&self, reveal: RevealPolicy) -> String {
        let probe = Self {
            doc: self.doc.clone(),
            tree_rewritten: self.tree_rewritten,
            shadow_roots_capped: self.shadow_roots_capped,
            text_metrics_cache: OnceLock::new(),
        };
        probe
            .into_plain_text_with_gates(ExtractionScope::Clean, reveal, None)
            .0
    }

    fn prune_with_gates(
        doc: &mut Html,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        format: OutputFormat,
        page_url: Option<&Url>,
    ) -> (DisclosurePlan, NodeId, RenderHints, HashSet<NodeId>) {
        repair::repair_misplaced_content(doc);
        // One reading of the page's styles decides both what counts as a closed
        // panel and what is removed, so nothing is dropped that a gate cannot name.
        let stylesheet = StaticStylesheet::for_scope(doc, mode);
        let mut plan = plan_disclosures_and_gates(doc, mode, reveal, format, &stylesheet);
        let rescued_ids: HashSet<NodeId> = plan.rescued_panels.keys().copied().collect();
        let mut hints = RenderHints::default();
        let metrics = prune_dom(doc, mode, &rescued_ids, &mut hints, page_url, &stylesheet);

        let doc_root_id = doc.root_element().id();
        let body_id = body_or_root_id(doc);
        let root_id = match plan.baseline_root_id.filter(|&id| {
            id == doc_root_id
                || doc
                    .tree
                    .get(id)
                    .is_some_and(|n| n.ancestors().any(|a| a.id() == doc_root_id))
        }) {
            Some(id) if mode == ExtractionScope::Article && id != body_id && id != doc_root_id => {
                let post_bytes = metrics.get(&id).map_or(0, |m| m.prose_bytes + m.code_bytes);
                if post_bytes < 100
                    || post_bytes.saturating_mul(ARTICLE_MIN_BODY_SHARE) < plan.baseline_root_bytes
                {
                    let fallback = select_root_id(doc, mode, &metrics);
                    let fallback_bytes = metrics
                        .get(&fallback)
                        .map_or(0, |m| m.prose_bytes + m.code_bytes);
                    if fallback_bytes > post_bytes.saturating_mul(2) {
                        fallback
                    } else {
                        id
                    }
                } else {
                    id
                }
            }
            Some(id) => id,
            None => select_root_id(doc, mode, &metrics),
        };
        // Narrow on post-prune metrics: the baseline root was chosen while select
        // options and other detached text still counted as prose.
        let root_id = if mode == ExtractionScope::Article {
            narrow_article_root(doc, root_id, &metrics)
        } else {
            root_id
        };

        let surviving_rescued: HashSet<NodeId> = plan
            .rescued_panels
            .keys()
            .copied()
            .filter(|id| {
                doc.tree.get(*id).is_some_and(|n| {
                    (n.id() == root_id || n.ancestors().any(|a| a.id() == root_id))
                        && n.text().any(|text| {
                            text.chars()
                                .any(|c| !c.is_whitespace() && !super::is_stripped_control(c))
                        })
                })
            })
            .collect();
        plan.rescued_panels
            .retain(|id, _| surviving_rescued.contains(id));

        (plan, root_id, hints, surviving_rescued)
    }

    fn prune_and_render_with_gates(
        mut self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        format: OutputFormat,
        resources_base: Option<&Url>,
        resource_budget: Option<&UrlBudget>,
        render: impl FnOnce(NodeRef<'_>, &HashMap<NodeId, RescuedPanelMeta>, &RenderHints, &mut String),
    ) -> (
        String,
        Vec<ResourceDescriptor>,
        Vec<UiGateDescriptor>,
        RenderNotes,
    ) {
        let (plan, root_id, mut hints, surviving_rescued) =
            Self::prune_with_gates(&mut self.doc, mode, reveal, format, resources_base);
        let mut notes = RenderNotes {
            gates: plan.notes,
            ..Default::default()
        };
        let ui_gates = finalize_ui_gates(&plan.pending_gates, &surviving_rescued);

        let mut out = String::new();
        let mut resources = Vec::new();
        if let Some(root) = self.doc.tree.get(root_id) {
            if let (Some(base), Some(budget)) = (resources_base, resource_budget) {
                resources = index_resources_in_subtree(&self.doc, root, base, budget);
                notes.urls_omitted = budget.omitted();
            }
            if format != OutputFormat::Html {
                notes.math_omitted = mathml::collect(root, &mut hints.formulas);
            }
            render(root, &plan.rescued_panels, &hints, &mut out);
        }
        (out, resources, ui_gates, notes)
    }

    #[cfg(test)]
    pub(super) fn into_markdown_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: &Url,
        include_images: bool,
        include_links: bool,
    ) -> (
        String,
        Vec<ResourceDescriptor>,
        Vec<UiGateDescriptor>,
        RenderNotes,
    ) {
        self.into_markdown_with_budget_and_anchor(
            mode,
            reveal,
            base_url,
            include_images,
            include_links,
            &ExpansionBudget::default(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn into_markdown_with_budget_and_anchor(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: &Url,
        include_images: bool,
        include_links: bool,
        budget: &ExpansionBudget,
        anchor: Option<(&str, &str)>,
    ) -> (
        String,
        Vec<ResourceDescriptor>,
        Vec<UiGateDescriptor>,
        RenderNotes,
    ) {
        let pre_prune_anchor_id = anchor
            .and_then(|(target, _)| resolve_html_anchor_target(self.doc.root_element(), target));
        let trace = std::cell::RefCell::new(table_trace::TableTrace::default());
        let mut anchor_placed = false;
        let (raw, resources, ui_gates, mut notes) = self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Markdown,
            Some(base_url),
            Some(&budget.resources),
            |r, rescued, hints, o| {
                let anchor_target = anchor.and_then(|(target, sentinel)| {
                    resolve_html_anchor_target(r, target)
                        .or_else(|| {
                            pre_prune_anchor_id
                                .filter(|&id| id == r.id() || r.descendants().any(|n| n.id() == id))
                        })
                        .map(|id| (id, sentinel))
                });
                anchor_placed = anchor_target.is_some();
                let opts = super::html_markdown::MarkdownRenderOptions {
                    trace: Some(&trace),
                    tables: &budget.tables,
                    full: mode == ExtractionScope::Full,
                    base_url,
                    urls: &budget.urls,
                    include_images,
                    include_links,
                    anchor_target,
                };
                super::html_markdown::render_pruned_dom_to_markdown(r, rescued, hints, opts, o)
            },
        );
        notes.urls_omitted |= budget.urls.omitted();
        notes.tables_clipped = budget.tables.clipped();
        let mut trace = trace.into_inner();
        let sentinel = anchor.map(|(_, s)| s);
        let (content, anchor_offset) = super::markdown::compact_traced_html_markdown_with_anchor(
            &raw,
            mode == ExtractionScope::Full,
            &mut trace,
            sentinel,
        );
        notes.structure = trace.finish();
        notes.anchor_offset = anchor_offset;
        notes.anchor_placed = anchor_placed;
        (content, resources, ui_gates, notes)
    }

    pub(super) fn into_markdown_fragment(
        self,
        mode: ExtractionScope,
        base_url: &Url,
        include_images: bool,
        include_links: bool,
        budget: &ExpansionBudget,
    ) -> String {
        let opts = super::html_markdown::MarkdownRenderOptions {
            trace: None,
            tables: &budget.tables,
            full: mode == ExtractionScope::Full,
            base_url,
            urls: &budget.urls,
            include_images,
            include_links,
            anchor_target: None,
        };
        let (raw, _, _, _) = self.prune_and_render_with_gates(
            mode,
            RevealPolicy::None,
            OutputFormat::Markdown,
            Some(base_url),
            None,
            |r, rescued, hints, o| {
                super::html_markdown::render_pruned_dom_to_markdown(r, rescued, hints, opts, o)
            },
        );
        super::markdown::compact_html_markdown(&raw, opts.full)
    }

    pub(super) fn into_sanitized_html_fragment(
        self,
        base_url: &Url,
        budget: &ExpansionBudget,
    ) -> (String, Vec<ResourceDescriptor>) {
        let (html, resources, _, _) = self.prune_and_render_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            OutputFormat::Html,
            Some(base_url),
            Some(&budget.resources),
            |root, _, _, out| serialize_sanitized_html_fragment(root, out),
        );
        (html, resources)
    }

    pub fn into_plain_text(self, mode: ExtractionScope) -> String {
        self.into_plain_text_with_gates(mode, RevealPolicy::None, None)
            .0
    }

    pub(super) fn into_plain_text_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        resources: Option<(&Url, &UrlBudget)>,
    ) -> (
        String,
        Vec<ResourceDescriptor>,
        Vec<UiGateDescriptor>,
        RenderNotes,
    ) {
        self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Text,
            resources.map(|(base, _)| base),
            resources.map(|(_, budget)| budget),
            |root, rescued, hints, out| *out = plain_text(root, rescued, hints),
        )
    }

    pub(super) fn extract_resources_and_gates(
        self,
        mode: ExtractionScope,
        format: OutputFormat,
        base_url: &Url,
    ) -> (Vec<ResourceDescriptor>, Vec<UiGateDescriptor>, RenderNotes) {
        let (_, resources, ui_gates, notes) = self.prune_and_render_with_gates(
            mode,
            RevealPolicy::None,
            format,
            Some(base_url),
            Some(&UrlBudget::default()),
            |_, _, _, _| {},
        );
        // Raw HTML returns the original source. Pruning affects the
        // resource index only, so no body text was withheld by UI gates.
        let notes = RenderNotes {
            urls_omitted: notes.urls_omitted,
            ..Default::default()
        };
        (resources, ui_gates, notes)
    }
}

const MAX_SHADOW_ROOT_UNWRAPS: usize = 512;

/// Collects `<style>` and `<slot>` nodes inside a declarative shadow `<template>`
/// without descending into nested inert `<template>` subtrees.
fn collect_shadow_styles_and_slots(
    doc: &Html,
    template_id: NodeId,
) -> (Vec<NodeId>, Vec<(NodeId, Option<String>)>) {
    let mut style_ids = Vec::new();
    let mut slots = Vec::new();
    let Some(root) = doc.tree.get(template_id) else {
        return (style_ids, slots);
    };
    let mut stack: Vec<NodeRef<'_>> = root.children().rev().collect();
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Element(el) => match el.name() {
                "template" => {}
                "style" => style_ids.push(node.id()),
                "slot" if el.attr(component_styles::FILLED).is_none() => {
                    let name = el
                        .attr("name")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    slots.push((node.id(), name));
                    stack.extend(node.children().rev());
                }
                _ => stack.extend(node.children().rev()),
            },
            Node::Fragment => stack.extend(node.children().rev()),
            _ => {}
        }
    }
    (style_ids, slots)
}

/// Scopes element `id` attributes defined inside a declarative shadow root (`template_id`)
/// and matching `aria-controls` / `aria-labelledby` / `aria-describedby` / `for` references
/// within that shadow subtree so sibling web-component instances sharing internal IDs
/// (e.g. `id="accordionContent"`) do not collide once flattened into the light document.
fn scope_shadow_root_ids(doc: &mut Html, template_id: NodeId, sr_idx: usize) {
    let mut subtree_els: Vec<NodeId> = Vec::new();
    let mut defined_ids: HashSet<String> = HashSet::new();
    if let Some(root) = doc.tree.get(template_id) {
        let mut stack: Vec<NodeRef<'_>> = root.children().rev().collect();
        while let Some(node) = stack.pop() {
            match node.value() {
                Node::Element(el) => {
                    if el.name() == "template" {
                        continue;
                    }
                    if let Some(id) = el.attr("id").map(str::trim).filter(|s| !s.is_empty()) {
                        defined_ids.insert(id.to_string());
                    }
                    subtree_els.push(node.id());
                    stack.extend(node.children().rev());
                }
                Node::Fragment => stack.extend(node.children().rev()),
                _ => {}
            }
        }
    }
    if defined_ids.is_empty() {
        return;
    }
    let prefix = format!("__pleb_sr{sr_idx}__");
    for node_id in subtree_els {
        let Some(mut node_mut) = doc.tree.get_mut(node_id) else {
            continue;
        };
        let Node::Element(el) = node_mut.value() else {
            continue;
        };
        if let Some(id) = el.attr("id").map(str::trim) {
            if defined_ids.contains(id) {
                el.set_attr("id", format!("{prefix}{id}"));
            }
        }
        if let Some(for_id) = el.attr("for").map(str::trim) {
            if defined_ids.contains(for_id) {
                el.set_attr("for", format!("{prefix}{for_id}"));
            }
        }
        for attr_name in ["aria-controls", "aria-labelledby", "aria-describedby"] {
            let rewritten = el.attr(attr_name).and_then(|val| {
                let mut changed = false;
                let tokens: Vec<String> = val
                    .split_ascii_whitespace()
                    .map(|tok| {
                        if defined_ids.contains(tok) {
                            changed = true;
                            format!("{prefix}{tok}")
                        } else {
                            tok.to_string()
                        }
                    })
                    .collect();
                changed.then(|| tokens.join(" "))
            });
            if let Some(new_val) = rewritten {
                el.set_attr(attr_name, new_val);
            }
        }
    }
}

/// Unwraps HTML5 Declarative Shadow DOM `<template shadowrootmode="open|closed">` elements
/// in-place (deepest first) while leaving ordinary inert `<template>` tags untouched.
/// Strips shadow-scoped `<style>` nodes, which [`component_styles`] has read, scopes
/// shadow-internal IDs/ARIA references to prevent sibling collisions, and projects host
/// light-DOM children into matching named/default `<slot>` elements (replacing slot
/// fallback children when assigned nodes exist). Slots that are hidden stay around their content.
/// Returns `true` only when an eligible shadow root beyond `MAX_SHADOW_ROOT_UNWRAPS` exists.
fn unwrap_declarative_shadow_dom(doc: &mut Html) -> bool {
    let mut shadow_templates: Vec<NodeId> = Vec::new();
    let mut capped = false;
    for desc in doc.root_element().descendants() {
        if let Node::Element(el) = desc.value() {
            if component_styles::is_shadow_root(el) {
                if shadow_templates.len() >= MAX_SHADOW_ROOT_UNWRAPS {
                    capped = true;
                    break;
                }
                shadow_templates.push(desc.id());
            }
        }
    }
    // Process deepest shadow templates first so nested declarative shadow roots unwrap cleanly.
    for (sr_idx, template_id) in shadow_templates.into_iter().rev().enumerate() {
        let Some(host_id) = doc
            .tree
            .get(template_id)
            .and_then(|t| t.parent())
            .map(|p| p.id())
        else {
            continue;
        };

        // What these hide is in the `style` of the elements by now. They are not for the rest of the page.
        let (style_ids, slots) = collect_shadow_styles_and_slots(doc, template_id);
        for style_id in style_ids {
            if let Some(mut style_mut) = doc.tree.get_mut(style_id) {
                if style_mut.parent().is_some() {
                    style_mut.detach();
                }
            }
        }

        // Scope internal IDs and ARIA IDREFs before projecting light-DOM children into slots.
        scope_shadow_root_ids(doc, template_id, sr_idx);

        if !slots.is_empty() {
            let mut named_light: HashMap<String, Vec<NodeId>> = HashMap::new();
            let mut default_light: Vec<NodeId> = Vec::new();
            if let Some(host_ref) = doc.tree.get(host_id) {
                for child in host_ref.children() {
                    if child.id() == template_id {
                        continue;
                    }
                    match child.value() {
                        Node::Element(el) => {
                            if let Some(slot_name) =
                                el.attr("slot").map(str::trim).filter(|s| !s.is_empty())
                            {
                                named_light
                                    .entry(slot_name.to_string())
                                    .or_default()
                                    .push(child.id());
                            } else {
                                default_light.push(child.id());
                            }
                        }
                        Node::Text(text) if !text.trim().is_empty() => {
                            default_light.push(child.id());
                        }
                        _ => {}
                    }
                }
            }

            for (slot_id, slot_name) in slots {
                if doc.tree.get(slot_id).and_then(|s| s.parent()).is_none() {
                    continue;
                }
                let slot_hidden = doc
                    .tree
                    .get(slot_id)
                    .and_then(|slot| slot.value().as_element())
                    .is_some_and(is_element_hidden_or_inert);
                let assigned = match slot_name {
                    Some(ref name) => named_light.remove(name).unwrap_or_default(),
                    None => std::mem::take(&mut default_light),
                };
                if !assigned.is_empty() {
                    let fallback_ids: Vec<NodeId> = doc
                        .tree
                        .get(slot_id)
                        .map(|s| s.children().map(|c| c.id()).collect())
                        .unwrap_or_default();
                    for fb_id in fallback_ids {
                        if let Some(mut fb_mut) = doc.tree.get_mut(fb_id) {
                            if fb_mut.parent().is_some() {
                                fb_mut.detach();
                            }
                        }
                    }
                    for light_id in assigned {
                        if light_id == slot_id || is_ancestor_or_eq(doc, light_id, slot_id) {
                            continue;
                        }
                        if let Some(mut slot_mut) = doc.tree.get_mut(slot_id) {
                            if slot_hidden {
                                slot_mut.append_id(light_id);
                            } else if slot_mut.parent().is_some() {
                                slot_mut.insert_id_before(light_id);
                            }
                        }
                    }
                } else if !slot_hidden {
                    let fallback_ids: Vec<NodeId> = doc
                        .tree
                        .get(slot_id)
                        .map(|s| s.children().map(|c| c.id()).collect())
                        .unwrap_or_default();
                    for fb_id in fallback_ids {
                        if fb_id == slot_id || is_ancestor_or_eq(doc, fb_id, slot_id) {
                            continue;
                        }
                        if let Some(mut slot_mut) = doc.tree.get_mut(slot_id) {
                            if slot_mut.parent().is_some() {
                                slot_mut.insert_id_before(fb_id);
                            }
                        }
                    }
                }
                if slot_hidden {
                    if let Some(mut slot) = doc.tree.get_mut(slot_id) {
                        if let Node::Element(slot) = slot.value() {
                            slot.set_attr(component_styles::FILLED, String::new());
                        }
                    }
                    continue;
                }
                if let Some(mut slot_mut) = doc.tree.get_mut(slot_id) {
                    if slot_mut.parent().is_some() {
                        slot_mut.detach();
                    }
                }
            }
        }

        let Some(template_ref) = doc.tree.get(template_id) else {
            continue;
        };
        if template_ref.parent().is_none() {
            continue;
        }
        let mut hoist_ids: Vec<NodeId> = Vec::new();
        for child in template_ref.children() {
            if matches!(child.value(), Node::Fragment) {
                hoist_ids.extend(child.children().map(|gc| gc.id()));
            } else {
                hoist_ids.push(child.id());
            }
        }
        for child_id in hoist_ids {
            if child_id == template_id || is_ancestor_or_eq(doc, child_id, template_id) {
                continue;
            }
            if let Some(mut tmpl_mut) = doc.tree.get_mut(template_id) {
                if tmpl_mut.parent().is_some() {
                    tmpl_mut.insert_id_before(child_id);
                }
            }
        }
        if let Some(mut tmpl_mut) = doc.tree.get_mut(template_id) {
            if tmpl_mut.parent().is_some() {
                tmpl_mut.detach();
            }
        }
    }
    capped
}

const MAX_REACT_STREAM_OPS: usize = 512;

enum ReactStreamOp {
    Boundary {
        target_id: String,
        source_id: String,
    },
    Segment {
        source_id: String,
        placeholder_id: String,
    },
}

fn is_valid_react_stream_id(id: &str, prefix: &str) -> bool {
    id.len() > prefix.len()
        && id.len() <= 64
        && id.starts_with(prefix)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
}

fn parse_quoted_js_arg(bytes: &[u8], start: usize) -> Option<(&str, usize)> {
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let quote = *bytes.get(i)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    i += 1;
    let arg_start = i;
    while i < bytes.len() && bytes[i] != quote {
        if bytes[i] == b'\\' || bytes[i] == b'\n' || bytes[i] == b'\r' {
            return None;
        }
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let arg = std::str::from_utf8(&bytes[arg_start..i]).ok()?;
    Some((arg, i + 1))
}

fn extract_react_stream_ops(script: &str, out: &mut Vec<ReactStreamOp>) {
    let bytes = script.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() && out.len() < MAX_REACT_STREAM_OPS {
        // Skip comments and quoted data before recognizing literal calls.
        if bytes[i..].starts_with(b"//") {
            i += bytes[i..]
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .unwrap_or(bytes.len() - i);
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            let Some(end) = script[i + 2..].find("*/") else {
                break;
            };
            i += end + 4;
            continue;
        }
        if matches!(bytes[i], b'\'' | b'"' | b'\x60') {
            let quote = bytes[i];
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                i += 1;
                if b == quote {
                    break;
                }
                if b == b'\\' {
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i] == b'$' && bytes[i + 1] == b'R' && bytes[i + 3] == b'(' {
            let kind = bytes[i + 2];
            let boundary_before = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'$' | b'.'));
            if boundary_before && matches!(kind, b'C' | b'S') {
                if let Some((first, mut pos)) = parse_quoted_js_arg(bytes, i + 4) {
                    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                        pos += 1;
                    }
                    if bytes.get(pos) == Some(&b',') {
                        if let Some((second, mut end)) = parse_quoted_js_arg(bytes, pos + 1) {
                            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                                end += 1;
                            }
                            if bytes.get(end) == Some(&b')') {
                                if kind == b'C'
                                    && is_valid_react_stream_id(first, "B:")
                                    && is_valid_react_stream_id(second, "S:")
                                {
                                    out.push(ReactStreamOp::Boundary {
                                        target_id: first.to_string(),
                                        source_id: second.to_string(),
                                    });
                                } else if kind == b'S'
                                    && is_valid_react_stream_id(first, "S:")
                                    && is_valid_react_stream_id(second, "P:")
                                {
                                    out.push(ReactStreamOp::Segment {
                                        source_id: first.to_string(),
                                        placeholder_id: second.to_string(),
                                    });
                                }
                                i = end + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
}

fn is_ancestor_or_eq(doc: &Html, maybe_ancestor: NodeId, node_id: NodeId) -> bool {
    if maybe_ancestor == node_id {
        return true;
    }
    doc.tree
        .get(node_id)
        .is_some_and(|n| n.ancestors().any(|a| a.id() == maybe_ancestor))
}

/// Reconstructs React 18/19 out-of-order streaming SSR payloads (`$RS("S:x","P:y")` segment splices
/// and `$RC("B:x","S:y")` Suspense boundary completions) directly in the parsed DOM tree so
/// streamed content hidden in `<div hidden id="S:...">` templates lands in its real document slot.
fn resolve_react_streaming_ssr(doc: &mut Html) {
    let mut ops = Vec::new();
    for (script, el) in doc.elements() {
        if el.name() != "script"
            || el.attr("src").is_some()
            || !matches!(
                el.attr("type")
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "" | "module"
                    | "text/javascript"
                    | "application/javascript"
                    | "application/ecmascript"
                    | "text/ecmascript"
            )
        {
            continue;
        }
        if ops.len() >= MAX_REACT_STREAM_OPS {
            break;
        }
        let text: String = script.text().collect();
        if text.contains("$RC(") || text.contains("$RS(") {
            extract_react_stream_ops(&text, &mut ops);
        }
    }
    if ops.is_empty() {
        return;
    }

    let mut templates: HashMap<String, NodeId> = HashMap::new();
    let mut sources: HashMap<String, NodeId> = HashMap::new();
    for desc in doc.root_element().descendants() {
        let Node::Element(el) = desc.value() else {
            continue;
        };
        let Some(id) = el.attr("id") else {
            continue;
        };
        if el.name() == "template" && (id.starts_with("B:") || id.starts_with("P:")) {
            templates.entry(id.to_string()).or_insert(desc.id());
        } else if el.name() == "div" && el.attr("hidden").is_some() && id.starts_with("S:") {
            sources.entry(id.to_string()).or_insert(desc.id());
        }
    }
    if templates.is_empty() || sources.is_empty() {
        return;
    }

    let mut consumed_sources: HashSet<NodeId> = HashSet::new();
    for op in ops {
        let (target_key, source_key, is_boundary) = match &op {
            ReactStreamOp::Boundary {
                target_id,
                source_id,
            } => (target_id.as_str(), source_id.as_str(), true),
            ReactStreamOp::Segment {
                source_id,
                placeholder_id,
            } => (placeholder_id.as_str(), source_id.as_str(), false),
        };
        let (Some(&target_id), Some(&source_id)) =
            (templates.get(target_key), sources.get(source_key))
        else {
            continue;
        };
        if !consumed_sources.insert(source_id) {
            continue;
        }
        let target_attached = doc
            .tree
            .get(target_id)
            .is_some_and(|n| n.parent().is_some());
        let source_attached = doc
            .tree
            .get(source_id)
            .is_some_and(|n| n.parent().is_some());
        if !target_attached
            || !source_attached
            || is_ancestor_or_eq(doc, source_id, target_id)
            || is_ancestor_or_eq(doc, target_id, source_id)
        {
            continue;
        }

        let children: Vec<NodeId> = doc
            .tree
            .get(source_id)
            .map(|n| n.children().map(|c| c.id()).collect())
            .unwrap_or_default();

        let fallback_ids: Vec<NodeId> = if is_boundary {
            let mut collected = Vec::new();
            let mut found_close = false;
            let mut depth = 0usize;
            let mut cursor = doc.tree.get(target_id);
            while let Some(node) = cursor {
                if let Node::Comment(comment) = node.value() {
                    let data = comment.comment.as_ref();
                    if data == "/$" || data == "/&" {
                        if depth == 0 {
                            found_close = true;
                            break;
                        }
                        depth -= 1;
                    } else if matches!(data, "$" | "$?" | "$~" | "$!" | "&") {
                        depth += 1;
                    }
                }
                collected.push(node.id());
                cursor = node.next_sibling();
            }
            if found_close {
                collected
            } else {
                vec![target_id]
            }
        } else {
            vec![target_id]
        };

        for child_id in children {
            if let Some(mut target_mut) = doc.tree.get_mut(target_id) {
                target_mut.insert_id_before(child_id);
            }
        }
        detach_nodes(doc, fallback_ids);
        if let Some(mut src_mut) = doc.tree.get_mut(source_id) {
            if src_mut.parent().is_some() {
                src_mut.detach();
            }
        }
    }
}

fn is_spa_root(el: &Element) -> bool {
    if el.name() == "app-root"
        || el.attr("data-reactroot").is_some()
        || el.attr("data-sveltekit-preload-data").is_some()
    {
        return true;
    }
    matches!(el.attr("id"), Some("root" | "app" | "__next" | "__nuxt"))
}

pub(super) fn has_role_token(el: &Element, roles: &[&str]) -> bool {
    el.attr("role")
        .is_some_and(|r| r.split_ascii_whitespace().any(|tok| eq_any_ci(tok, roles)))
}

pub(crate) fn is_landmark_element(el: &Element) -> bool {
    is_main_landmark(el) || el.name() == "article"
}

pub(crate) fn is_inert_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

pub(crate) fn is_heading_tag(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

/// Single-target `NodeId` lookup in the pruned `HtmlTree` (`docs/89` Track 1).
///
/// Priority: exact `id`/`<a name>` -> exact `user-content-<target>` -> ASCII case-insensitive
/// `id`/`<a name>` -> ASCII case-insensitive `user-content-<target>`. Skips inert subtrees and
/// table/grid cells (withholding the jump cleanly rather than corrupting table frames), and lifts
/// inline anchors inside `<h1..h6>` or `<dt>` to their enclosing heading/term element.
fn resolve_html_anchor_target(root: NodeRef<'_>, target: &str) -> Option<NodeId> {
    if target.is_empty() {
        return None;
    }
    let uc_prefix = "user-content-";
    let match_rank = |val: &str| -> Option<u8> {
        if val == target {
            Some(0)
        } else if val.strip_prefix(uc_prefix) == Some(target) {
            Some(1)
        } else if val.eq_ignore_ascii_case(target) {
            Some(2)
        } else if val.len() == uc_prefix.len() + target.len()
            && val.is_char_boundary(uc_prefix.len())
            && val[..uc_prefix.len()].eq_ignore_ascii_case(uc_prefix)
            && val[uc_prefix.len()..].eq_ignore_ascii_case(target)
        {
            Some(3)
        } else {
            None
        }
    };

    let mut best: Option<(u8, NodeRef<'_>)> = None;
    for node in root.descendants() {
        let Some(el) = node.value().as_element() else {
            continue;
        };
        let rank = el
            .attr("id")
            .and_then(match_rank)
            .into_iter()
            .chain(
                (el.name() == "a")
                    .then(|| el.attr("name").and_then(match_rank))
                    .flatten(),
            )
            .min();
        let Some(rank) = rank else {
            continue;
        };
        if best
            .as_ref()
            .is_some_and(|&(best_rank, _)| rank >= best_rank)
        {
            continue;
        }
        // Skip targets inside inert elements or table/grid layouts.
        let disqualified = std::iter::once(node)
            .chain(node.ancestors().take_while(|a| a.id() != root.id()))
            .any(|anc| {
                anc.value().as_element().is_some_and(|e| {
                    is_inert_tag(e.name())
                        || e.name() == "head"
                        || e.name() == "table"
                        || has_role_token(e, &["table", "grid"])
                })
            });
        if disqualified {
            continue;
        }
        best = Some((rank, node));
        if rank == 0 {
            break;
        }
    }

    let matched = best?.1;
    // Lift inline anchors/spans inside a heading or `<dt>` to their enclosing heading/term so
    // backlink-skipping (`.headerlink`) never drops the anchor target.
    if matched
        .value()
        .as_element()
        .is_some_and(|el| matches!(el.name(), "a" | "span"))
    {
        for anc in matched.ancestors() {
            if anc.id() == root.id() {
                break;
            }
            if let Some(el) = anc.value().as_element() {
                if is_heading_tag(el.name()) || el.name() == "dt" {
                    return Some(anc.id());
                }
                if !matches!(
                    el.name(),
                    "a" | "span" | "code" | "em" | "strong" | "b" | "i"
                ) {
                    break;
                }
            }
        }
    }
    Some(matched.id())
}

pub(crate) fn body_or_root_id(doc: &Html) -> NodeId {
    doc.elements()
        .find_map(|(node, el)| (el.name() == "body").then_some(node.id()))
        .unwrap_or_else(|| doc.root_element().id())
}

pub(crate) fn is_math_container(el: &Element) -> bool {
    el.name() == "math"
        || el.attr("class").is_some_and(|c| {
            c.split_whitespace()
                .any(|t| eq_any_ci(t, &["katex", "katex-mathml", "mjx-container", "MathJax"]))
        })
}

pub(crate) fn has_h1_descendant(node: NodeRef<'_>) -> bool {
    node.descendants()
        .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "h1"))
}

pub(crate) fn doc_has_content_landmark(doc: &Html) -> bool {
    doc.elements().any(|(_, el)| is_landmark_element(el))
}

const MAX_HTML_SERIALIZE_DEPTH: usize = 96;

/// Minimal iterative HTML serializer for browser-revealed panel fragments after `prune_dom`.
fn serialize_sanitized_html_fragment(root: NodeRef<'_>, out: &mut String) {
    enum Step<'a> {
        Enter { node: NodeRef<'a>, depth: usize },
        Close(&'a str),
    }

    let mut stack = vec![Step::Enter {
        node: root,
        depth: 0,
    }];
    while let Some(step) = stack.pop() {
        match step {
            Step::Close(tag) => {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            Step::Enter { node, depth } => match node.value() {
                Node::Text(text) => push_escaped_text(text, out),
                Node::Element(el) => {
                    let tag = el.name();
                    if is_inert_tag(tag) || matches!(tag, "track" | "head" | "meta" | "link") {
                        continue;
                    }
                    let emit_tag =
                        !matches!(tag, "html" | "body") && depth < MAX_HTML_SERIALIZE_DEPTH;
                    if emit_tag {
                        out.push('<');
                        out.push_str(tag);
                        for (name, val) in el.attrs() {
                            if matches!(
                                name,
                                "href"
                                    | "src"
                                    | "alt"
                                    | "title"
                                    | "colspan"
                                    | "rowspan"
                                    | "lang"
                                    | "dir"
                                    | "role"
                            ) {
                                out.push(' ');
                                out.push_str(name);
                                out.push_str("=\"");
                                push_escaped_attr(val, out);
                                out.push('"');
                            }
                        }
                        out.push('>');
                        if is_void_element(tag) {
                            continue;
                        }
                        stack.push(Step::Close(tag));
                    }
                    let next_depth = if emit_tag { depth + 1 } else { depth };
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            depth: next_depth,
                        });
                    }
                }
                _ => {
                    for child in node.children().rev() {
                        stack.push(Step::Enter { node: child, depth });
                    }
                }
            },
        }
    }
}

fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn push_escaped_text(text: &str, out: &mut String) {
    push_escaped(text, false, out);
}

fn push_escaped_attr(val: &str, out: &mut String) {
    push_escaped(val, true, out);
}

fn push_escaped(val: &str, escape_quote: bool, out: &mut String) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' if escape_quote => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}
