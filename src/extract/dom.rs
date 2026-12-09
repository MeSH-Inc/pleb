use ego_tree::{NodeId, NodeRef};
use scraper::{Html, Node, Selector};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, OnceLock};
use url::Url;

use super::resources::{
    index_resources_in_subtree, is_prunable_avatar_or_camo_badge_src, ResourceDescriptor,
};
use super::ui_gates::{finalize_ui_gates, plan_disclosures_and_gates, UiGateDescriptor};
use super::url::{normalize_crawl_url, resolve_and_clean_url, ResolvedUrl};
use super::{ExtractionScope, OutputFormat, RevealPolicy};

#[derive(Debug, Clone, Copy, Default)]
pub struct DomTextMetrics {
    pub visible_text_len: usize,
    pub unhidden_visible_text_len: usize,
    pub prose_bytes: usize,
    pub script_count: usize,
    pub has_empty_spa_root: bool,
    pub has_password_input: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NodeMetrics {
    pub prose_bytes: usize,
    pub link_text_bytes: usize,
    pub link_count: usize,
    pub code_bytes: usize,
    pub heading_count: usize,
    pub form_count: usize,
    pub has_landmark: bool,
    pub has_h1: bool,
}

const BOILERPLATE_ATTR_PATTERNS: &[&str] = &[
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
    "social-buttons",
    "social-share",
    "share-buttons",
    "sidebar-toc",
];

const CODE_GUTTER_CLASSES: &[&str] = &[
    "hljs-ln",
    "hljs-ln-numbers",
    "blob-num",
    "linenos",
    "gutter",
    "highlighttable",
    "rouge-table",
];

static TITLE_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("title").unwrap());
static META_CONTENT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("meta[content]").unwrap());
static SCRIPT_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("script").unwrap());
static BASE_HREF_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("base[href]").unwrap());
static META_REFRESH_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("meta[http-equiv][content]").unwrap());
static HEAD_LINK_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("head link[rel][href]").unwrap());
static BODY_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("body").unwrap());
static ALWAYS_STRIP_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("script, style, noscript, template").unwrap());
static BOILERPLATE_TAG_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("nav, footer, aside").unwrap());
static ARIA_BOILERPLATE_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(concat!(
        "[role=\"navigation\"],",
        "[role=\"search\"],",
        "[role=\"banner\"],",
        "[role=\"contentinfo\"],",
        "[role=\"complementary\"],",
        "[role=\"menu\"],",
        "[role=\"menubar\"],",
        "[role=\"tooltip\"],",
        "[aria-hidden=\"true\"],",
        "[hidden],",
        "dialog:not([open])"
    ))
    .unwrap()
});
static PRE_NOISE_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(concat!(
        "pre button, pre [role=\"button\"], pre .line-numbers-rows,",
        "h1 button, h2 button, h3 button, h4 button, h5 button, h6 button"
    ))
    .unwrap()
});
static HEADER_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("header").unwrap());
static H1_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("h1").unwrap());
static ATTR_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("[id], [class]").unwrap());
static ARTICLE_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("article").unwrap());
static MAIN_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("main, [role=\"main\"]").unwrap());
static BLOCK_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("section, div").unwrap());
static A_HREF_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());
static BUTTON_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("button").unwrap());
static STYLE_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("[style]").unwrap());
static INERT_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("[inert]").unwrap());
static IMG_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("img").unwrap());
static ARIA_COLLAPSED_CTRL_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("[aria-expanded=\"false\"][aria-controls]").unwrap());
static CHECKBOX_POPUP_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input[type=\"checkbox\"][aria-haspopup=\"true\"]").unwrap());
pub(crate) static WEBMCP_FORM_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("form[toolname][tooldescription]").unwrap());
static FORM_SEL: LazyLock<Selector> = LazyLock::new(|| Selector::parse("form").unwrap());
static HIDDEN_INPUT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input[type=\"hidden\"][name]").unwrap());

/// Unified structural visibility classification shared across pruning, disclosure rescue,
/// UI-gate indexing, and WebMCP discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementVisibility {
    /// No structural hiding or hard exclusion signal on this element.
    Visible,
    /// Hidden solely by a recoverable disclosure mechanism (`[hidden]`, `[aria-hidden="true"]`,
    /// inline `display: none` / `visibility: hidden`, or `hidden`/`d-none`/`is-hidden` classes).
    StructuralDisclosureHidden,
    /// Disqualified from rescue, control eligibility, visible text, and WebMCP discovery.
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentMetadata {
    pub author: Option<String>,
    pub published_date: Option<String>,
    pub is_paid_content: bool,
}

/// HTML document parsed once via `scraper` (`atomic` tendrils) for metrics,
/// link discovery, and pruned extraction.
pub struct ParsedHtml {
    doc: Html,
    text_metrics_cache: OnceLock<DomTextMetrics>,
}

impl ParsedHtml {
    pub fn parse(html: &str) -> Self {
        let mut doc = Html::parse_document(html);
        if contains_ascii_ci(html.as_bytes(), b"shadowrootmode") {
            unwrap_declarative_shadow_dom(&mut doc);
        }
        if html.contains("$RC(") || html.contains("$RS(") {
            resolve_react_streaming_ssr(&mut doc);
        }
        Self {
            doc,
            text_metrics_cache: OnceLock::new(),
        }
    }

    pub fn title(&self) -> Option<String> {
        let title_el = self.doc.select(&TITLE_SEL).next()?;
        collapsed_node_text(*title_el)
    }

    /// Extract document provenance (`author`, normalized `published_date`) and structured
    /// paywall declaration (`isAccessibleForFree: false`) from HTML `<meta>` tags and JSON-LD.
    pub fn document_metadata(&self) -> DocumentMetadata {
        let mut citation_authors: Vec<String> = Vec::new();
        let mut meta_author: Option<String> = None;
        let mut meta_date_primary: Option<String> = None;
        let mut meta_date_secondary: Option<String> = None;

        for el in self.doc.select(&META_CONTENT_SEL) {
            let val = el.value();
            let Some(raw_content) = val.attr("content").map(str::trim).filter(|s| !s.is_empty())
            else {
                continue;
            };
            let key_raw = val.attr("name").or_else(|| val.attr("property"));
            let Some(key) = key_raw.map(|k| k.trim().to_ascii_lowercase()) else {
                continue;
            };
            match key.as_str() {
                "citation_author" => {
                    if let Some(author) = normalize_meta_author(raw_content) {
                        if !citation_authors
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(&author))
                        {
                            citation_authors.push(author);
                        }
                    }
                }
                "author" | "article:author" | "dc.creator" | "dcterms.creator"
                | "parsely-author" | "byl" => {
                    if meta_author.is_none() {
                        meta_author = normalize_meta_author(raw_content);
                    }
                }
                "article:published_time"
                | "og:article:published_time"
                | "citation_publication_date"
                | "citation_date"
                | "citation_online_date"
                | "datepublished"
                | "publish-date"
                | "publish_date"
                | "pubdate"
                | "dc.date.issued"
                | "dcterms.issued"
                | "parsely-pub-date"
                | "sailthru.date" => {
                    if let Some(d) = normalize_meta_date(raw_content) {
                        if meta_date_primary.is_none()
                            || (is_iso_ymd(&d)
                                && !meta_date_primary.as_deref().is_some_and(is_iso_ymd))
                        {
                            meta_date_primary = Some(d);
                        }
                    }
                }
                "date" | "dc.date" if meta_date_secondary.is_none() => {
                    meta_date_secondary = normalize_meta_date(raw_content);
                }
                _ => {}
            }
        }

        let mut ld_person_author: Option<String> = None;
        let mut ld_fallback_author: Option<String> = None;
        let mut ld_date: Option<String> = None;
        let mut is_paid_content = false;

