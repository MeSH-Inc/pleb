use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::rc::Rc;
use url::Url;

use super::html_tree::{has_ancestor_tag, Element, Html, Node, NodeRef};

use super::dom::{
    collapse_inline_whitespace, collapse_non_empty, collapsed_node_text, has_class_token,
    parse_html_dimension, resolve_img_src, resolve_picture_image,
};
use super::url::{ResolvedUrl, UrlBudget};

/// Number of `ResourceKind` variants, the most a kind filter can list.
pub const RESOURCE_KIND_COUNT: usize = 6;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Diagram,
    Image,
    Transcript,
    Document,
    Dataset,
    Schema,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Diagram => "diagram",
            Self::Image => "image",
            Self::Transcript => "transcript",
            Self::Document => "document",
            Self::Dataset => "dataset",
            Self::Schema => "schema",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResourceSalience {
    High,
    Medium,
}

impl ResourceSalience {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ResourceDescriptor {
    pub identifier: String,
    pub kind: ResourceKind,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section_heading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<(u32, u32)>,
    pub salience: ResourceSalience,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// SHA-256 of the staged bytes; present only once the resource is staged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_sha256: Option<String>,
}

const IMAGE_NOISE_URL_PATTERNS: &[&str] = &[
    "shields.io",
    "badgen.net",
    "codecov.io",
    "coveralls.io",
    "badge",
    "avatar",
    "gravatar",
    "profileicon",
    "communityicon",
    "usericon",
    "emoji",
    "1x1",
];

/// Compute a deterministic URL-derived resource identifier (`r_<8hex>`) so resource IDs stay
/// stable across re-fetches even when surrounding feed items shift.
pub fn resource_identifier(url: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, url.as_bytes());
    let b = digest.as_ref();
    format!("r_{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
}

const TECHNICAL_VISUAL_EXACT_TOKENS: &[&str] = &[
    "diagram",
    "diagrams",
    "arch",
    "architecture",
    "flow",
    "flowchart",
    "flowcharts",
    "workflow",
    "dataflow",
    "statemachine",
    "chart",
    "charts",
    "barchart",
    "linechart",
    "piechart",
    "plot",
    "plots",
    "scatter",
    "histogram",
    "graph",
    "graphs",
    "flamegraph",
    "flamegraphs",
    "callgraph",
    "bench",
    "benchmark",
    "benchmarks",
    "schema",
    "schemas",
    "erd",
    "topology",
    "topologies",
    "pipeline",
    "pipelines",
    "sequence",
    "uml",
    "mermaid",
    "graphviz",
];

const MAX_RESOURCE_CONTEXT_BYTES: usize = 512;

fn cap_resource_context(raw: String) -> Rc<str> {
    if raw.len() <= MAX_RESOURCE_CONTEXT_BYTES {
        return Rc::from(raw);
    }
    let end = super::floor_char_boundary(&raw, MAX_RESOURCE_CONTEXT_BYTES);
    Rc::from(raw[..end].trim_end())
}

pub(crate) fn index_resources_in_subtree(
    doc: &Html,
    root: NodeRef<'_>,
    base_url: &Url,
    budget: &UrlBudget,
) -> Vec<ResourceDescriptor> {
    let mut ctx = ResourceIndexContext {
        base_url,
        budget,
        current_heading: None,
        seen_urls: HashSet::new(),
        resources: Vec::new(),
    };
    walk_for_resources(root, &mut ctx);
    ctx.current_heading = None;
    index_head_metadata(doc, &mut ctx);
    ctx.resources
}

fn index_head_metadata(doc: &Html, ctx: &mut ResourceIndexContext<'_>) {
    let (mut pdf_url, mut citation_title) = (None, None);
    let mut alt_feeds: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for (node, el) in doc.elements() {
        let name = el.name();
        if !matches!(name, "meta" | "link") || !has_ancestor_tag(node, "head") {
            continue;
        }
        if name == "meta" {
            let (Some(meta_name), Some(content)) = (
                el.attr("name").map(str::trim),
                el.attr("content").map(str::trim).filter(|s| !s.is_empty()),
            ) else {
                continue;
            };
            if pdf_url.is_none() && meta_name.eq_ignore_ascii_case("citation_pdf_url") {
                pdf_url = Some(content);
            } else if citation_title.is_none() && meta_name.eq_ignore_ascii_case("citation_title") {
                citation_title = collapse_non_empty(content);
            }
        } else {
            let (Some(rel), Some(raw_type), Some(href)) =
                (el.attr("rel"), el.attr("type"), el.attr("href"))
            else {
                continue;
            };
            if !rel
                .split_ascii_whitespace()
                .any(|token| token.eq_ignore_ascii_case("alternate"))
            {
                continue;
            }
            let mime = super::extract_mime(Some(raw_type));
            if !matches!(
                mime.as_deref(),
                Some("application/rss+xml" | "application/atom+xml" | "application/feed+json")
            ) {
                continue;
            }
            if let Some(url) = resolve_http_url(href, ctx) {
                alt_feeds.push((
                    url.to_string(),
                    mime,
                    el.attr("title").and_then(collapse_non_empty),
                ));
            }
        }
    }
    if let Some(resolved_url) = pdf_url.and_then(|raw| resolve_http_url(raw, ctx)) {
        ctx.push(
            ResourceKind::Document,
            resolved_url.to_string(),
            Some("application/pdf".to_string()),
            citation_title.or_else(|| Some("PDF".to_string())),
            None,
            ResourceSalience::High,
        );
    }
    for (url, mime, title) in alt_feeds {
        ctx.push(
            ResourceKind::Document,
            url,
            mime,
            title,
            None,
            ResourceSalience::Medium,
        );
    }
}

struct ResourceIndexContext<'a> {
    base_url: &'a Url,
    budget: &'a UrlBudget,
    current_heading: Option<Rc<str>>,
    seen_urls: HashSet<String>,
    resources: Vec<ResourceDescriptor>,
}

