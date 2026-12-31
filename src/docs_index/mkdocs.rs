//! MkDocs / Material `search/search_index.json` parser and ranker (`docs/89` §6.1).

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use url::Url;

use super::{
    check_json_depth, extract_word_boundary_excerpt, normalize_query_tokens, stem_token,
    validate_same_origin_index_url, AnchorProvenance, DocsIndexError, IndexCandidate,
    MAX_INDEX_ENTRIES, MAX_JSON_DEPTH,
};

#[derive(Debug, Clone)]
pub(crate) struct MkDocsEntry {
    pub(crate) url: String,
    pub(crate) display_title: String,
    pub(crate) title_lower: String,
    pub(crate) text: String,
    pub(crate) text_lower: String,
    pub(crate) anchor_provenance: Option<AnchorProvenance>,
}

#[derive(Debug, Clone)]
pub(crate) struct MkDocsIndex {
    pub(crate) entries: Vec<MkDocsEntry>,
    pub(crate) page_urls: Vec<String>,
}

#[derive(Deserialize)]
struct RawMkDocsIndex {
    #[serde(default)]
    docs: Vec<RawMkDocsDoc>,
}

#[derive(Deserialize)]
struct RawMkDocsDoc {
    #[serde(default)]
    location: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
}

fn strip_simple_html_and_collapse(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' if in_tag => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn base_location(loc: &str) -> &str {
    loc.split_once('#').map_or(loc, |(base, _)| base)
}

pub(crate) fn parse(root_url: &Url, bytes: &[u8]) -> Result<MkDocsIndex, DocsIndexError> {
    if !check_json_depth(bytes, MAX_JSON_DEPTH) {
        return Err(DocsIndexError::DepthExceeded);
    }
    crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;

    let raw: RawMkDocsIndex = serde_json::from_slice(bytes)
        .map_err(|e| DocsIndexError::Parse(format!("invalid MkDocs search_index.json: {e}")))?;

    if raw.docs.is_empty() {
        return Err(DocsIndexError::Parse(
            "MkDocs search_index.json contains no docs".into(),
        ));
    }

    // Pass 1: collect cleaned docs, parent page titles, and title frequencies for repeated-heading dedup.
    let mut cleaned: Vec<(String, String, String, String, Option<AnchorProvenance>)> =
        Vec::with_capacity(raw.docs.len().min(MAX_INDEX_ENTRIES));
    let mut page_titles: HashMap<String, String> = HashMap::new();
    let mut title_counts: HashMap<String, usize> = HashMap::new();
    let mut seen_pages: HashSet<String> = HashSet::new();
    let mut page_urls: Vec<String> = Vec::new();

    for (i, doc) in raw.docs.into_iter().take(MAX_INDEX_ENTRIES).enumerate() {
        if i.is_multiple_of(256) {
            crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
        }
        let Some(resolved) = validate_same_origin_index_url(root_url, &doc.location) else {
            continue;
        };
        let has_frag = resolved.fragment().is_some_and(|f| !f.is_empty());
        let anchor_prov = has_frag.then_some(AnchorProvenance::Declared);
        let title = strip_simple_html_and_collapse(&doc.title);
        let text = strip_simple_html_and_collapse(&doc.text);
        let base_loc = base_location(&doc.location).to_string();

        if !has_frag {
            if !title.is_empty() {
                page_titles
                    .entry(base_loc.clone())
                    .or_insert_with(|| title.clone());
            }
            let url_str = resolved.to_string();
            if seen_pages.insert(url_str.clone()) {
                page_urls.push(url_str);
            }
        } else {
            let mut page_only = resolved.clone();
            page_only.set_fragment(None);
            let page_str = page_only.to_string();
            if seen_pages.insert(page_str.clone()) {
                page_urls.push(page_str);
            }
        }
        if !title.is_empty() {
            *title_counts.entry(title.to_ascii_lowercase()).or_insert(0) += 1;
        }
        cleaned.push((resolved.into(), base_loc, title, text, anchor_prov));
    }

    if cleaned.is_empty() {
        return Err(DocsIndexError::Parse(
            "MkDocs search_index.json had no valid same-origin entries".into(),
        ));
    }

    let mut entries = Vec::with_capacity(cleaned.len());
    for (url, base_loc, title, text, anchor_provenance) in cleaned {
        let lower_title = title.to_ascii_lowercase();
        let repeated = title_counts.get(&lower_title).copied().unwrap_or(0) > 1;
        let display_title = if anchor_provenance.is_some() && repeated {
            if let Some(parent) = page_titles
                .get(&base_loc)
                .filter(|p| !p.eq_ignore_ascii_case(&title))
            {
                format!("{title} ({parent})")
            } else {
                title.clone()
            }
        } else if title.is_empty() {
            page_titles
                .get(&base_loc)
                .cloned()
                .unwrap_or_else(|| url.clone())
        } else {
            title.clone()
        };
        let title_lower = display_title.to_ascii_lowercase();
        let text_lower = text.to_ascii_lowercase();
        entries.push(MkDocsEntry {
            url,
            display_title,
            title_lower,
            text,
            text_lower,
            anchor_provenance,
        });
    }

    Ok(MkDocsIndex { entries, page_urls })
}

impl MkDocsIndex {
    pub(crate) fn all_page_urls(&self) -> Vec<String> {
        self.page_urls.clone()
    }

    pub(crate) fn query(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<IndexCandidate>, DocsIndexError> {
        let raw_lower = query.trim().to_ascii_lowercase();
        if raw_lower.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = normalize_query_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let stems: Vec<String> = tokens.iter().map(|t| stem_token(t)).collect();

        let mut candidates: Vec<IndexCandidate> = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            if i.is_multiple_of(512) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            let mut score = 0.0f64;
            let mut matched_terms = 0usize;

            for (tok, stem) in tokens.iter().zip(stems.iter()) {
                let in_title = entry.title_lower.contains(tok.as_str())
                    || (stem.len() >= 3 && entry.title_lower.contains(stem.as_str()));
                let in_body = entry.text_lower.contains(tok.as_str())
                    || (stem.len() >= 3 && entry.text_lower.contains(stem.as_str()));
                if in_title {
                    score += if entry.title_lower.contains(tok.as_str()) {
                        10.0
                    } else {
                        6.0
                    };
                }
                if in_body {
                    let count = entry.text_lower.matches(tok.as_str()).count().min(5);
                    score += if count > 0 {
                        3.0 + (count as f64).ln_1p()
                    } else {
                        2.0
                    };
                }
                if in_title || in_body {
                    matched_terms += 1;
                }
            }

            if matched_terms == 0 {
                continue;
            }
            if tokens.len() > 1 && matched_terms == tokens.len() {
                score *= 1.4;
            }
            if entry.title_lower.contains(&raw_lower) {
                score += 12.0;
            } else if entry.text_lower.contains(&raw_lower) {
                score += 5.0;
            }
            // Mild preference for targeted sections with declared anchors when body matches.
            if entry.anchor_provenance.is_some() {
                score += 0.5;
            }

            let snippet = extract_word_boundary_excerpt(&entry.text, &tokens, 240);
            candidates.push(IndexCandidate {
                url: entry.url.clone(),
                title: entry.display_title.clone(),
                snippet,
                score,
                exact_symbol_match: false,
                anchor_provenance: entry.anchor_provenance,
            });
        }

        candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.url.cmp(&b.url)));
        candidates.truncate(limit);
        Ok(candidates)
    }
}