        let mut scanned_scripts = 0usize;
        for script in self.doc.select(&SCRIPT_SEL) {
            let is_ld = script.value().attr("type").is_some_and(|ty| {
                let t = ty.trim();
                t.eq_ignore_ascii_case("application/ld+json")
                    || strip_prefix_ci(t, "application/ld+json;").is_some()
            });
            if !is_ld {
                continue;
            }
            scanned_scripts += 1;
            if scanned_scripts > 16 {
                break;
            }
            let mut raw = String::new();
            let mut oversized = false;
            for child in script.children() {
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

        let author = if !citation_authors.is_empty() {
            format_author_list(&citation_authors)
        } else {
            ld_person_author.or(meta_author).or(ld_fallback_author)
        };

        let published_date = match (meta_date_primary, ld_date) {
            (Some(m), _) if is_iso_ymd(&m) => Some(m),
            (_, Some(l)) if is_iso_ymd(&l) => Some(l),
            (Some(m), _) => Some(m),
            (None, Some(l)) => Some(l),
            (None, None) => meta_date_secondary,
        };

        DocumentMetadata {
            author,
            published_date,
            is_paid_content,
        }
    }

    pub fn base_href(&self) -> Option<String> {
        self.doc
            .select(&BASE_HREF_SEL)
            .next()
            .and_then(|el| el.value().attr("href"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn markdown_alternate_url(&self, page_url: &Url) -> Option<Url> {
        let base = self.effective_base_url(page_url);
        for el in self.doc.select(&HEAD_LINK_SEL) {
            let Some(rel) = el.value().attr("rel") else {
                continue;
            };
            if !rel
                .split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("alternate"))
                || !crate::policy::is_markdown_content_type(el.value().attr("type"))
            {
                continue;
            }
            let Some(href) = el
                .value()
                .attr("href")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Ok(resolved) = base.join(href) else {
                continue;
            };
            if resolved != *page_url && crate::policy::is_safe_alternate_url(page_url, &resolved) {
                return Some(resolved);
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
        for el in self.doc.select(&META_REFRESH_SEL) {
            let Some(equiv) = el.value().attr("http-equiv") else {
                continue;
            };
            if !equiv.trim().eq_ignore_ascii_case("refresh") {
                continue;
            }
            let Some(content) = el.value().attr("content") else {
                continue;
            };
            let Some(raw_target) = parse_meta_refresh_target(content) else {
                continue;
            };
            let Ok(resolved) = base.join(raw_target) else {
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
        if page_url.as_str() == super::url::OFFLINE_NO_BASE_URL {
            return page_url.clone();
        }
        self.base_href()
            .and_then(|href| page_url.join(&href).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or_else(|| page_url.clone())
    }

    pub fn extract_webmcp_tools(&self, page_url: &Url) -> Vec<super::webmcp::WebMcpToolDescriptor> {
        let effective_base = self.effective_base_url(page_url);
        super::webmcp::extract_declarative_tools(&self.doc, page_url, &effective_base)
    }

    /// Compute bottom-up `NodeMetrics` in a single `O(N)` post-order pass over the DOM,
    /// returning `(metrics_by_node, visited_node_count)`.
    pub fn compute_node_metrics(&self) -> (HashMap<NodeId, NodeMetrics>, usize) {
        collect_doc_metrics(&self.doc, None)
    }

    pub fn text_metrics(&self) -> DomTextMetrics {
        *self
            .text_metrics_cache
            .get_or_init(|| self.compute_text_metrics())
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
        for form in self.doc.select(&FORM_SEL) {
            let form_hidden = form.value().attr("hidden").is_some()
                || form.value().attr("style").is_some_and(|style| {
                    let compact: String = style
                        .chars()
                        .filter(|ch| !ch.is_ascii_whitespace())
                        .collect();
                    compact.to_ascii_lowercase().contains("display:none")
                });
            let mut hidden_input_count = 0usize;
            let mut has_solution_input = false;
            for input in form.select(&HIDDEN_INPUT_SEL) {
                let Some(name) = input.value().attr("name").map(str::trim) else {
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
        let mut scan = TextMetricsScan::default();
        let (map, _) = collect_doc_metrics(&self.doc, Some(&mut scan));

        let body_metrics = map.get(&body_id).copied().unwrap_or_default();
        let visible_text_len = body_metrics.prose_bytes + body_metrics.code_bytes;
        let has_empty_spa_root = scan.spa_root_ids.into_iter().any(|id| {
            let m = map.get(&id).copied().unwrap_or_default();
            m.prose_bytes + m.code_bytes < 50
        });

        DomTextMetrics {
            visible_text_len,
            unhidden_visible_text_len: scan.unhidden_visible_text_len,
            prose_bytes: body_metrics.prose_bytes,
            script_count: scan.script_count,
            has_empty_spa_root,
            has_password_input: scan.has_password_input,
        }
    }

    pub fn links(&self, page_url: &Url) -> Vec<Url> {
        self.links_with_titles(page_url)
            .into_iter()
            .map(|(url, _)| url)
            .collect()
    }

    pub fn links_with_titles(&self, page_url: &Url) -> Vec<(Url, Option<String>)> {
        let base = self.effective_base_url(page_url);
        let mut links = Vec::new();
        let mut seen = HashSet::new();

        for element in self.doc.select(&A_HREF_SEL) {
            let Some(href) = element.value().attr("href") else {
                continue;
            };
            let trimmed = href.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let ResolvedUrl::Resolved(cleaned) = resolve_and_clean_url(trimmed, &base) {
                if let Ok(resolved) = Url::parse(&cleaned) {
                    if !matches!(resolved.scheme(), "http" | "https") {
                        continue;
                    }
                    let norm = normalize_crawl_url(&resolved);
                    if seen.insert(norm) {
                        let raw_label = element.text().collect::<String>();
                        let label = super::normalize_navigation_title(&raw_label)
                            .or_else(|| {
                                element
                                    .value()
                                    .attr("title")
                                    .and_then(super::normalize_navigation_title)
                            })
                            .or_else(|| {
                                element
                                    .value()
                                    .attr("aria-label")
                                    .and_then(super::normalize_navigation_title)
                            });
                        links.push((resolved, label));
                    }
                }
            }
        }

        links
    }

    fn prune_and_render_with_gates(
        mut self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        format: OutputFormat,
        resources_base: Option<&Url>,
        render: impl FnOnce(
            NodeRef<'_, Node>,
            &HashMap<NodeId, RescuedPanelMeta>,
            &HashSet<NodeId>,
            &mut String,
        ),
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        let mut plan = plan_disclosures_and_gates(&self.doc, mode, reveal, format);
        let rescued_ids: HashSet<NodeId> = plan.rescued_panels.keys().copied().collect();
        let mut math_only_nodes = HashSet::new();
        let metrics = prune_dom(
            &mut self.doc,
            mode,
            &rescued_ids,
            &mut math_only_nodes,
            plan.baseline_root_id,
        );

        let root_id = if let Some(baseline_root) = plan.baseline_root_id {
            if self.doc.tree.get(baseline_root).is_some() {
                baseline_root
            } else {
                select_root_id(&self.doc, mode, &metrics)
            }
        } else {
            select_root_id(&self.doc, mode, &metrics)
        };

        let surviving_rescued: HashSet<NodeId> =
            plan.rescued_panels
                .keys()
                .copied()
                .filter(|id| {
                    self.doc.tree.get(*id).is_some_and(|n| {
                        n.id() == root_id || n.ancestors().any(|a| a.id() == root_id)
                    })
                })
                .collect();
        plan.rescued_panels
            .retain(|id, _| surviving_rescued.contains(id));

        let ui_gates = finalize_ui_gates(&plan.pending_gates, &surviving_rescued);

        let mut out = String::new();
        let mut resources = Vec::new();
        if let Some(root) = self.doc.tree.get(root_id) {
            if let Some(base) = resources_base {
                resources = index_resources_in_subtree(&self.doc, root, base);
            }
            render(root, &plan.rescued_panels, &math_only_nodes, &mut out);
        }
        (out, resources, ui_gates)
    }

    pub(crate) fn into_markdown_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: &Url,
        include_images: bool,
        include_links: bool,
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        let opts = super::html_markdown::MarkdownRenderOptions {
            base_url,
            include_images,
            include_links,
        };
        let (raw, resources, ui_gates) = self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Markdown,
            Some(base_url),
            |r, rescued, math_only, o| {
                super::html_markdown::render_pruned_dom_to_markdown(r, rescued, math_only, opts, o)
            },
        );
        (super::markdown::compact_markdown(&raw), resources, ui_gates)
    }

    pub fn into_pruned_html(self, mode: ExtractionScope) -> String {
        self.into_pruned_html_with_gates(mode, RevealPolicy::None, None)
            .0
    }

    pub(crate) fn into_pruned_html_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: Option<&Url>,
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Markdown,
            base_url,
            |r, rescued, math_only, o| {
                serialize_pruned_html(r, false, false, rescued, math_only, o)
            },
        )
    }

    pub fn into_plain_text(self, mode: ExtractionScope) -> String {
        self.into_plain_text_with_gates(mode, RevealPolicy::None, None)
            .0
    }

    pub(crate) fn into_plain_text_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: Option<&Url>,
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        let (raw, resources, ui_gates) = self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Text,
            base_url,
            |r, rescued, math_only, o| collect_plain_text(r, false, false, rescued, math_only, o),
        );
        (normalize_plain_text(&raw), resources, ui_gates)
    }

    pub(crate) fn extract_resources_and_gates(
        self,
        mode: ExtractionScope,
        format: OutputFormat,
        base_url: &Url,
    ) -> (Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        let (_, resources, ui_gates) = self.prune_and_render_with_gates(
            mode,
            RevealPolicy::None,
            format,
            Some(base_url),
            |_, _, _, _| {},
        );
        (resources, ui_gates)
    }
}

const MAX_SHADOW_ROOT_UNWRAPS: usize = 512;

/// Unwraps HTML5 Declarative Shadow DOM `<template shadowrootmode="open|closed">` elements
/// in-place (deepest first) while leaving ordinary inert `<template>` tags untouched.
fn unwrap_declarative_shadow_dom(doc: &mut Html) {
    let mut shadow_templates: Vec<NodeId> = Vec::new();
    for desc in doc.root_element().descendants() {
        if shadow_templates.len() >= MAX_SHADOW_ROOT_UNWRAPS {
            break;
        }
        if let Node::Element(el) = desc.value() {
            if el.name() == "template"
                && el.attr("shadowrootmode").is_some_and(|mode| {
                    let m = mode.trim();
                    m.eq_ignore_ascii_case("open") || m.eq_ignore_ascii_case("closed")
                })
            {
                shadow_templates.push(desc.id());
            }
        }
    }
    // Process deepest shadow templates first so nested declarative shadow roots unwrap cleanly.
    for template_id in shadow_templates.into_iter().rev() {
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
    for script in doc.select(&SCRIPT_SEL) {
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

fn is_spa_root(el: &scraper::node::Element) -> bool {
    if el.name() == "app-root"
        || el.attr("data-reactroot").is_some()
        || el.attr("data-sveltekit-preload-data").is_some()
    {
        return true;
    }
    matches!(el.attr("id"), Some("root" | "app" | "__next" | "__nuxt"))
}

pub(crate) fn is_landmark_element(el: &scraper::node::Element) -> bool {
    matches!(el.name(), "main" | "article")
        || el
            .attr("role")
            .is_some_and(|r| r.eq_ignore_ascii_case("main"))
}

pub(crate) fn is_inert_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template")
}

pub(crate) fn is_heading_tag(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

pub(crate) fn body_or_root_id(doc: &Html) -> NodeId {
    doc.select(&BODY_SEL)
        .next()
        .map(|el| el.id())
        .unwrap_or_else(|| doc.root_element().id())
}

pub(crate) fn is_math_container(el: &scraper::node::Element) -> bool {
    el.name() == "math"
        || el.attr("class").is_some_and(|c| {
            c.split_whitespace()
                .any(|t| eq_any_ci(t, &["katex", "katex-mathml", "mjx-container", "MathJax"]))
        })
}

pub(crate) fn has_h1_descendant(node: NodeRef<'_, Node>) -> bool {
    node.descendants()
        .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "h1"))
}

pub(crate) fn doc_has_content_landmark(doc: &Html) -> bool {
    doc.select(&MAIN_SEL).next().is_some() || doc.select(&ARTICLE_SEL).next().is_some()
}

fn collect_doc_metrics(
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

pub(crate) fn is_protected_container(el: &scraper::node::Element) -> bool {
    is_landmark_element(el) || el.name() == "table"
}

#[derive(Default)]
struct TextMetricsScan {
    script_count: usize,
    unhidden_visible_text_len: usize,
    has_password_input: bool,
    spa_root_ids: Vec<NodeId>,
}

impl NodeMetrics {
    pub(crate) fn accumulate(&mut self, child: Self) {
        self.prose_bytes += child.prose_bytes;
        self.link_text_bytes += child.link_text_bytes;
        self.link_count += child.link_count;
        self.code_bytes += child.code_bytes;
        self.heading_count += child.heading_count;
        self.form_count += child.form_count;
        self.has_landmark |= child.has_landmark;
        self.has_h1 |= child.has_h1;
    }
}

fn walk_node_metrics(
    root: NodeRef<'_, Node>,
    in_link: bool,
    in_code: bool,
    in_hidden: bool,
    map: &mut HashMap<NodeId, NodeMetrics>,
    visits: &mut usize,
    mut scan: Option<&mut TextMetricsScan>,
) -> NodeMetrics {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a, Node>,
            in_link: bool,
            in_code: bool,
            in_hidden: bool,
            parent_acc_idx: usize,
        },
        ExitElement {
            node_id: NodeId,
            acc_idx: usize,
            parent_acc_idx: usize,
        },
    }

    let mut accumulators: Vec<NodeMetrics> = vec![NodeMetrics::default()];
    let mut stack: Vec<Step<'_>> = vec![Step::Enter {
        node: root,
        in_link,
        in_code,
        in_hidden,
        parent_acc_idx: 0,
    }];

    while let Some(step) = stack.pop() {
        match step {
            Step::ExitElement {
                node_id,
                acc_idx,
                parent_acc_idx,
            } => {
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
                parent_acc_idx,
            } => {
                *visits += 1;
                match node.value() {
                    Node::Text(text) => {
                        let bytes: usize = text.split_whitespace().map(str::len).sum();
                        if !in_hidden {
                            if let Some(s) = scan.as_deref_mut() {
                                s.unhidden_visible_text_len += bytes;
                            }
                        }
                        let mut m = NodeMetrics::default();
                        if in_code {
                            m.code_bytes = bytes;
                        } else {
                            m.prose_bytes = bytes;
                            if in_link {
                                m.link_text_bytes = bytes;
                            }
                        }
                        accumulators[parent_acc_idx].accumulate(m);
                    }
                    Node::Element(el) => {
                        let tag = el.name();
                        if tag == "script" {
                            if let Some(s) = scan.as_deref_mut() {
                                s.script_count += 1;
                            }
                            continue;
                        }
                        if is_inert_tag(tag) || tag == "svg" {
                            continue;
                        }
                        let child_in_hidden = in_hidden
                            || tag == "head"
                            || classify_element_visibility(el) != ElementVisibility::Visible;
                        if let Some(s) = scan.as_deref_mut() {
                            if tag == "input"
                                && el
                                    .attr("type")
                                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("password"))
                            {
                                s.has_password_input = true;
                            }
                            if is_spa_root(el) {
                                s.spa_root_ids.push(node.id());
                            }
                        }

                        let is_nav_control = matches!(tag, "a" | "button");
                        let entering_link = is_nav_control && !in_link;
                        let child_in_link = in_link || is_nav_control;
                        let child_in_code = in_code || matches!(tag, "pre" | "code");

                        let acc = NodeMetrics {
                            link_count: usize::from(entering_link),
                            heading_count: usize::from(is_heading_tag(tag)),
                            form_count: usize::from(tag == "form"),
                            has_landmark: is_protected_container(el),
                            has_h1: tag == "h1",
                            ..Default::default()
                        };
                        let acc_idx = accumulators.len();
                        accumulators.push(acc);
                        stack.push(Step::ExitElement {
                            node_id: node.id(),
                            acc_idx,
                            parent_acc_idx,
                        });
                        for child in node.children().rev() {
                            stack.push(Step::Enter {
                                node: child,
                                in_link: child_in_link,
                                in_code: child_in_code,
                                in_hidden: child_in_hidden,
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

fn prune_dom(
    doc: &mut Html,
    mode: ExtractionScope,
    rescued_ids: &HashSet<NodeId>,
    math_only_nodes: &mut HashSet<NodeId>,
    baseline_root_id: Option<NodeId>,
) -> HashMap<NodeId, NodeMetrics> {
    let mut to_detach: Vec<NodeId> = Vec::new();

    collect_selector_ids(doc, &ALWAYS_STRIP_SEL, &mut to_detach);
    collect_selector_ids(doc, &PRE_NOISE_SEL, &mut to_detach);

    if matches!(mode, ExtractionScope::Clean | ExtractionScope::Article) {
        collect_selector_ids(doc, &BOILERPLATE_TAG_SEL, &mut to_detach);
        collect_selector_ids(doc, &WEBMCP_FORM_SEL, &mut to_detach);

        for el in doc.select(&INERT_SEL) {
            if !matches!(el.value().name(), "html" | "body") {
                to_detach.push(el.id());
            }
        }

        for el in doc.select(&ARIA_BOILERPLATE_SEL) {
            let name = el.value().name();
            if matches!(name, "html" | "body") {
                continue;
            }
            if rescued_ids.contains(&el.id()) {
                continue;
            }
            let vis = classify_element_visibility(el.value());
            if vis != ElementVisibility::HardExcluded && find_tex_annotation(*el).is_some() {
                math_only_nodes.insert(el.id());
            } else {
                to_detach.push(el.id());
            }
        }

        for el in doc.select(&HEADER_SEL) {
            if el.select(&H1_SEL).next().is_none() {
                to_detach.push(el.id());
            }
        }

        let doc_has_landmark = doc_has_content_landmark(doc);
        let collapsed_ids: HashSet<&str> = doc
            .select(&ARIA_COLLAPSED_CTRL_SEL)
            .filter(|ctrl| {
                doc_has_landmark
                    || ctrl.ancestors().any(|a| {
                        matches!(
                            a.value(),
                            Node::Element(e) if matches!(e.name(), "header" | "nav" | "aside" | "footer")
                        )
                    })
            })
            .filter_map(|ctrl| ctrl.value().attr("aria-controls"))
            .flat_map(str::split_whitespace)
            .collect();

        for el in doc.select(&ATTR_SEL) {
            let val = el.value();
            if matches!(val.name(), "html" | "body") || is_landmark_element(val) {
                continue;
            }
            if rescued_ids.contains(&el.id()) {
                continue;
            }
            let has_sr = val.attr("class").is_some_and(has_sr_only_class);
            if has_sr {
                if is_math_container(val) && find_tex_annotation(*el).is_some() {
                    math_only_nodes.insert(el.id());
                } else {
                    to_detach.push(el.id());
                }
                continue;
            }
            let has_bp_pattern = has_boilerplate_pattern_attr(val.attr("id"), val.attr("class"));
            let has_disc_hidden = val.attr("class").is_some_and(has_disclosure_hidden_class);
            let is_collapsed_panel = !collapsed_ids.is_empty()
                && val.attr("id").is_some_and(|id| collapsed_ids.contains(id))
                && !el
                    .ancestors()
                    .any(|a| matches!(a.value(), Node::Element(e) if is_landmark_element(e)));
            if (has_bp_pattern || has_disc_hidden || is_collapsed_panel)
                && !contains_heading_or_landmark(*el)
            {
                if !has_bp_pattern && find_tex_annotation(*el).is_some() {
                    math_only_nodes.insert(el.id());
                } else {
                    to_detach.push(el.id());
                }
            }
        }

        for el in doc.select(&STYLE_SEL) {
            let val = el.value();
            if matches!(val.name(), "html" | "body") || rescued_ids.contains(&el.id()) {
                continue;
            }
            let Some(style) = val.attr("style") else {
                continue;
            };
            match classify_inline_style(style) {
                ElementVisibility::Visible => {}
                ElementVisibility::HardExcluded => {
                    if is_math_container(val) && find_tex_annotation(*el).is_some() {
                        math_only_nodes.insert(el.id());
                    } else {
                        to_detach.push(el.id());
                    }
                }
                ElementVisibility::StructuralDisclosureHidden => {
                    if find_tex_annotation(*el).is_some() {
                        math_only_nodes.insert(el.id());
                    } else {
                        to_detach.push(el.id());
                    }
                }
            }
        }
        for el in doc.select(&IMG_SEL) {
            let val = el.value();
            let has_max_dim = |limit: u32| {
                ["width", "height"].iter().any(|a| {
                    val.attr(a)
                        .and_then(parse_html_dimension)
                        .is_some_and(|n| n <= limit)
                })
            };
            let tiny = has_max_dim(1);
            let empty_alt = val.attr("alt").is_some_and(|a| a.trim().is_empty());
            let decorative_empty = val
                .attr("role")
                .is_some_and(|r| eq_any_ci(r.trim(), &["presentation", "none"]))
                && val.attr("alt").is_none_or(|a| a.trim().is_empty());
            let small_icon = empty_alt
                && (has_max_dim(32)
                    || el
                        .ancestors()
                        .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "button")));
            let in_figure = el
                .ancestors()
                .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "figure"));
            let large_dims = val
                .attr("width")
                .and_then(parse_html_dimension)
                .is_some_and(|w| w >= 200)
                && val
                    .attr("height")
                    .and_then(parse_html_dimension)
                    .is_some_and(|h| h >= 150);
            let avatar_or_camo_badge = !in_figure
                && !large_dims
                && (resolve_img_src(val)
                    .is_some_and(|src| is_prunable_avatar_or_camo_badge_src(&src))
                    || val
                        .attr("alt")
                        .is_some_and(|a| a.trim().to_ascii_lowercase().ends_with(" avatar")));
            if tiny || decorative_empty || small_icon || avatar_or_camo_badge {
                to_detach.push(el.id());
            }
        }
        for desc in doc.root_element().descendants() {
            if let Node::Element(e) = desc.value() {
                let tag = e.name();
                if tag.contains('-')
                    && tag.to_ascii_lowercase().contains("screen-reader")
                    && !contains_heading_or_landmark(desc)
                {
                    to_detach.push(desc.id());
                    continue;
                }
                if !matches!(tag, "html" | "body" | "main" | "article")
                    && is_ad_wrapper_element(e)
                    && !contains_heading_or_landmark(desc)
                    && collapsed_node_text(desc).is_none_or(|t| t.len() <= 60)
                {
                    to_detach.push(desc.id());
                }
            }
        }
        for el in doc.select(&CHECKBOX_POPUP_SEL) {
            if el.value().attr("checked").is_none() {
                if let Some(parent) = el.parent() {
                    let is_safe_box = matches!(
                        parent.value(),
                        Node::Element(p) if !matches!(p.name(), "html" | "body" | "main" | "article" | "header" | "form" | "section")
                    );
                    if is_safe_box && !contains_heading_or_landmark(parent) {
                        to_detach.push(parent.id());
                    }
                }
            }
        }
        for el in doc.select(&A_HREF_SEL) {
            if is_heading_permalink_anchor(*el)
                || matches!(
                    extract_cf_email(el.value()),
                    Some(CfEmailDecoded::ShareQuery)
                )
            {
                to_detach.push(el.id());
            } else if let Some(skip_target) = standalone_skip_link_detach_target(*el) {
                to_detach.push(skip_target);
            }
        }
        for el in doc.select(&BUTTON_SEL) {
            if is_skip_text(*el)
                && !el
                    .ancestors()
                    .any(|a| matches!(a.value(), Node::Element(e) if is_landmark_element(e)))
            {
                to_detach.push(el.id());
            }
        }
    }

    detach_nodes(doc, to_detach);

    // Full scope never runs link-density pruning or metric-based root selection.
    if !matches!(mode, ExtractionScope::Clean | ExtractionScope::Article) {
        return HashMap::new();
    }

    // Single-pass O(N) metrics for landmark-protected link-density pruning & root selection.
    let (mut metrics, _) = collect_doc_metrics(doc, None);

    let mut density_detach = Vec::new();
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        collect_link_density_prune_ids(root, false, false, &metrics, &mut density_detach);
        if mode == ExtractionScope::Article {
            collect_article_recirculation_prune_ids(root, &metrics, &mut density_detach);
        }
    }
    if !density_detach.is_empty() {
        detach_nodes(doc, density_detach);
        // Only Article mode without a surviving baseline root consumes post-prune metrics.
        if mode == ExtractionScope::Article
            && baseline_root_id.is_none_or(|id| doc.tree.get(id).is_none())
        {
            metrics = collect_doc_metrics(doc, None).0;
        }
    }

    metrics
}

fn detach_nodes(doc: &mut Html, ids: Vec<NodeId>) {
    for id in ids {
        if let Some(mut node) = doc.tree.get_mut(id) {
            if node.parent().is_some() {
                node.detach();
            }
        }
    }
}

fn collect_link_density_prune_ids(
    root: NodeRef<'_, Node>,
    in_protected: bool,
    in_header: bool,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let mut stack = vec![(root, in_protected, in_header)];
    while let Some((node, in_protected, in_header)) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push((child, in_protected, in_header));
            }
            continue;
        };

        let tag = el.name();
        let now_protected = in_protected || is_protected_container(el);
        let now_header = in_header || tag == "header";

        if !now_protected && !matches!(tag, "html" | "body" | "head" | "header") {
            if let Some(m) = metrics.get(&node.id()) {
                let min_links = if in_header { 2 } else { 3 };
                if !m.has_landmark
                    && m.heading_count == 0
                    && m.code_bytes == 0
                    && m.link_count >= min_links
                    && m.prose_bytes > 0
                    && m.link_text_bytes * 100 > m.prose_bytes * 65
                    && (m.link_text_bytes / m.link_count) <= 32
                {
                    out.push(node.id());
                    continue;
                }
            }
        }

        for child in node.children().rev() {
            stack.push((child, now_protected, now_header));
        }
    }
}

const RECIRCULATION_ATTR_PATTERNS: &[&str] = &[
    "related-articles",
    "related-stories",
    "related-posts",
    "related-episodes",
    "related-content",
    "most-popular",
    "popular-posts",
    "trending-posts",
    "recommended-posts",
    "more-stories",
    "more-from",
    "article-recommendations",
];

fn is_ad_wrapper_element(el: &scraper::node::Element) -> bool {
    const AD_DATA_ATTRS: &[&str] = &[
        "data-ad-wrapper",
        "data-ad-slot",
        "data-ad-container",
        "data-ad-unit",
        "data-ad-region",
        "data-google-query-id",
    ];
    if AD_DATA_ATTRS.iter().any(|attr| el.attr(attr).is_some()) {
        return true;
    }
    el.attr("aria-label")
        .is_some_and(|label| label.to_ascii_lowercase().contains("advertisement"))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CfEmailDecoded {
    InlineAddress(String),
    ShareQuery,
}

fn parse_ascii_hex_byte([hi_byte, lo_byte]: [u8; 2]) -> Option<u8> {
    let hi = (hi_byte as char).to_digit(16)? as u8;
    let lo = (lo_byte as char).to_digit(16)? as u8;
    Some((hi << 4) | lo)
}

fn decode_cf_email_hex(raw_hex: &str) -> Option<String> {
    let hex = raw_hex.trim();
    let raw = hex.as_bytes();
    if raw.len() < 4 || raw.len() > 2048 || !raw.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = raw.as_chunks::<2>();
    let (&first, rest) = pairs.split_first()?;
    let key = parse_ascii_hex_byte(first)?;
    let mut bytes = Vec::with_capacity(rest.len());
    for &pair in rest {
        bytes.push(parse_ascii_hex_byte(pair)? ^ key);
    }
    let decoded = String::from_utf8(bytes).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_string())
}

pub(super) fn extract_cf_email(el: &scraper::node::Element) -> Option<CfEmailDecoded> {
    let raw_hex = if let Some(cf) = el.attr("data-cfemail") {
        cf
    } else if el.name() == "a" {
        let href = el.attr("href")?;
        let marker = "/cdn-cgi/l/email-protection#";
        let pos = href.find(marker)?;
        let rest = &href[pos + marker.len()..];
        rest.split(['?', '&', ' ', '\t', '\r', '\n']).next()?
    } else {
        return None;
    };
    let decoded = decode_cf_email_hex(raw_hex)?;
    if decoded.starts_with('?') || decoded.to_ascii_lowercase().starts_with("mailto:?") {
        Some(CfEmailDecoded::ShareQuery)
    } else {
        Some(CfEmailDecoded::InlineAddress(decoded))
    }
}

pub(super) fn is_cf_email_placeholder(node: NodeRef<'_, Node>) -> bool {
    let Some(text) = collapsed_node_text(node) else {
        return true;
    };
    let lower = text.to_ascii_lowercase();
    lower == "[email protected]" || lower == "email protected"
}

fn has_recirculation_attr(id: Option<&str>, class: Option<&str>) -> bool {
    let check = |val: &str| {
        let lower = val.to_ascii_lowercase();
        RECIRCULATION_ATTR_PATTERNS
            .iter()
            .any(|pat| contains_word_prefix(&lower, pat))
    };
    id.is_some_and(check) || class.is_some_and(check)
}

fn is_recirculation_heading_text(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "related stories"
            | "related articles"
            | "related posts"
            | "related episodes"
            | "most popular"
            | "popular stories"
            | "trending now"
            | "recommended stories"
            | "recommended for you"
    ) || (lower.starts_with("more from ") && lower.len() <= 40)
}

fn leading_recirculation_heading(node: NodeRef<'_, Node>) -> bool {
    for desc in node.descendants().skip(1) {
        match desc.value() {
            Node::Text(t) => {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    return is_recirculation_heading_text(trimmed);
                }
            }
            Node::Element(el) => {
                if matches!(el.name(), "h2" | "h3" | "h4") {
                    return collapsed_node_text(desc)
                        .is_some_and(|text| is_recirculation_heading_text(&text));
                }
            }
            _ => {}
        }
    }
    false
}

fn count_recirculation_cards(node: NodeRef<'_, Node>) -> (usize, usize) {
    let mut article_cards = 0usize;
    let mut linked_headings = 0usize;
    for desc in node.descendants().skip(1) {
        let Node::Element(el) = desc.value() else {
            continue;
        };
        if el.name() == "article" {
            article_cards += 1;
        } else if matches!(el.name(), "h2" | "h3" | "h4")
            && desc
                .descendants()
                .any(|d| matches!(d.value(), Node::Element(a) if a.name() == "a" && a.attr("href").is_some()))
        {
            linked_headings += 1;
        }
    }
    (article_cards, linked_headings)
}

fn collect_article_recirculation_prune_ids(
    root: NodeRef<'_, Node>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push(child);
            }
            continue;
        };

        let tag = el.name();
        if matches!(tag, "div" | "section" | "aside" | "ul") {
            if let Some(m) = metrics.get(&node.id()) {
                if !m.has_h1
                    && m.code_bytes == 0
                    && (has_recirculation_attr(el.attr("id"), el.attr("class"))
                        || leading_recirculation_heading(node))
                {
                    let non_link_prose = m.prose_bytes.saturating_sub(m.link_text_bytes);
                    let link_heavy = m.link_count >= 1
                        && m.prose_bytes > 0
                        && m.link_text_bytes * 100 >= m.prose_bytes * 40;
                    let (article_cards, linked_headings) = count_recirculation_cards(node);
                    let card_grid = article_cards >= 2 || linked_headings >= 2;
                    if non_link_prose <= 80 || link_heavy || card_grid {
                        out.push(node.id());
                        continue;
                    }
                }
            }
        }

        for child in node.children().rev() {
            stack.push(child);
        }
    }
}

