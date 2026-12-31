//! Curated `/llms.txt` Markdown inventory parser and ranker (`docs/89` §6.1).

use std::collections::HashSet;
use url::Url;

use super::{
    normalize_query_tokens, stem_token, validate_same_origin_index_url, AnchorProvenance,
    DocsIndexError, IndexCandidate, MAX_INDEX_ENTRIES, MAX_LLMS_TXT_BYTES,
};

#[derive(Debug, Clone)]
pub(crate) struct LlmsEntry {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) section: String,
    pub(crate) description: String,
    pub(crate) searchable_lower: String,
    pub(crate) anchor_provenance: Option<AnchorProvenance>,
}

#[derive(Debug, Clone)]
pub(crate) struct LlmsTxtIndex {
    pub(crate) entries: Vec<LlmsEntry>,
}

fn parse_markdown_link_item(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))?
        .trim_start();
    let after_open = rest.strip_prefix('[')?;
    let close_bracket = after_open.find("](")?;
    let title = after_open[..close_bracket].trim();
    if title.is_empty() {
        return None;
    }
    let after_paren = &after_open[close_bracket + 2..];
    let close_paren = after_paren.find(')')?;
    let href = after_paren[..close_paren].trim();
    if href.is_empty() {
        return None;
    }
    let trailing = after_paren[close_paren + 1..].trim();
    let desc = trailing
        .strip_prefix(':')
        .or_else(|| trailing.strip_prefix("—"))
        .or_else(|| trailing.strip_prefix("–"))
        .or_else(|| trailing.strip_prefix('-'))
        .unwrap_or(trailing)
        .trim();
    Some((title.to_string(), href.to_string(), desc.to_string()))
}

pub(crate) fn parse(root_url: &Url, bytes: &[u8]) -> Result<LlmsTxtIndex, DocsIndexError> {
    if bytes.len() > MAX_LLMS_TXT_BYTES {
        return Err(DocsIndexError::SizeExceeded);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| DocsIndexError::Parse("llms.txt is not valid UTF-8".into()))?;
    // Reject HTML disguised as llms.txt (e.g., SPA fallback serving index.html with 200 OK).
    let trimmed_start = text.trim_start();
    if trimmed_start.starts_with('<')
        && (crate::contains_ascii_ci(trimmed_start.as_bytes(), b"<!doctype")
            || crate::contains_ascii_ci(trimmed_start.as_bytes(), b"<html"))
    {
        return Err(DocsIndexError::Parse(
            "llms.txt response appears to be HTML".into(),
        ));
    }

    let mut current_section = String::new();
    let mut entries = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();

    for (i, line) in text.lines().enumerate() {
        if i.is_multiple_of(512) {
            crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
        }
        if entries.len() >= MAX_INDEX_ENTRIES {
            break;
        }
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix('#') {
            let heading_text = heading.trim_start_matches('#').trim();
            if !heading_text.is_empty() {
                current_section = heading_text.to_string();
            }
            continue;
        }
        let Some((title, href, description)) = parse_markdown_link_item(trimmed) else {
            continue;
        };
        let Some(resolved) = validate_same_origin_index_url(root_url, &href) else {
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
        let searchable_lower =
            format!("{title} {current_section} {description}").to_ascii_lowercase();
        entries.push(LlmsEntry {
            url: url_str,
            title,
            section: current_section.clone(),
            description,
            searchable_lower,
            anchor_provenance,
        });
    }

    if entries.is_empty() {
        return Err(DocsIndexError::Parse(
            "llms.txt contained no valid same-origin Markdown links".into(),
        ));
    }

    Ok(LlmsTxtIndex { entries })
}

impl LlmsTxtIndex {
    pub(crate) fn all_page_urls(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.url.clone()).collect()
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

        let mut candidates = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            if i.is_multiple_of(512) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            let title_lower = entry.title.to_ascii_lowercase();
            let mut score = 0.0f64;
            let mut matched = 0usize;
            for (tok, stem) in tokens.iter().zip(stems.iter()) {
                let in_title = title_lower.contains(tok.as_str())
                    || (stem.len() >= 3 && title_lower.contains(stem.as_str()));
                let in_all = entry.searchable_lower.contains(tok.as_str())
                    || (stem.len() >= 3 && entry.searchable_lower.contains(stem.as_str()));
                if in_title {
                    score += 6.0;
                }
                if in_all {
                    score += 2.0;
                    matched += 1;
                }
            }
            if matched == 0 {
                continue;
            }
            if matched == tokens.len() && tokens.len() > 1 {
                score *= 1.3;
            }
            let snippet = if !entry.description.is_empty() {
                entry.description.clone()
            } else if !entry.section.is_empty() {
                format!("llms.txt section: {}", entry.section)
            } else {
                format!("llms.txt entry: {}", entry.title)
            };
            // Curated llms.txt never claims exact full-text symbol authority (`exact_symbol_match: false`).
            candidates.push(IndexCandidate {
                url: entry.url.clone(),
                title: entry.title.clone(),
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
