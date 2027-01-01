//! Site-native documentation index discovery, caching, parsing, and local search (`docs/89` §6).
//!
//! Architectural layer: **Layer 7** (alongside `fetch`; below `crawl` [Layer 8], `search` [Layer 10],
//! `stats` [Layer 11], and `context` [Layer 12]).
//!
//! Supports four multi-site documentation artifacts without site-specific hardcoding:
//! - Sphinx (`searchindex.js`)
//! - MkDocs / Material (`search/search_index.json`)
//! - Curated `/llms.txt`
//! - Rustdoc (`all.html`)

pub(crate) mod llms_txt;
pub(crate) mod mkdocs;
pub(crate) mod rustdoc_all;
pub(crate) mod sphinx;

use std::sync::Arc;
use std::time::Duration;
use url::Url;

use crate::calendar::now_unix_secs;
use crate::extract::html_tree::Html;
use crate::extract::ParsedHtml;
use crate::http_evidence::HttpCacheEvidence;
use crate::policy::page_cache::{
    evaluate_admission_expiry_with_profile, AcceptClass, DocsIndexHintRecord, PageCacheKey,
    PageCacheLookup, PageCacheStoreInput, Refresh304Outcome, DOCS_INDEX_CACHE_PROFILE,
};
use crate::policy::{is_safe_redirect_url, is_safe_subresource_url, ContentOutcome};
use crate::runtime::{Acquisition, RuntimeContext};
use crate::sha256_hex;
use crate::transport::{HttpResponse, RequestHeaderOptions, TransportClient};

pub const MAX_DOCS_INDEX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_LLMS_TXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_INDEX_ENTRIES: usize = 50_000;
pub const MAX_JSON_DEPTH: usize = 32;
pub const NEGATIVE_TOMBSTONE_TTL_SECS: u64 = 3_600;
pub const ROOT_HINT_TTL_SECS: u64 = 86_400;
const MAX_REDIRECT_HOPS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocsIndexFormat {
    Sphinx,
    MkDocs,
    LlmsTxt,
    RustdocAll,
}