pub(crate) fn classify_element_visibility(el: &scraper::node::Element) -> ElementVisibility {
    if is_inert_tag(el.name())
        || (el.name() == "dialog" && el.attr("open").is_none())
        || el.attr("inert").is_some()
    {
        return ElementVisibility::HardExcluded;
    }

    let style_vis = el.attr("style").map(classify_inline_style);
    if style_vis == Some(ElementVisibility::HardExcluded) {
        return ElementVisibility::HardExcluded;
    }

    let class_attr = el.attr("class");
    if class_attr.is_some_and(has_sr_only_class) {
        return ElementVisibility::HardExcluded;
    }

    if el.attr("hidden").is_some()
        || el
            .attr("aria-hidden")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        || style_vis == Some(ElementVisibility::StructuralDisclosureHidden)
        || class_attr.is_some_and(has_disclosure_hidden_class)
    {
        return ElementVisibility::StructuralDisclosureHidden;
    }

    ElementVisibility::Visible
}

pub(crate) fn is_element_hidden_or_inert(el: &scraper::node::Element) -> bool {
    classify_element_visibility(el) != ElementVisibility::Visible
}

pub(crate) fn is_hidden_or_inert(node: NodeRef<'_, Node>) -> bool {
    std::iter::once(node)
        .chain(node.ancestors())
        .any(|n| matches!(n.value(), Node::Element(el) if is_element_hidden_or_inert(el)))
}