impl ResourceIndexContext<'_> {
    fn push(
        &mut self,
        kind: ResourceKind,
        url: String,
        mime_hint: Option<String>,
        label: Option<String>,
        dimensions: Option<(u32, u32)>,
        salience: ResourceSalience,
    ) {
        if self.seen_urls.contains(&url) {
            return;
        }
        let identifier = resource_identifier(&url);
        let resource = ResourceDescriptor {
            identifier,
            kind,
            url,
            mime_hint,
            section_heading: self.current_heading.as_deref().map(str::to_owned),
            label,
            dimensions,
            salience,
            staged_path: None,
            byte_count: None,
            content_type: None,
            acquired_sha256: None,
        };
        if self.budget.retain(super::url::wire_size(&resource) + 1) {
            self.seen_urls.insert(resource.url.clone());
            self.resources.push(resource);
        }
    }
}

fn walk_for_resources(root: NodeRef<'_>, ctx: &mut ResourceIndexContext<'_>) {
    enum Step<'a> {
        Enter {
            node: NodeRef<'a>,
            in_figure: bool,
            in_article: bool,
            caption_idx: Option<usize>,
        },
        RestoreHeading(Option<Rc<str>>),
        PopCaption,
    }

    let mut captions: Vec<Rc<str>> = Vec::new();
    let mut stack: Vec<Step<'_>> = vec![Step::Enter {
        node: root,
        in_article: false,
        in_figure: false,
        caption_idx: None,
    }];

    while let Some(step) = stack.pop() {
        let (node, in_figure, in_article, caption_idx) = match step {
            Step::RestoreHeading(saved) => {
                ctx.current_heading = saved;
                continue;
            }
            Step::PopCaption => {
                captions.pop();
                continue;
            }
            Step::Enter {
                node,
                in_article,
                in_figure,
                caption_idx,
            } => (node, in_figure, in_article, caption_idx),
        };

        let Node::Element(el) = node.value() else {
            for child in node.children().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_article,
                    in_figure,
                    caption_idx,
                });
            }
            continue;
        };

        let tag = el.name();
        let in_article = in_article || matches!(tag, "article" | "main");
        if matches!(tag, "script" | "style" | "noscript" | "template") {
            continue;
        }

        if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
            if let Some(heading) = collapsed_node_text(node) {
                ctx.current_heading = Some(cap_resource_context(heading));
            }
        }

        if matches!(tag, "article" | "li") {
            let saved_heading = ctx.current_heading.clone();
            if tag == "article" {
                if let Some(heading) = first_article_heading(node) {
                    ctx.current_heading = Some(cap_resource_context(heading));
                }
            }
            stack.push(Step::RestoreHeading(saved_heading));
            for child in node.children().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_article,
                    in_figure,
                    caption_idx,
                });
            }
            continue;
        }

        if tag == "figure" || has_class_token(el, "figure") {
            let next_caption_idx = if let Some(caption) = find_figcaption_text(node) {
                let idx = captions.len();
                captions.push(cap_resource_context(caption));
                stack.push(Step::PopCaption);
                Some(idx)
            } else {
                None
            };
            for child in node.children().rev() {
                stack.push(Step::Enter {
                    node: child,
                    in_article,
                    in_figure: true,
                    caption_idx: next_caption_idx,
                });
            }
            continue;
        }

        let current_caption = caption_idx.and_then(|idx| captions.get(idx).map(Rc::as_ref));

        if tag == "picture" {
            if let Some((src, alt, title)) = resolve_picture_image(node) {
                maybe_index_image(
                    src,
                    alt,
                    title,
                    node,
                    (in_figure, in_article),
                    current_caption,
                    ctx,
                );
            }
            continue;
        }

        if tag == "img" {
            if let Some(src) = resolve_img_src(el) {
                maybe_index_image(
                    src,
                    el.attr("alt"),
                    el.attr("title"),
                    node,
                    (in_figure, in_article),
                    current_caption,
                    ctx,
                );
            }
            continue;
        }

        if matches!(tag, "object" | "embed") {
            if let Some(url) = embedded_svg_src(el, ctx.base_url, ctx.budget)
                .and_then(|src| resolve_http_url(src, ctx))
            {
                let label = embedded_svg_label(el, current_caption);
                ctx.push(
                    ResourceKind::Diagram,
                    url.to_string(),
                    Some("image/svg+xml".to_owned()),
                    label,
                    None,
                    ResourceSalience::High,
                );
                continue;
            }
        }

        if tag == "track" {
            maybe_index_track(el, ctx);
            continue;
        }

        if tag == "a" {
            maybe_index_anchor(node, el, ctx);
        }

        for child in node.children().rev() {
            stack.push(Step::Enter {
                node: child,
                in_article,
                in_figure,
                caption_idx,
            });
        }
    }
}