impl DocsIndexFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sphinx => "sphinx",
            Self::MkDocs => "mkdocs",
            Self::LlmsTxt => "llms_txt",
            Self::RustdocAll => "rustdoc_all",
        }
    }

    pub fn from_str_name(raw: &str) -> Option<Self> {
        match raw {
            "sphinx" => Some(Self::Sphinx),
            "mkdocs" => Some(Self::MkDocs),
            "llms_txt" => Some(Self::LlmsTxt),
            "rustdoc_all" => Some(Self::RustdocAll),
            _ => None,
        }
    }

    pub const fn max_bytes(self) -> usize {
        match self {
            Self::LlmsTxt => MAX_LLMS_TXT_BYTES,
            Self::Sphinx | Self::MkDocs | Self::RustdocAll => MAX_DOCS_INDEX_ENTRY_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorProvenance {
    Declared,
    Synthesized,
}

#[derive(Debug, Clone)]
pub struct IndexCandidate {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub score: f64,
    pub exact_symbol_match: bool,
    pub anchor_provenance: Option<AnchorProvenance>,
}

#[derive(Debug, Clone)]
pub struct DocsIndexHint {
    pub format: DocsIndexFormat,
    pub root_url: Url,
    pub index_url: Url,
}

#[derive(Debug, thiserror::Error)]
pub enum DocsIndexError {
    #[error("docs index exceeded size limit")]
    SizeExceeded,
    #[error("docs index JSON nesting exceeded depth bound ({MAX_JSON_DEPTH})")]
    DepthExceeded,
    #[error("docs index parse failed: {0}")]
    Parse(String),
    #[error("docs index work cancelled")]
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct ParsedDocsIndex(ParsedDocsIndexKind);

#[derive(Debug, Clone)]
enum ParsedDocsIndexKind {
    Sphinx(sphinx::SphinxIndex),
    MkDocs(mkdocs::MkDocsIndex),
    LlmsTxt(llms_txt::LlmsTxtIndex),
    RustdocAll(rustdoc_all::RustdocAllIndex),
}

impl ParsedDocsIndex {
    pub const fn format(&self) -> DocsIndexFormat {
        match &self.0 {
            ParsedDocsIndexKind::Sphinx(_) => DocsIndexFormat::Sphinx,
            ParsedDocsIndexKind::MkDocs(_) => DocsIndexFormat::MkDocs,
            ParsedDocsIndexKind::LlmsTxt(_) => DocsIndexFormat::LlmsTxt,
            ParsedDocsIndexKind::RustdocAll(_) => DocsIndexFormat::RustdocAll,
        }
    }

    pub fn all_page_urls(&self) -> Vec<String> {
        match &self.0 {
            ParsedDocsIndexKind::Sphinx(i) => i.all_page_urls(),
            ParsedDocsIndexKind::MkDocs(i) => i.all_page_urls(),
            ParsedDocsIndexKind::LlmsTxt(i) => i.all_page_urls(),
            ParsedDocsIndexKind::RustdocAll(i) => i.all_page_urls(),
        }
    }

    pub fn query(&self, query: &str, limit: usize) -> Result<Vec<IndexCandidate>, DocsIndexError> {
        match &self.0 {
            ParsedDocsIndexKind::Sphinx(i) => i.query(query, limit),
            ParsedDocsIndexKind::MkDocs(i) => i.query(query, limit),
            ParsedDocsIndexKind::LlmsTxt(i) => i.query(query, limit),
            ParsedDocsIndexKind::RustdocAll(i) => i.query(query, limit),
        }
    }
}

/// Parse an index synchronously (caller must hold a `work::admit_cpu` permit in async paths).
pub fn parse_docs_index_sync(
    format: DocsIndexFormat,
    root_url: &Url,
    bytes: &[u8],
) -> Result<ParsedDocsIndex, DocsIndexError> {
    if bytes.len() > format.max_bytes() {
        return Err(DocsIndexError::SizeExceeded);
    }
    let kind = match format {
        DocsIndexFormat::Sphinx => ParsedDocsIndexKind::Sphinx(sphinx::parse(root_url, bytes)?),
        DocsIndexFormat::MkDocs => ParsedDocsIndexKind::MkDocs(mkdocs::parse(root_url, bytes)?),
        DocsIndexFormat::LlmsTxt => ParsedDocsIndexKind::LlmsTxt(llms_txt::parse(root_url, bytes)?),
        DocsIndexFormat::RustdocAll => {
            ParsedDocsIndexKind::RustdocAll(rustdoc_all::parse(root_url, bytes)?)
        }
    };
    Ok(ParsedDocsIndex(kind))
}

/// Parse an index under `work::admit_cpu()` with cooperative `checkpoint()` cancellation.
pub async fn parse_docs_index_admitted(
    format: DocsIndexFormat,
    root_url: Url,
    bytes: Vec<u8>,
) -> Result<Arc<ParsedDocsIndex>, DocsIndexError> {
    let permit = crate::work::admit_cpu()
        .await
        .map_err(|_| DocsIndexError::Cancelled)?;
    let parsed = permit
        .run(move || parse_docs_index_sync(format, &root_url, &bytes))
        .await
        .map_err(|_| DocsIndexError::Cancelled)??;
    Ok(Arc::new(parsed))
}

/// Query a parsed index under `work::admit_cpu()` with cooperative `checkpoint()` cancellation.
pub async fn query_docs_index_admitted(
    index: Arc<ParsedDocsIndex>,
    query: String,
    limit: usize,
) -> Result<Vec<IndexCandidate>, DocsIndexError> {
    let permit = crate::work::admit_cpu()
        .await
        .map_err(|_| DocsIndexError::Cancelled)?;
    permit
        .run(move || index.query(&query, limit))
        .await
        .map_err(|_| DocsIndexError::Cancelled)?
}

/// Validate that `raw` (relative or absolute) resolves to an `http`/`https` URL on the exact
/// same origin as `base`, with zero userinfo, no HTTPS->HTTP downgrade, and passing
/// `is_safe_subresource_url`. Applied uniformly to both discovered artifact URLs (`<script src>`)
/// and every emitted index entry URL (`docs/89` §6.1).
pub fn validate_same_origin_index_url(base: &Url, raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("file:")
        || lower.starts_with("mailto:")
        || lower.starts_with("blob:")
    {
        return None;
    }
    let resolved = base.join(trimmed).ok()?;
    if !is_safe_subresource_url(base, &resolved) {
        return None;
    }
    if resolved.origin() != base.origin() {
        return None;
    }
    Some(resolved)
}

/// Single-pass linear scanner verifying JSON container nesting depth stays `<= max_depth`
/// prior to calling `serde_json::from_slice`.
pub fn check_json_depth(bytes: &[u8], max_depth: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max_depth {
                    return false;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    true
}

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "how", "in", "is", "it", "of",
    "on", "or", "that", "the", "this", "to", "with",
];

pub(crate) fn normalize_query_tokens(query: &str) -> Vec<String> {
    let raw: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let filtered: Vec<String> = raw
        .iter()
        .filter(|t| !STOPWORDS.contains(&t.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        raw
    } else {
        filtered
    }
}

pub(crate) fn stem_token(token: &str) -> String {
    if token.len() <= 4 {
        return token.to_string();
    }
    if let Some(stem) = token.strip_suffix("ing") {
        if stem.len() >= 3 {
            return stem.to_string();
        }
    }
    if let Some(stem) = token.strip_suffix("ies") {
        if stem.len() >= 3 {
            return format!("{stem}y");
        }
    }
    if let Some(stem) = token.strip_suffix("ed") {
        if stem.len() >= 3 {
            return stem.to_string();
        }
    }
    if let Some(stem) = token.strip_suffix('s') {
        if stem.len() >= 3 && !token.ends_with("ss") {
            return stem.to_string();
        }
    }
    token.to_string()
}

pub(crate) fn extract_word_boundary_excerpt(
    text: &str,
    tokens: &[String],
    max_chars: usize,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lower = text.to_ascii_lowercase();
    let match_byte = tokens
        .iter()
        .filter_map(|t| lower.find(t.as_str()))
        .min()
        .unwrap_or(0);

    // Back up slightly before the first match to provide surrounding context, clamped to UTF-8 boundaries.
    let mut start = match_byte.saturating_sub(48);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    if start > 0 {
        if let Some(space) = text[start..].find(char::is_whitespace) {
            if space < 24 {
                start += space + 1;
            }
        }
    }
    let slice = &text[start..];
    let mut end = slice.len();
    if slice.chars().count() > max_chars {
        let mut cut = slice
            .char_indices()
            .nth(max_chars)
            .map_or(slice.len(), |(idx, _)| idx);
        while cut > 0 && !slice.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(last_ws) = slice[..cut].rfind(char::is_whitespace) {
            if last_ws > cut / 2 {
                cut = last_ws;
            }
        }
        end = cut;
    }
    let body = slice[..end].trim();
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(body);
    if start + end < text.len() {
        out.push('…');
    }
    out
}

fn directory_base_url(page_url: &Url) -> Url {
    let mut base = page_url.clone();
    base.set_query(None);
    base.set_fragment(None);
    let path = base.path().to_string();
    if !path.ends_with('/') {
        let parent = match path.rfind('/') {
            Some(pos) => &path[..=pos],
            None => "/",
        };
        base.set_path(parent);
    }
    base
}

fn strip_trailing_filename_for_root(url: &Url, suffix: &str) -> Option<Url> {
    let path = url.path();
    let prefix = path.strip_suffix(suffix)?;
    let mut root = url.clone();
    root.set_query(None);
    root.set_fragment(None);
    root.set_path(if prefix.is_empty() { "/" } else { prefix });
    Some(root)
}

const HTML_HINT_BYTES: usize = 128 * 1024;

/// The parser can repair or reparent markup after the prefix boundary.
/// Only an unmodified tree of exactly the bounded input can be shared.
pub(crate) fn discover_html_docs_hints(
    page_url: &Url,
    html: &str,
    parsed: &mut Option<ParsedHtml>,
) -> Vec<DocsIndexHint> {
    if html.len() <= HTML_HINT_BYTES && matches!(page_url.scheme(), "http" | "https") {
        let Some(page) = parsed else {
            let (page, hints) =
                ParsedHtml::parse_with_source(html, |doc| hints_in_document(page_url, doc));
            *parsed = Some(page);
            return hints;
        };
        if let Some(doc) = page.original_document() {
            return hints_in_document(page_url, doc);
        }
    }
    detect_html_docs_hints(page_url, html)
}

/// Detect Sphinx, MkDocs/Material, and Rustdoc index roots purely from an acquired HTML document
/// (`0` network requests). Every emitted URL is validated strictly same-origin.
pub fn detect_html_docs_hints(page_url: &Url, html: &str) -> Vec<DocsIndexHint> {
    if !matches!(page_url.scheme(), "http" | "https") {
        return Vec::new();
    }
    let end = html.floor_char_boundary(HTML_HINT_BYTES);
    hints_in_document(page_url, &Html::parse_document(&html[..end]))
}

fn hints_in_document(page_url: &Url, doc: &Html) -> Vec<DocsIndexHint> {
    let mut generator_sphinx = false;
    let mut generator_mkdocs = false;
    let mut generator_rustdoc = false;
    let mut sphinx_url_root: Option<String> = None;
    let mut rustdoc_root_path: Option<String> = None;
    let mut hints: Vec<DocsIndexHint> = Vec::new();
    fn push_unique(hints: &mut Vec<DocsIndexHint>, hint: DocsIndexHint) {
        if !hints.iter().any(|h| h.index_url == hint.index_url) {
            hints.push(hint);
        }
    }

    for (_, el) in doc.elements() {
        match el.name() {
            "meta" => {
                let name = el.attr("name").unwrap_or("");
                if name.eq_ignore_ascii_case("generator") {
                    let content = el.attr("content").unwrap_or("").to_ascii_lowercase();
                    if content.contains("sphinx") {
                        generator_sphinx = true;
                    }
                    if content.contains("mkdocs") {
                        generator_mkdocs = true;
                    }
                    if content.contains("rustdoc") {
                        generator_rustdoc = true;
                    }
                } else if name.eq_ignore_ascii_case("rustdoc-vars") {
                    generator_rustdoc = true;
                    if let Some(rp) = el.attr("data-root-path").filter(|s| !s.is_empty()) {
                        rustdoc_root_path = Some(rp.to_string());
                    }
                }
            }
            "html" => {
                if let Some(root) = el.attr("data-content_root").filter(|s| !s.is_empty()) {
                    sphinx_url_root = Some(root.to_string());
                }
            }
            "script" => {
                if let Some(root) = el.attr("data-url_root").filter(|s| !s.is_empty()) {
                    sphinx_url_root = Some(root.to_string());
                }
                let Some(src) = el.attr("src").map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let src_no_query = src.split(['?', '#']).next().unwrap_or(src);
                if src_no_query.ends_with("searchindex.js") {
                    if let Some(idx_url) = validate_same_origin_index_url(page_url, src_no_query) {
                        let root_url = strip_trailing_filename_for_root(&idx_url, "searchindex.js")
                            .unwrap_or_else(|| directory_base_url(&idx_url));
                        push_unique(
                            &mut hints,
                            DocsIndexHint {
                                format: DocsIndexFormat::Sphinx,
                                root_url,
                                index_url: idx_url,
                            },
                        );
                    }
                } else if src_no_query.ends_with("search/main.js") {
                    if let Some(main_js) = validate_same_origin_index_url(page_url, src_no_query) {
                        if let Some(root_url) =
                            strip_trailing_filename_for_root(&main_js, "search/main.js")
                        {
                            if let Some(idx_url) = validate_same_origin_index_url(
                                &root_url,
                                "search/search_index.json",
                            ) {
                                push_unique(
                                    &mut hints,
                                    DocsIndexHint {
                                        format: DocsIndexFormat::MkDocs,
                                        root_url,
                                        index_url: idx_url,
                                    },
                                );
                            }
                        }
                    }
                } else if src_no_query.ends_with("documentation_options.js") {
                    generator_sphinx = true;
                }
            }
            _ => {}
        }
    }

    let base_dir = directory_base_url(page_url);
    if generator_sphinx && !hints.iter().any(|h| h.format == DocsIndexFormat::Sphinx) {
        let root_url = sphinx_url_root
            .as_deref()
            .and_then(|rel| validate_same_origin_index_url(&base_dir, rel))
            .map(|u| directory_base_url(&u))
            .unwrap_or_else(|| base_dir.clone());
        if let Some(idx_url) = validate_same_origin_index_url(&root_url, "searchindex.js") {
            push_unique(
                &mut hints,
                DocsIndexHint {
                    format: DocsIndexFormat::Sphinx,
                    root_url,
                    index_url: idx_url,
                },
            );
        }
    }

    if generator_mkdocs && !hints.iter().any(|h| h.format == DocsIndexFormat::MkDocs) {
        if let Some(idx_url) = validate_same_origin_index_url(&base_dir, "search/search_index.json")
        {
            push_unique(
                &mut hints,
                DocsIndexHint {
                    format: DocsIndexFormat::MkDocs,
                    root_url: base_dir.clone(),
                    index_url: idx_url,
                },
            );
        }
    }

    // Rustdoc detection via meta generator or canonical `docs.rs/<crate>/<ver>/<crate>/` URL shape.
    let docs_rs_crate_root = infer_docs_rs_crate_root(page_url);
    if generator_rustdoc || docs_rs_crate_root.is_some() {
        let crate_root = docs_rs_crate_root.or_else(|| {
            if let Some(ref rp) = rustdoc_root_path {
                // `data-root-path` points to the doc root (`../`); crate root is one level below on multi-crate docs,
                // or `base_dir` itself when already at crate root (`./`).
                if rp == "./" || rp == "." {
                    Some(base_dir.clone())
                } else {
                    validate_same_origin_index_url(&base_dir, rp).map(|u| directory_base_url(&u))
                }
            } else {
                Some(base_dir.clone())
            }
        });
        if let Some(root_url) = crate_root {
            if let Some(idx_url) = validate_same_origin_index_url(&root_url, "all.html") {
                push_unique(
                    &mut hints,
                    DocsIndexHint {
                        format: DocsIndexFormat::RustdocAll,
                        root_url,
                        index_url: idx_url,
                    },
                );
            }
        }
    }

    hints
}

fn infer_docs_rs_crate_root(url: &Url) -> Option<Url> {
    if !matches!(url.host_str(), Some("docs.rs" | "www.docs.rs")) {
        return None;
    }
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() < 3 {
        return None;
    }
    let (krate, ver, mod_root) = (segs[0], segs[1], segs[2]);
    let mut root = url.clone();
    root.set_query(None);
    root.set_fragment(None);
    root.set_path(&format!("/{krate}/{ver}/{mod_root}/"));
    Some(root)
}

/// Passive zero-network flywheel invoked by `pleb fetch` on anonymous public HTML fetches.
pub async fn record_passive_hints_direct(
    ctx: &RuntimeContext,
    final_url: &Url,
    hints: Vec<DocsIndexHint>,
    verified_public_egress: bool,
) {
    if hints.is_empty() {
        return;
    }
    let Some(host) = final_url.host_str().map(str::to_ascii_lowercase) else {
        return;
    };
    let cache = ctx.docs_index_cache.clone();
    let proxy_key = crate::net_identity::storage_key(ctx.config.proxy.explicit_url());
    let now = now_unix_secs();
    let _ = ctx
        .spawn_blocking_tracked(move || {
            let Ok(gen) = cache.current_generation() else {
                return;
            };
            for hint in hints {
                let rec = DocsIndexHintRecord {
                    root_url: hint.root_url.to_string(),
                    index_url: hint.index_url.to_string(),
                    format: hint.format.as_str().to_string(),
                    verified_public_egress,
                    expires_at_unix: now.saturating_add(ROOT_HINT_TTL_SECS),
                };
                let _ = cache.record_host_hint(gen, &proxy_key, &host, rec, now);
            }
        })
        .await;
}

/// Passive zero-network flywheel scanning `html` and recording any detected docs-index root hints.
pub async fn record_passive_html_hints(
    ctx: &RuntimeContext,
    final_url: &Url,
    html: &str,
    verified_public_egress: bool,
) {
    let hints = detect_html_docs_hints(final_url, html);
    record_passive_hints_direct(ctx, final_url, hints, verified_public_egress).await;
}

/// Outcome of probing a single docs-index artifact URL.
enum ArtifactFetchOutcome {
    Ready {
        index: Arc<ParsedDocsIndex>,
        sha256: String,
        cacheable_derivative: bool,
        remaining_ttl_secs: u64,
        verified_public_egress: bool,
    },
    NotFound,
    HaltOrigin,
    Unavailable,
}

#[allow(clippy::too_many_arguments)]
async fn get_index_with_redirects(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    base_url: &Url,
    mut url: Url,
    max_bytes: usize,
    respect_robots: bool,
    public_only: bool,
    polite_spacing: Duration,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
) -> Option<HttpResponse> {
    let deadline = tokio::time::Instant::now() + client.default_timeout();
    let mut redirect_urls = Vec::new();
    let mut prev_hop_evidence: Option<HttpCacheEvidence> = None;

    for hop in 0..=MAX_REDIRECT_HOPS {
        validate_same_origin_index_url(base_url, url.as_str())?;
        if respect_robots
            && !ctx
                .robots()
                .is_allowed_with_policy(client, url.as_str(), public_only)
                .await
        {
            return None;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let req_opts = RequestHeaderOptions {
            public_only,
            named_host: base_url.host_str().map(str::to_string),
            disable_redirects: true,
            stateless_anonymous: true,
            if_none_match: if hop == 0 {
                if_none_match.clone()
            } else {
                None
            },
            if_modified_since: if hop == 0 {
                if_modified_since.clone()
            } else {
                None
            },
            ..Default::default()
        };
        let mut resp = tokio::time::timeout_at(
            deadline,
            crate::politeness::with_spacing(
                if hop == 0 {
                    polite_spacing
                } else {
                    Duration::ZERO
                },
                client.get_with_request_options(url.as_str(), remaining, max_bytes, &req_opts),
            ),
        )
        .await
        .ok()?
        .ok()?;

        if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(ref prev) = prev_hop_evidence {
                resp.cache_evidence.merge_hop(prev);
            }
            if !redirect_urls.is_empty() {
                resp.cache_evidence.redirect_urls = redirect_urls;
            }
            return Some(resp);
        }
        let next = url.join(resp.location_header.as_deref()?).ok()?;
        if !is_safe_redirect_url(&url, &next)
            || validate_same_origin_index_url(base_url, next.as_str()).is_none()
        {
            return None;
        }
        match prev_hop_evidence.as_mut() {
            Some(prev) => {
                let mut merged = resp.cache_evidence;
                merged.merge_hop(prev);
                *prev = merged;
            }
            None => prev_hop_evidence = Some(resp.cache_evidence),
        }
        redirect_urls.push(url.to_string());
        url = next;
    }
    None
}

fn response_is_challenge_or_blocked(resp: &HttpResponse) -> bool {
    if matches!(resp.status, 403 | 429 | 503) {
        return true;
    }
    if crate::classify::classify_definitive_challenge_headers(resp.status, &resp.diagnostics)
        .is_some()
    {
        return true;
    }
    let is_html = resp.is_html()
        || crate::extract::has_positive_html_prefix(&resp.body, resp.content_type.as_deref());
    if is_html {
        let decoded =
            crate::extract::decode_text_bytes_cow(&resp.body, resp.content_type.as_deref());
        let class = crate::classify::classify_response_with_headers(
            resp.status,
            true,
            None,
            Some(&resp.final_url),
            &decoded,
            &resp.diagnostics,
            &mut None,
        );
        return matches!(
            class,
            crate::classify::ResponseClassification::Challenge { .. }
                | crate::classify::ResponseClassification::RateLimited { .. }
                | crate::classify::ResponseClassification::Blocked { .. }
        );
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn fetch_or_load_artifact(
    ctx: &dyn Acquisition,
    client: &TransportClient,
    hint: &DocsIndexHint,
    respect_robots: bool,
    public_only: bool,
    no_cache: bool,
    polite_spacing: Duration,
    allow_network_on_miss: bool,
) -> ArtifactFetchOutcome {
    let anon = ctx.anonymous();
    let use_disk = !no_cache && anon.is_some() && !ctx.proxy().is_active();
    let cache_key = PageCacheKey::build(&hint.index_url, AcceptClass::Raw).key_hex();
    let proxy_key = crate::net_identity::storage_key(ctx.proxy().explicit_url());
    let now = now_unix_secs();

    let (lookup, observed_gen, observed_rev) = if let Some(rt) = anon.filter(|_| use_disk) {
        let tomb = {
            let c = rt.docs_index_cache.clone();
            let pk = proxy_key.clone();
            let u = hint.index_url.to_string();
            rt.spawn_blocking_tracked(move || c.is_negative_tombstone_active(&pk, &u, now))
                .await
                .unwrap_or(false)
        };
        if tomb {
            return ArtifactFetchOutcome::Unavailable;
        }
        rt.docs_index_cache
            .lookup_for_acquisition_async(cache_key.clone(), now)
            .await
            .unwrap_or((PageCacheLookup::Miss, 0, None))
    } else {
        (PageCacheLookup::Miss, 0, None)
    };

    match lookup {
        PageCacheLookup::Fresh(entry) if entry.replay_allowed(public_only, respect_robots) => {
            if respect_robots && !entry.redirect_urls.is_empty() {
                for hop_url in &entry.redirect_urls {
                    if !ctx
                        .robots()
                        .is_allowed_with_policy(client, hop_url, public_only)
                        .await
                    {
                        return ArtifactFetchOutcome::Unavailable;
                    }
                }
            }
            let sha = entry.body_sha256.clone();
            let remaining = entry.expires_at_unix.saturating_sub(now);
            let verified_pub = entry.verified_public_egress;
            let root_str = hint.root_url.to_string();
            if let Some(rt) = anon {
                if let Some(parsed) = rt.get_parsed_docs_index::<ParsedDocsIndex>(&root_str, &sha) {
                    return ArtifactFetchOutcome::Ready {
                        index: parsed,
                        sha256: sha,
                        cacheable_derivative: true,
                        remaining_ttl_secs: remaining,
                        verified_public_egress: verified_pub,
                    };
                }
            }
            if let Ok(parsed) =
                parse_docs_index_admitted(hint.format, hint.root_url.clone(), entry.body).await
            {
                if let Some(rt) = anon {
                    rt.put_parsed_docs_index(root_str, sha.clone(), Arc::clone(&parsed));
                }
                return ArtifactFetchOutcome::Ready {
                    index: parsed,
                    sha256: sha,
                    cacheable_derivative: true,
                    remaining_ttl_secs: remaining,
                    verified_public_egress: verified_pub,
                };
            }
            return ArtifactFetchOutcome::Unavailable;
        }
        PageCacheLookup::Stale(stale) if stale.replay_allowed(public_only, respect_robots) => {
            let resp = get_index_with_redirects(
                ctx,
                client,
                &hint.root_url,
                hint.index_url.clone(),
                hint.format.max_bytes(),
                respect_robots,
                public_only,
                polite_spacing,
                stale.etag.clone(),
                stale.last_modified.clone(),
            )
            .await;
            let Some(resp) = resp else {
                return ArtifactFetchOutcome::Unavailable;
            };
            if response_is_challenge_or_blocked(&resp) {
                return ArtifactFetchOutcome::HaltOrigin;
            }
            if resp.status == 304 {
                if let Some(rt) = anon {
                    let allow_refresh =
                        stale.verified_public_egress && resp.cache_evidence.verified_public_egress;
                    if let Ok(Refresh304Outcome::Refreshed(refreshed)) = rt
                        .docs_index_cache
                        .refresh_on_304_with_admission_async(
                            observed_gen,
                            cache_key.clone(),
                            stale,
                            resp.cache_evidence,
                            now,
                            allow_refresh || !public_only,
                        )
                        .await
                    {
                        let sha = refreshed.body_sha256.clone();
                        let remaining = refreshed.expires_at_unix.saturating_sub(now);
                        let verified_pub = refreshed.verified_public_egress;
                        let root_str = hint.root_url.to_string();
                        let parsed = if let Some(cached) =
                            rt.get_parsed_docs_index::<ParsedDocsIndex>(&root_str, &sha)
                        {
                            Ok(cached)
                        } else {
                            parse_docs_index_admitted(
                                hint.format,
                                hint.root_url.clone(),
                                refreshed.body,
                            )
                            .await
                        };
                        if let Ok(index) = parsed {
                            rt.put_parsed_docs_index(root_str, sha.clone(), Arc::clone(&index));
                            return ArtifactFetchOutcome::Ready {
                                index,
                                sha256: sha,
                                cacheable_derivative: true,
                                remaining_ttl_secs: remaining,
                                verified_public_egress: verified_pub,
                            };
                        }
                    }
                }
                return ArtifactFetchOutcome::Unavailable;
            }
            return handle_fresh_index_response(
                ctx,
                hint,
                resp,
                use_disk,
                observed_gen,
                observed_rev,
                cache_key,
                proxy_key,
                now,
            )
            .await;
        }
        _ => {}
    }

    if !allow_network_on_miss {
        return ArtifactFetchOutcome::Unavailable;
    }

    let Some(resp) = get_index_with_redirects(
        ctx,
        client,
        &hint.root_url,
        hint.index_url.clone(),
        hint.format.max_bytes(),
        respect_robots,
        public_only,
        polite_spacing,
        None,
        None,
    )
    .await
    else {
        return ArtifactFetchOutcome::Unavailable;
    };

    handle_fresh_index_response(
        ctx,
        hint,
        resp,
        use_disk,
        observed_gen,
        observed_rev,
        cache_key,
        proxy_key,
        now,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_fresh_index_response(
    ctx: &dyn Acquisition,
    hint: &DocsIndexHint,
    resp: HttpResponse,
    use_disk: bool,
    observed_gen: u64,
    observed_rev: Option<u64>,
    cache_key: String,
    proxy_key: String,
    now: u64,
) -> ArtifactFetchOutcome {
    if response_is_challenge_or_blocked(&resp) {
        return ArtifactFetchOutcome::HaltOrigin;
    }
    if matches!(resp.status, 404 | 410) {
        if use_disk {
            if let Some(rt) = ctx.anonymous() {
                let c = rt.docs_index_cache.clone();
                let u = hint.index_url.to_string();
                let st = resp.status;
                let _ = rt
                    .spawn_blocking_tracked(move || {
                        let _ = c.record_negative_tombstone(
                            observed_gen,
                            &proxy_key,
                            &u,
                            st,
                            NEGATIVE_TOMBSTONE_TTL_SECS,
                            now,
                        );
                    })
                    .await;
            }
        }
        return ArtifactFetchOutcome::NotFound;
    }
    if resp.status != 200 || resp.body.is_empty() || resp.body.len() > hint.format.max_bytes() {
        return ArtifactFetchOutcome::Unavailable;
    }

    // Parse-before-cache: never commit unparseable or malformed bytes to `docs-index-cache/`.
    let sha = sha256_hex(&resp.body);
    let parsed = match parse_docs_index_admitted(
        hint.format,
        hint.root_url.clone(),
        resp.body.clone(),
    )
    .await
    {
        Ok(p) => p,
        Err(_) => return ArtifactFetchOutcome::Unavailable,
    };

    let admission_expiry = evaluate_admission_expiry_with_profile(
        &DOCS_INDEX_CACHE_PROFILE,
        &resp.cache_evidence,
        resp.status,
        ContentOutcome::Complete,
        resp.body.len(),
        resp.cache_evidence.etag.as_deref(),
        resp.cache_evidence.last_modified.as_deref(),
        now,
    );
    let cacheable_derivative = admission_expiry.is_some();
    let remaining_ttl_secs = admission_expiry
        .map(|exp| exp.saturating_sub(now))
        .unwrap_or(0);
    let verified_public_egress = resp.cache_evidence.verified_public_egress;

    if let Some(rt) = ctx.anonymous() {
        if cacheable_derivative {
            rt.put_parsed_docs_index(hint.root_url.to_string(), sha.clone(), Arc::clone(&parsed));
        }
        if use_disk && cacheable_derivative {
            let cache = rt.docs_index_cache.clone();
            let host = hint
                .root_url
                .host_str()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let req_url = hint.index_url.to_string();
            let final_url = resp.final_url.clone();
            let content_type = resp.content_type.clone();
            let strategy = format!("docs_index_{}", hint.format.as_str());
            let body = resp.body;
            let evidence = resp.cache_evidence;
            let root_url_str = hint.root_url.to_string();
            let fmt_str = hint.format.as_str().to_string();
            let _ = rt
                .spawn_blocking_tracked(move || {
                    let input = PageCacheStoreInput {
                        request_url: req_url.clone(),
                        final_url,
                        extract_base_url: None,
                        navigational_links: None,
                        status_code: 200,
                        content_type,
                        strategy,
                        content_outcome: ContentOutcome::Complete,
                        body: &body,
                    };
                    let _ = cache.store(
                        observed_gen,
                        observed_rev,
                        &cache_key,
                        &input,
                        &evidence,
                        now,
                    );
                    if !host.is_empty() {
                        let rec = DocsIndexHintRecord {
                            root_url: root_url_str,
                            index_url: req_url,
                            format: fmt_str,
                            verified_public_egress,
                            expires_at_unix: now.saturating_add(ROOT_HINT_TTL_SECS),
                        };
                        let _ = cache.record_host_hint(observed_gen, &proxy_key, &host, rec, now);
                    }
                })
                .await;
        }
    }

    ArtifactFetchOutcome::Ready {
        index: parsed,
        sha256: sha,
        cacheable_derivative,
        remaining_ttl_secs,
        verified_public_egress,
    }
}

/// Active docs-index discovery for `pleb map` (`docs/89` §6.3).
/// Probes HTML-declared hints first, then `<root>/llms.txt` and `<origin>/llms.txt`.
/// Halts immediately on `403`/`429`/challenge; never writes to disk under `AuthenticatedContext`.
pub async fn discover_and_fetch_index_for_map(
    ctx: &dyn Acquisition,
    seed_url: &Url,
    seed_html_hints: Vec<DocsIndexHint>,
    respect_robots: bool,
    public_only: bool,
    no_cache: bool,
    polite_spacing: Duration,
) -> Option<(Arc<ParsedDocsIndex>, DocsIndexFormat)> {
    let effective_public_only = public_only
        || (!ctx.proxy().is_active()
            && !ctx.is_authenticated()
            && seed_url
                .host_str()
                .is_some_and(|h| !crate::policy::is_local_or_private_host(h)));
    let client = if effective_public_only {
        if let Some(rt) = ctx.anonymous() {
            Arc::new(TransportClient::public_only(
                rt.config.timeout,
                &rt.politeness,
            ))
        } else {
            ctx.robots_client().ok()?
        }
    } else {
        ctx.robots_client().ok()?
    };
    let mut probes = seed_html_hints;

    let seed_dir = directory_base_url(seed_url);
    if let Some(root_llms) = validate_same_origin_index_url(&seed_dir, "llms.txt") {
        if !probes.iter().any(|p| p.index_url == root_llms) {
            probes.push(DocsIndexHint {
                format: DocsIndexFormat::LlmsTxt,
                root_url: seed_dir.clone(),
                index_url: root_llms,
            });
        }
    }
    if let Some(origin_llms) = validate_same_origin_index_url(seed_url, "/llms.txt") {
        if !probes.iter().any(|p| p.index_url == origin_llms) {
            let mut origin_root = seed_url.clone();
            origin_root.set_query(None);
            origin_root.set_fragment(None);
            origin_root.set_path("/");
            probes.push(DocsIndexHint {
                format: DocsIndexFormat::LlmsTxt,
                root_url: origin_root,
                index_url: origin_llms,
            });
        }
    }

    for hint in probes {
        match fetch_or_load_artifact(
            ctx,
            &client,
            &hint,
            respect_robots,
            effective_public_only,
            no_cache,
            polite_spacing,
            true,
        )
        .await
        {
            ArtifactFetchOutcome::Ready { index, .. } => {
                let fmt = index.format();
                return Some((index, fmt));
            }
            ArtifactFetchOutcome::HaltOrigin => return None,
            ArtifactFetchOutcome::NotFound | ArtifactFetchOutcome::Unavailable => continue,
        }
    }
    None
}

/// Read-only inspection of whether a cached or passively-hinted docs index exists for a
/// normalized `--site` target, returning a stable cache-key fingerprint (`"none"` when absent).
pub fn inspect_site_index_fingerprint_sync(
    cache: &crate::policy::PageCache,
    proxy_key: &str,
    host: &str,
    path_prefix: Option<&str>,
    require_verified_public: bool,
) -> Option<(DocsIndexHint, String)> {
    let now = now_unix_secs();
    let hints = cache.lookup_host_hints(proxy_key, host, now);
    let chosen = select_best_hint(hints, path_prefix, require_verified_public)?;
    let hint = DocsIndexHint {
        format: DocsIndexFormat::from_str_name(&chosen.format)?,
        root_url: Url::parse(&chosen.root_url).ok()?,
        index_url: Url::parse(&chosen.index_url).ok()?,
    };
    let key_hex = PageCacheKey::build(&hint.index_url, AcceptClass::Raw).key_hex();
    let fp = match cache.lookup(&key_hex, now) {
        PageCacheLookup::Fresh(e) => format!("fresh:{}:{}", chosen.format, e.body_sha256),
        PageCacheLookup::Stale(e) => format!("stale:{}:{}", chosen.format, e.body_sha256),
        PageCacheLookup::Miss => format!("hint:{}:{}", chosen.format, chosen.index_url),
    };
    Some((hint, fp))
}

/// Convenience wrapper over [`inspect_site_index_fingerprint_sync`] for callers with a [`RuntimeContext`].
pub fn inspect_search_site_index_fingerprint(
    ctx: &RuntimeContext,
    host: &str,
    path_prefix: Option<&str>,
    require_verified_public: bool,
) -> Option<(DocsIndexHint, String)> {
    let proxy_key = crate::net_identity::storage_key(ctx.config.proxy.explicit_url());
    inspect_site_index_fingerprint_sync(
        &ctx.docs_index_cache,
        &proxy_key,
        host,
        path_prefix,
        require_verified_public,
    )
}

fn select_best_hint(
    hints: Vec<DocsIndexHintRecord>,
    path_prefix: Option<&str>,
    require_verified_public: bool,
) -> Option<DocsIndexHintRecord> {
    let target_path = path_prefix.unwrap_or("/");
    let format_priority = |fmt: &str| match fmt {
        "sphinx" => 4u8,
        "mkdocs" => 3,
        "rustdoc_all" => 2,
        "llms_txt" => 1,
        _ => 0,
    };

    hints
        .into_iter()
        .filter(|h| !require_verified_public || h.verified_public_egress)
        .filter(|h| {
            Url::parse(&h.root_url).ok().is_some_and(|u| {
                let root_path = u.path();
                target_path == "/"
                    || target_path.starts_with(root_path)
                    || root_path.starts_with(target_path)
            })
        })
        .max_by(|a, b| {
            let len_a = Url::parse(&a.root_url).map_or(0, |u| u.path().len());
            let len_b = Url::parse(&b.root_url).map_or(0, |u| u.path().len());
            len_a
                .cmp(&len_b)
                .then_with(|| format_priority(&a.format).cmp(&format_priority(&b.format)))
        })
}

/// Result returned from a cached-only docs-index lookup for `pleb search --site`.
#[derive(Debug, Clone)]
pub struct DocsIndexSearchOutcome {
    pub candidates: Vec<IndexCandidate>,
    pub format: DocsIndexFormat,
    pub exact_symbol_match: bool,
    pub index_sha256: String,
    pub cacheable_derivative: bool,
    pub remaining_ttl_secs: u64,
    pub verified_public_egress: bool,
}

/// Cached-only (zero cold probe on unknown hosts) local docs-index query for `pleb search --site`.
/// Uses DNS-pinned `TransportClient::public_only` + `robots.txt` for any conditional revalidation
/// or passively-discovered root fetch (`docs/89` §6.3, `SECURITY.md` §3.1).
pub async fn query_cached_docs_index_for_search(
    ctx: &RuntimeContext,
    hint: &DocsIndexHint,
    query: &str,
    limit: usize,
    path_prefix: Option<&str>,
    no_cache: bool,
) -> Option<DocsIndexSearchOutcome> {
    if ctx.config.proxy.is_active() {
        return None;
    }
    let public_only = !ctx.config.allow_local_page_cache_for_tests;
    let acq: &dyn Acquisition = ctx;
    let scoped = acq.scope(public_only).ok()?;
    let client = if public_only {
        Arc::new(TransportClient::public_only(
            ctx.config.timeout,
            &ctx.politeness,
        ))
    } else {
        ctx.client().ok()?
    };

    let ArtifactFetchOutcome::Ready {
        index,
        sha256,
        cacheable_derivative,
        remaining_ttl_secs,
        verified_public_egress,
    } = fetch_or_load_artifact(
        &scoped,
        &client,
        hint,
        true,
        public_only,
        no_cache,
        Duration::ZERO,
        true,
    )
    .await
    else {
        return None;
    };

    let format = index.format();
    let mut candidates =
        query_docs_index_admitted(index, query.to_string(), limit.saturating_mul(3).max(10))
            .await
            .ok()?;
    if let Some(prefix) = path_prefix.filter(|p| !p.is_empty() && *p != "/") {
        candidates.retain(|c| {
            Url::parse(&c.url)
                .ok()
                .is_some_and(|u| u.path().starts_with(prefix))
        });
    }
    candidates.truncate(limit);
    let exact_symbol_match = candidates.first().is_some_and(|c| c.exact_symbol_match);
    Some(DocsIndexSearchOutcome {
        candidates,
        format,
        exact_symbol_match,
        index_sha256: sha256,
        cacheable_derivative,
        remaining_ttl_secs,
        verified_public_egress,
    })
}

#[test]
fn hint_discovery_preserves_the_exact_source_prefix_and_order() {
    use crate::extract::html_tree::DOCUMENT_PARSES;

    let url = Url::parse("https://docs.example.org/guide/index.html").unwrap();
    let first = r#"<script src="../searchindex.js"></script>"#;
    let second = r#"<script src="./search/main.js"></script>"#;
    let both = format!("{first}{second}{first}");
    let at_limit = format!("{}{both}", " ".repeat(HTML_HINT_BYTES - both.len()));
    let split = format!(
        "{first}{}🌙{second}",
        " ".repeat(HTML_HINT_BYTES - first.len() - 1)
    );
    let malformed = format!("<table><b><tr><td>{both}<i></table>");
    let shadow =
        format!("<x-guide><template shadowrootmode=open>{first}</template>{second}</x-guide>");
    let stream = format!(
        r#"<template id="B:0"></template>{first}<div hidden id="S:0">{second}</div><script>$RC("B:0","S:0")</script>"#
    );

    let identity = |hints: Vec<DocsIndexHint>| {
        hints
            .into_iter()
            .map(|h| (h.format, h.root_url, h.index_url))
            .collect::<Vec<_>>()
    };
    for (body, hint_count, extra_parses) in [
        (at_limit.as_str(), 2, 0),
        (split.as_str(), 1, 1),
        (malformed.as_str(), 2, 0),
        (shadow.as_str(), 2, 1),
        (stream.as_str(), 2, 1),
        ("<main>No index here.</main>", 0, 0),
    ] {
        let expected = identity(detect_html_docs_hints(&url, body));
        assert_eq!(expected.len(), hint_count, "{expected:?}");
        for classified in [false, true] {
            let mut parsed = classified.then(|| ParsedHtml::parse(body));
            let before = DOCUMENT_PARSES.get();
            let actual = discover_html_docs_hints(&url, body, &mut parsed);
            assert_eq!(identity(actual), expected);
            assert_eq!(
                DOCUMENT_PARSES.get() - before,
                if classified { extra_parses } else { 1 }
            );
        }
    }
}
