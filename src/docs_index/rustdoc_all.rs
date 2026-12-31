//! Rustdoc `all.html` pure-HTML item inventory parser and ranker (`docs/89` §6.1).

use std::collections::HashSet;
use url::Url;

use crate::extract::html_tree::Html;

use super::{
    normalize_query_tokens, validate_same_origin_index_url, AnchorProvenance, DocsIndexError,
    IndexCandidate, MAX_INDEX_ENTRIES,
};

#[derive(Debug, Clone)]
pub(crate) struct RustdocItem {
    pub(crate) path: String,
    pub(crate) short_name: String,
    pub(crate) kind: String,
    pub(crate) url: String,
    pub(crate) anchor_provenance: Option<AnchorProvenance>,
}

#[derive(Debug, Clone)]
pub(crate) struct RustdocAllIndex {
    pub(crate) items: Vec<RustdocItem>,
}

fn classify_rustdoc_section_id(id_or_heading: &str) -> Option<&'static str> {
    let lower = id_or_heading.trim().to_ascii_lowercase();
    match lower.as_str() {
        "structs" | "struct" => Some("struct"),
        "enums" | "enum" => Some("enum"),
        "traits" | "trait" => Some("trait"),
        "functions" | "fns" | "fn" => Some("fn"),
        "macros" | "macro" => Some("macro"),
        "types" | "type definitions" | "typedefs" | "type" => Some("type"),
        "constants" | "constant" => Some("constant"),
        "statics" | "static" => Some("static"),
        "unions" | "union" => Some("union"),
        "attributes" | "attribute macros" => Some("attr"),
        "derives" | "derive macros" => Some("derive"),
        "primitives" | "primitive types" => Some("primitive"),
        "keywords" => Some("keyword"),
        "modules" | "mods" => Some("mod"),
        "trait aliases" | "traitaliases" => Some("traitalias"),
        _ => None,
    }
}

fn infer_kind_from_href(href: &str) -> &'static str {
    let file = href.rsplit('/').next().unwrap_or(href);
    if file.starts_with("struct.") {
        "struct"
    } else if file.starts_with("enum.") {
        "enum"
    } else if file.starts_with("trait.") {
        "trait"
    } else if file.starts_with("fn.") {
        "fn"
    } else if file.starts_with("macro.") {
        "macro"
    } else if file.starts_with("type.") {
        "type"
    } else if file.starts_with("constant.") {
        "constant"
    } else if file.starts_with("static.") {
        "static"
    } else if file.starts_with("union.") {
        "union"
    } else if file.starts_with("attr.") {
        "attr"
    } else if file.starts_with("derive.") {
        "derive"
    } else if file.starts_with("primitive.") {
        "primitive"
    } else if file.ends_with("/index.html") {
        "mod"
    } else {
        "item"
    }
}

