use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

use crate::contains_ascii_ci;

use super::html_tree::{has_ancestor_tag, Element, Html, Node, NodeId, NodeRef, Text};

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
    pub has_visible_password_input: bool,
    pub has_visible_login_form: bool,
}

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

const CODE_GUTTER_CLASSES: &[&str] = &[
    "hljs-ln",
    "hljs-ln-numbers",
    "blob-num",
    "linenos",
    "gutter",
    "highlighttable",
    "rouge-table",
];

#[inline]
fn is_main_landmark(el: &Element) -> bool {
    el.name() == "main" || has_role_token(el, &["main"])
}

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

/// HTML document parsed once via `html5ever` into a compact arena for metrics,
/// link discovery, and pruned extraction.
pub struct ParsedHtml {
    doc: Html,
    text_metrics_cache: OnceLock<DomTextMetrics>,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum LinkPriority {
    Content,
    #[default]
    Normal,
    Chrome,
}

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
        let mut citation_authors: Vec<String> = Vec::new();
        let mut meta_authors: Vec<String> = Vec::new();
        let mut meta_date_primary: Option<String> = None;
        let mut meta_date_secondary: Option<String> = None;

        for (_, val) in self.doc.elements() {
            if val.name() != "meta" {
                continue;
            }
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
                        if citation_authors.len() < 4
                            && !citation_authors
                                .iter()
                                .any(|existing| existing.eq_ignore_ascii_case(&author))
                        {
                            citation_authors.push(author);
                        }
                    }
                }
                "author" | "article:author" | "dc.creator" | "dcterms.creator"
                | "parsely-author" | "byl" => {
                    if let Some(name) = normalize_meta_author(raw_content) {
                        if meta_authors.len() < 4
                            && !meta_authors.iter().any(|v| v.eq_ignore_ascii_case(&name))
                        {
                            meta_authors.push(name);
                        }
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
        for (script, script_el) in self.doc.elements() {
            if script_el.name() != "script" {
                continue;
            }
            let is_ld = script_el.attr("type").is_some_and(|ty| {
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

        DocumentMetadata {
            author,
            published_date,
            is_paid_content,
        }
    }

    pub fn base_href(&self) -> Option<String> {
        self.doc
            .elements()
            .find_map(|(_, el)| (el.name() == "base").then(|| el.attr("href")).flatten())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn markdown_alternate_url(&self, page_url: &Url) -> Option<Url> {
        self.markdown_advertisement(page_url, false)
    }

    pub(crate) fn markdown_advertisement(&self, page_url: &Url, allow_self: bool) -> Option<Url> {
        let head = self
            .doc
            .elements()
            .find_map(|(node, el)| (el.name() == "head").then_some(node))?;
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
            let Ok(mut resolved) = base_url.join(href) else {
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

    pub(crate) fn visible_wall_text(&self) -> String {
        let mut text = String::new();
        if let Some(body) = self.doc.tree.get(body_or_root_id(&self.doc)) {
            walk_bounded_visible_text(body, 604, &mut text, |el| {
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
        walk_bounded_visible_text(landmark, 4096, &mut text, |el| {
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
        let base = self.effective_base_url(page_url);
        let mut links: Vec<(Url, Option<String>, LinkPriority)> = Vec::new();
        let mut seen = HashMap::<String, usize>::new();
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
            if let ResolvedUrl::Resolved(cleaned) = resolve_and_clean_url(trimmed, &base) {
                if let Ok(resolved) = Url::parse(&cleaned) {
                    if !matches!(resolved.scheme(), "http" | "https") {
                        continue;
                    }
                    let norm = normalize_crawl_url(&resolved);
                    let priority = if parent == LinkPriority::Normal && element.child_elements().any(|n| matches!(n.value(), Node::Element(e) if e.name()=="img" && has_class_token(e,"logo"))) {
                        LinkPriority::Chrome
                    } else { parent };
                    if let Some(&index) = seen.get(&norm) {
                        links[index].2 = links[index].2.min(priority);
                    } else {
                        seen.insert(norm, links.len());
                        let raw_label = element.text().collect::<String>();
                        let label = super::normalize_navigation_title(&raw_label)
                            .or_else(|| {
                                el.attr("title").and_then(super::normalize_navigation_title)
                            })
                            .or_else(|| {
                                el.attr("aria-label")
                                    .and_then(super::normalize_navigation_title)
                            });
                        links.push((resolved, label, priority));
                    }
                }
            }
        }

        links.sort_by_key(|link| link.2);
        links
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

    fn prune_with_gates(
        doc: &mut Html,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        format: OutputFormat,
        page_url: Option<&Url>,
    ) -> (
        super::ui_gates::DisclosurePlan,
        NodeId,
        RenderHints,
        HashSet<NodeId>,
    ) {
        let mut plan = plan_disclosures_and_gates(doc, mode, reveal, format);
        let rescued_ids: HashSet<NodeId> = plan.rescued_panels.keys().copied().collect();
        let mut hints = RenderHints::default();
        let metrics = prune_dom(doc, mode, &rescued_ids, &mut hints, page_url);

        let doc_root_id = doc.root_element().id();
        let body_id = doc
            .elements()
            .find(|(_, el)| el.name() == "body")
            .map(|(node, _)| node.id())
            .unwrap_or(doc_root_id);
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
                            text.chars().any(|c| {
                                !c.is_whitespace() && !super::webmcp::is_stripped_control(c)
                            })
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
        render: impl FnOnce(NodeRef<'_>, &HashMap<NodeId, RescuedPanelMeta>, &RenderHints, &mut String),
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>, bool) {
        let (plan, root_id, hints, surviving_rescued) =
            Self::prune_with_gates(&mut self.doc, mode, reveal, format, resources_base);
        let reveal_capped = plan.reveal_capped;
        let ui_gates = finalize_ui_gates(&plan.pending_gates, &surviving_rescued);

        let mut out = String::new();
        let mut resources = Vec::new();
        if let Some(root) = self.doc.tree.get(root_id) {
            if let Some(base) = resources_base {
                resources = index_resources_in_subtree(&self.doc, root, base);
            }
            render(root, &plan.rescued_panels, &hints, &mut out);
        }
        (out, resources, ui_gates, reveal_capped)
    }

    pub(crate) fn into_markdown_with_gates(
        self,
        mode: ExtractionScope,
        reveal: RevealPolicy,
        base_url: &Url,
        include_images: bool,
        include_links: bool,
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>, bool) {
        let opts = super::html_markdown::MarkdownRenderOptions {
            full: mode == ExtractionScope::Full,
            base_url,
            include_images,
            include_links,
        };
        let (raw, resources, ui_gates, reveal_capped) = self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Markdown,
            Some(base_url),
            |r, rescued, hints, o| {
                super::html_markdown::render_pruned_dom_to_markdown(r, rescued, hints, opts, o)
            },
        );
        (
            super::markdown::compact_html_markdown(&raw, opts.full),
            resources,
            ui_gates,
            reveal_capped,
        )
    }

    pub(crate) fn into_sanitized_html_fragment(
        self,
        base_url: &Url,
    ) -> (String, Vec<ResourceDescriptor>) {
        let (html, resources, _, _) = self.prune_and_render_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            OutputFormat::Html,
            Some(base_url),
            |root, _, _, out| serialize_sanitized_html_fragment(root, out),
        );
        (html, resources)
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
    ) -> (String, Vec<ResourceDescriptor>, Vec<UiGateDescriptor>, bool) {
        let (raw, resources, ui_gates, reveal_capped) = self.prune_and_render_with_gates(
            mode,
            reveal,
            OutputFormat::Text,
            base_url,
            |r, rescued, hints, o| collect_plain_text(r, false, false, rescued, hints, o),
        );
        (
            normalize_plain_text(&raw),
            resources,
            ui_gates,
            reveal_capped,
        )
    }

    pub(crate) fn extract_resources_and_gates(
        self,
        mode: ExtractionScope,
        format: OutputFormat,
        base_url: &Url,
    ) -> (Vec<ResourceDescriptor>, Vec<UiGateDescriptor>) {
        let (_, resources, ui_gates, _) = self.prune_and_render_with_gates(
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

pub(crate) fn is_protected_container(el: &Element) -> bool {
    is_landmark_element(el) || el.name() == "table"
}

#[derive(Default)]
struct FormLoginState {
    has_visible_password: bool,
    has_visible_login_submit: bool,
}

#[derive(Default)]
struct TextMetricsScan {
    script_count: usize,
    unhidden_visible_text_len: usize,
    has_password_input: bool,
    has_visible_password_input: bool,
    has_visible_login_form: bool,
    spa_root_ids: Vec<NodeId>,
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
            } => {
                if let Some(s) = scan.as_deref_mut() {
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
                                            let take = super::floor_char_boundary(text, rem);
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
                            if is_spa_root(el) {
                                s.spa_root_ids.push(node.id());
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

#[derive(Clone, Copy, Default)]
struct PruneAncestors {
    cell: Option<NodeId>,
    in_layout: bool,
    in_table: bool,
    in_headered_table: bool,
    in_foreign_object: bool,
    in_pre: bool,
    in_heading: bool,
    in_landmark: bool,
    in_button: bool,
    in_figure: bool,
    in_form: bool,
}

fn collect_collapsed_panel_ids<'a>(root: NodeRef<'a>) -> HashSet<&'a str> {
    let mut doc_has_landmark = false;
    let mut candidates: Vec<(&'a str, bool)> = Vec::new();
    let mut stack = vec![(root, false)];
    while let Some((node, in_chrome)) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push((child, in_chrome));
            }
            continue;
        };
        let tag = el.name();
        if !doc_has_landmark && is_landmark_element(el) {
            doc_has_landmark = true;
        }
        if el.attr("aria-expanded") == Some("false") {
            if let Some(controls) = el.attr("aria-controls") {
                candidates.push((controls, in_chrome));
            }
        }
        let child_chrome = in_chrome || matches!(tag, "header" | "nav" | "aside" | "footer");
        for child in node.children().rev() {
            stack.push((child, child_chrome));
        }
    }

    let mut collapsed_ids = HashSet::new();
    for (controls, in_chrome) in candidates {
        if doc_has_landmark || in_chrome {
            collapsed_ids.extend(controls.split_whitespace());
        }
    }
    collapsed_ids
}

fn is_aria_boilerplate_element(el: &Element, tag: &str) -> bool {
    has_role_token(
        el,
        &[
            "navigation",
            "search",
            "banner",
            "contentinfo",
            "complementary",
            "menu",
            "menubar",
            "tooltip",
        ],
    ) || el.attr("aria-hidden") == Some("true")
        || el.attr("hidden").is_some()
        || (tag == "dialog" && el.attr("open").is_none())
}

fn is_prunable_img(el: &Element, in_button: bool, in_figure: bool) -> bool {
    let has_max_dim = |limit: u32| {
        ["width", "height"].iter().any(|a| {
            el.attr(a)
                .and_then(parse_html_dimension)
                .is_some_and(|n| n <= limit)
        })
    };
    if has_max_dim(1) {
        return true;
    }
    let empty_alt = el.attr("alt").is_some_and(|a| a.trim().is_empty());
    let decorative_empty = has_role_token(el, &["presentation", "none"])
        && el.attr("alt").is_none_or(|a| a.trim().is_empty());
    if decorative_empty {
        return true;
    }
    let small_icon = empty_alt && (has_max_dim(32) || in_button);
    if small_icon {
        return true;
    }
    let large_dims = el
        .attr("width")
        .and_then(parse_html_dimension)
        .is_some_and(|w| w >= 200)
        && el
            .attr("height")
            .and_then(parse_html_dimension)
            .is_some_and(|h| h >= 150);
    !in_figure
        && !large_dims
        && (resolve_img_src(el).is_some_and(|src| is_prunable_avatar_or_camo_badge_src(&src))
            || el
                .attr("alt")
                .is_some_and(|a| ends_with_ascii_ci(a.trim(), " avatar")))
}

fn is_chrome_header(node: NodeRef<'_>, landmarks: &mut HashMap<NodeId, Option<bool>>) -> bool {
    // A hero can contain navigation alongside the article's only headline and byline.
    let Some(parent) = node.parent() else {
        return false;
    };
    let Some(has_headline) = *landmarks.entry(parent.id()).or_insert_with(|| {
        parent
            .children()
            .find(|n| n.value().as_element().is_some_and(is_landmark_element))
            .map(has_h1_descendant)
    }) else {
        return false;
    };
    if !has_headline
        && node
            .descendants()
            .any(|n| matches!(n.value(), Node::Element(e) if e.name() == "p"))
    {
        return false;
    }
    let mut links = 0;
    let mut prose = 0;
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Element(e)
                if e.name() == "nav" || (e.name() == "form" && has_role_token(e, &["search"])) =>
            {
                return true
            }
            Node::Element(e) if e.name() == "a" && e.attr("href").is_some() => links += 1,
            Node::Text(t) => prose += t.trim().len(),
            _ => stack.extend(n.children()),
        }
    }
    links >= 3 && prose < 120
}

fn is_control_form(node: NodeRef<'_>, in_landmark: bool) -> bool {
    if node
        .descendants()
        .any(|n| n.value().as_element().is_some_and(is_landmark_element))
    {
        return false;
    }
    // Keep labelled actions and task checkboxes embedded in article prose.
    let mut article_control = false;
    let mut search_or_picker = false;
    let mut stack = vec![node];
    let mut bytes = 0;
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Element(e) => match e.name() {
                "table" | "pre" | "h1" | "h2" | "h3" => return false,
                "select" | "datalist" => search_or_picker = true,
                "input" => match e.attr("type") {
                    Some("search") => search_or_picker = true,
                    Some("checkbox") => article_control = true,
                    _ => {}
                },
                "button" | "label" => article_control = true,
                "option" | "optgroup" | "textarea" => {}
                tag if is_inert_tag(tag) => {}
                _ => stack.extend(n.children()),
            },
            Node::Text(t) => {
                bytes += t.trim().len();
                if bytes >= 80 {
                    return false;
                }
            }
            _ => {}
        }
    }
    search_or_picker || !in_landmark || !article_control
}

pub(super) fn grid_column(el: &Element) -> Option<&str> {
    ["data-column", "data-plan", "aria-colindex"]
        .into_iter()
        .find_map(|key| el.attr(key))
        .map(str::trim)
}

pub(super) fn is_table_root(el: &Element) -> bool {
    el.name() == "table" || has_role_token(el, &["table", "grid", "treegrid"])
}

pub(super) fn is_table_cell(el: &Element) -> bool {
    matches!(el.name(), "th" | "td")
        || (el.attr("data-grid-cell").is_some() && grid_column(el).is_some())
        || has_role_token(el, &["columnheader", "rowheader", "cell", "gridcell"])
}

#[derive(Default)]
pub(super) struct RenderHints {
    pub(super) math_only_nodes: HashSet<NodeId>,
    /// The document loads MathJax or KaTeX, so raw TeX between math delimiters
    /// in text nodes is source the page would typeset, not prose.
    pub(super) tex_typesetter: bool,
    cells: HashSet<NodeId>,
    empty_cells: HashSet<NodeId>,
    comparison_cells: HashSet<NodeId>,
}

fn orphan_navigation(node: NodeRef<'_>) -> bool {
    let mut stack: Vec<_> = node.children().collect();
    while let Some(child) = stack.pop() {
        match child.value() {
            Node::Text(t)
                if t.chars().all(|c| c.is_whitespace() || "|·•/-".contains(c))
                    || matches!(t.trim(), "[-]" | "[–]" | "[+]") => {}
            Node::Element(e)
                if matches!(e.name(), "a" | "button")
                    && collapsed_node_text(child)
                        .is_some_and(|s| matches!(s.as_str(), "[-]" | "[–]" | "[+]")) => {}
            Node::Element(e) if matches!(e.name(), "span" | "i" | "b") => {
                stack.extend(child.children())
            }
            Node::Comment(_) => {}
            _ => return false,
        }
    }
    true
}

pub(super) fn separate_action_links(node: NodeRef<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if in_action_bar(node)
        || parent.value().as_element().is_some_and(|e| {
            matches!(e.name(), "nav" | "header" | "th") || has_role_token(e, &["navigation"])
        })
    {
        return true;
    }
    // A link-only action row can end with a labelled count. Bare numbers
    // in an inline citation do not establish an action row.
    parent.value().as_element().is_some_and(|e| e.name() == "p")
        && parent.first_child() == node.prev_sibling()
        && node.next_sibling().is_none()
        && collapsed_node_text(node).is_some_and(|s| {
            s.split_once(' ').is_some_and(|(n, label)| {
                n.parse::<u32>().is_ok() && label.chars().any(char::is_alphabetic)
            })
        })
}

fn in_action_bar(node: NodeRef<'_>) -> bool {
    node.ancestors()
        .filter_map(|n| n.value().as_element())
        .take_while(|el| el.name() != "table")
        .any(|el| {
            [
                "actions",
                "votelinks",
                "subline",
                "subtext",
                "comhead",
                "reply",
                "comment-meta",
            ]
            .iter()
            .any(|class| has_class_token(el, class))
        })
}

fn is_layout_action(node: NodeRef<'_>, el: &Element) -> bool {
    let Some((path, _)) = el.attr("href").and_then(|h| h.split_once('?')) else {
        return false;
    };
    if !in_action_bar(node) {
        return false;
    }
    let action = path.trim_start_matches('/');
    matches!(
        action,
        "fave" | "favorite" | "vote" | "upvote" | "downvote" | "reply" | "flag" | "hide" | "unvote"
    ) && collapsed_node_text(node).is_none_or(|label| {
        matches!(
            label.trim_matches(['[', ']']).to_ascii_lowercase().as_str(),
            "favorite"
                | "unfavorite"
                | "vote"
                | "upvote"
                | "downvote"
                | "reply"
                | "flag"
                | "hide"
                | "unvote"
        )
    })
}

fn source_gutter(node: NodeRef<'_>, el: &Element) -> bool {
    if !matches!(el.name(), "div" | "pre" | "td" | "span") {
        return false;
    }
    let numbered_span = node
        .children()
        .find_map(|n| n.value().as_element())
        .is_some_and(|e| {
            e.name() == "span" && e.attr("id").is_some_and(|id| id.parse::<u32>().is_ok())
        });
    if !(numbered_span
        || el.attr("data-nosnippet").is_some()
        || has_gutter_marker(el)
        || has_class_token(el, "line-numbers")
        || has_class_token(el, "src-line-numbers"))
    {
        return false;
    }
    let mut previous = None;
    let mut count = 0;
    // Only a shallow gutter grammar is valid. In particular, code must
    // contain wrapped numbers, never bare lines from a numeric example.
    let mut stack = vec![(node.children(), false)];
    while let Some((children, in_code)) = stack.last_mut() {
        let Some(n) = children.next() else {
            stack.pop();
            continue;
        };
        let in_code = *in_code;
        match n.value() {
            Node::Element(e) => {
                if stack.len() > 4
                    || !(matches!(e.name(), "span" | "a")
                        || (!in_code && matches!(e.name(), "br" | "pre"))
                        || (e.name() == "code"
                            && matches!(n.parent().map(|p|p.value()),Some(Node::Element(p)) if p.name()=="pre")))
                {
                    return false;
                }
                if in_code {
                    let target = match e.name() {
                        "a" => e.attr("href").and_then(|href| href.strip_prefix('#')),
                        "span" => e.attr("id"),
                        _ => None,
                    };
                    let Some(target) = target else { return false };
                    let Some(child) = n.first_child() else {
                        return false;
                    };
                    let number = target.strip_prefix('L').unwrap_or(target);
                    if child.next_sibling().is_some()
                        || !number.bytes().all(|b| b.is_ascii_digit())
                        || child.value().as_text().is_none_or(|t| t.trim() != number)
                    {
                        return false;
                    }
                }
                stack.push((n.children(), e.name() == "code"));
            }
            Node::Text(t) if in_code && !t.trim().is_empty() => return false,
            Node::Text(t) => {
                for word in t.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    let Ok(number) = word.parse::<u32>() else {
                        return false;
                    };
                    if previous.is_some_and(|p: u32| p.checked_add(1) != Some(number)) {
                        return false;
                    }
                    previous = Some(number);
                    count += 1;
                }
            }
            _ => {}
        }
    }
    if count < 3 {
        return false;
    }
    let Some(source) = node.next_siblings().find(|n| n.value().is_element()) else {
        return false;
    };
    match source.value().as_element().map(|e| e.name()) {
        Some("pre" | "code") => true,
        Some("td" | "div") => source.children().any(|c| {
            c.value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "pre" | "code"))
        }),
        _ => false,
    }
}

// Move labels before rendering, so code fences and nested panels follow the
// ordinary renderer. Incomplete or ambiguous tab sets retain their source order.
fn tab_pairs(set: NodeRef<'_>) -> Vec<(NodeId, NodeId)> {
    let mut radios = Vec::new();
    let mut ids = HashSet::new();
    let mut labels = HashMap::new();
    let mut panels = Vec::new();
    for n in set.children() {
        let Some(e) = n.value().as_element() else {
            continue;
        };
        if e.name() == "input" && e.attr("type") == Some("radio") {
            let Some(id) = e.attr("id") else {
                return vec![];
            };
            if !ids.insert(id) {
                return vec![];
            }
            radios.push(id);
        } else if has_class_token(e, "tabbed-content") {
            panels.extend(
                n.children()
                    .filter(|p| {
                        p.value()
                            .as_element()
                            .is_some_and(|e| has_class_token(e, "tabbed-block"))
                    })
                    .map(|p| p.id()),
            );
        } else if e.name() == "label" || has_class_token(e, "tabbed-labels") {
            for label in std::iter::once(n).chain(n.children()) {
                if let Node::Element(l) = label.value() {
                    if l.name() == "label" {
                        if let Some(id) = l.attr("for") {
                            if labels.insert(id, label.id()).is_some() {
                                return vec![];
                            }
                        }
                    }
                }
            }
        }
    }
    if radios.len() < 2 || radios.len() != panels.len() || labels.len() != panels.len() {
        return vec![];
    }
    radios
        .into_iter()
        .zip(panels)
        .map(|(id, p)| Some((labels.remove(id)?, p)))
        .collect::<Option<_>>()
        .unwrap_or_default()
}

fn counter_pair(node: NodeRef<'_>) -> Option<NodeId> {
    let significant = |n: &NodeRef<'_>| {
        !matches!(n.value(), Node::Comment(_))
            && !matches!(n.value(),Node::Text(t) if t.trim().is_empty())
    };
    let digits = |root: NodeRef<'_>| {
        let mut value = String::new();
        for (i, n) in root.descendants().enumerate() {
            if i >= 128 {
                return None;
            }
            match n.value() {
                Node::Element(e)
                    if matches!(
                        e.name(),
                        "a" | "button" | "input" | "select" | "textarea" | "summary" | "label"
                    ) || e.attr("tabindex").is_some()
                        || has_role_token(e, &["button", "link", "checkbox", "switch"]) =>
                {
                    return None
                }
                Node::Text(t) => {
                    if value.len() + t.len() > 64 {
                        return None;
                    }
                    value.extend(t.chars().filter(|c| !c.is_whitespace()));
                }
                _ => {}
            }
        }
        (value.bytes().any(|b| b.is_ascii_digit())
            && value
                .chars()
                .all(|c| c.is_ascii_digit() || "$£€¥₹.,+-%−".contains(c)))
        .then_some(value)
    };
    let value = digits(node)?;
    [
        node.next_siblings().find(significant),
        node.prev_siblings().find(significant),
    ]
    .into_iter()
    .flatten()
    .find(|n| {
        matches!(n.value(),Node::Element(e) if e.attr("aria-hidden")==Some("true"))
            && digits(*n).as_ref() == Some(&value)
    })
    .map(|n| n.id())
}

fn editorial_widget(node: NodeRef<'_>, el: &Element) -> bool {
    if !matches!(el.name(), "div" | "section" | "ul" | "form" | "aside") {
        return false;
    }
    let marker = match (el.attr("class"), el.attr("aria-label")) {
        (Some(c), Some(a)) => format!("{c} {a}").to_ascii_lowercase(),
        (Some(m), None) | (None, Some(m)) => m.to_ascii_lowercase(),
        _ => return false,
    };
    let tokens = marker.split([' ', '-', '_']).collect::<Vec<_>>();
    let has = |t| tokens.contains(&t);
    let rating =
        marker.contains("ratingwidget") || (has("rating") && (has("star") || has("article")));
    let promo = (has("related") && has("nocontent") && has("cards"))
        || (el.attr("data-nosnippet").is_some() && (has("notice") || has("cta")))
        || (has("related") && has("sponsorship"))
        || (has("sponsor") && (has("promo") || has("widget")));
    let subscribe = has("newsletter") && (has("widget") || has("subscribe") || has("signup"));
    let social = (has("article") && has("actions"))
        || (has("share") && has("buttons"))
        || (has("social") && (has("links") || has("buttons") || has("share")));
    if !(rating || promo || subscribe || social) {
        return false;
    }
    // Bound both structural and text work even for deeply nested empty widgets.
    let (mut links, mut control, mut bytes, mut heading, mut prose) = (0, false, 0, false, false);
    for (i, n) in node.descendants().enumerate() {
        if i >= 128 {
            return false;
        }
        match n.value() {
            Node::Text(t) => {
                bytes += t.len();
                if bytes >= 600 {
                    return false;
                }
            }
            Node::Element(e) => match e.name() {
                "article" | "main" | "pre" | "table" | "h1" => return false,
                "h2" | "h3" => heading = true,
                "p" => prose = true,
                "a" => links += 1,
                "input" | "button" | "select" | "textarea" => control = true,
                _ => {}
            },
            _ => {}
        }
    }
    !(heading && prose)
        && (((subscribe || rating) && control)
            || (promo && links > 0)
            || (social && (links >= 2 || control)))
}

fn navigation_table(node: NodeRef<'_>, ranking: bool) -> bool {
    let mut current = node;
    loop {
        let mut previous = current.prev_siblings().filter(|n| {
            n.value().is_element() || n.value().as_text().is_some_and(|t| !t.trim().is_empty())
        });
        if let Some(logo) = previous.next() {
            if previous.next().is_some()
                || !logo.value().as_element().is_some_and(|e| {
                    matches!(e.name(), "header" | "img")
                        || has_role_token(e, &["banner"])
                        || has_class_token(e, "logo")
                        || has_class_token(e, "banner")
                        || (e.name() == "a"
                            && logo.child_elements().any(
                                |n| matches!(n.value(),Node::Element(img) if img.name()=="img"),
                            ))
                })
            {
                return false;
            }
        }
        let Some(parent) = current.parent() else {
            return false;
        };
        match parent.value().as_element().map(Element::name) {
            Some("main" | "body" | "header" | "nav" | "td") => break,
            Some("div" | "center") if ranking => current = parent,
            _ => return false,
        }
    }
    let mut cells = 0;
    let mut account_link = false;
    let (mut rows, mut links, mut pipes) = (0, 0, 0);
    for n in node.descendants().skip(1) {
        match n.value() {
            Node::Element(e) => match e.name() {
                "td" => cells += 1,
                "table" | "th" | "caption" | "pre" | "code" => return false,
                "tr" => {
                    rows += 1;
                    if rows > 1 {
                        return false;
                    }
                }
                "a" if e.attr("href").is_some() => {
                    links += 1;
                    account_link |= n.children().any(|c| {
                        c.value().as_text().is_some_and(|t| {
                            eq_any_ci(
                                t.trim(),
                                &["login", "log in", "sign in", "logout", "log out"],
                            )
                        })
                    });
                }
                _ => {}
            },
            Node::Text(t) if t.trim() == "|" => pipes += 1,
            Node::Text(t) if t.trim().len() > 40 => return false,
            _ => {}
        }
    }
    // Ranking can demote a link strip without the stronger account-menu
    // evidence required to remove a table from extracted content.
    if ranking {
        rows == 1 && links >= 3 && (pipes >= 2 || links == cells)
    } else {
        account_link && rows == 1 && links >= 5 && pipes >= 3
    }
}

fn wiki_edit_link(node: NodeRef<'_>, el: &Element) -> bool {
    let href = el.attr("href").unwrap_or_default();
    let edit = href
        .split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|p| p == "action=edit"));
    let mut icon = false;
    for (_, image) in node.elements().skip(1) {
        if image.name() == "span" {
            continue;
        }
        if image.name() != "img" || icon {
            return false;
        }
        let src = image.attr("src").unwrap_or_default();
        let file = src
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let name = file.split_once("px-").map_or(file, |(_, name)| name);
        let alt = image.attr("alt").unwrap_or_default().trim();
        if !name.starts_with("OOjs_UI_icon_edit")
            || !(edit || href.ends_with("/wiki/Edit") || has_class_token(image, "mw-file-element"))
            || !(alt.is_empty()
                || eq_any_ci(
                    alt,
                    &[
                        "edit",
                        "edit data",
                        "edit section",
                        "edit on wikidata",
                        "ウィキデータを編集",
                    ],
                ))
        {
            return false;
        }
        icon = true;
    }
    (icon || edit)
        && matches!(
            (icon, node_raw_text(node).trim()),
            (true, "") | (false, "[±]")
        )
}

fn wiki_categories(node: NodeRef<'_>, el: &Element) -> bool {
    matches!(el.name(), "div" | "aside" | "nav")
        && has_class_token(el, "catlinks")
        && (el.attr("id") == Some("catlinks")
            || node.elements().any(|(_, e)| {
                has_class_token(e, "mw-normal-catlinks")
                    || (e.name() == "a"
                        && e.attr("href")
                            .is_some_and(|h| h == "/category" || h.contains("/wiki/Category:")))
            }))
        && !node
            .elements()
            .any(|(_, e)| matches!(e.name(), "table" | "article" | "main" | "p"))
}

#[derive(Default)]
struct UtilitySummary {
    heading: bool,
    cells: usize,
    links: usize,
    other_link: bool,
    outside_text: bool,
    rich: bool,
}

// Fold child summaries in postorder. Nested wrappers never rescan their text.
fn utility_nodes(root: NodeRef<'_>) -> HashSet<NodeId> {
    let mut removed = HashSet::new();
    let mut summaries = HashMap::<NodeId, UtilitySummary>::new();
    let base = Url::parse("https://example.invalid/wiki/").unwrap();
    for (node, el) in root.elements().collect::<Vec<_>>().into_iter().rev() {
        let mut info = UtilitySummary::default();
        for child in node.children() {
            match child.value() {
                Node::Text(t) => info.outside_text |= t.chars().any(char::is_alphanumeric),
                Node::Element(_) => {
                    let c = summaries.remove(&child.id()).unwrap();
                    info.heading |= c.heading;
                    info.cells += c.cells;
                    info.links += c.links;
                    info.other_link |= c.other_link;
                    info.outside_text |= c.outside_text;
                    info.rich |= c.rich;
                }
                _ => (),
            }
        }
        let tag = el.name();
        info.heading |= is_heading_tag(tag);
        info.cells += usize::from(matches!(tag, "td" | "th"));
        info.rich |= matches!(
            tag,
            "img" | "input" | "button" | "select" | "video" | "audio" | "p" | "article" | "section"
        );
        if tag == "a" {
            info.links += 1;
            info.outside_text = false;
            info.other_link |= !el
                .attr("href")
                .and_then(|h| base.join(h).ok())
                .is_some_and(|u| {
                    matches!(u.scheme(), "http" | "https")
                        && (u.path().starts_with("/wiki/Help:")
                            || u.path().starts_with("/wiki/Template:"))
                });
        }
        if !info.heading
            && !info.rich
            && !info.outside_text
            && info.cells <= 1
            && info.links > 0
            && !info.other_link
            && matches!(tag, "div" | "span" | "aside" | "ul" | "tr")
            && has_class_token(el, "noprint")
        {
            removed.insert(node.id());
        }
        if !info.heading
            && matches!(tag, "div" | "span" | "aside" | "section")
            && hidden_warning(el)
        {
            removed.insert(node.id());
        }
        // Only direct keycaps, never arbitrary nested search results.
        if matches!(tag, "div" | "span" | "label" | "button")
            && el
                .classes()
                .any(|c| matches!(c, "search" | "search-shortcut" | "searchShortcut"))
            && node.child_elements().next().is_some()
            && node.child_elements().all(|c| {
                c.value().as_element().unwrap().name() == "kbd"
                    && c.child_elements().next().is_none()
            })
            && collapsed_node_text(node).is_some_and(|t| {
                let t = t.to_ascii_lowercase();
                t.len() < 96
                    && t.starts_with("search shortcut")
                    && (t.contains("cmd") || t.contains("ctrl") || t.contains('⌘'))
            })
        {
            removed.insert(node.id());
        }
        if matches!(tag, "ul" | "div" | "aside")
            && !info.outside_text
            && !info.rich
            && !info.heading
            && (2..=3).contains(&info.links)
            && repo_actions(node, &base)
        {
            removed.insert(node.id());
        }
        summaries.insert(node.id(), info);
    }
    removed
}

fn warning_class(el: &Element) -> bool {
    el.classes().any(|c| {
        c.split(['-', '_'])
            .any(|w| matches!(w, "version" | "warning"))
    })
}

fn hidden_warning(el: &Element) -> bool {
    warning_class(el)
        && (el.classes().any(|c| matches!(c, "go-Hidden" | "u-hidden"))
            || el.attr("class").is_some_and(has_disclosure_hidden_class))
        && !has_role_token(el, &["alert"])
        && el.attr("aria-hidden") != Some("false")
        && !el.attr("style").is_some_and(|style| {
            style
                .split(';')
                .filter_map(|s| s.split_once(':'))
                .any(|(k, v)| {
                    let value = v.to_ascii_lowercase();
                    let v = value.trim().trim_end_matches("!important").trim();
                    match k.trim().to_ascii_lowercase().as_str() {
                        "display" => matches!(
                            v,
                            "block" | "inline" | "inline-block" | "flex" | "grid" | "contents"
                        ),
                        "visibility" => v.eq_ignore_ascii_case("visible"),
                        _ => false,
                    }
                })
        })
}

fn repo_actions(node: NodeRef<'_>, base: &Url) -> bool {
    let (mut edit, mut issue) = (false, false);
    for item in node.child_elements() {
        let link = if item.value().as_element().unwrap().name() == "li" {
            let mut children = item.child_elements();
            let Some(first) = children.next() else {
                return false;
            };
            if children.next().is_some() {
                return false;
            }
            first
        } else {
            item
        };
        let e = link.value().as_element().unwrap();
        if e.name() != "a" {
            return false;
        }
        let Some(url) = e.attr("href").and_then(|h| base.join(h).ok()) else {
            return false;
        };
        let path = url.path();
        if path.ends_with("/issues/new") {
            issue = true
        } else if path.ends_with(".md") || path.ends_with(".mdx") {
            edit |= path.contains("/edit/")
        } else {
            return false;
        }
    }
    edit && issue
}

// Run ordinary pruning once. Propagate missing rows and accessible values
// to every enclosing panel, including nested previews.
pub(super) fn surviving_preview_nodes(
    doc: &Html,
    mode: ExtractionScope,
    root: NodeId,
) -> HashSet<NodeId> {
    let mut clean = doc.clone();
    prune_dom(
        &mut clean,
        mode,
        &HashSet::new(),
        &mut RenderHints::default(),
        None,
    );
    let Some(root) = clean.root_element().descendants().find(|n| n.id() == root) else {
        return HashSet::new();
    };
    let mut attached: HashSet<_> = root.descendants().map(|n| n.id()).collect();
    let mut missing = HashSet::new();
    for n in doc
        .root_element()
        .descendants()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let id = n.id();
        if !attached.contains(&id)
            && match n.value() {
                Node::Text(t) => !t.trim().is_empty(),
                Node::Element(e) => {
                    matches!(e.name(), "table" | "tr" | "td" | "th" | "img" | "svg")
                        || e.attr("aria-label").is_some()
                }
                _ => false,
            }
        {
            missing.insert(id);
        }
        if missing.contains(&id) {
            if let Some(parent) = n.parent() {
                missing.insert(parent.id());
            }
        }
    }
    attached.retain(|id| !missing.contains(id));
    attached
}