fn eq_any_ci(s: &str, opts: &[&str]) -> bool {
    opts.iter().any(|o| s.eq_ignore_ascii_case(o))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

fn parse_css_zero(val: &str) -> bool {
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

pub(crate) fn classify_inline_style(style: &str) -> ElementVisibility {
    let (mut overflow_hidden, mut zero_box, mut positioned, mut offscreen) =
        (false, false, false, false);
    let mut saw_structural = false;

    for decl in style.split(';') {
        let Some((prop, raw)) = decl.split_once(':') else {
            continue;
        };
        let (prop, trimmed) = (prop.trim(), raw.trim());
        let val = trimmed
            .len()
            .checked_sub(10)
            .filter(|&i| {
                trimmed.is_char_boundary(i) && trimmed[i..].eq_ignore_ascii_case("!important")
            })
            .map_or(trimmed, |i| trimmed[..i].trim_end());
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
        if (eq_any_ci(prop, &["opacity", "font-size"]) && parse_css_zero(val))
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
        zero_box |=
            eq_any_ci(prop, &["width", "height", "max-width", "max-height"]) && parse_css_zero(val);
        positioned |=
            prop.eq_ignore_ascii_case("position") && eq_any_ci(val, &["absolute", "fixed"]);
        offscreen |= eq_any_ci(prop, &["left", "top"]) && is_offscreen_px(val);
    }

    if (overflow_hidden && zero_box) || (positioned && offscreen) {
        ElementVisibility::HardExcluded
    } else if saw_structural {
        ElementVisibility::StructuralDisclosureHidden
    } else {
        ElementVisibility::Visible
    }
}

/// Extract sanitized visible text within `node` up to `max_bytes`, skipping all non-visible
/// subtrees and halting traversal as soon as `max_bytes` is reached.
pub(crate) fn extract_bounded_visible_text(
    node: NodeRef<'_, Node>,
    max_bytes: usize,
) -> Option<String> {
    let mut out = String::with_capacity(max_bytes.min(128));
    let mut pending_space = false;
    walk_bounded_visible_text(node, max_bytes, &mut out, &mut pending_space);
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn walk_bounded_visible_text(
    root: NodeRef<'_, Node>,
    max_bytes: usize,
    out: &mut String,
    pending_space: &mut bool,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if out.len() >= max_bytes {
            return;
        }
        match node.value() {
            Node::Text(text) => {
                for ch in text.chars() {
                    if super::webmcp::is_stripped_control(ch) {
                        if matches!(ch, '\t' | '\n' | '\r') && !out.is_empty() {
                            *pending_space = true;
                        }
                        continue;
                    }
                    if ch.is_whitespace() {
                        if !out.is_empty() {
                            *pending_space = true;
                        }
                        continue;
                    }
                    if *pending_space {
                        if out.len() + 1 > max_bytes {
                            return;
                        }
                        out.push(' ');
                        *pending_space = false;
                    }
                    if out.len() + ch.len_utf8() > max_bytes {
                        return;
                    }
                    out.push(ch);
                }
            }
            Node::Element(el) => {
                if classify_element_visibility(el) != ElementVisibility::Visible {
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

fn node_raw_text(node: NodeRef<'_, Node>) -> String {
    let mut raw = String::new();
    collect_raw_text(node, &mut raw);
    raw
}

pub(crate) fn collapsed_node_text(node: NodeRef<'_, Node>) -> Option<String> {
    collapse_non_empty(&node_raw_text(node))
}

fn is_skip_text(node: NodeRef<'_, Node>) -> bool {
    collapsed_node_text(node)
        .is_some_and(|t| t.len() <= 48 && t.to_ascii_lowercase().starts_with("skip to "))
}

fn is_skip_fragment_link(node: NodeRef<'_, Node>) -> bool {
    let Node::Element(el) = node.value() else {
        return false;
    };
    el.attr("href")
        .is_some_and(|h| h.trim().starts_with('#') && h.trim().len() > 1)
        && is_skip_text(node)
}

fn container_only_skip_links(node: NodeRef<'_, Node>) -> bool {
    let mut saw_skip = false;
    for desc in node.descendants() {
        match desc.value() {
            Node::Element(el) if el.name() == "a" => {
                if !is_skip_fragment_link(desc) {
                    return false;
                }
                saw_skip = true;
            }
            Node::Text(t)
                if !t.trim().is_empty()
                    && !desc
                        .ancestors()
                        .take_while(|a| a.id() != node.id())
                        .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "a")) =>
            {
                return false;
            }
            _ => {}
        }
    }
    saw_skip
}

fn standalone_skip_link_detach_target(anchor: NodeRef<'_, Node>) -> Option<NodeId> {
    if !is_skip_fragment_link(anchor) {
        return None;
    }
    let parent = anchor.parent()?;
    let Node::Element(parent_el) = parent.value() else {
        return None;
    };
    if container_only_skip_links(parent) {
        match parent_el.name() {
            "li" => {
                return parent
                    .parent()
                    .filter(|list| {
                        matches!(list.value(), Node::Element(e) if matches!(e.name(), "ul" | "ol"))
                            && container_only_skip_links(*list)
                    })
                    .map(|list| list.id())
                    .or_else(|| Some(parent.id()));
            }
            "div" | "p" | "span" => return Some(parent.id()),
            _ => {}
        }
    }
    let inside_landmark = anchor
        .ancestors()
        .any(|a| matches!(a.value(), Node::Element(e) if is_landmark_element(e)));
    if inside_landmark {
        return None;
    }
    let is_structural_parent = matches!(
        parent_el.name(),
        "body" | "div" | "header" | "nav" | "section" | "aside"
    ) || parent_el.name().contains('-');
    if !is_structural_parent {
        return None;
    }
    let has_sibling_prose = parent
        .children()
        .any(|c| matches!(c.value(), Node::Text(t) if !t.trim().is_empty()));
    if has_sibling_prose {
        return None;
    }
    Some(anchor.id())
}

fn is_heading_permalink_anchor(node: NodeRef<'_, Node>) -> bool {
    let Node::Element(el) = node.value() else {
        return false;
    };
    let Some(href) = el.attr("href").map(str::trim) else {
        return false;
    };
    if !href.starts_with('#') {
        return false;
    }

    let has_permalink_class = el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|tok| {
            matches!(
                tok.to_ascii_lowercase().as_str(),
                "headerlink"
                    | "anchor"
                    | "anchor-link"
                    | "heading-anchor"
                    | "pilcrow"
                    | "permalink"
                    | "self-link"
                    | "section-anchor"
            )
        })
    });

    let inside_heading = node
        .ancestors()
        .any(|anc| matches!(anc.value(), Node::Element(e) if is_heading_tag(e.name())));

    let cleaned: String = node_raw_text(node)
        .chars()
        .filter(|&c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\u{2060}'
                )
        })
        .collect();
    if matches!(cleaned.as_str(), "¶" | "🔗") {
        return true;
    }
    (has_permalink_class || inside_heading) && matches!(cleaned.as_str(), "" | "#" | "§")
}