fn first_article_heading(root: NodeRef<'_>) -> Option<String> {
    let mut stack: Vec<NodeRef<'_>> = root.children().rev().collect();
    while let Some(child) = stack.pop() {
        if let Node::Element(el) = child.value() {
            let tag = el.name();
            if matches!(
                tag,
                "article" | "script" | "style" | "noscript" | "template" | "svg"
            ) {
                continue;
            }
            let is_heading = matches!(tag, "h1" | "h2" | "h3")
                || el
                    .attr("role")
                    .is_some_and(|r| r.eq_ignore_ascii_case("heading"))
                || el
                    .attr("slot")
                    .is_some_and(|s| s.eq_ignore_ascii_case("title"));
            if is_heading {
                if let Some(heading) = collapsed_node_text(child) {
                    return Some(heading);
                }
            }
        }
        for gc in child.children().rev() {
            stack.push(gc);
        }
    }
    None
}

pub(super) fn embedded_svg_src<'a>(
    el: &'a Element,
    base_url: &Url,
    budget: &UrlBudget,
) -> Option<&'a str> {
    let src = el.attr(if el.name() == "object" { "data" } else { "src" })?;
    let src = src.trim();
    if src.is_empty() || src.starts_with('#') {
        return None;
    }
    let url = budget.join(src, base_url)?;
    if !matches!(url.scheme(), "http" | "https")
        && !(base_url.scheme() == "pleb-offline" && Url::parse(src).is_err())
    {
        return None;
    }
    if (super::extract_mime(el.attr("type")).as_deref() != Some("image/svg+xml")
        && !url.path().to_ascii_lowercase().ends_with(".svg"))
        || ["width", "height"].iter().any(|attr| {
            el.attr(attr)
                .and_then(parse_html_dimension)
                .is_some_and(|px| px <= 1)
        })
        || has_image_noise_class(el)
        || is_image_noise_url(&url)
    {
        return None;
    }
    Some(src)
}