const PRE_TOOLBAR_MAX_NON_CONTROL_BYTES: usize = 32;
const MICRO_CONTROL_MAX_LABEL_CHARS: usize = 25;
const MICRO_BUTTON_MIN_REPEATS: usize = 3;
const MICRO_ANCHOR_MIN_REPEATS: usize = 5;

fn is_discourse_generator_content(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed
        .as_bytes()
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"discourse"))
        && trimmed
            .as_bytes()
            .get(9)
            .is_none_or(|b| !b.is_ascii_alphabetic())
}

fn discourse_topic_target(page_url: &Url) -> Option<(&str, Option<u64>)> {
    for (k, v) in page_url.query_pairs() {
        if k.eq_ignore_ascii_case("page") && v.trim() != "1" {
            return None;
        }
    }
    let path = page_url.path();
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.split('/');
    if parts.next()? != "t" {
        return None;
    }
    let is_numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let parse_post_num = |s: &str| -> Option<u64> {
        if !is_numeric(s) {
            return None;
        }
        let num = s.parse::<u64>().ok()?;
        (num >= 1).then_some(num)
    };
    let first = parts.next()?;
    if first.is_empty() {
        return None;
    }
    let Some(second) = parts.next() else {
        // `/t/<numeric_id>`
        return is_numeric(first).then_some((first, None));
    };
    if second.is_empty() {
        return None;
    }
    let Some(third) = parts.next() else {
        // `/t/<numeric_id>/<post_num>` or `/t/<slug>/<numeric_id>`
        if is_numeric(first) && is_numeric(second) {
            return parse_post_num(second).map(|post| (first, Some(post)));
        }
        if !is_numeric(first) && is_numeric(second) {
            return Some((second, None));
        }
        return None;
    };
    if parts.next().is_some() || third.is_empty() {
        return None;
    }
    // `/t/<slug>/<numeric_id>/<post_num>`
    if is_numeric(second) {
        parse_post_num(third).map(|post| (second, Some(post)))
    } else {
        None
    }
}