fn collect_selector_ids(doc: &Html, selector: &Selector, out: &mut Vec<NodeId>) {
    for el in doc.select(selector) {
        let name = el.value().name();
        if !matches!(name, "html" | "body") {
            out.push(el.id());
        }
    }
}

pub(crate) fn contains_heading_or_landmark(node: NodeRef<'_, Node>) -> bool {
    node.descendants().any(
        |d| matches!(d.value(), Node::Element(e) if e.name() == "h1" || is_landmark_element(e)),
    )
}

fn has_boilerplate_pattern(lower: &str) -> bool {
    BOILERPLATE_ATTR_PATTERNS
        .iter()
        .any(|pat| contains_word_prefix(lower, pat))
}

pub(crate) fn has_boilerplate_pattern_attr(id: Option<&str>, class: Option<&str>) -> bool {
    id.is_some_and(|v| has_boilerplate_pattern(&v.to_ascii_lowercase()))
        || class.is_some_and(|v| has_boilerplate_pattern(&v.to_ascii_lowercase()))
}

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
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

fn contains_word_prefix(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        if start == 0 || !bytes[start - 1].is_ascii_alphanumeric() {
            return true;
        }
        offset = start + 1;
    }
    false
}

pub(crate) fn select_root_id(
    doc: &Html,
    mode: ExtractionScope,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> NodeId {
    let body_id = body_or_root_id(doc);

    if mode != ExtractionScope::Article {
        return body_id;
    }

    let node_text_len = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| m.prose_bytes + m.code_bytes)
            .unwrap_or(0)
    };

    let articles: Vec<(NodeId, usize)> = doc
        .select(&ARTICLE_SEL)
        .map(|el| (el.id(), node_text_len(el.id())))
        .filter(|(_, len)| *len >= 100)
        .collect();

    if articles.len() == 1 {
        return articles[0].0;
    }
    if articles.len() > 1 {
        let total: usize = articles.iter().map(|(_, l)| *l).sum();
        if let Some((best_id, best_len)) = articles.iter().max_by_key(|(_, l)| *l) {
            if *best_len * 100 >= total * 65 {
                return *best_id;
            }
        }
    }

    if let Some(main_el) = doc
        .select(&MAIN_SEL)
        .find(|el| node_text_len(el.id()) >= 100)
    {
        return main_el.id();
    }

    let mut best: Option<(NodeId, usize)> = None;
    for el in doc.select(&BLOCK_SEL) {
        let Some(m) = metrics.get(&el.id()) else {
            continue;
        };
        let text_len = m.prose_bytes + m.code_bytes;
        if text_len < 150 {
            continue;
        }
        let score = text_len.saturating_sub(m.link_text_bytes);
        if score >= 150 && best.is_none_or(|(_, b)| score > b) {
            best = Some((el.id(), score));
        }
    }
    if let Some((id, _)) = best {
        return id;
    }

    body_id
}

fn summary_heading_reordered_children<'a>(
    node: NodeRef<'a, Node>,
    tag: &str,
) -> Option<Vec<NodeRef<'a, Node>>> {
    let in_summary_header = tag == "summary"
        || (matches!(tag, "section" | "div" | "header")
            && node
                .parent()
                .is_some_and(|p| matches!(p.value(), Node::Element(e) if e.name() == "summary")));
    if !in_summary_header {
        return None;
    }
    let children: Vec<_> = node.children().collect();
    let h_idx = children
        .iter()
        .position(|c| matches!(c.value(), Node::Element(e) if is_heading_tag(e.name())))?;
    if h_idx == 0 {
        return None;
    }
    let is_inline_meta = |t: &str| {
        matches!(
            t,
            "span"
                | "a"
                | "small"
                | "time"
                | "code"
                | "em"
                | "strong"
                | "sup"
                | "sub"
                | "b"
                | "i"
                | "kbd"
                | "abbr"
                | "mark"
        )
    };
    let mut has_visible = false;
    for &prefix in &children[..h_idx] {
        match prefix.value() {
            Node::Text(t) => has_visible |= !t.trim().is_empty(),
            Node::Element(e) if is_inline_meta(e.name()) => {
                if prefix.descendants().any(|d| {
                    d != prefix
                        && matches!(d.value(), Node::Element(de) if !is_inline_meta(de.name()))
                }) {
                    return None;
                }
                has_visible |= !node_raw_text(prefix).trim().is_empty();
            }
            Node::Comment(_) => {}
            _ => return None,
        }
    }
    has_visible.then(|| {
        std::iter::once(children[h_idx])
            .chain(children[..h_idx].iter().copied())
            .chain(children[h_idx + 1..].iter().copied())
            .collect()
    })
}

pub(super) fn for_each_ordered_child<'a>(
    node: NodeRef<'a, Node>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a, Node>),
) {
    if let Some(ordered) = summary_heading_reordered_children(node, tag) {
        for child in ordered {
            f(child);
        }
    } else {
        for child in node.children() {
            f(child);
        }
    }
}

pub(super) fn for_each_ordered_child_rev<'a>(
    node: NodeRef<'a, Node>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a, Node>),
) {
    if let Some(ordered) = summary_heading_reordered_children(node, tag) {
        for child in ordered.into_iter().rev() {
            f(child);
        }
    } else {
        for child in node.children().rev() {
            f(child);
        }
    }
}

fn emit_math_tag(tex: &str, display: bool, out: &mut String) {
    out.push_str("<math data-tex=\"");
    push_escaped_attr(tex, out);
    out.push_str(if display {
        "\" data-display=\"1\"></math>"
    } else {
        "\" data-display=\"0\"></math>"
    });
}

pub(super) fn should_emit_rescued_heading(
    node: NodeRef<'_, Node>,
    meta: &RescuedPanelMeta,
) -> bool {
    if meta.was_hidden {
        return true;
    }
    let Some(first_el) = node.children().find(|c| c.value().is_element()) else {
        return true;
    };
    let Some(el) = first_el.value().as_element() else {
        return true;
    };
    if !is_heading_tag(el.name()) {
        return true;
    }
    !extract_bounded_visible_text(first_el, 128).is_some_and(|text| {
        text.to_ascii_lowercase()
            .contains(&meta.label.to_ascii_lowercase())
    })
}

const MAX_HTML_SERIALIZE_DEPTH: usize = 96;