pub(super) fn embedded_svg_label(el: &Element, caption: Option<&str>) -> Option<String> {
    caption
        .map(str::to_owned)
        .or_else(|| el.attr("aria-label").and_then(collapse_non_empty))
        .or_else(|| el.attr("title").and_then(collapse_non_empty))
}

fn adjacent_diagram_cue(node: NodeRef<'_>) -> bool {
    // Inspect only a bounded caption prefix, never the enclosing article.
    let cue = |sibling: NodeRef<'_>| {
        if !sibling
            .value()
            .as_element()
            .is_some_and(|e| matches!(e.name(), "p" | "figcaption"))
        {
            return false;
        }
        let text: String = sibling
            .descendants()
            .take(16)
            .filter_map(|n| n.value().as_text())
            .flat_map(|t| t.text.chars())
            .take(128)
            .collect();
        let mut words = text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .take(6);
        words.any(|w| w.eq_ignore_ascii_case("diagram") || w.eq_ignore_ascii_case("figure"))
    };
    let visible = |n: &NodeRef<'_>| {
        !matches!(n.value(), Node::Comment(_))
            && !n
                .value()
                .as_text()
                .is_some_and(|t| t.text.trim().is_empty())
    };
    node.next_siblings().find(visible).is_some_and(cue)
        || node.prev_siblings().find(visible).is_some_and(cue)
}