#[derive(Clone, Copy, Default)]
struct NonControlTextStats {
    bytes: usize,
    starts_ws: bool,
    ends_ws: bool,
    has_non_ws: bool,
}

impl NonControlTextStats {
    fn from_text(s: &str) -> Self {
        let starts_ws = s.chars().next().is_some_and(char::is_whitespace);
        let ends_ws = s.chars().next_back().is_some_and(char::is_whitespace);
        let mut bytes = 0usize;
        let mut count = 0usize;
        for word in s.split_whitespace() {
            if count > 0 {
                bytes += 1;
            }
            bytes += word.len();
            count += 1;
        }
        Self {
            bytes,
            starts_ws,
            ends_ws,
            has_non_ws: count > 0,
        }
    }

    fn merge(&mut self, other: Self) {
        if !self.has_non_ws {
            self.bytes = other.bytes;
            self.starts_ws = self.starts_ws || other.starts_ws;
            self.ends_ws = other.ends_ws;
            self.has_non_ws = other.has_non_ws;
        } else if !other.has_non_ws {
            self.ends_ws = self.ends_ws || other.ends_ws;
        } else {
            let need_space = self.ends_ws || other.starts_ws;
            self.bytes = self
                .bytes
                .saturating_add(usize::from(need_space))
                .saturating_add(other.bytes);
            self.ends_ws = other.ends_ws;
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PreSubtreeStats {
    has_code: bool,
    has_control: bool,
    has_protected: bool,
    non_control_text: NonControlTextStats,
}

fn is_pre_interactive_control(el: &Element) -> bool {
    matches!(el.name(), "button" | "input" | "select" | "textarea")
        || has_role_token(el, &["button"])
}

fn is_pre_toolbar_block_tag(tag: &str) -> bool {
    const TAGS: &[&str] = &[
        "aside",
        "dd",
        "details",
        "div",
        "dl",
        "dt",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "header",
        "li",
        "menu",
        "nav",
        "ol",
        "p",
        "section",
        "summary",
        "ul",
    ];
    TAGS.binary_search(&tag).is_ok()
}

/// Collect block children inside `<pre>` that are siblings of a `<code>` subtree
/// (never an ancestor of `<code>`, never inside `<code>`, never a line wrapper),
/// contain at least one interactive control, and have `<= 32` bytes of non-control text.
fn collect_pre_sibling_toolbar_ids(pre: NodeRef<'_>, out: &mut HashSet<NodeId>) {
    enum Step<'a> {
        Enter { node: NodeRef<'a>, in_control: bool },
        Exit,
    }

    let mut frames: Vec<(NodeId, bool, PreSubtreeStats)> =
        vec![(pre.id(), false, PreSubtreeStats::default())];
    let mut candidates: Vec<NodeId> = Vec::new();
    let mut stack: Vec<Step<'_>> = pre
        .children()
        .rev()
        .map(|child| Step::Enter {
            node: child,
            in_control: false,
        })
        .collect();

    while let Some(step) = stack.pop() {
        match step {
            Step::Exit => {
                let Some((id, is_candidate, stats)) = frames.pop() else {
                    continue;
                };
                if is_candidate
                    && !stats.has_code
                    && !stats.has_protected
                    && stats.has_control
                    && stats.non_control_text.bytes <= PRE_TOOLBAR_MAX_NON_CONTROL_BYTES
                {
                    candidates.push(id);
                }
                if let Some((_, _, parent)) = frames.last_mut() {
                    parent.has_code |= stats.has_code;
                    parent.has_control |= stats.has_control;
                    parent.has_protected |= stats.has_protected;
                    parent.non_control_text.merge(stats.non_control_text);
                }
            }
            Step::Enter { node, in_control } => match node.value() {
                Node::Text(text) => {
                    if !in_control {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.non_control_text
                                .merge(NonControlTextStats::from_text(text));
                        }
                    }
                }
                Node::Element(el) => {
                    let tag = el.name();
                    if is_inert_tag(tag) {
                        continue;
                    }
                    if tag == "pre" {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.has_protected = true;
                        }
                        continue;
                    }
                    if tag == "code" {
                        if let Some((_, _, cur)) = frames.last_mut() {
                            cur.has_code = true;
                            cur.has_protected = true;
                        }
                        continue;
                    }
                    let is_protected = is_codemirror_line_or_gutter(el);
                    let is_ctrl = is_pre_interactive_control(el);
                    let child_in_control = in_control || is_ctrl;
                    let is_candidate =
                        !in_control && !is_ctrl && !is_protected && is_pre_toolbar_block_tag(tag);
                    let init = PreSubtreeStats {
                        has_control: is_ctrl,
                        has_protected: is_protected,
                        ..PreSubtreeStats::default()
                    };
                    frames.push((node.id(), is_candidate, init));
                    stack.push(Step::Exit);
                    for child in node.children().rev() {
                        stack.push(Step::Enter {
                            node: child,
                            in_control: child_in_control,
                        });
                    }
                }
                _ => {}
            },
        }
    }

    if frames.first().is_some_and(|(_, _, stats)| stats.has_code) {
        out.extend(candidates);
    }
}

const PRE_TOOLBAR_LANDMARK_ROLES: &[&str] = &[
    "main",
    "navigation",
    "banner",
    "contentinfo",
    "complementary",
    "region",
];

fn is_excluded_code_wrapper_parent(el: &Element) -> bool {
    const TAGS: &[&str] = &[
        "article",
        "aside",
        "blockquote",
        "body",
        "dialog",
        "dl",
        "footer",
        "form",
        "header",
        "html",
        "main",
        "nav",
        "ol",
        "section",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "ul",
    ];
    TAGS.binary_search(&el.name()).is_ok() || has_role_token(el, PRE_TOOLBAR_LANDMARK_ROLES)
}

fn is_codemirror_line_or_gutter(el: &Element) -> bool {
    const CLASSES: &[&str] = &[
        "cm-line",
        "line",
        "cm-gutters",
        "cm-gutter",
        "cm-foldGutter",
        "cm-activeLineGutter",
    ];
    CLASSES.iter().any(|c| has_class_token(el, c))
}

fn is_disallowed_external_toolbar_element(el: &Element) -> bool {
    const TAGS: &[&str] = &[
        "article",
        "aside",
        "caption",
        "code",
        "figcaption",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "label",
        "main",
        "nav",
        "pre",
        "section",
        "table",
    ];
    TAGS.binary_search(&el.name()).is_ok()
        || is_codemirror_line_or_gutter(el)
        || has_role_token(el, PRE_TOOLBAR_LANDMARK_ROLES)
        || has_role_token(el, &["tablist", "tab", "tabpanel"])
}

fn is_navigable_anchor(el: &Element) -> bool {
    if el.name() != "a" {
        return false;
    }
    el.attr("href")
        .map(str::trim)
        .is_some_and(|href| !href.is_empty() && !href.starts_with('#') && !is_javascript_href(href))
}

fn immediate_element_sibling<'a>(
    siblings: impl Iterator<Item = NodeRef<'a>>,
) -> Option<NodeRef<'a>> {
    for sib in siblings {
        match sib.value() {
            Node::Element(_) => return Some(sib),
            Node::Text(t) if t.trim().is_empty() => continue,
            Node::Comment(_) => continue,
            _ => return None,
        }
    }
    None
}

fn external_pre_sibling_toolbar_targets(
    sib: NodeRef<'_>,
    rescued_ids: &HashSet<NodeId>,
) -> Vec<NodeId> {
    let Node::Element(sib_el) = sib.value() else {
        return Vec::new();
    };
    if rescued_ids.contains(&sib.id())
        || is_inert_tag(sib_el.name())
        || is_disallowed_external_toolbar_element(sib_el)
        || is_navigable_anchor(sib_el)
    {
        return Vec::new();
    }

    let sib_is_control = is_pre_interactive_control(sib_el);
    if sib_is_control
        && collapsed_node_text(sib).is_some_and(|t| t.len() > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES)
    {
        return Vec::new();
    }

    let mut has_control = sib_is_control;
    let mut has_oversized_control = false;
    let mut controls: Vec<NodeId> = Vec::new();
    let mut non_control_text = NonControlTextStats::default();
    let mut stack: Vec<(NodeRef<'_>, bool)> = sib
        .children()
        .rev()
        .map(|child| (child, sib_is_control))
        .collect();

    while let Some((node, in_control)) = stack.pop() {
        if rescued_ids.contains(&node.id()) {
            return Vec::new();
        }
        match node.value() {
            Node::Text(text) => {
                if !in_control {
                    non_control_text.merge(NonControlTextStats::from_text(text));
                    if non_control_text.bytes > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES {
                        return Vec::new();
                    }
                }
            }
            Node::Element(el) => {
                if is_inert_tag(el.name()) {
                    continue;
                }
                if is_disallowed_external_toolbar_element(el) || is_navigable_anchor(el) {
                    return Vec::new();
                }
                let is_ctrl = is_pre_interactive_control(el);
                if is_ctrl {
                    has_control = true;
                    if !in_control {
                        if collapsed_node_text(node)
                            .is_some_and(|t| t.len() > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES)
                        {
                            has_oversized_control = true;
                        } else {
                            controls.push(node.id());
                        }
                    }
                }
                let child_in_control = in_control || is_ctrl;
                for child in node.children().rev() {
                    stack.push((child, child_in_control));
                }
            }
            _ => {}
        }
    }

    if !has_control || non_control_text.bytes > PRE_TOOLBAR_MAX_NON_CONTROL_BYTES {
        return Vec::new();
    }
    if sib_is_control
        || (non_control_text.bytes == 0 && !controls.is_empty() && !has_oversized_control)
    {
        vec![sib.id()]
    } else {
        controls
    }
}

/// Collect immediate element siblings of `<pre>` inside a non-root code wrapper container
/// (such as Prism/Docusaurus/VitePress `<div class="code-block"><pre>...</pre><div class="code-toolbar">...</div></div>`).
fn collect_external_pre_sibling_toolbar_ids(
    pre: NodeRef<'_>,
    rescued_ids: &HashSet<NodeId>,
    pre_toolbars: &mut HashSet<NodeId>,
    to_detach: &mut Vec<NodeId>,
) {
    let Some(parent) = pre.parent() else {
        return;
    };
    let Some(parent_el) = parent.value().as_element() else {
        return;
    };
    if is_excluded_code_wrapper_parent(parent_el) {
        return;
    }
    for sib in [
        immediate_element_sibling(pre.prev_siblings()),
        immediate_element_sibling(pre.next_siblings()),
    ]
    .into_iter()
    .flatten()
    {
        for target in external_pre_sibling_toolbar_targets(sib, rescued_ids) {
            if pre_toolbars.insert(target) {
                to_detach.push(target);
            }
        }
    }
}

enum MicroAnchorKind {
    ActionOrPlaceholder,
    Fragment(String),
}

fn is_javascript_href(raw: &str) -> bool {
    const TARGET: &[u8; 11] = b"javascript:";
    let mut matched = 0usize;
    for ch in raw.chars() {
        if ch.is_ascii_control() || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii() || (ch as u8).to_ascii_lowercase() != TARGET[matched] {
            return false;
        }
        matched += 1;
        if matched == TARGET.len() {
            return true;
        }
    }
    false
}

fn is_shared_micro_action_token(token: &str) -> bool {
    const TOKENS: &[&str] = &[
        "block",
        "bookmark",
        "collapse",
        "copy",
        "delete",
        "dismiss",
        "downvote",
        "edit",
        "expand",
        "fave",
        "favorite",
        "flag",
        "follow",
        "helpful",
        "hide",
        "like",
        "mute",
        "permalink",
        "pin",
        "quote",
        "react",
        "remove",
        "reply",
        "report",
        "save",
        "share",
        "star",
        "subscribe",
        "thank",
        "toggle",
        "unblock",
        "unbookmark",
        "unfavorite",
        "unfollow",
        "unhide",
        "unlike",
        "unmute",
        "unpin",
        "unsave",
        "unstar",
        "unsubscribe",
        "unvote",
        "unwatch",
        "upvote",
        "vote",
        "watch",
    ];
    TOKENS.binary_search(&token).is_ok()
}

fn is_action_only_query<'a>(
    pairs: impl Iterator<Item = (Cow<'a, str>, Cow<'a, str>)>,
    base_pairs: &HashSet<(Cow<'a, str>, Cow<'a, str>)>,
) -> bool {
    const META_KEYS: &[&str] = &[
        "_wpnonce",
        "auth",
        "cid",
        "comment",
        "comment_id",
        "commentid",
        "csrf",
        "csrf_token",
        "dir",
        "goto",
        "how",
        "id",
        "item",
        "item_id",
        "itemid",
        "next",
        "node",
        "nonce",
        "pid",
        "post",
        "post_id",
        "postid",
        "reason",
        "redirect",
        "ref",
        "return",
        "sig",
        "t",
        "target",
        "tid",
        "token",
        "uid",
    ];
    let mut has_action = false;
    for (k, v) in pairs {
        if !base_pairs.is_empty()
            && base_pairs.contains(&(Cow::Borrowed(k.as_ref()), Cow::Borrowed(v.as_ref())))
        {
            continue;
        }
        let key = k.to_ascii_lowercase();
        if is_shared_micro_action_token(&key)
            || matches!(
                key.as_str(),
                "replyto" | "replytocom" | "reaction" | "thanks"
            )
        {
            has_action = true;
        } else if matches!(
            key.as_str(),
            "action" | "do" | "op" | "act" | "cmd" | "verb"
        ) {
            let val = v.to_ascii_lowercase();
            if is_shared_micro_action_token(&val)
                || matches!(val.as_str(), "mark" | "close" | "reopen" | "comment")
            {
                has_action = true;
            } else {
                return false;
            }
        } else if META_KEYS.binary_search(&key.as_str()).is_err() {
            return false;
        }
    }
    has_action
}