fn serialize_pruned_html(
    root: NodeRef<'_, Node>,
    in_interactive: bool,
    in_math_only: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a, Node>,
            in_interactive: bool,
            in_math_only: bool,
            emit_depth: usize,
        },
        CloseTag(&'a str),
        Literal(&'static str),
    }

    let mut stack: Vec<Step<'_>> = vec![Step::Enter {
        node: root,
        in_interactive,
        in_math_only,
        emit_depth: 0,
    }];

    while let Some(step) = stack.pop() {
        let (node, in_interactive, in_math_only, emit_depth) = match step {
            Step::CloseTag(tag) => {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
                continue;
            }
            Step::Literal(lit) => {
                out.push_str(lit);
                continue;
            }
            Step::Enter {
                node,
                in_interactive,
                in_math_only,
                emit_depth,
            } => (node, in_interactive, in_math_only, emit_depth),
        };

        if in_math_only {
            match node.value() {
                Node::Text(_) => continue,
                Node::Element(el) => {
                    if is_inert_tag(el.name()) || el.name() == "track" {
                        continue;
                    }
                    if el.name() == "math" {
                        if let Some(tex) = find_tex_annotation(node) {
                            emit_math_tag(&tex, is_display_math(node, el), out);
                        }
                        continue;
                    }
                    let children: Vec<_> = node.children().collect();
                    for child in children.into_iter().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            in_interactive,
                            in_math_only: true,
                            emit_depth,
                        });
                    }
                    continue;
                }
                _ => {
                    let children: Vec<_> = node.children().collect();
                    for child in children.into_iter().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            in_interactive,
                            in_math_only: true,
                            emit_depth,
                        });
                    }
                    continue;
                }
            }
        }

        if math_only_nodes.contains(&node.id()) {
            let children: Vec<_> = node.children().collect();
            for child in children.into_iter().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_interactive,
                    in_math_only: true,
                    emit_depth,
                });
            }
            continue;
        }

        match node.value() {
            Node::Text(text) => push_escaped_text(text, out),
            Node::Element(el) => {
                let tag = el.name();
                if is_inert_tag(tag) || tag == "track" {
                    continue;
                }

                if tag == "svg" {
                    if !in_interactive {
                        if let Some(summary) = extract_svg_diagram_summary(node, el) {
                            out.push_str("<svg aria-label=\"");
                            push_escaped_attr(&summary, out);
                            out.push_str("\"></svg>");
                        } else if let Some(cell_label) = extract_cell_svg_label(node, el) {
                            push_escaped_text(&cell_label, out);
                        }
                    }
                    continue;
                }

                if let Some(cf) = extract_cf_email(el) {
                    match cf {
                        CfEmailDecoded::ShareQuery => continue,
                        CfEmailDecoded::InlineAddress(addr) => {
                            if el.attr("data-cfemail").is_some() || is_cf_email_placeholder(node) {
                                push_escaped_text(&addr, out);
                                continue;
                            }
                            if tag == "a" {
                                let emit_wrapper = emit_depth < MAX_HTML_SERIALIZE_DEPTH;
                                if emit_wrapper {
                                    out.push_str("<a href=\"mailto:");
                                    push_escaped_attr(&addr, out);
                                    out.push_str("\">");
                                    stack.push(Step::CloseTag("a"));
                                }
                                let child_interactive =
                                    in_interactive || is_svg_chrome_ancestor(el);
                                let mut ordered = Vec::new();
                                for_each_ordered_child(node, tag, |child| ordered.push(child));
                                for child in ordered.into_iter().rev() {
                                    stack.push(Step::Enter {
                                        node: child,
                                        in_interactive: child_interactive,
                                        in_math_only: false,
                                        emit_depth: emit_depth + usize::from(emit_wrapper),
                                    });
                                }
                                continue;
                            }
                        }
                    }
                }

                if has_class_token(el, "ltx_note")
                    && emit_ltx_note_html(node, in_interactive, rescued, math_only_nodes, out)
                {
                    continue;
                }
                if tag == "math" {
                    if let Some(tex) = find_tex_annotation(node) {
                        emit_math_tag(&tex, is_display_math(node, el), out);
                        continue;
                    }
                }

                if tag == "picture" {
                    if let Some((src, alt, title)) = resolve_picture_image(node) {
                        emit_img_tag(&src, alt.as_deref(), title.as_deref(), out);
                    }
                    continue;
                }

                if tag == "img" {
                    if let Some(src) = resolve_img_src(el) {
                        emit_img_tag(&src, el.attr("alt"), el.attr("title"), out);
                    }
                    continue;
                }

                if tag == "pre" {
                    let mut code = String::new();
                    collect_pre_code_text(node, &mut code);
                    if !code.trim().is_empty() {
                        let lang = find_code_lang(
                            node,
                            node.descendants().filter(
                                |n| matches!(n.value(), Node::Element(e) if e.name() == "code"),
                            ),
                        );
                        emit_code_block(lang.as_deref(), &code, out);
                        continue;
                    }
                }

                if tag == "table" {
                    if !subtree_has_table_content(node) {
                        continue;
                    }
                    if let Some((lang, code)) = try_extract_code_gutter_table(node) {
                        emit_code_block(lang.as_deref(), &code, out);
                        continue;
                    }
                    if let Some(equations) = try_extract_equation_layout_table(node) {
                        for (tex, eqno) in equations {
                            let tagged = match eqno.as_deref() {
                                Some(raw_eq) if !tex.contains("\\tag") => {
                                    let (_, inner) = extract_eqno_tag_inner(raw_eq);
                                    if is_valid_eqno_inner(inner) {
                                        std::borrow::Cow::Owned(format!("{tex} \\tag{{{inner}}}"))
                                    } else {
                                        std::borrow::Cow::Borrowed(tex.as_str())
                                    }
                                }
                                _ => std::borrow::Cow::Borrowed(tex.as_str()),
                            };
                            emit_math_tag(tagged.as_ref(), true, out);
                        }
                        continue;
                    }
                    if is_nested_layout_table(node) {
                        emit_unwrapped_layout_table(
                            node,
                            in_interactive,
                            rescued,
                            math_only_nodes,
                            out,
                        );
                        continue;
                    }
                    if try_emit_normalized_span_table(
                        node,
                        in_interactive,
                        rescued,
                        math_only_nodes,
                        out,
                    ) {
                        continue;
                    }
                }

                let is_void = is_void_element(tag);
                let emit_wrapper = emit_depth < MAX_HTML_SERIALIZE_DEPTH;
                if emit_wrapper || is_void {
                    out.push('<');
                    out.push_str(tag);
                    for (name, value) in el.attrs() {
                        out.push(' ');
                        out.push_str(name);
                        out.push_str("=\"");
                        push_escaped_attr(value, out);
                        out.push('"');
                    }
                    out.push('>');
                }

                if is_void {
                    continue;
                }

                if let Some(meta) = rescued.get(&node.id()) {
                    if should_emit_rescued_heading(node, meta) {
                        let lvl = meta.heading_level.clamp(2, 6);
                        let prefix = match meta.kind {
                            RescuedPanelKind::Tab => "Tab",
                            RescuedPanelKind::Disclosure => "Disclosure",
                        };
                        out.push_str(&format!("<h{lvl}>{prefix}: "));
                        push_escaped_text(&meta.label, out);
                        out.push_str(&format!("</h{lvl}>"));
                    }
                }

                if let Some(depth) = article_reply_depth(el) {
                    out.push_str(&format!("<pleb-depth data-depth=\"{depth}\"></pleb-depth>"));
                }

                if emit_wrapper {
                    stack.push(Step::CloseTag(tag));
                }

                let child_interactive = in_interactive || is_svg_chrome_ancestor(el);
                let separate_breadcrumbs = is_css_breadcrumb_container(el);
                let next_depth = emit_depth + usize::from(emit_wrapper);
                let mut child_steps: Vec<Step<'_>> = Vec::new();
                let mut saw_breadcrumb_item = false;
                let mut saw_text_since_breadcrumb_item = false;
                for_each_ordered_child(node, tag, |child| {
                    if separate_breadcrumbs {
                        match child.value() {
                            Node::Text(t) if !t.trim().is_empty() => {
                                saw_text_since_breadcrumb_item = true;
                            }
                            Node::Element(child_el)
                                if matches!(child_el.name(), "span" | "a" | "li")
                                    && collapsed_node_text(child).is_some() =>
                            {
                                if saw_breadcrumb_item && !saw_text_since_breadcrumb_item {
                                    child_steps.push(Step::Literal(" / "));
                                }
                                saw_breadcrumb_item = true;
                                saw_text_since_breadcrumb_item = false;
                            }
                            _ => {}
                        }
                    }
                    child_steps.push(Step::Enter {
                        node: child,
                        in_interactive: child_interactive,
                        in_math_only: false,
                        emit_depth: next_depth,
                    });
                });
                for child_step in child_steps.into_iter().rev() {
                    stack.push(child_step);
                }
            }
            _ => {
                let children: Vec<_> = node.children().collect();
                for child in children.into_iter().rev() {
                    stack.push(Step::Enter {
                        node: child,
                        in_interactive,
                        in_math_only: false,
                        emit_depth,
                    });
                }
            }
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

fn emit_code_block(lang: Option<&str>, code: &str, out: &mut String) {
    out.push_str("<pre><code");
    if let Some(lang) = lang {
        out.push_str(" class=\"language-");
        push_escaped_attr(lang, out);
        out.push('"');
    }
    out.push('>');
    push_escaped_text(code, out);
    out.push_str("</code></pre>");
}

fn emit_img_tag(src: &str, alt: Option<&str>, title: Option<&str>, out: &mut String) {
    out.push_str("<img src=\"");
    push_escaped_attr(src, out);
    out.push('"');
    for (name, val) in [("alt", alt), ("title", title)] {
        if let Some(v) = val {
            out.push(' ');
            out.push_str(name);
            out.push_str("=\"");
            push_escaped_attr(v, out);
            out.push('"');
        }
    }
    out.push('>');
}

fn is_data_uri(url: &str) -> bool {
    strip_prefix_ci(url.trim_start(), "data:").is_some()
}

fn valid_img_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !is_data_uri(trimmed)).then(|| trimmed.to_string())
}

pub(crate) fn resolve_img_src(el: &scraper::node::Element) -> Option<String> {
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
    picture: NodeRef<'_, Node>,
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

pub(super) fn find_tex_annotation(node: NodeRef<'_, Node>) -> Option<String> {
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

pub(super) fn is_display_math(node: NodeRef<'_, Node>, el: &scraper::node::Element) -> bool {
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

pub(super) fn is_svg_chrome_ancestor(el: &scraper::node::Element) -> bool {
    matches!(el.name(), "a" | "button" | "nav" | "header" | "footer")
        || el
            .attr("role")
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("button"))
}

pub(super) fn is_css_breadcrumb_container(el: &scraper::node::Element) -> bool {
    el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|tok| {
            let lower = tok.to_ascii_lowercase();
            lower == "breadcrumb" || lower == "breadcrumbs"
        })
    }) || el
        .attr("aria-label")
        .is_some_and(|label| label.to_ascii_lowercase().contains("breadcrumb"))
}

fn has_svg_icon_class(el: &scraper::node::Element) -> bool {
    el.attr("class").is_some_and(|cls| {
        cls.split_whitespace().any(|raw| {
            let tok = raw.to_ascii_lowercase();
            matches!(tok.as_str(), "icon" | "octicon" | "lucide" | "feather")
                || ["icon-", "octicon-", "lucide-", "feather-", "fa-"]
                    .iter()
                    .any(|p| tok.starts_with(p))
                || tok.ends_with("-icon")
        })
    })
}