fn maybe_index_image(
    raw_src: &str,
    alt: Option<&str>,
    title: Option<&str>,
    node: NodeRef<'_>,
    (in_figure, in_article): (bool, bool),
    figure_caption: Option<&str>,
    ctx: &mut ResourceIndexContext<'_>,
) {
    let el = node
        .value()
        .as_element()
        .filter(|e| e.name() == "img")
        .or_else(|| {
            node.child_elements()
                .filter_map(|child| child.value().as_element())
                .find(|e| e.name() == "img")
        });
    if let Some(img_el) = el {
        if img_el.attr("role").is_some_and(|r| {
            let t = r.trim();
            t.eq_ignore_ascii_case("presentation") || t.eq_ignore_ascii_case("none")
        }) {
            return;
        }
        if super::dom::is_aria_hidden_true(img_el) {
            return;
        }
        if has_image_noise_class(img_el) {
            return;
        }
    }

    let css = |key: &str| {
        el?.attr("style")?
            .split(';')
            .filter_map(|s| s.split_once(':'))
            .filter(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| super::dom::css_priority(v))
            // The last declaration wins within a priority level.
            .max_by_key(|(_, important)| *important)
            .map(|(value, _)| value)
    };
    let dimension = |key: &str| {
        css(key)
            .and_then(parse_html_dimension)
            .or_else(|| el?.attr(key).and_then(parse_html_dimension))
    };
    let width = dimension("width");
    let height = dimension("height");

    if width.is_some_and(|w| w < 100) || height.is_some_and(|h| h < 80) {
        return;
    }

    let Some(resolved_url) = resolve_http_url(raw_src, ctx) else {
        return;
    };

    if is_image_noise_url(&resolved_url) {
        return;
    }

    let alt_clean = alt.and_then(collapse_non_empty);
    if alt_clean.is_none()
        && resolved_url
            .path()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| {
                matches!(
                    token.to_ascii_lowercase().as_str(),
                    "crest"
                        | "badge"
                        | "emblem"
                        | "tracker"
                        | "icon"
                        | "icons"
                        | "logo"
                        | "logos"
                        | "sprite"
                )
            })
    {
        return;
    }
    let title_clean = title.and_then(collapse_non_empty);
    let label = if in_figure {
        figure_caption
            .and_then(collapse_non_empty)
            .or_else(|| alt_clean.clone())
            .or(title_clean)
    } else {
        alt_clean.clone().or(title_clean)
    };

    let large_dims = width.is_some_and(|w| w >= 300) && height.is_some_and(|h| h >= 150);
    if !in_figure
        && !large_dims
        && label
            .as_deref()
            .is_some_and(|l| l.to_ascii_lowercase().ends_with(" avatar"))
    {
        return;
    }
    let mime_hint = infer_image_mime(resolved_url.path());
    let is_svg = mime_hint.as_deref() == Some("image/svg+xml");
    let is_diagram = has_technical_visual_cue(label.as_deref(), resolved_url.path())
        || (in_article
            && alt_clean.is_none()
            && mime_hint.is_some()
            && (in_figure || adjacent_diagram_cue(node)))
        || (is_svg && (in_figure || large_dims));

    // Article illustrations often have no alt text or intrinsic dimensions.
    // A short, explicit label by itself remains weak evidence of salience.
    let responsive_article_image = in_article
        && !alt.is_some_and(|s| s.trim().is_empty())
        && !is_svg
        && mime_hint.is_some()
        && el.is_some_and(|e| {
            let wide = css("width")
                .or_else(|| e.attr("width"))
                .and_then(|w| w.trim().strip_suffix('%'))
                .and_then(|n| n.parse::<f32>().ok())
                .is_some_and(|w| w >= 50.);
            wide || (width.is_none()
                && height.is_none()
                && e.attr("alt").is_none()
                && e.attr("width").is_none()
                && css("width").is_none())
        });
    let (kind, salience) = if is_diagram {
        (ResourceKind::Diagram, ResourceSalience::High)
    } else if responsive_article_image
        || ((in_figure || large_dims) && label.as_ref().is_some_and(|l| l.len() >= 10))
        || alt_clean.as_ref().is_some_and(|a| a.len() >= 16)
    {
        (ResourceKind::Image, ResourceSalience::Medium)
    } else {
        return;
    };

    let dimensions = match (width, height) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    };

    ctx.push(
        kind,
        resolved_url.to_string(),
        mime_hint,
        label,
        dimensions,
        salience,
    );
}

fn maybe_index_track(el: &Element, ctx: &mut ResourceIndexContext<'_>) {
    let Some(raw_src) = el.attr("src").map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(resolved_url) = resolve_http_url(raw_src, ctx) else {
        return;
    };
    let path_lower = resolved_url.path().to_ascii_lowercase();
    let is_caption_ext = path_lower.ends_with(".vtt") || path_lower.ends_with(".srt");

    let kind_ok = match el.attr("kind").map(str::trim) {
        None | Some("") => true,
        Some(k) => {
            k.eq_ignore_ascii_case("captions")
                || k.eq_ignore_ascii_case("subtitles")
                || k.eq_ignore_ascii_case("descriptions")
        }
    };

    if !kind_ok && !is_caption_ext {
        return;
    }

    let label = el
        .attr("label")
        .and_then(collapse_non_empty)
        .or_else(|| el.attr("srclang").and_then(collapse_non_empty));

    let mime_hint = if path_lower.ends_with(".srt") {
        Some("application/x-subrip".to_string())
    } else {
        Some("text/vtt".to_string())
    };

    ctx.push(
        ResourceKind::Transcript,
        resolved_url.to_string(),
        mime_hint,
        label,
        None,
        ResourceSalience::High,
    );
}