fn cached_base_pairs<'a, 'u>(
    cache: &'a mut Option<HashSet<(Cow<'u, str>, Cow<'u, str>)>>,
    page_url: Option<&'u Url>,
) -> &'a HashSet<(Cow<'u, str>, Cow<'u, str>)> {
    cache.get_or_insert_with(|| {
        page_url
            .map(|u| u.query_pairs().collect())
            .unwrap_or_default()
    })
}

fn classify_micro_control_anchor<'u>(
    el: &Element,
    page_url: Option<&'u Url>,
    base_pairs_cache: &mut Option<HashSet<(Cow<'u, str>, Cow<'u, str>)>>,
) -> Option<MicroAnchorKind> {
    let raw = el.attr("href").unwrap_or("").trim();
    if raw.is_empty() || raw == "#" || is_javascript_href(raw) {
        return Some(MicroAnchorKind::ActionOrPlaceholder);
    }
    if raw.starts_with('#') {
        return Some(MicroAnchorKind::Fragment(raw.to_owned()));
    }
    if !raw.contains('?') {
        return None;
    }
    if let Some(query_part) = raw.strip_prefix('?') {
        let query_only = query_part.split('#').next().unwrap_or(query_part);
        if !query_only.is_empty()
            && is_action_only_query(
                ::url::form_urlencoded::parse(query_only.as_bytes()),
                cached_base_pairs(base_pairs_cache, page_url),
            )
        {
            return Some(MicroAnchorKind::ActionOrPlaceholder);
        }
        return None;
    }
    let base = page_url.filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let resolved = base.join(raw).ok()?;
    if resolved.scheme() != base.scheme()
        || resolved.host_str() != base.host_str()
        || resolved.port_or_known_default() != base.port_or_known_default()
        || resolved.path().trim_end_matches('/') != base.path().trim_end_matches('/')
    {
        return None;
    }
    let query = resolved.query().filter(|q| !q.is_empty())?;
    if is_action_only_query(
        ::url::form_urlencoded::parse(query.as_bytes()),
        cached_base_pairs(base_pairs_cache, page_url),
    ) {
        return Some(MicroAnchorKind::ActionOrPlaceholder);
    }
    None
}

fn is_inline_phrasing_wrapper(tag: &str) -> bool {
    matches!(
        tag,
        "span"
            | "em"
            | "strong"
            | "b"
            | "i"
            | "u"
            | "s"
            | "small"
            | "sub"
            | "sup"
            | "mark"
            | "cite"
            | "q"
            | "abbr"
            | "del"
            | "ins"
            | "code"
            | "kbd"
            | "samp"
            | "var"
            | "dfn"
            | "bdi"
            | "bdo"
            | "time"
    )
}