pub(crate) fn parse(root_url: &Url, bytes: &[u8]) -> Result<RustdocAllIndex, DocsIndexError> {
    let html_str = crate::extract::decode_text_bytes(bytes, Some("text/html"));
    crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;

    let doc = Html::parse_document(&html_str);
    let mut current_kind: Option<&'static str> = None;
    let mut items = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();

    for (i, (node, el)) in doc.elements().enumerate() {
        if i.is_multiple_of(512) {
            crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
        }
        if items.len() >= MAX_INDEX_ENTRIES {
            break;
        }
        match el.name() {
            "h2" | "h3" => {
                if let Some(id) = el.attr("id").and_then(classify_rustdoc_section_id) {
                    current_kind = Some(id);
                } else {
                    let heading_text: String = node.text().collect();
                    if let Some(kind) = classify_rustdoc_section_id(&heading_text) {
                        current_kind = Some(kind);
                    }
                }
            }
            "a" => {
                let Some(href) = el.attr("href").map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if href.starts_with('#') {
                    continue;
                }
                // Only admit links inside rustdoc `all-items` lists or explicitly typed item files.
                let inside_all_items = node.ancestors().any(|anc| {
                    anc.value().as_element().is_some_and(|e| {
                        e.name() == "ul"
                            && e.attr("class").is_some_and(|c| {
                                c.split_ascii_whitespace().any(|t| t == "all-items")
                            })
                    })
                });
                let inferred = infer_kind_from_href(href);
                if !inside_all_items && inferred == "item" {
                    continue;
                }
                let raw_name: String = node.text().collect();
                let path = raw_name.split_whitespace().collect::<Vec<_>>().join("");
                if path.is_empty() {
                    continue;
                }
                let Some(resolved) = validate_same_origin_index_url(root_url, href) else {
                    continue;
                };
                let anchor_provenance = resolved
                    .fragment()
                    .is_some_and(|f| !f.is_empty())
                    .then_some(AnchorProvenance::Declared);
                let url_str = resolved.to_string();
                if !seen_urls.insert(url_str.clone()) {
                    continue;
                }
                let kind = if inferred != "item" {
                    inferred
                } else {
                    current_kind.unwrap_or("item")
                };
                let short_name = path.rsplit("::").next().unwrap_or(&path).to_string();
                items.push(RustdocItem {
                    path,
                    short_name,
                    kind: kind.to_string(),
                    url: url_str,
                    anchor_provenance,
                });
            }
            _ => {}
        }
    }

    if items.is_empty() {
        return Err(DocsIndexError::Parse(
            "rustdoc all.html contained no valid item entries".into(),
        ));
    }

    Ok(RustdocAllIndex { items })
}

impl RustdocAllIndex {
    pub(crate) fn all_page_urls(&self) -> Vec<String> {
        self.items.iter().map(|i| i.url.clone()).collect()
    }

    pub(crate) fn query(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<IndexCandidate>, DocsIndexError> {
        let raw_trimmed = query.trim().to_ascii_lowercase();
        if raw_trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = normalize_query_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let mut candidates = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            if i.is_multiple_of(512) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            let path_lower = item.path.to_ascii_lowercase();
            let short_lower = item.short_name.to_ascii_lowercase();
            let kind_lower = item.kind.to_ascii_lowercase();

            let exact_path = path_lower == raw_trimmed;
            let exact_short = short_lower == raw_trimmed;
            let exact_kind_plus_name = tokens.len() == 2
                && ((tokens[0] == kind_lower && short_lower == tokens[1])
                    || (tokens[1] == kind_lower && short_lower == tokens[0]));
            let all_tokens_match = tokens.iter().all(|t| {
                path_lower.contains(t.as_str())
                    || short_lower.contains(t.as_str())
                    || kind_lower == t.as_str()
            });

            let score = if exact_path {
                100.0
            } else if exact_short || exact_kind_plus_name {
                90.0
            } else if all_tokens_match {
                let tail_exact = tokens
                    .last()
                    .is_some_and(|last| short_lower == last.as_str());
                if tail_exact {
                    78.0
                } else {
                    42.0
                }
            } else {
                let matched = tokens
                    .iter()
                    .filter(|t| path_lower.contains(t.as_str()) || short_lower.contains(t.as_str()))
                    .count();
                if matched == 0 || (tokens.len() > 1 && matched * 2 < tokens.len()) {
                    continue;
                }
                18.0 * (matched as f64 / tokens.len() as f64)
            };

            let exact_symbol_match = exact_path
                || exact_short
                || exact_kind_plus_name
                || (all_tokens_match
                    && tokens
                        .last()
                        .is_some_and(|last| short_lower == last.as_str()));

            candidates.push(IndexCandidate {
                url: item.url.clone(),
                title: format!("{} ({})", item.path, item.kind),
                snippet: format!("Rustdoc {}: {}", item.kind, item.path),
                score,
                exact_symbol_match,
                anchor_provenance: item.anchor_provenance,
            });
        }

        candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.url.cmp(&b.url)));
        candidates.truncate(limit);
        Ok(candidates)
    }
}