fn maybe_index_anchor(node: NodeRef<'_>, el: &Element, ctx: &mut ResourceIndexContext<'_>) {
    let Some(raw_href) = el.attr("href").map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if raw_href.starts_with('#') {
        return;
    }
    let Some(resolved_url) = resolve_http_url(raw_href, ctx) else {
        return;
    };
    let Some((kind, mime_hint)) = classify_linked_artifact_url(&resolved_url) else {
        return;
    };

    let label = collapsed_node_text(node).or_else(|| el.attr("title").and_then(collapse_non_empty));

    ctx.push(
        kind,
        resolved_url.to_string(),
        Some(mime_hint.to_string()),
        label,
        None,
        ResourceSalience::High,
    );
}

fn classify_linked_artifact_url(url: &Url) -> Option<(ResourceKind, &'static str)> {
    let path_lower = url.path().to_ascii_lowercase();
    let filename = path_lower.rsplit('/').next().unwrap_or("");
    if matches!(filename, "openapi.yaml" | "openapi.yml") {
        return Some((ResourceKind::Schema, "application/yaml"));
    }
    if matches!(filename, "openapi.json" | "swagger.json") || path_lower.ends_with(".schema.json") {
        return Some((ResourceKind::Schema, "application/json"));
    }
    if matches!(filename, "llms.txt" | "llms-full.txt") {
        return Some((ResourceKind::Schema, "text/plain"));
    }
    match filename.rsplit_once('.')?.1 {
        "pdf" => Some((ResourceKind::Document, "application/pdf")),
        "csv" => Some((ResourceKind::Dataset, "text/csv")),
        "tsv" => Some((ResourceKind::Dataset, "text/tab-separated-values")),
        "parquet" => Some((ResourceKind::Dataset, "application/vnd.apache.parquet")),
        "jsonl" => Some((ResourceKind::Dataset, "application/x-ndjson")),
        "proto" => Some((ResourceKind::Schema, "text/plain")),
        "sql" => Some((ResourceKind::Schema, "application/sql")),
        _ => None,
    }
}