pub(super) fn extract_svg_diagram_summary(
    node: NodeRef<'_, Node>,
    el: &scraper::node::Element,
) -> Option<String> {
    if el
        .attr("role")
        .is_some_and(|r| r.trim().eq_ignore_ascii_case("button"))
    {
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
    let segments = collect_svg_text_segments(node);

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

fn collect_svg_text_segments(svg_node: NodeRef<'_, Node>) -> Vec<String> {
    const MAX_SEGMENTS: usize = 32;
    let mut segments = Vec::new();
    let mut seen = HashSet::new();
    walk_svg_text_segments(svg_node, &mut segments, &mut seen, MAX_SEGMENTS);
    segments
}

fn is_svg_non_content_tag(tag: &str) -> bool {
    eq_any_ci(tag, &["style", "script", "defs", "title", "desc"])
}

fn walk_svg_text_segments(
    node: NodeRef<'_, Node>,
    segments: &mut Vec<String>,
    seen: &mut HashSet<String>,
    max_segments: usize,
) {
    if segments.len() >= max_segments {
        return;
    }
    for child in node.children() {
        if segments.len() >= max_segments {
            return;
        }
        let Node::Element(el) = child.value() else {
            continue;
        };
        let tag = el.name();
        if is_svg_non_content_tag(tag) {
            continue;
        }
        if eq_any_ci(tag, &["text", "foreignobject"]) {
            let mut raw = String::new();
            collect_svg_visible_text(child, &mut raw);
            if let Some(seg) = collapse_non_empty(&raw) {
                if !is_ignored_svg_segment(&seg) && seen.insert(seg.clone()) {
                    segments.push(seg);
                }
            }
        } else {
            walk_svg_text_segments(child, segments, seen, max_segments);
        }
    }
}

fn collect_svg_visible_text(node: NodeRef<'_, Node>, out: &mut String) {
    match node.value() {
        Node::Text(text) => out.push_str(text),
        Node::Element(el) => {
            let tag = el.name();
            if is_svg_non_content_tag(tag) {
                return;
            }
            if eq_any_ci(tag, &["tspan", "div", "p", "br", "li"])
                && !out.is_empty()
                && !out.ends_with(char::is_whitespace)
            {
                out.push(' ');
            }
            for child in node.children() {
                collect_svg_visible_text(child, out);
            }
        }
        _ => {
            for child in node.children() {
                collect_svg_visible_text(child, out);
            }
        }
    }
}

fn is_ignored_svg_segment(seg: &str) -> bool {
    let char_count = seg.chars().count();
    char_count > 80 || (char_count == 1 && !seg.chars().next().unwrap().is_alphanumeric())
}

fn extract_svg_label(node: NodeRef<'_, Node>, el: &scraper::node::Element) -> Option<String> {
    el.attr("aria-label")
        .and_then(collapse_non_empty)
        .or_else(|| {
            node.children()
                .filter(|child| matches!(child.value(), Node::Element(e) if e.name() == "title"))
                .find_map(collapsed_node_text)
        })
}

pub(super) fn extract_cell_svg_label(
    node: NodeRef<'_, Node>,
    el: &scraper::node::Element,
) -> Option<String> {
    if el
        .attr("aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        || el
            .attr("role")
            .is_some_and(|r| eq_any_ci(r.trim(), &["presentation", "none", "button"]))
    {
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
            "td" | "th" => {
                cell_node = Some(anc);
                break;
            }
            "table" | "tr" | "a" | "button" | "form" => return None,
            _ => {}
        }
    }
    let cell = cell_node?;
    if cell_has_non_svg_text(cell) {
        return None;
    }

    let label = extract_svg_label(node, el)?;
    if label.chars().count() > 48 {
        return None;
    }
    if eq_any_ci(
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
    ) {
        return None;
    }
    Some(label)
}

fn cell_has_non_svg_text(node: NodeRef<'_, Node>) -> bool {
    for child in node.children() {
        match child.value() {
            Node::Text(text) => {
                if text
                    .chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}'))
                {
                    return true;
                }
            }
            Node::Element(el) => {
                let tag = el.name();
                if tag == "svg" || is_inert_tag(tag) {
                    continue;
                }
                if cell_has_non_svg_text(child) {
                    return true;
                }
            }
            _ => {
                if cell_has_non_svg_text(child) {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn subtree_has_table_content(node: NodeRef<'_, Node>) -> bool {
    match node.value() {
        Node::Text(text) => text
            .chars()
            .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}')),
        Node::Element(el) => {
            let tag = el.name();
            if is_inert_tag(tag) {
                return false;
            }
            if matches!(tag, "img" | "picture" | "math") {
                return true;
            }
            if tag == "svg" {
                return extract_svg_diagram_summary(node, el).is_some()
                    || extract_cell_svg_label(node, el).is_some();
            }
            node.children().any(subtree_has_table_content)
        }
        _ => node.children().any(subtree_has_table_content),
    }
}

pub(super) fn try_extract_code_gutter_table(
    table: NodeRef<'_, Node>,
) -> Option<(Option<String>, String)> {
    // Never unwrap tables that contain <thead> or <th> headers.
    if table
        .descendants()
        .any(|d| matches!(d.value(), Node::Element(el) if matches!(el.name(), "thead" | "th")))
    {
        return None;
    }

    let mut rows = Vec::new();
    collect_tbody_rows(table, false, &mut rows)?;
    if rows.is_empty() || rows.iter().any(|tds| tds.len() != 2) {
        return None;
    }

    let mut explicit_gutter = matches!(table.value(), Node::Element(el) if has_gutter_marker(el));
    let mut sequential_ints = rows.len() >= 3;
    let mut all_code_cells = true;

    for (idx, tds) in rows.iter().enumerate() {
        let (col0, col1) = (tds[0], tds[1]);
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

    if !explicit_gutter && !(sequential_ints && all_code_cells) {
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
    node: NodeRef<'a, Node>,
    strict: bool,
    rows: &mut Vec<Vec<NodeRef<'a, Node>>>,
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

fn has_gutter_marker(el: &scraper::node::Element) -> bool {
    el.attr("data-line-number").is_some()
        || el.attr("class").is_some_and(|cls| {
            cls.split_whitespace()
                .any(|tok| eq_any_ci(tok, CODE_GUTTER_CLASSES))
        })
}

fn subtree_has_code_tag(node: NodeRef<'_, Node>) -> bool {
    node.descendants()
        .any(|d| matches!(d.value(), Node::Element(el) if matches!(el.name(), "pre" | "code")))
}

pub(super) fn find_code_lang<'a>(
    container: NodeRef<'a, Node>,
    inner: impl Iterator<Item = NodeRef<'a, Node>>,
) -> Option<String> {
    inner
        .chain(std::iter::once(container))
        .chain(container.ancestors().take(3))
        .find_map(|node| match node.value() {
            Node::Element(el) => extract_lang_from_element(el),
            _ => None,
        })
}

pub(super) fn try_extract_equation_layout_table(
    table: NodeRef<'_, Node>,
) -> Option<Vec<(String, Option<String>)>> {
    if table.descendants().skip(1).any(|d| {
        matches!(
            d.value(),
            Node::Element(el) if matches!(el.name(), "thead" | "th" | "caption" | "table")
        )
    }) {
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

pub(super) fn is_nested_layout_table(table: NodeRef<'_, Node>) -> bool {
    if is_hn_comment_layout_table(table) {
        return true;
    }
    let mut has_nested_table = false;
    for section in table.children() {
        let Some(tag) = section.value().as_element().map(|e| e.name()) else {
            continue;
        };
        if matches!(tag, "thead" | "caption" | "tfoot") {
            return false;
        }
        let rows: Box<dyn Iterator<Item = NodeRef<'_, Node>>> = match tag {
            "tbody" => Box::new(section.children()),
            "tr" => Box::new(std::iter::once(section)),
            _ => continue,
        };
        for row in rows {
            if !matches!(row.value(), Node::Element(e) if e.name() == "tr") {
                continue;
            }
            for cell in row.children() {
                let Some(ctag) = cell.value().as_element().map(|e| e.name()) else {
                    continue;
                };
                if ctag == "th" {
                    return false;
                }
                if ctag == "td"
                    && cell
                        .descendants()
                        .skip(1)
                        .any(|d| matches!(d.value(), Node::Element(e) if e.name() == "table"))
                {
                    has_nested_table = true;
                }
            }
        }
    }
    has_nested_table
}

pub(super) fn parse_table_span_attr(el: &scraper::node::Element, attr: &str) -> usize {
    el.attr(attr)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(32))
        .unwrap_or(1)
}

/// Normalize HTML data tables that use `colspan`/`rowspan`, `<th scope="row">`,
/// mixed `<th>`/`<td>` first rows, or ragged row widths into an explicit uniform
/// HTML table grid before `htmd` converts it to Markdown so cells are never dropped
/// or shifted under spanning headers.
fn try_emit_normalized_span_table<'a>(
    table: NodeRef<'a, Node>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) -> bool {
    struct RawCell<'a> {
        node: NodeRef<'a, Node>,
        is_th: bool,
        is_scope_row: bool,
        colspan: usize,
        rowspan: usize,
    }
    struct RawRow<'a> {
        from_thead: bool,
        cells: Vec<RawCell<'a>>,
    }

    let mut caption_node: Option<NodeRef<'a, Node>> = None;
    let mut rows: Vec<RawRow<'a>> = Vec::new();
    let mut has_any_th = false;
    let mut has_any_thead = false;
    let mut has_spans = false;

    let mut push_tr = |tr: NodeRef<'a, Node>, from_thead: bool| {
        let mut cells = Vec::new();
        for cell in tr.children() {
            if let Node::Element(cel) = cell.value() {
                if matches!(cel.name(), "th" | "td") {
                    let is_th = cel.name() == "th";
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
                }
            }
        }
        if !cells.is_empty() {
            rows.push(RawRow { from_thead, cells });
        }
    };

    for child in table.children() {
        let Node::Element(el) = child.value() else {
            continue;
        };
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

    if rows.is_empty() || (!has_any_th && !has_any_thead) {
        return false;
    }

    let row0 = &rows[0];
    let row0_all_th = row0.cells.iter().all(|c| c.is_th);
    let row0_has_scope_row = row0.cells.iter().any(|c| c.is_scope_row);
    let row0_col_header = (row0.from_thead || row0_all_th) && !row0_has_scope_row;
    let ragged = rows.iter().any(|r| r.cells.len() != row0.cells.len());
    if !has_spans && row0_col_header && !ragged {
        return false;
    }

    let mut grid: Vec<Vec<(bool, String)>> = Vec::with_capacity(rows.len());
    let mut active_rowspans: Vec<(usize, String)> = Vec::new();
    let mut max_cols = 0usize;

    for raw_row in &rows {
        let mut out_row: Vec<(bool, String)> = Vec::new();
        let mut col = 0usize;

        let flush_active = |col: &mut usize,
                            active: &mut Vec<(usize, String)>,
                            out_row: &mut Vec<(bool, String)>| {
            while *col < active.len() && active[*col].0 > 0 {
                let carried = active[*col].1.clone();
                active[*col].0 -= 1;
                out_row.push((false, carried));
                *col += 1;
            }
        };

        flush_active(&mut col, &mut active_rowspans, &mut out_row);
        for cell in &raw_row.cells {
            flush_active(&mut col, &mut active_rowspans, &mut out_row);
            let mut cell_html = String::new();
            for ch in cell.node.children() {
                serialize_pruned_html(
                    ch,
                    in_interactive,
                    false,
                    rescued,
                    math_only_nodes,
                    &mut cell_html,
                );
            }
            let bold_row_hdr = cell.is_th && !row0_col_header;
            for offset in 0..cell.colspan {
                let text = if offset == 0 {
                    cell_html.clone()
                } else {
                    String::new()
                };
                if col >= active_rowspans.len() {
                    active_rowspans.resize(col + 1, (0, String::new()));
                }
                if cell.rowspan > 1 {
                    active_rowspans[col] = (cell.rowspan - 1, String::new());
                }
                out_row.push((bold_row_hdr && offset == 0, text));
                col += 1;
            }
        }
        flush_active(&mut col, &mut active_rowspans, &mut out_row);
        max_cols = max_cols.max(out_row.len());
        grid.push(out_row);
    }

    if max_cols == 0 {
        return false;
    }

    if let Some(cap) = caption_node {
        let mut cap_html = String::new();
        for ch in cap.children() {
            serialize_pruned_html(
                ch,
                in_interactive,
                false,
                rescued,
                math_only_nodes,
                &mut cap_html,
            );
        }
        if !cap_html.trim().is_empty() {
            out.push_str("<p><strong>");
            out.push_str(cap_html.trim());
            out.push_str("</strong></p>");
        }
    }

    out.push_str("<table><thead><tr>");
    let body_start = if row0_col_header {
        for c in 0..max_cols {
            out.push_str("<th>");
            if let Some((_, html)) = grid[0].get(c) {
                out.push_str(html);
            }
            out.push_str("</th>");
        }
        1
    } else {
        for _ in 0..max_cols {
            out.push_str("<th></th>");
        }
        0
    };
    out.push_str("</tr></thead><tbody>");
    for row in &grid[body_start..] {
        out.push_str("<tr>");
        for c in 0..max_cols {
            out.push_str("<td>");
            if let Some((bold, html)) = row.get(c) {
                if *bold && !html.trim().is_empty() {
                    out.push_str("<strong>");
                    out.push_str(html);
                    out.push_str("</strong>");
                } else {
                    out.push_str(html);
                }
            }
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
    true
}

fn emit_unwrapped_layout_table(
    node: NodeRef<'_, Node>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) {
    for child in node.children() {
        let Some(tag) = child.value().as_element().map(|e| e.name()) else {
            continue;
        };
        match tag {
            "tbody" => {
                emit_unwrapped_layout_table(child, in_interactive, rescued, math_only_nodes, out)
            }
            "tr" => {
                if let Some(depth) = hn_comment_depth(child) {
                    out.push_str(&format!("<pleb-depth data-depth=\"{depth}\"></pleb-depth>"));
                }
                emit_unwrapped_layout_table(child, in_interactive, rescued, math_only_nodes, out)
            }
            "td" => {
                let mut inner = String::new();
                for cell_child in child.children() {
                    serialize_pruned_html(
                        cell_child,
                        in_interactive,
                        false,
                        rescued,
                        math_only_nodes,
                        &mut inner,
                    );
                }
                if !inner.trim().is_empty() {
                    out.push_str("<div>");
                    out.push_str(&inner);
                    out.push_str("</div>");
                }
            }
            "colgroup" | "col" => {}
            _ => serialize_pruned_html(child, in_interactive, false, rescued, math_only_nodes, out),
        }
    }
}

fn collect_td_math_cell(node: NodeRef<'_, Node>, out: &mut Vec<String>) -> bool {
    match node.value() {
        Node::Text(text) => text
            .chars()
            .all(|c| c.is_whitespace() || matches!(c, ',' | '.' | ';' | ':')),
        Node::Element(el) => {
            if is_inert_tag(el.name()) {
                return true;
            }
            if el.name() == "math" {
                let Some(tex) = find_tex_annotation(node) else {
                    return false;
                };
                out.push(tex);
                return true;
            }
            if matches!(el.name(), "img" | "svg" | "input") {
                return false;
            }
            node.children()
                .all(|child| collect_td_math_cell(child, out))
        }
        _ => node
            .children()
            .all(|child| collect_td_math_cell(child, out)),
    }
}

fn has_eqno_marker(td: NodeRef<'_, Node>) -> bool {
    td.descendants().any(|d| {
        matches!(
            d.value(),
            Node::Element(el)
                if (d == td || el.name() == "span")
                    && el.attr("class").is_some_and(|c| contains_ascii_ci(c.as_bytes(), b"eqno"))
        )
    })
}

pub(super) fn extract_eqno_tag_inner(trimmed: &str) -> (bool, &str) {
    let enclosed = (trimmed.starts_with('(') && trimmed.ends_with(')') && trimmed.len() >= 2)
        || (trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2);
    let core = if enclosed {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    (enclosed, core.trim())
}

pub(super) fn is_valid_eqno_inner(inner: &str) -> bool {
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

fn extract_lang_from_element(el: &scraper::node::Element) -> Option<String> {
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

pub(crate) fn collect_raw_text(root: NodeRef<'_, Node>, out: &mut String) {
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

fn is_pre_line_wrapper(el: &scraper::node::Element) -> bool {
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

pub(super) fn collect_pre_code_text(node: NodeRef<'_, Node>, out: &mut String) {
    let mut pending_newline = false;
    collect_pre_code_inner(node, out, &mut pending_newline, false);
}

fn collect_pre_code_inner(
    root: NodeRef<'_, Node>,
    out: &mut String,
    pending_newline: &mut bool,
    in_line: bool,
) {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a, Node>,
            in_line: bool,
        },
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

fn collect_plain_text(
    root: NodeRef<'_, Node>,
    in_interactive: bool,
    in_math_only: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a, Node>,
            in_interactive: bool,
            in_math_only: bool,
        },
        AfterCell,
        AfterBlock,
    }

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
            Step::AfterBlock => {
                if !out.is_empty() && !out.ends_with('\n') {
                    trim_trailing_spaces(out);
                    out.push('\n');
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

        if math_only_nodes.contains(&node.id()) {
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
                        } else if let Some(cell_label) = extract_cell_svg_label(node, el) {
                            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                                out.push(' ');
                            }
                            out.push_str(&cell_label);
                        }
                    }
                    continue;
                }
                if tag == "table" && !subtree_has_table_content(node) {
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
                if has_class_token(el, "ltx_note")
                    && emit_ltx_note_plain(node, in_interactive, rescued, math_only_nodes, out)
                {
                    continue;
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

                let is_block = matches!(
                    tag,
                    "p" | "div"
                        | "section"
                        | "article"
                        | "main"
                        | "header"
                        | "footer"
                        | "aside"
                        | "nav"
                        | "blockquote"
                        | "pre"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "li"
                        | "ul"
                        | "ol"
                        | "tr"
                        | "dt"
                        | "dd"
                        | "figcaption"
                        | "figure"
                        | "details"
                        | "summary"
                        | "hr"
                );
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

fn trim_trailing_spaces(s: &mut String) {
    while s.ends_with(' ') {
        s.pop();
    }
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

fn normalize_plain_text(raw: &str) -> String {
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

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn parse_meta_refresh_target(content: &str) -> Option<&str> {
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

pub(super) fn has_class_token(el: &scraper::node::Element, target: &str) -> bool {
    el.attr("class")
        .is_some_and(|c| c.split_whitespace().any(|t| t.eq_ignore_ascii_case(target)))
}

pub(super) fn find_ltx_note_parts(
    node: NodeRef<'_, Node>,
) -> Option<(Option<String>, NodeRef<'_, Node>)> {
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

fn serialize_ltx_note_content_html(
    node: NodeRef<'_, Node>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) {
    for child in node.children() {
        if let Node::Element(el) = child.value() {
            if has_class_token(el, "ltx_note_mark") || has_class_token(el, "ltx_note_type") {
                continue;
            }
        }
        serialize_pruned_html(child, in_interactive, false, rescued, math_only_nodes, out);
    }
}

fn emit_ltx_note_html(
    node: NodeRef<'_, Node>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) -> bool {
    let Some((mark, content)) = find_ltx_note_parts(node) else {
        return false;
    };
    let mut body = String::new();
    serialize_ltx_note_content_html(content, in_interactive, rescued, math_only_nodes, &mut body);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    if node.prev_sibling().is_some() && !out.is_empty() && !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str("<pleb-note");
    if let Some(m) = mark {
        out.push_str(" data-mark=\"");
        push_escaped_attr(&m, out);
        out.push('"');
    }
    out.push('>');
    out.push_str(trimmed);
    out.push_str("</pleb-note>");
    true
}

fn emit_ltx_note_plain(
    node: NodeRef<'_, Node>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    math_only_nodes: &HashSet<NodeId>,
    out: &mut String,
) -> bool {
    let Some((mark, content)) = find_ltx_note_parts(node) else {
        return false;
    };
    let mut body = String::new();
    for child in content.children() {
        if let Node::Element(el) = child.value() {
            if has_class_token(el, "ltx_note_mark") || has_class_token(el, "ltx_note_type") {
                continue;
            }
        }
        collect_plain_text(
            child,
            in_interactive,
            false,
            rescued,
            math_only_nodes,
            &mut body,
        );
    }
    let Some(trimmed) = collapse_non_empty(&body) else {
        return true;
    };
    if !out.is_empty() && !out.ends_with([' ', '\n']) {
        out.push(' ');
    }
    out.push('[');
    if let Some(m) = mark {
        out.push_str(&m);
        out.push_str(": ");
    }
    out.push_str(&trimmed);
    out.push(']');
    true
}

pub(super) fn article_reply_depth(el: &scraper::node::Element) -> Option<u8> {
    if el.name() != "article" {
        return None;
    }
    el.attr("data-depth")
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|&d| (1..=16).contains(&d))
}

pub(super) fn hn_comment_depth(tr_node: NodeRef<'_, Node>) -> Option<u8> {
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

fn is_hn_comment_layout_table(table: NodeRef<'_, Node>) -> bool {
    if let Node::Element(el) = table.value() {
        if has_class_token(el, "comment-tree") {
            return true;
        }
    }
    let mut has_ind = false;
    let mut has_default = false;
    for section in table.children() {
        let Some(tag) = section.value().as_element().map(|e| e.name()) else {
            continue;
        };
        if matches!(tag, "thead" | "caption" | "tfoot") {
            return false;
        }
        let rows: Box<dyn Iterator<Item = NodeRef<'_, Node>>> = match tag {
            "tbody" => Box::new(section.children()),
            "tr" => Box::new(std::iter::once(section)),
            _ => continue,
        };
        for row in rows {
            if !matches!(row.value(), Node::Element(e) if e.name() == "tr") {
                continue;
            }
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
        }
    }
    has_ind && has_default
}

fn format_author_list(authors: &[String]) -> Option<String> {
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

fn normalize_meta_author(raw: &str) -> Option<String> {
    let collapsed = collapse_non_empty(raw)?;
    let stripped = strip_prefix_ci(&collapsed, "by ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&collapsed);
    let lower = stripped.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("www.")
        || stripped == "@"
    {
        return None;
    }
    clamp_meta_string(stripped, 120)
}

fn is_iso_ymd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn normalize_meta_date(raw: &str) -> Option<String> {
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

fn walk_json_ld_metadata(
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
mod meta_refresh_tests {
    use super::*;

    #[test]
    fn meta_refresh_parses_redirect_stub_and_ignores_content_pages() {
        let base = Url::parse("https://www.inkandswitch.com/local-first/").unwrap();
        let stub = ParsedHtml::parse(
            r#"<!doctype html><html><head><meta http-equiv="refresh" content="0; url=/essay/local-first"></head></html>"#,
        );
        assert_eq!(
            stub.meta_refresh_url(&base).as_ref().map(Url::as_str),
            Some("https://www.inkandswitch.com/essay/local-first")
        );

        let quoted = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="Refresh" content="2; URL='https://example.org/next'"></head></html>"#,
        );
        assert_eq!(
            quoted.meta_refresh_url(&base).as_ref().map(Url::as_str),
            Some("https://example.org/next")
        );

        let slow = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="refresh" content="30; url=/reload"></head></html>"#,
        );
        assert!(slow.meta_refresh_url(&base).is_none());

        let js_scheme = ParsedHtml::parse(
            r#"<html><head><meta http-equiv="refresh" content="0; url=javascript:alert(1)"></head></html>"#,
        );
        assert!(js_scheme.meta_refresh_url(&base).is_none());

        let full_body = format!(
            r#"<html><head><meta http-equiv="refresh" content="0; url=/other"></head><body><p>{}</p></body></html>"#,
            "substantial article content ".repeat(12)
        );
        assert!(ParsedHtml::parse(&full_body)
            .meta_refresh_url(&base)
            .is_none());

        // Pre-parse fast check skips normal HTML without meta-refresh tokens.
        assert!(!may_contain_meta_refresh(
            "<html><head><title>Normal</title></head><body><p>Refresh your view</p></body></html>"
        ));
        assert!(may_contain_meta_refresh(
            r#"<html><head><meta HTTP-EQUIV="Refresh" content="0; url=/next"></head></html>"#
        ));

        // SSRF & HTTPS->HTTP downgrade targets are blocked from a public HTTPS origin.
        for blocked in [
            "http://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/admin",
            "https://localhost:8080/internal",
            "http://example.org/downgrade",
        ] {
            let html = format!(
                r#"<html><head><meta http-equiv="refresh" content="0; url={blocked}"></head></html>"#
            );
            assert!(
                ParsedHtml::parse(&html).meta_refresh_url(&base).is_none(),
                "meta-refresh SSRF/downgrade target must be blocked: {blocked}"
            );
        }
    }
}