fn inline_node_has_alphanumeric_prose(node: NodeRef<'_>, budget: &mut usize) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match cur.value() {
            Node::Text(t) => {
                if t.chars().any(char::is_alphanumeric) {
                    return true;
                }
            }
            Node::Element(el) => {
                let name = el.name();
                if matches!(name, "a" | "button") || !is_inline_phrasing_wrapper(name) {
                    continue;
                }
                for child in cur.children() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    false
}

/// Returns true when a named `#fragment` anchor is an inline cross-reference
/// (wraps inline code such as Sphinx/Rustdoc symbols, or sits inline beside
/// alphanumeric prose words in the same block run) rather than a standalone
/// repeated UI micro-control (`#top`, `#share`).
fn is_inline_prose_fragment_anchor(node: NodeRef<'_>) -> bool {
    let mut desc_budget = 16usize;
    let mut stack: Vec<NodeRef<'_>> = node.children().collect();
    while let Some(cur) = stack.pop() {
        if desc_budget == 0 {
            break;
        }
        desc_budget -= 1;
        if let Node::Element(el) = cur.value() {
            if matches!(el.name(), "code" | "kbd" | "samp" | "var") {
                return true;
            }
            for child in cur.children() {
                stack.push(child);
            }
        }
    }

    let scan_side = |siblings: &mut dyn Iterator<Item = NodeRef<'_>>| {
        let mut budget = 32usize;
        let mut saw_clause_punct = false;
        for sib in siblings {
            if budget == 0 {
                return false;
            }
            match sib.value() {
                Node::Text(t) => {
                    budget = budget.saturating_sub(1);
                    if t.chars().any(char::is_alphanumeric) {
                        return true;
                    }
                    if t.bytes()
                        .any(|b| matches!(b, b',' | b';' | b':' | b'(' | b')' | b'[' | b']'))
                    {
                        saw_clause_punct = true;
                    }
                }
                Node::Element(el) => {
                    let name = el.name();
                    if name == "button" {
                        return false;
                    }
                    if name == "a" {
                        // Space-separated link chains (`[pdf] [source] [Share]`) are action bars,
                        // whereas comma/parenthesis-joined lists (`(HTTP, STRUCTURED-FIELDS)`) stay prose.
                        if !saw_clause_punct {
                            return false;
                        }
                        saw_clause_punct = false;
                        budget = budget.saturating_sub(1);
                        continue;
                    }
                    if !is_inline_phrasing_wrapper(name) {
                        return false;
                    }
                    if inline_node_has_alphanumeric_prose(sib, &mut budget) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    };

    let mut cur = node;
    for _ in 0..=4 {
        if scan_side(&mut cur.prev_siblings()) || scan_side(&mut cur.next_siblings()) {
            return true;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent
            .value()
            .as_element()
            .is_some_and(|e| is_inline_phrasing_wrapper(e.name()))
        {
            break;
        }
        cur = parent;
    }
    false
}

fn is_attached_to_root(
    doc: &Html,
    root_id: NodeId,
    id: NodeId,
    memo: &mut HashMap<NodeId, bool>,
) -> bool {
    if let Some(&attached) = memo.get(&id) {
        return attached;
    }
    let mut path = Vec::new();
    let mut cur = id;
    let attached = loop {
        if cur == root_id {
            break true;
        }
        if let Some(&cached) = memo.get(&cur) {
            break cached;
        }
        path.push(cur);
        match doc.tree.get(cur).and_then(|node| node.parent()) {
            Some(parent) => cur = parent.id(),
            None => break false,
        }
    };
    for node_id in path {
        memo.insert(node_id, attached);
    }
    attached
}

fn prune_dom(
    doc: &mut Html,
    mode: ExtractionScope,
    rescued_ids: &HashSet<NodeId>,
    hints: &mut RenderHints,
    page_url: Option<&Url>,
) -> HashMap<NodeId, NodeMetrics> {
    let clean_or_article = matches!(mode, ExtractionScope::Clean | ExtractionScope::Article);
    let mut to_detach: Vec<NodeId> = Vec::new();
    let mut orphan_candidates = HashSet::new();
    let mut selectors = Vec::new();
    let mut pre_toolbars: HashSet<NodeId> = HashSet::new();
    let mut btn_groups: HashMap<String, Vec<NodeId>> = HashMap::new();
    let mut anchor_groups: HashMap<String, Vec<(NodeId, Option<String>)>> = HashMap::new();
    let mut base_pairs_cache: Option<HashSet<(Cow<'_, str>, Cow<'_, str>)>> = None;
    hints.comparison_cells = super::html_markdown::comparison_cells(doc);
    hints.tex_typesetter = super::html_markdown::ships_tex_typesetter(doc);
    hints.cells.extend(&hints.comparison_cells);
    let mut landmarks = HashMap::new();
    let mut protected_desc_memo: HashMap<NodeId, bool> = HashMap::new();
    let mut h1_desc_memo: HashMap<NodeId, bool> = HashMap::new();
    let mut tabs = Vec::new();
    let doc_root_id = doc.root_element().id();

    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        let collapsed_ids = if clean_or_article {
            collect_collapsed_panel_ids(root)
        } else {
            HashSet::new()
        };

        let utilities = if clean_or_article {
            utility_nodes(root)
        } else {
            HashSet::new()
        };
        let mut stack = vec![(root, PruneAncestors::default())];
        while let Some((node, ctx)) = stack.pop() {
            if ctx.in_layout
                && matches!(node.value(), Node::Text(t) if t.trim()=="|")
                && in_action_bar(node)
                && node
                    .parent()
                    .and_then(|p| p.value().as_element())
                    .is_some_and(|e| matches!(e.name(), "span" | "font" | "small" | "div"))
                && [node.prev_sibling(), node.next_sibling()]
                    .iter()
                    .flatten()
                    .any(|n| matches!(n.value(),Node::Element(e) if e.name()=="a"))
            {
                to_detach.push(node.id());
                continue;
            }
            let Node::Element(el) = node.value() else {
                for child in node.children().rev() {
                    stack.push((child, ctx));
                }
                continue;
            };

            let tag = el.name();
            let id = node.id();

            if has_class_token(el, "tabbed-set") {
                tabs.extend(tab_pairs(node));
            }
            let counter = el
                .attr("class")
                .filter(|s| has_sr_only_class(s))
                .and_then(|_| counter_pair(node));
            if let Some(id) = counter {
                to_detach.push(id);
            }
            if (!ctx.in_headered_table && source_gutter(node, el))
                || (clean_or_article
                    && ((tag == "table" && navigation_table(node, false))
                        || editorial_widget(node, el)
                        || wiki_categories(node, el)
                        || (!rescued_ids.contains(&id) && utilities.contains(&id))
                        || has_class_token(el, "mw-editsection")
                        || (tag == "a" && wiki_edit_link(node, el))))
            {
                to_detach.push(id);
                continue;
            }
            super::html_markdown::register_cells(node, el, &mut hints.cells);
            let cell = if hints.cells.contains(&id) {
                if !cell_has_visible_text(node) {
                    hints.empty_cells.insert(id);
                }
                Some(id)
            } else if is_table_cell(el) {
                None
            } else {
                ctx.cell
            };

            // Always strip inert elements and pre/heading noise controls.
            if is_inert_tag(tag)
                || pre_toolbars.contains(&id)
                || (ctx.in_pre
                    && (tag == "button"
                        || has_role_token(el, &["button"])
                        || has_class_token(el, "line-numbers-rows")))
                || (ctx.in_heading && tag == "button")
            {
                to_detach.push(id);
                continue;
            }
            if tag == "pre" && !ctx.in_pre {
                collect_pre_sibling_toolbar_ids(node, &mut pre_toolbars);
                if clean_or_article {
                    collect_external_pre_sibling_toolbar_ids(
                        node,
                        rescued_ids,
                        &mut pre_toolbars,
                        &mut to_detach,
                    );
                }
            }

            if clean_or_article {
                // Plan selectors identify projected columns before clean-mode removal.
                if tag == "select" {
                    selectors.push(id);
                    continue;
                }
                let is_root_tag = matches!(tag, "html" | "body");
                let mut detach_self =
                    matches!(tag, "nav" | "footer" | "option" | "optgroup" | "datalist")
                        || (tag == "form" && is_control_form(node, ctx.in_landmark))
                        || (tag == "form"
                            && el.attr("toolname").is_some()
                            && el.attr("tooldescription").is_some())
                        || (!is_root_tag
                            && el.attr("inert").is_some()
                            && !rescued_ids.contains(&id))
                        || (tag == "header"
                            && (!subtree_has_memo(node, &mut h1_desc_memo, |e| e.name() == "h1")
                                || (!ctx.in_landmark && is_chrome_header(node, &mut landmarks))));

                let mut mark_math_only = false;
                let is_rescued = !detach_self && rescued_ids.contains(&id);

                if !detach_self
                    && !is_root_tag
                    && !is_rescued
                    && is_aria_boilerplate_element(el, tag)
                {
                    let vis = classify_element_visibility(el);
                    if vis != ElementVisibility::HardExcluded && find_tex_annotation(node).is_some()
                    {
                        mark_math_only = true;
                    } else {
                        detach_self = true;
                    }
                }

                if !detach_self
                    && !is_root_tag
                    && !is_rescued
                    && !is_landmark_element(el)
                    && (el.attr("id").is_some() || el.attr("class").is_some())
                {
                    let has_sr = el.attr("class").is_some_and(has_sr_only_class);
                    // Consume the empty slot once, in document order.
                    if has_sr
                        && counter.is_none()
                        && !cell.is_some_and(|id| {
                            hints.empty_cells.contains(&id)
                                && collapsed_node_text(node).is_some_and(|s| s.len() <= 64)
                                && hints.empty_cells.remove(&id)
                        })
                    {
                        if is_math_container(el) && find_tex_annotation(node).is_some() {
                            mark_math_only = true;
                        } else {
                            detach_self = true;
                        }
                    } else {
                        let has_bp_pattern =
                            has_boilerplate_pattern_attr(el.attr("id"), el.attr("class"));
                        let has_disc_hidden =
                            el.attr("class").is_some_and(has_disclosure_hidden_class)
                                && (!warning_class(el) || hidden_warning(el));
                        let is_collapsed_panel = !collapsed_ids.is_empty()
                            && !ctx.in_landmark
                            && el
                                .attr("id")
                                .is_some_and(|id_attr| collapsed_ids.contains(id_attr));
                        if (has_bp_pattern || has_disc_hidden || is_collapsed_panel)
                            && !subtree_has_memo(
                                node,
                                &mut protected_desc_memo,
                                is_heading_or_landmark,
                            )
                        {
                            if !has_bp_pattern && find_tex_annotation(node).is_some() {
                                mark_math_only = true;
                            } else {
                                detach_self = true;
                            }
                        }
                    }
                }

                if !detach_self && !is_root_tag && !is_rescued {
                    if let Some(style) = el.attr("style") {
                        match style_visibility(style, ctx.in_foreign_object) {
                            ElementVisibility::Visible => {}
                            ElementVisibility::HardExcluded => {
                                if is_math_container(el) && find_tex_annotation(node).is_some() {
                                    mark_math_only = true;
                                } else {
                                    detach_self = true;
                                }
                            }
                            ElementVisibility::StructuralDisclosureHidden => {
                                if find_tex_annotation(node).is_some() {
                                    mark_math_only = true;
                                } else {
                                    detach_self = true;
                                }
                            }
                        }
                    }
                }

                if !detach_self && tag == "img" && is_prunable_img(el, ctx.in_button, ctx.in_figure)
                {
                    detach_self = true;
                }

                if !detach_self
                    && tag.contains('-')
                    && contains_ascii_ci(tag.as_bytes(), b"screen-reader")
                    && !subtree_has_memo(node, &mut protected_desc_memo, is_heading_or_landmark)
                {
                    detach_self = true;
                }

                if !detach_self
                    && !matches!(tag, "html" | "body" | "main" | "article")
                    && is_ad_wrapper_element(el)
                    && !subtree_has_memo(node, &mut protected_desc_memo, is_heading_or_landmark)
                    && collapsed_node_text(node).is_none_or(|t| t.len() <= 60)
                {
                    detach_self = true;
                }

                // Evaluate parent-detaching rules even when the trigger node itself is
                // already marked `detach_self` (e.g. a CSS-only popup menu whose checkbox
                // has `style="display:none"`, `hidden`, `sr-only`, or `aria-hidden="true"`).
                if tag == "input"
                    && el
                        .attr("type")
                        .is_some_and(|t| t.eq_ignore_ascii_case("checkbox"))
                    && el.attr("aria-haspopup") == Some("true")
                    && el.attr("checked").is_none()
                {
                    if let Some(parent) = node.parent() {
                        let is_safe_box = matches!(
                            parent.value(),
                            Node::Element(p) if !matches!(p.name(), "html" | "body" | "main" | "article" | "header" | "form" | "section")
                        );
                        if is_safe_box
                            && !subtree_has_memo(
                                parent,
                                &mut protected_desc_memo,
                                is_heading_or_landmark,
                            )
                        {
                            to_detach.push(parent.id());
                        }
                    }
                }

                if tag == "a" && el.attr("href").is_some() {
                    if !detach_self
                        && ((ctx.in_layout && is_layout_action(node, el))
                            || is_heading_permalink_anchor(node)
                            || matches!(extract_cf_email(el), Some(CfEmailDecoded::ShareQuery)))
                    {
                        detach_self = true;
                    } else if let Some(skip_target) = standalone_skip_link_detach_target(node) {
                        if skip_target == id {
                            detach_self = true;
                        } else {
                            to_detach.push(skip_target);
                        }
                    }
                }

                if !detach_self
                    && tag == "button"
                    && ((!ctx.in_landmark && is_skip_text(node))
                        || (!ctx.in_form && is_copy_page_action_button(node, el)))
                {
                    detach_self = true;
                }

                if detach_self {
                    if el
                        .attr("aria-hidden")
                        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
                    {
                        if let Some(parent) = node.parent().filter(|p| {
                            p.value()
                                .as_element()
                                .is_some_and(|el| matches!(el.name(), "span" | "div"))
                        }) {
                            orphan_candidates.insert(parent.id());
                        }
                    }
                    to_detach.push(id);
                    continue;
                }
                if !ctx.in_pre && !ctx.in_table && !ctx.in_heading && !rescued_ids.contains(&id) {
                    if tag == "button"
                        && !ctx.in_form
                        && el.attr("href").is_none()
                        && el.attr("formaction").is_none()
                        && !el
                            .attr("type")
                            .is_some_and(|t| t.trim().eq_ignore_ascii_case("submit"))
                    {
                        if let Some(label) = collapsed_node_text(node)
                            .filter(|s| s.chars().count() <= MICRO_CONTROL_MAX_LABEL_CHARS)
                        {
                            btn_groups.entry(label).or_default().push(id);
                        }
                    } else if tag == "a" {
                        if let Some(kind) =
                            classify_micro_control_anchor(el, page_url, &mut base_pairs_cache)
                        {
                            if !(matches!(kind, MicroAnchorKind::Fragment(_))
                                && is_inline_prose_fragment_anchor(node))
                            {
                                if let Some(label) = collapsed_node_text(node)
                                    .filter(|s| s.chars().count() <= MICRO_CONTROL_MAX_LABEL_CHARS)
                                {
                                    let frag = match kind {
                                        MicroAnchorKind::Fragment(f) => Some(f),
                                        MicroAnchorKind::ActionOrPlaceholder => None,
                                    };
                                    anchor_groups.entry(label).or_default().push((id, frag));
                                }
                            }
                        }
                    }
                }
                if mark_math_only {
                    hints.math_only_nodes.insert(id);
                }
            }

            let headered = tag == "table"
                && node.descendants().any(|d| {
                    d.value()
                        .as_element()
                        .is_some_and(|e| matches!(e.name(), "th" | "thead" | "caption"))
                });
            let child_ctx = PruneAncestors {
                cell,
                in_foreign_object: ctx.in_foreign_object
                    || tag.eq_ignore_ascii_case("foreignObject"),
                in_table: ctx.in_table || is_table_root(el),
                in_headered_table: ctx.in_headered_table || headered,
                in_layout: if clean_or_article && tag == "table" {
                    is_nested_layout_table(node) || (ctx.in_layout && !headered)
                } else {
                    ctx.in_layout
                },
                in_pre: ctx.in_pre || tag == "pre",
                in_heading: ctx.in_heading || is_heading_tag(tag),
                in_landmark: ctx.in_landmark || is_landmark_element(el),
                in_button: ctx.in_button || tag == "button",
                in_figure: ctx.in_figure || tag == "figure",
                in_form: ctx.in_form || tag == "form",
            };
            for child in node.children().rev() {
                stack.push((child, child_ctx));
            }
        }
    }

    for (label, panel) in tabs {
        if let Some(mut panel) = doc.tree.get_mut(panel) {
            panel.prepend(Node::Text(Text { text: " ".into() }));
            panel.prepend_id(label);
        }
    }
    detach_nodes(doc, to_detach);
    let orphans = orphan_candidates
        .into_iter()
        .filter(|id| doc.tree.get(*id).is_some_and(orphan_navigation))
        .collect();
    detach_nodes(doc, orphans);

    // Full scope never runs link-density pruning or metric-based root selection.
    if !clean_or_article {
        return HashMap::new();
    }

    if !btn_groups.is_empty() || !anchor_groups.is_empty() {
        let mut attached_memo: HashMap<NodeId, bool> = HashMap::new();
        let mut micro_detach: Vec<NodeId> = Vec::new();
        let mut suppressed_buttons = 0usize;
        let mut suppressed_anchors = 0usize;

        for mut ids in btn_groups.into_values() {
            if ids.len() < MICRO_BUTTON_MIN_REPEATS {
                continue;
            }
            ids.retain(|&id| is_attached_to_root(doc, doc_root_id, id, &mut attached_memo));
            if ids.len() >= MICRO_BUTTON_MIN_REPEATS {
                suppressed_buttons += ids.len();
                micro_detach.extend(ids);
            }
        }

        for entries in anchor_groups.into_values() {
            if entries.len() < MICRO_ANCHOR_MIN_REPEATS {
                continue;
            }
            let mut live_ids = Vec::with_capacity(entries.len());
            let mut first_frag: Option<String> = None;
            let mut distinct_frags = false;
            for (id, frag) in entries {
                if !is_attached_to_root(doc, doc_root_id, id, &mut attached_memo) {
                    continue;
                }
                if let Some(f) = frag {
                    if let Some(first) = &first_frag {
                        if first != &f {
                            distinct_frags = true;
                            break;
                        }
                    } else {
                        first_frag = Some(f);
                    }
                }
                live_ids.push(id);
            }
            if !distinct_frags && live_ids.len() >= MICRO_ANCHOR_MIN_REPEATS {
                suppressed_anchors += live_ids.len();
                micro_detach.extend(live_ids);
            }
        }

        if !micro_detach.is_empty() {
            detach_nodes(doc, micro_detach);
            crate::log::debug!(
                "pruned {} repeated micro-controls ({} buttons, {} anchors)",
                suppressed_buttons + suppressed_anchors,
                suppressed_buttons,
                suppressed_anchors
            );
        }
    }

    super::html_markdown::dedup_responsive_tables(doc, rescued_ids, &mut selectors);
    detach_nodes(doc, selectors);

    // Single-pass O(N) metrics for landmark-protected link-density pruning & root selection.
    let (mut metrics, _) = collect_doc_metrics(doc, None);

    let mut density_detach = Vec::new();
    if let Some(root) = doc.tree.get(doc.root_element().id()) {
        collect_link_density_prune_ids(root, &metrics, &mut density_detach);
        if mode == ExtractionScope::Article {
            collect_article_recirculation_prune_ids(root, &metrics, &mut density_detach);
            collect_article_link_led_prune_ids(root, &metrics, &mut density_detach);
        }
    }
    if !density_detach.is_empty() {
        detach_nodes(doc, density_detach);
        // Article mode narrows its root on post-prune metrics.
        if mode == ExtractionScope::Article {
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

fn is_link_chrome(el: &Element, compounds: bool) -> bool {
    [el.attr("class"), el.attr("id")]
        .into_iter()
        .flatten()
        .any(|value| {
            value.split_ascii_whitespace().any(|token| {
                let token = token.to_ascii_lowercase().replace('_', "-");
                if !compounds {
                    return matches!(
                        token.as_str(),
                        "widget" | "newsletter" | "related" | "sidebar" | "link-farm"
                    );
                }
                token.contains("tag-cloud")
                    || token.contains("link-farm")
                    || token.split('-').any(|part| {
                        matches!(
                            part,
                            "widget"
                                | "newsletter"
                                | "related"
                                | "sidebar"
                                | "pagination"
                                | "breadcrumb"
                                | "breadcrumbs"
                                | "tagcloud"
                        )
                    })
            })
        })
}

fn collect_link_density_prune_ids(
    root: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let removable_aside = |node: NodeRef<'_>| {
        node.value()
            .as_element()
            .is_some_and(|e| e.name() == "aside")
            && metrics.get(&node.id()).is_none_or(|m| {
                !m.has_landmark
                    && !m.has_h1
                    && !m.has_table_header
                    && m.code_bytes == 0
                    && (m.prose_bytes.saturating_sub(m.link_text_bytes) < 180
                        || (m.link_count >= 5 && m.link_text_bytes * 100 >= m.prose_bytes * 65))
            })
    };
    // A directory index may be the only content of an otherwise empty
    // source viewer. Protect its enclosing layout, but not adjacent menus.
    let mut layouts = HashSet::new();
    let directory = root
        .descendants()
        .find(|n| matches!(n.value(),Node::Element(e) if e.attr("id")==Some("side-menu")))
        .filter(|menu| {
            let Some(body) = root
                .child_elements()
                .find(|n| matches!(n.value(),Node::Element(e) if e.name()=="body"))
                .and_then(|n| metrics.get(&n.id()))
            else {
                return false;
            };
            metrics.get(&menu.id()).is_some_and(|m| {
                if m.link_count == 0 || body.code_bytes != 0 {
                    return false;
                }
                // Nav, footer and boilerplate headers are already detached.
                // Discount only outermost discarded asides, never the menu twice.
                let mut remaining = body.prose_bytes.saturating_sub(m.prose_bytes);
                let mut pending = vec![root];
                while let Some(n) = pending.pop() {
                    if n.id() == menu.id() {
                        continue;
                    }
                    if removable_aside(n) {
                        if let Some(aside) = metrics.get(&n.id()) {
                            remaining = remaining.saturating_sub(aside.prose_bytes);
                        }
                    } else {
                        pending.extend(n.child_elements());
                    }
                }
                remaining < 256
            })
        })
        .map(|menu| {
            layouts.extend(menu.ancestors().map(|n| n.id()));
            menu.id()
        });
    let mut stack = vec![(root, false, false, false)];
    while let Some((node, in_protected, in_header, in_content)) = stack.pop() {
        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push((child, in_protected, in_header, in_content));
            }
            continue;
        };

        let tag = el.name();
        let now_protected =
            in_protected || is_protected_container(el) || directory == Some(node.id());
        let now_header = in_header || tag == "header";
        let content = in_content
            || matches!(el.attr("id"), Some("main" | "content" | "main-content"))
            || is_landmark_element(el)
            || (tag == "table" && metrics.get(&node.id()).is_some_and(|m| m.has_table_header));
        // A substantial explanatory aside is part of the article. Evaluate
        // it after stripping forms and hidden chrome, with the other widgets.
        if removable_aside(node) {
            out.push(node.id());
            continue;
        }
        if matches!(tag, "div" | "section" | "ul" | "ol")
            // Editorial sections such as "related-work" can contain
            // citations. Inside content, expand matching only on lists.
            && is_link_chrome(el, !content || matches!(tag,"ul"|"ol") || has_class_token(el,"columns"))
            && metrics.get(&node.id()).is_some_and(|m| {
                !m.has_landmark
                    && !m.has_h1
                    && m.code_bytes == 0
                    && !m.has_table_header
                    && ((m.prose_bytes.saturating_sub(m.link_text_bytes) < 240
                        && ((m.link_count >= 2 && m.link_text_bytes * 100 >= m.prose_bytes * 40)
                            || (el.attr("class").is_some_and(|c| c.contains("newsletter"))
                                && (m.link_count > 0 || m.prose_bytes < 100))))
                        || (m.link_count >= 5 && m.link_text_bytes * 100 >= m.prose_bytes * 65))
            })
        {
            out.push(node.id());
            continue;
        }
        if !content
            && matches!(tag, "center" | "span")
            && metrics.get(&node.id()).is_some_and(|m| {
                m.link_count >= 5
                    && m.link_text_chars <= 20 * m.link_count
                    && m.link_text_bytes * 100 > m.prose_bytes * 80
                    && m.heading_count == 0
                    && m.code_bytes == 0
            })
            && collapsed_node_text(node).is_some_and(|text| !text.contains(['.', '!', '?']))
        {
            out.push(node.id());
            continue;
        }

        if (!now_protected || (el.attr("id") == Some("side-menu") && directory != Some(node.id())))
            && !layouts.contains(&node.id())
            && !matches!(tag, "html" | "body" | "head" | "header")
        {
            if let Some(m) = metrics.get(&node.id()) {
                let min_links = if in_header { 2 } else { 3 };
                if !m.has_landmark
                    && (m.heading_count == 0 || el.attr("id") == Some("side-menu"))
                    && m.code_bytes == 0
                    && m.link_count >= min_links
                    && m.prose_bytes > 0
                    && m.link_text_bytes * 100 > m.prose_bytes * 65
                    && m.link_text_chars <= 32 * m.link_count
                {
                    out.push(node.id());
                    continue;
                }
            }
        }

        // A heading can introduce a standalone list, or an API index
        // with an intervening explanatory paragraph (including bare body).
        let mut heading = false;
        for child in node.child_elements() {
            let e = child.value().as_element().unwrap();
            let columns = e.name() == "div"
                && has_class_token(e, "columns")
                && child.child_elements().any(|c| {
                    c.value()
                        .as_element()
                        .is_some_and(|l| matches!(l.name(), "ul" | "ol"))
                });
            let primary = heading
                && !now_header
                && tag != "aside"
                && !is_link_chrome(e, true)
                && (columns || (content && matches!(e.name(), "ul" | "ol")));
            heading = is_heading_tag(e.name()) || (heading && e.name() == "p");
            stack.push((child, now_protected || primary, now_header, content));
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

fn is_ad_wrapper_element(el: &Element) -> bool {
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
        .is_some_and(|label| contains_ascii_ci(label.as_bytes(), b"advertisement"))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CfEmailDecoded {
    InlineAddress(String),
    ShareQuery,
}

fn decode_cf_email_hex(raw_hex: &str) -> Option<String> {
    let hex = raw_hex.trim();
    let raw = hex.as_bytes();
    if raw.len() < 4 || raw.len() > 2048 || !raw.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = raw.as_chunks::<2>();
    let (&first, rest) = pairs.split_first()?;
    let key = super::url::hex_byte(first[0], first[1])?;
    let mut bytes = Vec::with_capacity(rest.len());
    for &pair in rest {
        bytes.push(super::url::hex_byte(pair[0], pair[1])? ^ key);
    }
    let decoded = String::from_utf8(bytes).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(trimmed.to_string())
}

pub(super) fn extract_cf_email(el: &Element) -> Option<CfEmailDecoded> {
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

pub(super) fn is_cf_email_placeholder(node: NodeRef<'_>) -> bool {
    let Some(text) = collapsed_node_text(node) else {
        return true;
    };
    let lower = text.to_ascii_lowercase();
    lower == "[email protected]" || lower == "email protected"
}

fn has_recirculation_attr(id: Option<&str>, class: Option<&str>) -> bool {
    let check = |val: &str| {
        RECIRCULATION_ATTR_PATTERNS
            .iter()
            .any(|pat| contains_word_prefix_ci(val, pat))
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

fn leading_recirculation_heading(node: NodeRef<'_>) -> bool {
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

fn count_recirculation_cards(node: NodeRef<'_>) -> (usize, usize) {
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
    root: NodeRef<'_>,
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

const LINK_LED_MIN_PROSE: usize = 300;
const LINK_LED_PROSE_MULTIPLE: usize = 2;
const LINK_LED_COMMA_FLOOR: usize = 10;
const LINK_LED_LIST_SHARE_PERCENT: usize = 50;

/// A `div` or `section` with several links whose text is at least half link text.
fn link_led_block(
    node: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> Option<NodeMetrics> {
    let el = node.value().as_element()?;
    let m = *metrics.get(&node.id())?;
    (matches!(el.name(), "div" | "section")
        && !(m.has_landmark || m.has_h1 || m.has_table_header || m.code_bytes > 0)
        && m.link_count >= 2
        && m.link_text_bytes * 2 >= m.prose_bytes.max(1))
    .then_some(m)
}

/// Count linked fields only if the row also has an independent text
/// field. One anchor wrapping the whole row supplies no such evidence.
fn linked_fields(row: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> usize {
    let mut links = 0;
    let mut label = false;
    for field in row.child_elements().filter_map(|c| metrics.get(&c.id())) {
        if field.link_count > 0 {
            links += 1;
        } else if field.prose_bytes > 0 {
            label = true;
        }
    }
    if label {
        links
    } else {
        0
    }
}

/// Repeated rows with a status and multiple linked columns are data.
fn has_linked_rows(node: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> bool {
    node.child_elements()
        .filter(|row| {
            matches!(row.value(), Node::Element(el) if el.name() == "div")
                && linked_fields(*row, metrics) >= 2
        })
        .nth(1)
        .is_some()
}

/// Comma-rich text is annotated prose (citations, credits); a block that is
/// mostly list items is a link list the author placed in the body.
fn link_led_block_is_content(
    node: NodeRef<'_>,
    block: &NodeMetrics,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> bool {
    let (mut commas, mut list_bytes) = (0usize, 0usize);
    let mut pending = vec![node];
    while let Some(n) = pending.pop() {
        match n.value() {
            Node::Text(text) => commas += text.matches([',', '，', '、']).count(),
            Node::Element(el) if matches!(el.name(), "ul" | "ol" | "dl") => {
                list_bytes += metrics.get(&n.id()).map_or(0, |m| m.prose_bytes);
            }
            Node::Element(_) if has_linked_rows(n, metrics) => return true,
            _ => pending.extend(n.children()),
        }
    }
    commas >= LINK_LED_COMMA_FLOOR
        || list_bytes * 100 >= block.prose_bytes * LINK_LED_LIST_SHARE_PERCENT
}

/// Where a parent's running prose is at least twice the text of its link-led
/// child blocks, those blocks are teasers beside the body. Where they are a
/// larger share the page is a directory or gallery and they are its content.
fn collect_article_link_led_prune_ids(
    root: NodeRef<'_>,
    metrics: &HashMap<NodeId, NodeMetrics>,
    out: &mut Vec<NodeId>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let m = metrics.get(&node.id()).copied().unwrap_or_default();
        let blocks: Vec<(NodeRef<'_>, NodeMetrics)> = node
            .child_elements()
            .filter_map(|child| Some((child, link_led_block(child, metrics)?)))
            .collect();
        let led: usize = blocks.iter().map(|(_, b)| b.prose_bytes).sum();
        let led_links: usize = blocks.iter().map(|(_, b)| b.link_text_bytes).sum();
        // Text outside the link-led blocks, with link text discounted throughout.
        let running = (m.prose_bytes + led_links).saturating_sub(m.link_text_bytes + led);
        let teasers = running >= LINK_LED_MIN_PROSE && led * LINK_LED_PROSE_MULTIPLE <= running;
        for (child, block) in &blocks {
            if teasers && !link_led_block_is_content(*child, block, metrics) {
                out.push(child.id());
            }
        }
        stack.extend(node.child_elements());
    }
}

pub(crate) fn classify_element_visibility(el: &Element) -> ElementVisibility {
    element_visibility(el, false)
}

fn element_visibility(el: &Element, inherit_font: bool) -> ElementVisibility {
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

pub(super) fn css_priority(value: &str) -> (&str, bool) {
    let value = value.trim();
    if let Some((v, suffix)) = value.rsplit_once('!') {
        if suffix.trim().eq_ignore_ascii_case("important") {
            return (v.trim_end(), true);
        }
    }
    (value, false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PanelStyle {
    Ordinary,
    Clipped,
    Collapsed,
}

// Overflow clipping alone needs an explicit owner. A zero-height accordion
// may also be associated with its only adjacent disclosure button.
pub(super) fn panel_style(el: &Element) -> PanelStyle {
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

fn style_visibility(style: &str, inherit_font: bool) -> ElementVisibility {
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

fn walk_bounded_visible_text(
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
                    if super::webmcp::is_stripped_control(ch) {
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

fn node_raw_text(node: NodeRef<'_>) -> String {
    let mut raw = String::new();
    collect_raw_text(node, &mut raw);
    raw
}

pub(crate) fn collapsed_node_text(node: NodeRef<'_>) -> Option<String> {
    collapse_non_empty(&node_raw_text(node))
}

fn is_skip_text(node: NodeRef<'_>) -> bool {
    collapsed_node_text(node)
        .is_some_and(|t| t.len() <= 48 && t.to_ascii_lowercase().starts_with("skip to "))
}

fn is_copy_page_action_label(label: &str) -> bool {
    eq_any_ci(
        label,
        &[
            "copy page",
            "copy markdown",
            "copy as markdown",
            "copy page as markdown",
            "copy for llm",
            "copy for llms",
            "copy url",
            "copy link",
            "copy page link",
            "copy to clipboard",
            "copy code",
        ],
    )
}

fn is_copy_page_action_button(node: NodeRef<'_>, el: &Element) -> bool {
    if el
        .attr("type")
        .is_some_and(|t| t.eq_ignore_ascii_case("submit"))
        || el.attr("aria-controls").is_some()
        || el.attr("aria-expanded").is_some()
        || has_role_token(el, &["tab"])
    {
        return false;
    }

    let mut parts: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    let mut stack: Vec<NodeRef<'_>> = node.children().rev().collect();
    while let Some(cur) = stack.pop() {
        match cur.value() {
            Node::Text(t) => {
                if let Some(clean) = collapse_non_empty(t) {
                    total_bytes += clean.len();
                    if total_bytes > 64 || parts.len() >= 4 {
                        return false;
                    }
                    parts.push(clean);
                }
            }
            Node::Element(cel) => {
                let tag = cel.name();
                if is_inert_tag(tag) || tag == "svg" {
                    continue;
                }
                if tag == "a" || is_heading_tag(tag) || is_landmark_element(cel) {
                    return false;
                }
                for child in cur.children().rev() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }

    if parts.is_empty() {
        return false;
    }
    if parts.len() == 1 {
        return is_copy_page_action_label(&parts[0]);
    }
    let joined = parts.join(" ");
    if is_copy_page_action_label(&joined) {
        return true;
    }
    let mut saw_specific = false;
    for part in &parts {
        if is_copy_page_action_label(part) {
            saw_specific = true;
        } else if !part.eq_ignore_ascii_case("copy") {
            return false;
        }
    }
    saw_specific
}

fn is_skip_fragment_link(node: NodeRef<'_>) -> bool {
    let Node::Element(el) = node.value() else {
        return false;
    };
    el.attr("href")
        .is_some_and(|h| h.trim().starts_with('#') && h.trim().len() > 1)
        && is_skip_text(node)
}

fn container_only_skip_links(node: NodeRef<'_>) -> bool {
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

fn standalone_skip_link_detach_target(anchor: NodeRef<'_>) -> Option<NodeId> {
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

fn is_heading_permalink_anchor(node: NodeRef<'_>) -> bool {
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

fn is_heading_or_landmark(el: &Element) -> bool {
    el.name() == "h1" || is_landmark_element(el)
}

fn subtree_has_memo(
    root: NodeRef<'_>,
    memo: &mut HashMap<NodeId, bool>,
    pred: fn(&Element) -> bool,
) -> bool {
    if let Some(&cached) = memo.get(&root.id()) {
        return cached;
    }
    let mut stack = vec![(root, false)];
    while let Some((node, expanded)) = stack.pop() {
        let id = node.id();
        if memo.contains_key(&id) {
            continue;
        }
        if expanded {
            let has = node
                .children()
                .any(|c| memo.get(&c.id()).copied().unwrap_or(false));
            memo.insert(id, has);
        } else if matches!(node.value(), Node::Element(e) if pred(e)) {
            memo.insert(id, true);
        } else {
            stack.push((node, true));
            for child in node.children() {
                if !matches!(child.value(), Node::Text(_) | Node::Comment(_))
                    && !memo.contains_key(&child.id())
                {
                    stack.push((child, false));
                }
            }
        }
    }
    memo.get(&root.id()).copied().unwrap_or(false)
}

fn has_boilerplate_pattern(val: &str) -> bool {
    BOILERPLATE_ATTR_PATTERNS
        .iter()
        .any(|pat| contains_word_prefix_ci(val, pat))
}

pub(crate) fn has_boilerplate_pattern_attr(id: Option<&str>, class: Option<&str>) -> bool {
    id.is_some_and(has_boilerplate_pattern) || class.is_some_and(has_boilerplate_pattern)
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

fn contains_word_prefix_ci(haystack: &str, needle: &str) -> bool {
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

pub(crate) fn select_root_id(
    doc: &Html,
    mode: ExtractionScope,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> NodeId {
    let body_id = body_or_root_id(doc);

    if mode != ExtractionScope::Article {
        return body_id;
    }
    select_article_landmark_id(doc, metrics, body_id)
}

/// A div wrapping one paragraph contributes the same direct prose as the
/// paragraph itself. Whitespace and comments do not make it a section.
fn wraps_paragraph(node: NodeRef<'_>) -> bool {
    if !matches!(node.value(), Node::Element(el) if el.name() == "div") {
        return false;
    }
    let mut children = node.children().filter(|c| match c.value() {
        Node::Text(t) => !t.trim().is_empty(),
        Node::Element(_) => true,
        _ => false,
    });
    matches!(children.next().map(|c| c.value()), Some(Node::Element(el)) if el.name() == "p")
        && children.next().is_none()
}

/// A heading introduces a list of records with distinct linked names
/// and metadata. A sidebar containing unrelated headings and links does
/// not make its parent a directory.
fn headed_records(node: NodeRef<'_>, metrics: &HashMap<NodeId, NodeMetrics>) -> bool {
    let mut siblings = node.child_elements();
    if !siblings.any(|c| matches!(c.value(), Node::Element(el) if is_heading_tag(el.name()))) {
        return false;
    }
    siblings.any(|section| {
        section.elements().any(|(list, el)| {
            matches!(el.name(), "ul" | "ol")
                && list
                    .child_elements()
                    .filter(|item| {
                        matches!(item.value(), Node::Element(e) if e.name() == "li")
                            && item.child_elements().any(|row| {
                                matches!(row.value(), Node::Element(e) if e.name() == "div")
                                    && linked_fields(row, metrics) > 0
                            })
                    })
                    .nth(1)
                    .is_some()
        })
    })
}

/// Descends from the landmark root while one container child holds the dominant
/// share of its parent's non-link prose, shedding minor sibling containers such
/// as share bars, comment forms and recirculation blocks. Stops where prose is
/// split or where the parent has block content of its own.
fn narrow_article_root(
    doc: &Html,
    root_id: NodeId,
    metrics: &HashMap<NodeId, NodeMetrics>,
) -> NodeId {
    let content = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| (m.prose_bytes + m.code_bytes).saturating_sub(m.link_text_bytes))
            .unwrap_or(0)
    };
    let mut current = root_id;
    while let Some(node) = doc.tree.get(current) {
        let containers = || {
            node.child_elements().filter(|child| {
                matches!(child.value(), Node::Element(el)
                if matches!(el.name(), "div" | "section" | "article" | "main"))
            })
        };
        let Some(best) = containers().max_by_key(|c| content(c.id())) else {
            break;
        };
        let id = best.id();
        let bytes = content(id);
        // The winning paragraph may be the whole article. Count *other*
        // wrapped paragraphs as direct prose, just like bare siblings.
        let nested: usize = containers()
            .filter(|c| c.id() == id || !wraps_paragraph(*c))
            .map(|c| content(c.id()))
            .sum();
        let direct = content(current).saturating_sub(nested);
        if bytes < ARTICLE_NARROW_MIN_BYTES
            || bytes * 100 < content(current) * ARTICLE_NARROW_SHARE_PERCENT
            || direct * 100 > content(current) * ARTICLE_NARROW_DIRECT_PERCENT
            || node
                .child_elements()
                .any(|c| c.id() != id && headed_records(c, metrics))
        {
            break;
        }
        current = id;
    }
    current
}

/// An `<article>` must hold at least 1/4 of the body prose to be the root.
const ARTICLE_MIN_BODY_SHARE: usize = 4;
const ARTICLE_NARROW_MIN_BYTES: usize = 600;
const ARTICLE_NARROW_SHARE_PERCENT: usize = 80;
/// Above this share of direct block content the parent is itself the body.
const ARTICLE_NARROW_DIRECT_PERCENT: usize = 5;

fn select_article_landmark_id(
    doc: &Html,
    metrics: &HashMap<NodeId, NodeMetrics>,
    body_id: NodeId,
) -> NodeId {
    let node_text_len = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| m.prose_bytes + m.code_bytes)
            .unwrap_or(0)
    };

    let body_text_len = node_text_len(body_id);
    let articles: Vec<(NodeId, usize)> = doc
        .elements()
        .filter(|&(_, el)| el.name() == "article")
        .map(|(node, _)| (node.id(), node_text_len(node.id())))
        .filter(|(_, len)| *len >= 100)
        .collect();

    // A lone or dominant teaser card marked up as <article> is not the page's article.
    if let [(id, len)] = articles[..] {
        if len * ARTICLE_MIN_BODY_SHARE >= body_text_len {
            return id;
        }
    }
    if articles.len() > 1 {
        let total: usize = articles.iter().map(|(_, l)| *l).sum();
        if let Some((best_id, best_len)) = articles.iter().max_by_key(|(_, l)| *l) {
            if *best_len * 100 >= total * 65 && *best_len * ARTICLE_MIN_BODY_SHARE >= body_text_len
            {
                return *best_id;
            }
        }
    }

    if let Some((main_node, main_len)) = doc
        .elements()
        .filter(|&(_, el)| is_main_landmark(el))
        .map(|(node, _)| (node, node_text_len(node.id())))
        .filter(|&(_, len)| len >= 100)
        .max_by_key(|&(_, len)| len)
    {
        if main_len * ARTICLE_MIN_BODY_SHARE >= body_text_len || has_h1_descendant(main_node) {
            return main_node.id();
        }
    }

    let non_link_score = |id: NodeId| {
        metrics
            .get(&id)
            .map(|m| (m.prose_bytes + m.code_bytes).saturating_sub(m.link_text_bytes))
            .unwrap_or(0)
    };
    let body_score = non_link_score(body_id);
    let body_layout_score: usize = doc
        .tree
        .get(body_id)
        .map(|body| {
            // A collection of sections, headed entries or table wrappers
            // cannot lend its combined weight to one minority block.
            body.child_elements()
                .filter(|c| {
                    matches!(c.value(), Node::Element(el) if el.name() == "div")
                        && !wraps_paragraph(*c)
                        && !metrics
                            .get(&c.id())
                            .is_some_and(|m| m.heading_count > 0 && m.link_count == 0)
                        && !c
                            .child_elements()
                            .any(|n| matches!(n.value(), Node::Element(e) if e.name() == "table"))
                })
                .map(|c| non_link_score(c.id()))
                .sum()
        })
        .unwrap_or(0);
    let mut best: Option<(NodeId, usize)> = None;
    for (node, el) in doc.elements() {
        if !matches!(el.name(), "section" | "div") {
            continue;
        }
        let score = non_link_score(node.id());
        if score >= 150 && best.is_none_or(|(_, b)| score > b) {
            best = Some((node.id(), score));
        }
    }
    if let Some((id, score)) = best {
        if doc.tree.get(id).is_some_and(|winner| {
            wraps_paragraph(winner)
                && winner.parent().is_some_and(|parent| {
                    parent
                        .child_elements()
                        .any(|c| c.id() != id && wraps_paragraph(c))
                })
        }) {
            return body_id;
        }
        if score * 2 >= body_score || body_layout_score * 2 >= body_score {
            return id;
        }
    }

    body_id
}

fn summary_heading_reordered_children<'a>(
    node: NodeRef<'a>,
    tag: &str,
) -> Option<Vec<NodeRef<'a>>> {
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
    node: NodeRef<'a>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a>),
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
    node: NodeRef<'a>,
    tag: &str,
    mut f: impl FnMut(NodeRef<'a>),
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

pub(super) fn should_emit_rescued_heading(node: NodeRef<'_>, meta: &RescuedPanelMeta) -> bool {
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

pub(super) fn find_tex_annotation(node: NodeRef<'_>) -> Option<String> {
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

pub(super) fn is_display_math(node: NodeRef<'_>, el: &Element) -> bool {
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

pub(super) fn is_svg_chrome_ancestor(el: &Element) -> bool {
    matches!(el.name(), "a" | "button" | "nav" | "header" | "footer")
        || has_role_token(el, &["button"])
}

pub(super) fn is_css_breadcrumb_container(el: &Element) -> bool {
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

pub(super) fn extract_svg_diagram_summary(node: NodeRef<'_>, el: &Element) -> Option<String> {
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

pub(super) fn collect_svg_text_segments(svg_node: NodeRef<'_>, standalone: bool) -> Vec<String> {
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

fn extract_svg_label(node: NodeRef<'_>, el: &Element) -> Option<String> {
    el.attr("aria-label")
        .and_then(collapse_non_empty)
        .or_else(|| {
            node.children()
                .filter(|child| {
                    matches!(child.value(), Node::Element(e) if e.name() == "title")
                        && !is_hidden_or_inert(*child)
                })
                .find_map(collapsed_node_text)
        })
}

pub(super) fn extract_cell_svg_label(
    node: NodeRef<'_>,
    el: &Element,
    hints: &RenderHints,
) -> Option<String> {
    if el
        .attr("aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        || has_role_token(el, &["presentation", "none", "button"])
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

fn cell_has_visible_text(node: NodeRef<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.value() {
            Node::Text(t)
                if t.chars()
                    .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{feff}')) =>
            {
                return true
            }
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

pub(super) fn subtree_has_table_content(node: NodeRef<'_>, hints: &RenderHints) -> bool {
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
                    || extract_cell_svg_label(node, el, hints).is_some();
            }
            node.children().any(|c| subtree_has_table_content(c, hints))
        }
        _ => node.children().any(|c| subtree_has_table_content(c, hints)),
    }
}

pub(super) fn try_extract_code_gutter_table(
    table: NodeRef<'_>,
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

fn has_gutter_marker(el: &Element) -> bool {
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

pub(super) fn find_code_lang<'a>(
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

pub(super) fn try_extract_equation_layout_table(
    table: NodeRef<'_>,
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

pub(super) fn is_nested_layout_table(table: NodeRef<'_>) -> bool {
    if is_hn_comment_layout_table(table) {
        return true;
    }
    let mut has_nested_table = false;
    let mut has_pre = false;
    let mut has_actions = false;
    let mut nonempty_rows = 0usize;
    let mut active_col: Option<usize> = None;
    let mut multiple_active_cols = false;
    for section in table.children() {
        let Some(tag) = section.value().as_element().map(|e| e.name()) else {
            continue;
        };
        if matches!(tag, "thead" | "caption" | "tfoot") {
            return false;
        }
        let rows: Box<dyn Iterator<Item = NodeRef<'_>>> = match tag {
            "tbody" => Box::new(section.children()),
            "tr" => Box::new(std::iter::once(section)),
            _ => continue,
        };
        for row in rows {
            if !matches!(row.value(), Node::Element(e) if e.name() == "tr") {
                continue;
            }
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
                has_actions |= has_class_token(el, "votelinks") || has_class_token(el, "actions");
                let mut has_visual = false;
                for d in cell.descendants().skip(1) {
                    if let Some(de) = d.value().as_element() {
                        match de.name() {
                            "table" => has_nested_table = true,
                            "pre" => has_pre = true,
                            "img" | "svg" | "math" => has_visual = true,
                            _ => {}
                        }
                    }
                }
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
            if row_has_content {
                nonempty_rows += 1;
            }
        }
    }
    has_nested_table
        || !multiple_active_cols
        || (nonempty_rows == 1 && has_pre)
        || (has_actions
            && table
                .ancestors()
                .any(|a| matches!(a.value(), Node::Element(e) if e.name() == "table")))
}

pub(super) fn parse_table_span_attr(el: &Element, attr: &str) -> usize {
    el.attr(attr)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(32))
        .unwrap_or(1)
}

fn collect_td_math_cell(node: NodeRef<'_>, out: &mut Vec<String>) -> bool {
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

pub(super) fn collect_pre_code_text(node: NodeRef<'_>, out: &mut String) {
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

fn collect_plain_text(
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
                if tag == "table" && !subtree_has_table_content(node, hints) {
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
                    && emit_ltx_note_plain(node, in_interactive, rescued, hints, out)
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

pub(super) fn trim_trailing_spaces(s: &mut String) {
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

pub(super) fn has_class_token(el: &Element, target: &str) -> bool {
    el.attr("class")
        .is_some_and(|c| c.split_whitespace().any(|t| t.eq_ignore_ascii_case(target)))
}

pub(super) fn find_ltx_note_parts(node: NodeRef<'_>) -> Option<(Option<String>, NodeRef<'_>)> {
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

fn emit_ltx_note_plain(
    node: NodeRef<'_>,
    in_interactive: bool,
    rescued: &HashMap<NodeId, RescuedPanelMeta>,
    hints: &RenderHints,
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
        collect_plain_text(child, in_interactive, false, rescued, hints, &mut body);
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

pub(super) fn article_reply_depth(el: &Element) -> Option<u8> {
    if el.name() != "article" {
        return None;
    }
    el.attr("data-depth")
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|&d| (1..=16).contains(&d))
}

pub(super) fn hn_comment_depth(tr_node: NodeRef<'_>) -> Option<u8> {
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
    for section in table.children() {
        let Some(tag) = section.value().as_element().map(|e| e.name()) else {
            continue;
        };
        if matches!(tag, "thead" | "caption" | "tfoot") {
            return false;
        }
        let rows: Box<dyn Iterator<Item = NodeRef<'_>>> = match tag {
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

pub(super) fn normalize_meta_author(raw: &str) -> Option<String> {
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

fn is_iso_ymd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

pub(super) fn normalize_meta_date(raw: &str) -> Option<String> {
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

    #[test]
    fn visible_login_form_metrics_respect_visibility_containers_and_form_scope() {
        // Positive cases: visible <form> with visible password input + visible login submit control.
        for html in [
            r#"<main><form><input type="password" name="pw"><button type="submit">Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button><span>Sign</span> <span>In</span> to App</button></form></main>"#,
            r#"<main><form><input type="password"><input type="submit" value="Login"></form></main>"#,
            r#"<main><form><input type="password"><input type="button" value="Authenticate with SSO"></form></main>"#,
            r#"<main><form><input type="password"><button type="button">Log<br>in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                m.has_visible_login_form,
                "expected has_visible_login_form: {html}"
            );
        }

        // Excluded containers and hidden modals keep has_password_input=true while has_visible_login_form=false.
        for html in [
            r#"<div hidden><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div style="display:none"><form><input type="password"><button>Sign in</button></form></div>"#,
            r#"<div aria-hidden="true"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div class="d-none"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<dialog open><form><input type="password"><button>Sign in</button></form></dialog>"#,
            r#"<dialog><form><input type="password"><button>Sign in</button></form></dialog>"#,
            r#"<div role="dialog"><form><input type="password"><button>Sign in</button></form></div>"#,
            r#"<header><form><input type="password"><button>Log in</button></form></header>"#,
            r#"<nav><form><input type="password"><button>Log in</button></form></nav>"#,
            r#"<aside><form><input type="password"><button>Log in</button></form></aside>"#,
            r#"<div role="navigation"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div role="search"><form><input type="password"><button>Log in</button></form></div>"#,
            r#"<div role="banner"><form><input type="password"><button>Log in</button></form></div>"#,
            // Hidden password input or hidden submit button inside visible form.
            r#"<main><form><input type="password" hidden><button>Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button hidden>Log in</button></form></main>"#,
            r#"<main><form><input type="password"><button><span class="sr-only">Log in</span>Continue</button></form></main>"#,
            // Password input and login button split across two separate forms.
            r#"<main><form><input type="password"></form><form><button>Log in</button></form></main>"#,
            // Non-login button labels and word-boundary false positives.
            r#"<main><form><input type="password"><button>Sign up</button></form></main>"#,
            r#"<main><form><input type="password"><button>Blog in progress</button></form></main>"#,
            r#"<main><form><input type="password"><button>Log into settings</button></form></main>"#,
            r#"<main><form><input type="password"><button>Reauthenticate</button></form></main>"#,
            r#"<main><form><input type="password"><button type="reset">Log in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(
                m.has_password_input,
                "has_password_input must remain untouched: {html}"
            );
            assert!(
                !m.has_visible_login_form,
                "must NOT trigger has_visible_login_form: {html}"
            );
        }

        // Login button without password input.
        let no_pw = ParsedHtml::parse(
            r#"<main><form><input type="text"><button>Log in</button></form></main>"#,
        )
        .text_metrics();
        assert!(!no_pw.has_password_input && !no_pw.has_visible_login_form);
    }

    #[test]
    fn pre_sibling_toolbar_strips_short_control_siblings_and_preserves_code_and_cm_lines() {
        let base = Url::parse("https://docs.example.dev/guide").unwrap();
        let html = r#"<html><body><main>
            <pre>
                <div class="code-header"><span>rust</span><button type="button">Copy</button></div>
                <code class="language-rust">fn direct_sibling() {}</code>
            </pre>
            <pre>
                <div class="wrapper">
                    <div class="toolbar"><span>bash</span><span role="button">Copy</span></div>
                    <code class="language-bash">echo wrapped_sibling</code>
                </div>
            </pre>
            <pre>
                <div class="controls"><label>Wrap</label><input type="checkbox"><select><option>v1</option></select></div>
                <code class="language-sh">ls -la</code>
            </pre>
            <pre>
                <div class="long-note">This explanatory note exceeds thirty-two bytes of prose.<button>Copy</button></div>
                <code class="language-txt">kept_with_note</code>
            </pre>
            <pre>
                <div class="no-control"><span>caption</span></div>
                <code class="language-txt">kept_with_caption</code>
            </pre>
            <pre><code class="language-js"><div class="cm-line"><span role="button">▾</span><span>const cm = 1;</span></div><div class="cm-line"><span>return cm;</span></div></code></pre>
            <pre><div class="cm-line"><button>▾</button><span>bare_pre_cm_line();</span></div></pre>
            <div class="code-block">
                <pre><code class="language-bash">echo external_next_sibling</code></pre>
                <div class="code-toolbar"><button type="button">Copy</button></div>
            </div>
            <div class="code-block">
                <div class="code-header"><span>python</span><button type="button">Copy</button></div>
                <pre><code class="language-python">print("external_prev_sibling")</code></pre>
            </div>
            <div class="code-block">
                <pre><code class="language-sh">echo direct_btn_sibling</code></pre>
                <button type="button">Copy</button>
            </div>
            <section>
                <pre><code class="language-txt">section_code</code></pre>
                <button type="button">SubmitForm</button>
            </section>
            <div class="code-block">
                <pre><code class="language-txt">prose_sibling_code</code></pre>
                <div class="prose-note">This sibling explanation exceeds thirty-two bytes of prose.<button type="button">ActionBtn</button></div>
            </div>
            <div class="cm-editor">
                <div class="cm-gutters"><div class="cm-gutter cm-foldGutter"><span role="button">▾</span></div></div>
                <pre><code class="language-rs"><div class="cm-line"><span>let kept_cm = 2;</span></div></code></pre>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("fn direct_sibling() {}"), "{md}");
        assert!(!md.contains("rust\nfn direct_sibling"), "{md}");
        assert!(md.contains("echo wrapped_sibling"), "{md}");
        assert!(!md.contains("bash\necho wrapped_sibling"), "{md}");
        assert!(md.contains("ls -la"), "{md}");
        assert!(!md.contains("Wrap"), "{md}");
        // > 32 B non-control text sibling keeps its prose while stripping its <button>.
        assert!(
            md.contains("This explanatory note exceeds thirty-two bytes of prose."),
            "{md}"
        );
        assert!(md.contains("kept_with_note"), "{md}");
        // Sibling without interactive control stays intact.
        assert!(md.contains("caption"), "{md}");
        assert!(md.contains("kept_with_caption"), "{md}");
        // CodeMirror `.cm-line` wrappers inside `<code>` and bare `<pre>` stay intact.
        assert!(md.contains("const cm = 1;\nreturn cm;"), "{md}");
        assert!(md.contains("bare_pre_cm_line();"), "{md}");
        // External immediate siblings of `<pre>` inside non-root code wrappers strip Copy buttons
        // while preserving non-empty header caption text (e.g. filenames/language labels).
        assert!(md.contains("echo external_next_sibling"), "{md}");
        assert!(md.contains("print(\"external_prev_sibling\")"), "{md}");
        assert!(md.contains("python"), "{md}");
        assert!(md.contains("echo direct_btn_sibling"), "{md}");
        assert!(!md.contains("Copy"), "{md}");
        // Inverse guards: `<section>` sibling button, > 32 B sibling prose, and CodeMirror editor stay intact.
        assert!(
            md.contains("section_code") && md.contains("SubmitForm"),
            "{md}"
        );
        assert!(
            md.contains("prose_sibling_code")
                && md.contains("This sibling explanation exceeds thirty-two bytes of prose."),
            "{md}"
        );
        assert!(md.contains("let kept_cm = 2;"), "{md}");
    }

    #[test]
    fn repeated_micro_control_pruning_respects_thresholds_exclusions_and_zero_clutter() {
        let base = Url::parse("https://forum.example.org/posts/42?sort=top").unwrap();
        let html = r##"<html><body><main>
            <h1>Thread</h1>
            <h2><a href="#">HeadingAnchor</a> Section</h2>
            <h2><a href="#">HeadingAnchor</a> Section 2</h2>
            <h2><a href="#">HeadingAnchor</a> Section 3</h2>
            <h2><a href="#">HeadingAnchor</a> Section 4</h2>
            <h2><a href="#">HeadingAnchor</a> Section 5</h2>
            <div class="comments">
                <div><p>Comment 1</p><button>Reply</button><button>KeepTwo</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=1">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=1">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 2</p><button>Reply</button><button>KeepTwo</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=2">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=2">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 3</p><button>Reply</button><button href="/go">HrefBtn</button><button>Very long button label over twenty five chars</button><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=3">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=3">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 4</p><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=4">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=4">Upvote</a><a href="#">OnlyFour</a></div>
                <div><p>Comment 5</p><a href="#">Share</a><a href="javascript:void(0)">Bookmark</a><a href="?action=flag&amp;id=5">Flag</a><a href="/posts/42?sort=top&amp;vote=up&amp;cid=5">Upvote</a></div>
            </div>
            <table>
                <thead><tr><th>Name</th><th>Action</th></tr></thead>
                <tbody>
                    <tr><td>A</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>B</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>C</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>D</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                    <tr><td>E</td><td><button>TableAct</button><a href="#">TblLink</a></td></tr>
                </tbody>
            </table>
            <ul>
                <li>Paper 1 <a href="/pdf/2401.0001">[pdf]</a> <a href="../src/a.rs.html">source</a> <a href="#sec-1">Details</a></li>
                <li>Paper 2 <a href="/pdf/2401.0002">[pdf]</a> <a href="../src/b.rs.html">source</a> <a href="#sec-2">Details</a></li>
                <li>Paper 3 <a href="/pdf/2401.0003">[pdf]</a> <a href="../src/c.rs.html">source</a> <a href="#sec-3">Details</a></li>
                <li>Paper 4 <a href="/pdf/2401.0004">[pdf]</a> <a href="../src/d.rs.html">source</a> <a href="#sec-4">Details</a></li>
                <li>Paper 5 <a href="/pdf/2401.0005">[pdf]</a> <a href="../src/e.rs.html">source</a> <a href="#sec-5">Details</a></li>
            </ul>
        </main></body></html>"##;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        assert!(
            doc.warning.is_none(),
            "no warning clutter: {:?}",
            doc.warning
        );
        // Suppressed repeated controls.
        for dropped in ["Reply", "Share", "Bookmark", "Flag", "Upvote"] {
            assert!(
                !doc.content.contains(dropped),
                "should prune {dropped}:\n{}",
                doc.content
            );
        }
        // Thresholds, href-carrying button, and >25 char button preserved.
        assert!(doc.content.contains("KeepTwo"), "{}", doc.content);
        assert!(doc.content.contains("HrefBtn"), "{}", doc.content);
        assert!(
            doc.content
                .contains("Very long button label over twenty five chars"),
            "{}",
            doc.content
        );
        assert!(doc.content.contains("OnlyFour"), "{}", doc.content);
        // Exclusions: headings, tables, and distinct-href `<li>` links preserved.
        assert!(doc.content.contains("HeadingAnchor"), "{}", doc.content);
        assert!(doc.content.contains("TableAct"), "{}", doc.content);
        assert!(doc.content.contains("TblLink"), "{}", doc.content);
        assert_eq!(doc.content.matches("[pdf]").count(), 5, "{}", doc.content);
        assert_eq!(
            doc.content.matches("[source]").count(),
            5,
            "{}",
            doc.content
        );
        assert_eq!(
            doc.content.matches("[Details]").count(),
            5,
            "{}",
            doc.content
        );
    }

    #[test]
    fn discourse_markdown_advertisement_synthesizes_same_origin_raw_and_rejects_invalid() {
        let html = r#"<!doctype html><html><head>
            <meta name="GENERATOR" content="Discourse 3.3.0.beta1 - https://github.com/discourse/discourse">
            <base href="https://cdn.other.example/assets/">
            <title>Topic</title>
        </head><body><main><p>Hello</p></main></body></html>"#;
        let parsed = ParsedHtml::parse(html);

        for (input, expected) in [
            (
                "https://meta.discourse.org/t/12345",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/12345/7",
                "https://meta.discourse.org/raw/12345/7",
            ),
            (
                "https://meta.discourse.org/t/12345/7/",
                "https://meta.discourse.org/raw/12345/7",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345?page=1",
                "https://meta.discourse.org/raw/12345",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9",
                "https://meta.discourse.org/raw/12345/9",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9/",
                "https://meta.discourse.org/raw/12345/9",
            ),
            (
                "https://meta.discourse.org/t/my-topic-slug/12345/9?page=1",
                "https://meta.discourse.org/raw/12345/9",
            ),
        ] {
            let url = Url::parse(input).unwrap();
            assert_eq!(
                parsed
                    .markdown_advertisement(&url, false)
                    .as_ref()
                    .map(Url::as_str),
                Some(expected),
                "input={input}"
            );
        }

        // Non-numeric IDs, extra segments, non-topic paths, paginated pages (>1), post 0, and credentialed URLs must return None.
        for bad in [
            "https://meta.discourse.org/t/not-numeric",
            "https://meta.discourse.org/t/my-slug/not-numeric",
            "https://meta.discourse.org/t/my-slug/12345/not-numeric",
            "https://meta.discourse.org/t/my-slug/12345/0",
            "https://meta.discourse.org/t/12345/0",
            "https://meta.discourse.org/t/my-slug/12345/7/extra",
            "https://meta.discourse.org/t/my-slug/12345?page=2",
            "https://meta.discourse.org/t/my-slug/12345?PAGE=3",
            "https://meta.discourse.org/t/my-slug/12345?page=1&page=2",
            "https://meta.discourse.org/t/my-slug/12345?page=",
            "https://meta.discourse.org/t/my-slug/12345/9?page=2",
            "https://meta.discourse.org/c/general/4",
            "https://meta.discourse.org/raw/12345",
            "https://user:pass@meta.discourse.org/t/slug/12345",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                parsed.markdown_advertisement(&url, false).is_none(),
                "must reject {bad}"
            );
        }

        // Explicit `<link rel="alternate" type="text/markdown">` takes precedence over Discourse synthesis.
        let explicit = ParsedHtml::parse(
            r#"<html><head>
                <meta name="generator" content="Discourse 3.3">
                <link rel="alternate" type="text/markdown" href="/custom.md">
            </head><body></body></html>"#,
        );
        let url = Url::parse("https://meta.discourse.org/t/slug/12345").unwrap();
        assert_eq!(
            explicit
                .markdown_advertisement(&url, false)
                .as_ref()
                .map(Url::as_str),
            Some("https://meta.discourse.org/custom.md")
        );

        // Non-Discourse generator or `<meta>` in `<body>` must not synthesize `/raw/<id>`.
        for ignored_html in [
            r#"<html><head><meta name="generator" content="WordPress 6.5"></head><body></body></html>"#,
            r#"<html><head></head><body><meta name="generator" content="Discourse 3.3"></body></html>"#,
        ] {
            let doc = ParsedHtml::parse(ignored_html);
            assert!(doc.markdown_advertisement(&url, false).is_none());
        }
    }

    #[test]
    fn micro_control_live_check_scales_linearly_on_deeply_nested_dom() {
        let depth = 600usize;
        let buttons = 600usize;
        let mut html = String::with_capacity(depth * 24 + buttons * 32 + 128);
        html.push_str("<!doctype html><html><body><main>");
        for i in 0..depth {
            if i % 2 == 0 {
                html.push_str("<div>");
            } else {
                html.push_str("<marquee>");
            }
        }
        html.push_str("<p>Deeply nested target prose survives intact.</p>");
        for _ in 0..buttons {
            html.push_str("<button type=\"button\">Reply</button>");
        }
        for i in (0..depth).rev() {
            if i % 2 == 0 {
                html.push_str("</div>");
            } else {
                html.push_str("</marquee>");
            }
        }
        html.push_str("</main></body></html>");

        let base = Url::parse("https://deep.example.org/thread").unwrap();
        let started = std::time::Instant::now();
        let (md, _, _, _) = ParsedHtml::parse(&html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "expected linear-time micro-control pruning on deeply nested DOM, took {elapsed:?}"
        );
        assert!(
            md.contains("Deeply nested target prose survives intact."),
            "{md}"
        );
        assert!(!md.contains("Reply"), "{md}");
    }

    #[test]
    fn pre_internal_toolbar_preserves_nested_cm_line_and_nested_pre() {
        let base = Url::parse("https://docs.example.dev/editor").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <pre><code>first()</code><div><div class="cm-line"><button>▾</button>second()</div></div></pre>
            <pre><code>outer_code()</code><div><button>Copy</button><pre><code>nested_pre_code()</code></pre></div></pre>
            <pre><code>with_gutter()</code><div><div class="cm-gutters"><span role="button">▾</span></div><span>gutter_sibling_kept()</span></div></pre>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("first()"), "{md}");
        assert!(
            md.contains("second()"),
            "nested .cm-line must survive: {md}"
        );
        assert!(md.contains("outer_code()"), "{md}");
        assert!(
            md.contains("nested_pre_code()"),
            "nested <pre> must survive: {md}"
        );
        assert!(md.contains("with_gutter()"), "{md}");
        assert!(
            md.contains("gutter_sibling_kept()"),
            "wrapper containing .cm-gutters must survive: {md}"
        );
        assert!(!md.contains("Copy"), "{md}");
        assert!(!md.contains('▾'), "{md}");
    }

    #[test]
    fn external_pre_sibling_toolbar_preserves_figcaption_labels_links_and_filename_headers() {
        let base = Url::parse("https://docs.example.dev/snippets").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <figure>
                <figcaption>Listing 1: <a href="/src/lib.rs">src/lib.rs</a> <button type="button">Copy</button></figcaption>
                <pre><code class="language-rust">pub fn fig_code() {}</code></pre>
            </figure>
            <div class="code-block">
                <label>Configuration File</label>
                <pre><code class="language-toml">key = "val"</code></pre>
            </div>
            <div class="code-block">
                <div class="code-header"><a href="/blob/main/app.rs">app.rs</a><button type="button">CopyLinkHdr</button></div>
                <pre><code class="language-rust">fn linked_header() {}</code></pre>
            </div>
            <div class="code-block">
                <div class="code-header"><span>src/main.rs</span><button type="button">CopyFileBtn</button></div>
                <pre><code class="language-rust">fn filename_header() {}</code></pre>
            </div>
            <div class="code-block">
                <pre><code class="language-sh">echo pure_toolbar</code></pre>
                <div class="code-toolbar"><button type="button">CopyPure</button></div>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        // `<figcaption>` with navigable link stays intact.
        assert!(md.contains("Listing 1:"), "{md}");
        assert!(
            md.contains("[src/lib.rs](https://docs.example.dev/src/lib.rs)"),
            "{md}"
        );
        assert!(md.contains("pub fn fig_code() {}"), "{md}");
        // `<label>` caption stays intact.
        assert!(md.contains("Configuration File"), "{md}");
        // External sibling containing a navigable `<a href="...">` is excluded from toolbar detaching.
        assert!(
            md.contains("[app.rs](https://docs.example.dev/blob/main/app.rs)"),
            "{md}"
        );
        assert!(md.contains("CopyLinkHdr"), "{md}");
        // External sibling header with filename text + button detaches ONLY the button, keeping `src/main.rs`.
        assert!(md.contains("src/main.rs"), "filename must survive: {md}");
        assert!(
            !md.contains("CopyFileBtn"),
            "copy button inside header must be detached: {md}"
        );
        // Pure control toolbar with zero non-control text is detached completely.
        assert!(md.contains("echo pure_toolbar"), "{md}");
        assert!(!md.contains("CopyPure"), "{md}");
    }

    #[test]
    fn repeated_micro_controls_preserve_global_distinct_fragments_and_form_buttons() {
        let base = Url::parse("https://docs.example.org/spec").unwrap();
        let html = r##"<!doctype html><html><body><main>
            <h1>Specification</h1>
            <p>Clause A (<a href="#note-1">[1]</a>, see <a href="#sec-1">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause B (<a href="#note-2">[1]</a>, see <a href="#sec-2">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause C (<a href="#note-3">[1]</a>, see <a href="#sec-3">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause D (<a href="#note-4">[1]</a>, see <a href="#sec-4">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <p>Clause E (<a href="#note-5">[1]</a>, see <a href="#sec-5">here</a>, <a href="#sec-ref">Section 2.5</a>).</p>
            <div class="actions"><a href="#dup">SameFrag</a></div>
            <form action="/a"><input name="item" value="1"><button type="button">Apply</button></form>
            <form action="/b"><input name="item" value="2"><button type="button">Apply</button></form>
            <form action="/c"><input name="item" value="3"><button type="button">Apply</button></form>
            <div>
                <button type="submit">SaveRow</button>
                <button type="submit">SaveRow</button>
                <button type="submit">SaveRow</button>
                <button formaction="/x">RunTask</button>
                <button formaction="/y">RunTask</button>
                <button formaction="/z">RunTask</button>
                <button type="button">NoiseBtn</button>
                <button type="button">NoiseBtn</button>
                <button type="button">NoiseBtn</button>
            </div>
        </main></body></html>"##;

        let doc = crate::extract::extract_document(
            html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        // Distinct `#fragment` anchors and repeated inline prose cross-references are preserved
        // (first same-page fragment keeps its link target; repeats keep clean inline text).
        assert_eq!(doc.content.matches("[1]").count(), 5, "{}", doc.content);
        assert_eq!(doc.content.matches("[here]").count(), 5, "{}", doc.content);
        assert!(
            doc.content.contains("[Section 2.5](#sec-ref)"),
            "{}",
            doc.content
        );
        assert_eq!(
            doc.content.matches("Section 2.5").count(),
            5,
            "{}",
            doc.content
        );
        // Standalone repeated anchors pointing to the exact same `#dup` fragment are still pruned.
        assert!(!doc.content.contains("SameFrag"), "{}", doc.content);
        // Buttons inside `<form>`, with `type="submit"`, or with `formaction` are preserved.
        assert!(doc.content.contains("Apply"), "{}", doc.content);
        assert!(doc.content.contains("SaveRow"), "{}", doc.content);
        assert!(doc.content.contains("RunTask"), "{}", doc.content);
        // Plain repeated buttons outside forms are still pruned.
        assert!(!doc.content.contains("NoiseBtn"), "{}", doc.content);
    }

    #[test]
    fn external_pre_sibling_toolbar_preserves_wrapped_oversized_controls() {
        let base = Url::parse("https://docs.example.dev/toolbar").unwrap();
        let html = r#"<!doctype html><html><body><main>
            <div class="code-block">
                <pre><code class="language-rust">fn kept_with_oversized() {}</code></pre>
                <div><button>Very long descriptive action label over thirty two bytes</button></div>
            </div>
            <div class="code-block">
                <pre><code class="language-rust">fn kept_with_mixed() {}</code></pre>
                <div><button>CopyMix</button><button>Another very long descriptive button label exceeding limit</button></div>
            </div>
        </main></body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("fn kept_with_oversized() {}"), "{md}");
        assert!(
            md.contains("Very long descriptive action label over thirty two bytes"),
            "wrapped oversized button must survive external toolbar pruning: {md}"
        );
        assert!(md.contains("fn kept_with_mixed() {}"), "{md}");
        assert!(
            md.contains("Another very long descriptive button label exceeding limit"),
            "oversized sibling control in mixed wrapper must survive: {md}"
        );
        assert!(
            !md.contains("CopyMix"),
            "short control in mixed wrapper is still pruned: {md}"
        );
    }

    #[test]
    fn visible_password_input_metric_tracks_visibility_and_excluded_containers() {
        // Standalone visible password input (even outside <form> or with non-login submit) sets has_visible_password_input.
        for html in [
            r#"<main><input type="password" name="pw"></main>"#,
            r#"<main><form><input type="password"><button>Sign up</button></form></main>"#,
            r#"<main><form><input type="password"><button>Log in</button></form></main>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                m.has_visible_password_input,
                "expected has_visible_password_input: {html}"
            );
        }

        // Hidden elements and excluded chrome containers keep has_visible_password_input == false.
        for html in [
            r#"<div hidden><input type="password"></div>"#,
            r#"<div style="display:none"><input type="password"></div>"#,
            r#"<div aria-hidden="true"><input type="password"></div>"#,
            r#"<main><input type="password" hidden></main>"#,
            r#"<header><input type="password"></header>"#,
            r#"<nav><input type="password"></nav>"#,
            r#"<aside><input type="password"></aside>"#,
            r#"<dialog open><input type="password"></dialog>"#,
            r#"<div role="dialog"><input type="password"></div>"#,
            r#"<div role="navigation"><input type="password"></div>"#,
        ] {
            let m = ParsedHtml::parse(html).text_metrics();
            assert!(m.has_password_input, "expected has_password_input: {html}");
            assert!(
                !m.has_visible_password_input,
                "must NOT set has_visible_password_input: {html}"
            );
        }
    }

    #[test]
    fn closed_details_hides_non_summary_login_forms_while_open_details_exposes_them() {
        let closed = r#"<main><p>Short article.</p><details><summary>Account</summary><form><input type="password"><button>Sign in</button></form></details></main>"#;
        let mc = ParsedHtml::parse(closed).text_metrics();
        assert!(mc.has_password_input);
        assert!(!mc.has_visible_password_input);
        assert!(!mc.has_visible_login_form);

        let open = r#"<main><p>Short article.</p><details open><summary>Account</summary><form><input type="password"><button>Sign in</button></form></details></main>"#;
        let mo = ParsedHtml::parse(open).text_metrics();
        assert!(mo.has_password_input);
        assert!(mo.has_visible_password_input);
        assert!(mo.has_visible_login_form);

        // Only the first direct `<summary>` child is visible in a closed `<details>`.
        let second_summary = r#"<main><details><summary>First</summary><summary><form><input type="password"><button>Log in</button></form></summary></details></main>"#;
        let ms = ParsedHtml::parse(second_summary).text_metrics();
        assert!(ms.has_password_input);
        assert!(!ms.has_visible_password_input);
        assert!(!ms.has_visible_login_form);
    }

    #[test]
    fn deeply_nested_hidden_divs_wrapping_h1_prune_in_linear_time() {
        let depth = 1_400usize;
        let mut html = String::with_capacity(depth * 25 + 64);
        html.push_str("<!doctype html><html><body>");
        for _ in 0..depth {
            html.push_str("<div class=\"hidden\">");
        }
        html.push_str("<h1>Heading</h1><p>Protected prose.</p>");
        for _ in 0..depth {
            html.push_str("</div>");
        }
        html.push_str("</body></html>");

        let base = Url::parse("https://deep.example.org/hidden-h1").unwrap();
        let started = std::time::Instant::now();
        let (md, _, _, _) = ParsedHtml::parse(&html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "expected O(N) pruning on deep hidden chain with <h1>, took {elapsed:?}"
        );
        assert!(md.contains("Heading"), "{md}");
        assert!(md.contains("Protected prose."), "{md}");
    }

    #[test]
    fn whitespace_padded_aria_roles_preserve_external_tablist_and_landmark_parents() {
        let base = Url::parse("https://docs.example.dev/tabs").unwrap();
        let html = r#"<!doctype html><html><body>
            <div role=" main ">
                <div class="code-tabs">
                    <div role=" tablist "><button type="button">RustTab</button><button type="button">GoTab</button></div>
                    <pre><code class="language-rust">fn tab_code() {}</code></pre>
                </div>
                <div class="code-block">
                    <div class="code-toolbar"><span role=" button ">CopyTrim</span></div>
                    <pre><code class="language-rust">fn trimmed_btn() {}</code></pre>
                </div>
                <pre><code class="language-rust">fn main_sibling() {}</code></pre>
                <button type="button">MainAction</button>
            </div>
        </body></html>"#;

        let (md, _, _, _) = ParsedHtml::parse(html).into_markdown_with_gates(
            ExtractionScope::Clean,
            RevealPolicy::None,
            &base,
            true,
            true,
        );
        assert!(md.contains("RustTab"), "padded tablist must survive: {md}");
        assert!(md.contains("GoTab"), "padded tablist must survive: {md}");
        assert!(md.contains("fn tab_code() {}"), "{md}");
        assert!(md.contains("fn trimmed_btn() {}"), "{md}");
        assert!(
            !md.contains("CopyTrim"),
            "padded role=\" button \" toolbar control must be pruned: {md}"
        );
        assert!(
            md.contains("MainAction"),
            "padded role=\" main \" parent must not treat sibling button as code toolbar: {md}"
        );
    }

    #[test]
    fn article_scope_matches_whitespace_padded_and_mixed_case_main_landmark() {
        let base = Url::parse("https://docs.example.dev/guide").unwrap();
        let make_html = |role: &str| {
            format!(
                r#"<!doctype html><html><body>
                <section class="intro-shell"><p>{filler}</p></section>
                <div role="{role}">
                    <h1>Guide</h1>
                    <p>Primary guide body with plenty of substantive prose so it exceeds the one hundred byte article root landmark threshold comfortably.</p>
                </div>
            </body></html>"#,
                filler = "Peripheral marketing copy outside the main landmark. ".repeat(8),
            )
        };

        let render = |role: &str| {
            ParsedHtml::parse(&make_html(role))
                .into_markdown_with_gates(
                    ExtractionScope::Article,
                    RevealPolicy::None,
                    &base,
                    true,
                    true,
                )
                .0
        };

        let canonical = render("main");
        assert!(canonical.contains("Primary guide body"), "{canonical}");
        assert!(
            !canonical.contains("Peripheral marketing copy"),
            "article scope should isolate role=\"main\": {canonical}"
        );
        assert_eq!(render(" main "), canonical);
        assert_eq!(render(" MAIN "), canonical);
        assert_eq!(render("region main"), canonical);
        assert!(
            render("note").contains("Peripheral marketing copy"),
            "control without main role should fall back to longer section"
        );
    }

    #[test]
    fn aria_table_grid_and_treegrid_preserve_repeated_button_cells_like_native_table() {
        let base = Url::parse("https://status.example.dev/plans").unwrap();
        let native_html = r#"<!doctype html><html><body><main>
            <table>
                <thead><tr><th>Plan</th><th>Status</th></tr></thead>
                <tbody>
                    <tr><td>Starter</td><td><button type="button">Available</button></td></tr>
                    <tr><td>Pro</td><td><button type="button">Available</button></td></tr>
                    <tr><td>Enterprise</td><td><button type="button">Available</button></td></tr>
                </tbody>
            </table>
        </main></body></html>"#;

        let make_aria_html = |role: &str, cell_role: &str| {
            format!(
                r#"<!doctype html><html><body><main>
                <div role="{role}">
                    <div role="row">
                        <div role="columnheader">Plan</div>
                        <div role="columnheader">Status</div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Starter</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Pro</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                    <div role="row">
                        <div role="{cell_role}">Enterprise</div>
                        <div role="{cell_role}"><button type="button">Available</button></div>
                    </div>
                </div>
            </main></body></html>"#
            )
        };

        let find_opts = crate::extract::ExtractOptions {
            find: Some("Available".into()),
            ..Default::default()
        };
        let native_doc = crate::extract::extract_document(
            native_html,
            &base,
            Some("text/html"),
            &crate::extract::ExtractOptions::default(),
        )
        .unwrap();
        let native_find =
            crate::extract::extract_document(native_html, &base, Some("text/html"), &find_opts)
                .unwrap();
        assert_eq!(
            native_find.find_result.as_ref().map(|r| r.total_matches),
            Some(3),
            "{}",
            native_doc.content
        );

        for (role, cell_role) in [
            ("grid", "gridcell"),
            (" grid ", "gridcell"),
            ("table", "cell"),
            ("treegrid", "gridcell"),
        ] {
            let html = make_aria_html(role, cell_role);
            let doc = crate::extract::extract_document(
                &html,
                &base,
                Some("text/html"),
                &crate::extract::ExtractOptions::default(),
            )
            .unwrap();
            assert_eq!(
                doc.content, native_doc.content,
                "ARIA role={role:?} must match native <table> output:\n{}",
                doc.content
            );
            let found =
                crate::extract::extract_document(&html, &base, Some("text/html"), &find_opts)
                    .unwrap();
            assert_eq!(
                found.find_result.as_ref().map(|r| r.total_matches),
                Some(3),
                "ARIA role={role:?} --find Available must return 3 matches:\n{}",
                doc.content
            );
        }

        // Inverse control: repeated micro-control buttons outside a table/grid are still pruned.
        let outside_html = r#"<!doctype html><html><body><main>
            <h1>Plans</h1>
            <p>Starter tier <button type="button">Available</button></p>
            <p>Pro tier <button type="button">Available</button></p>
            <p>Enterprise tier <button type="button">Available</button></p>
        </main></body></html>"#;
        let outside_find =
            crate::extract::extract_document(outside_html, &base, Some("text/html"), &find_opts)
                .unwrap();
        assert_eq!(
            outside_find.find_result.as_ref().map(|r| r.total_matches),
            Some(0),
            "repeated buttons outside tables/grids should still be suppressed"
        );
    }
}