fn resolve_http_url(raw: &str, ctx: &ResourceIndexContext<'_>) -> Option<Url> {
    let ResolvedUrl::Resolved(cleaned) = ctx.budget.resolve(raw, ctx.base_url) else {
        return None;
    };
    let parsed = Url::parse(&cleaned).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

fn decorative_image_stem(path: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or_default();
    let stem = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
    matches!(
        stem.to_ascii_lowercase().as_str(),
        "dot" | "pixel" | "spacer"
    )
}

pub(crate) fn is_image_noise_url(url: &Url) -> bool {
    let lower = url.as_str().to_ascii_lowercase();
    if decorative_image_stem(url.path())
        || IMAGE_NOISE_URL_PATTERNS.iter().any(|p| lower.contains(p))
        || is_substack_small_avatar_url(&lower)
    {
        return true;
    }
    if let Some(decoded) = decode_camo_target_url(url) {
        let decoded_lower = decoded.to_ascii_lowercase();
        if IMAGE_NOISE_URL_PATTERNS
            .iter()
            .any(|p| decoded_lower.contains(p))
            || decorative_image_stem(decoded_lower.split(['?', '#']).next().unwrap_or_default())
            || decoded_lower.ends_with(".ico")
        {
            return true;
        }
    }
    url.path().to_ascii_lowercase().ends_with(".ico")
}

pub(crate) fn is_prunable_avatar_or_camo_badge_src(raw_src: &str) -> bool {
    let trimmed = raw_src.trim();
    let parsed = if trimmed.starts_with("//") {
        Url::parse(&format!("https:{trimmed}")).ok()
    } else {
        Url::parse(trimmed).ok()
    };
    let Some(url) = parsed else {
        return false;
    };
    let lower = url.as_str().to_ascii_lowercase();
    if is_substack_small_avatar_url(&lower) {
        return true;
    }
    if let Some(host) = url.host_str() {
        let host_lower = host.to_ascii_lowercase();
        if host_lower == "avatars.githubusercontent.com"
            || host_lower == "gravatar.com"
            || host_lower.ends_with(".gravatar.com")
        {
            return true;
        }
    }
    if let Some(decoded) = decode_camo_target_url(&url) {
        let decoded_lower = decoded.to_ascii_lowercase();
        const CAMO_BADGE_PATTERNS: &[&str] = &[
            "shields.io",
            "badgen.net",
            "codecov.io",
            "coveralls.io",
            "badge",
        ];
        if CAMO_BADGE_PATTERNS
            .iter()
            .any(|p| decoded_lower.contains(p))
        {
            return true;
        }
    }
    false
}

fn is_substack_small_avatar_url(lower: &str) -> bool {
    if lower.contains("_44x44.") || lower.contains("_48x48.") {
        return true;
    }
    if !lower.contains("substackcdn.com/image/fetch/") {
        return false;
    }
    let mut rest = lower;
    while let Some(pos) = rest.find("w_") {
        let after_w = &rest[pos + 2..];
        let w_len = after_w.bytes().take_while(|b| b.is_ascii_digit()).count();
        if let Ok(w) = after_w[..w_len].parse::<u32>() {
            if let Some(after_h) = after_w[w_len..].strip_prefix(",h_") {
                let h_len = after_h.bytes().take_while(|b| b.is_ascii_digit()).count();
                if let Ok(h) = after_h[..h_len].parse::<u32>() {
                    if w == h && w <= 128 {
                        return true;
                    }
                }
            }
        }
        rest = &rest[pos + 2..];
    }
    false
}

fn decode_camo_target_url(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if !(host == "camo.githubusercontent.com"
        || host.starts_with("pypi-camo.")
        || host.starts_with("camo."))
    {
        return None;
    }
    let hex_seg = url.path_segments()?.rfind(|s| !s.is_empty())?;
    if hex_seg.len() < 16 || hex_seg.len() > 4096 || !hex_seg.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex_seg.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        decoded.push(super::url::hex_byte(pair[0], pair[1])?);
    }
    let target = String::from_utf8(decoded).ok()?;
    let lower = target.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then_some(target)
}

fn has_image_noise_class(el: &Element) -> bool {
    let check = |val: &str| {
        val.split_whitespace().any(|raw| {
            let tok = raw.to_ascii_lowercase();
            tok.contains("badge")
                || tok.contains("avatar")
                || tok.contains("gravatar")
                || tok.contains("emoji")
                || tok.contains("pixel")
                || tok.contains("tracker")
                || tok == "icon"
                || tok.starts_with("icon-")
                || tok.ends_with("-icon")
        })
    };
    el.attr("class").is_some_and(check) || el.attr("id").is_some_and(check)
}

fn has_technical_visual_cue(label: Option<&str>, path: &str) -> bool {
    let check_tokens = |text: &str, is_path: bool| {
        let lower = text.to_ascii_lowercase();
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        for (idx, &tok) in tokens.iter().enumerate() {
            if TECHNICAL_VISUAL_EXACT_TOKENS.contains(&tok) {
                return true;
            }
            if tok == "fig"
                || (tok.starts_with("fig")
                    && tok.len() > 3
                    && tok[3..].bytes().all(|b| b.is_ascii_digit()))
            {
                return true;
            }
            if tok == "figure" {
                let next_is_num = tokens
                    .get(idx + 1)
                    .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
                if is_path || next_is_num {
                    return true;
                }
            }
            if tok == "state" {
                let next_is_tech = tokens.get(idx + 1).is_some_and(|n| {
                    matches!(
                        *n,
                        "machine" | "diagram" | "transition" | "transitions" | "graph" | "flow"
                    )
                });
                if is_path || next_is_tech {
                    return true;
                }
            }
        }
        false
    };
    label.is_some_and(|l| check_tokens(l, false)) || check_tokens(path, true)
}

pub(crate) fn infer_image_mime(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit('/').next()?.rsplit_once('.')?.1;
    let mime = match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        _ => return None,
    };
    Some(mime.to_string())
}

pub(super) fn find_figcaption_text(figure: NodeRef<'_>) -> Option<String> {
    for desc in figure.descendants() {
        if let Node::Element(el) = desc.value() {
            if el.name() == "figcaption" {
                if let Some(text) = collapsed_node_text(desc) {
                    return Some(text);
                }
            }
        }
    }
    figure.children().find_map(|child| match child.value() {
        Node::Element(el) if has_class_token(el, "title") => collapsed_node_text(child),
        _ => None,
    })
}

pub(crate) fn sanitize_dataset_stem(url: &Url) -> String {
    let seg = url
        .path_segments()
        .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
        .unwrap_or("dataset");
    let clean: String = seg
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .take(40)
        .collect();
    if clean.is_empty() {
        "dataset".to_string()
    } else {
        clean
    }
}

pub fn format_resource_manifest_markdown(resources: &[ResourceDescriptor]) -> String {
    if resources.is_empty() {
        return String::new();
    }

    let mut out = String::from(
        "## Linked Resources\n\n\
         | ID | Kind | Salience | Section | Dimensions | Label | URL |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
    );

    for res in resources {
        let section = res
            .section_heading
            .as_deref()
            .map(escape_table_cell)
            .unwrap_or_else(|| "-".to_string());
        let dims = res
            .dimensions
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "-".to_string());
        let label = res
            .label
            .as_deref()
            .map(escape_table_cell)
            .unwrap_or_else(|| "-".to_string());
        let url = escape_table_cell(&res.url);

        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            escape_table_cell(&res.identifier),
            res.kind.as_str(),
            res.salience.as_str(),
            section,
            dims,
            label,
            url
        ));
    }

    out.trim_end_matches('\n').to_string()
}

pub(crate) fn escape_table_cell(raw: &str) -> String {
    collapse_inline_whitespace(raw).trim().replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_alt_diagrams_need_article_context_and_survive_noise_checks() {
        let html = Html::parse_document(
            r#"
            <figure><img alt="" src="outside.png"></figure>
            <main>
              <img alt="" src="uncued.png" width="100%">
              <figure><img alt="" src="inside.png">
                <img alt="" src="dot.gif" width="100%">
                <img alt="" src="track.png" height="1">
                <img alt="" src="small.png" style="width:100%;width:12px">
                <img alt="" src="tools-icon.svg">
                <img alt="" src="tools.png" class="icon">
              </figure>
              <img alt="" src="jsonv2/api.png" width="100%">
              <p>This diagram provides an overview of this separation.</p>
              <article><p>Figure 2 shows another layer.</p>
                <picture><img alt="" src="layer.png"></picture></article>
            </main>"#,
        );
        let url = Url::parse("https://example.org/").unwrap();
        let images =
            index_resources_in_subtree(&html, html.root_element(), &url, &UrlBudget::default());
        assert_eq!(images.len(), 3, "{images:?}");
        for (image, path) in images
            .iter()
            .zip(["inside.png", "jsonv2/api.png", "layer.png"])
        {
            assert_eq!(image.kind, ResourceKind::Diagram);
            assert_eq!(image.url, url.join(path).unwrap().as_str());
        }
    }
}
