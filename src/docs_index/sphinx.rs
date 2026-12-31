//! Sphinx `searchindex.js` (`Search.setIndex({...})`) parser and ranker (`docs/89` §6.1).

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use url::Url;

use super::{
    check_json_depth, normalize_query_tokens, validate_same_origin_index_url, AnchorProvenance,
    DocsIndexError, IndexCandidate, MAX_INDEX_ENTRIES, MAX_JSON_DEPTH,
};

#[derive(Debug, Clone)]
pub(crate) struct SphinxDoc {
    pub(crate) url: String,
    pub(crate) title: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SphinxSymbol {
    pub(crate) fullname: String,
    pub(crate) shortname: String,
    pub(crate) objtype: String,
    pub(crate) url: String,
    pub(crate) doc_title: String,
    pub(crate) anchor_provenance: AnchorProvenance,
}

#[derive(Debug, Clone)]
pub(crate) struct SphinxHeading {
    pub(crate) heading: String,
    pub(crate) url: String,
    pub(crate) doc_title: String,
    pub(crate) anchor_provenance: Option<AnchorProvenance>,
}

#[derive(Debug, Clone)]
pub(crate) struct SphinxIndex {
    pub(crate) docs: Vec<SphinxDoc>,
    pub(crate) symbols: Vec<SphinxSymbol>,
    pub(crate) headings: Vec<SphinxHeading>,
    pub(crate) titleterms: HashMap<String, Vec<usize>>,
    pub(crate) terms: HashMap<String, Vec<usize>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrManyUsize {
    One(usize),
    Many(Vec<usize>),
}

impl OneOrManyUsize {
    fn into_vec(self) -> Vec<usize> {
        match self {
            Self::One(v) => vec![v],
            Self::Many(vs) => vs,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ObjTypeValue {
    Str(String),
    List(Vec<String>),
}

impl ObjTypeValue {
    fn into_slug(self) -> String {
        match self {
            Self::Str(s) => s,
            Self::List(parts) => parts.join("-"),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SphinxObjectsBucket {
    Map(HashMap<String, Vec<serde_json::Value>>),
    List(Vec<Vec<serde_json::Value>>),
}

#[derive(Deserialize)]
struct RawSphinxIndex {
    #[serde(default)]
    docnames: Vec<String>,
    #[serde(default)]
    titles: Vec<String>,
    #[serde(default)]
    filenames: Vec<String>,
    #[serde(default)]
    objtypes: HashMap<String, ObjTypeValue>,
    #[serde(default)]
    objects: HashMap<String, SphinxObjectsBucket>,
    #[serde(default)]
    titleterms: HashMap<String, OneOrManyUsize>,
    #[serde(default)]
    terms: HashMap<String, OneOrManyUsize>,
    #[serde(default)]
    alltitles: HashMap<String, Vec<Vec<serde_json::Value>>>,
}

fn strip_sphinx_wrapper(bytes: &[u8]) -> Result<&[u8], DocsIndexError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| DocsIndexError::Parse("sphinx searchindex.js is not valid UTF-8".into()))?;
    let trimmed = text.trim();
    let Some(start) = trimmed.find("Search.setIndex(") else {
        return Err(DocsIndexError::Parse(
            "missing Search.setIndex(...) wrapper".into(),
        ));
    };
    let after = &trimmed[start + "Search.setIndex(".len()..];
    let after = after.trim_end();
    let after = after.strip_suffix(';').unwrap_or(after).trim_end();
    let Some(json_str) = after.strip_suffix(')') else {
        return Err(DocsIndexError::Parse(
            "unterminated Search.setIndex(...) call".into(),
        ));
    };
    Ok(json_str.trim().as_bytes())
}

fn doc_relative_href(docname: &str, filename: Option<&str>) -> String {
    if let Some(f) = filename.filter(|f| !f.is_empty()) {
        if let Some(stem) = f
            .strip_suffix(".rst")
            .or_else(|| f.strip_suffix(".md"))
            .or_else(|| f.strip_suffix(".txt"))
        {
            return format!("{stem}.html");
        }
        if f.ends_with(".html") || f.ends_with(".htm") {
            return f.to_string();
        }
    }
    if docname.ends_with(".html") || docname.ends_with(".htm") {
        docname.to_string()
    } else {
        format!("{docname}.html")
    }
}

pub(crate) fn parse(root_url: &Url, bytes: &[u8]) -> Result<SphinxIndex, DocsIndexError> {
    let json_bytes = strip_sphinx_wrapper(bytes)?;
    if !check_json_depth(json_bytes, MAX_JSON_DEPTH) {
        return Err(DocsIndexError::DepthExceeded);
    }
    crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;

    let raw: RawSphinxIndex = serde_json::from_slice(json_bytes)
        .map_err(|e| DocsIndexError::Parse(format!("invalid Sphinx JSON: {e}")))?;

    if raw.docnames.is_empty() {
        return Err(DocsIndexError::Parse("Sphinx index has no docnames".into()));
    }

    let mut entry_count = 0usize;
    let mut docs = Vec::with_capacity(raw.docnames.len().min(MAX_INDEX_ENTRIES));
    let mut doc_index_map: HashMap<usize, usize> = HashMap::new();

    for (i, docname) in raw.docnames.iter().enumerate() {
        if i.is_multiple_of(256) {
            crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
        }
        if entry_count >= MAX_INDEX_ENTRIES {
            break;
        }
        let href = doc_relative_href(docname, raw.filenames.get(i).map(String::as_str));
        let Some(url) = validate_same_origin_index_url(root_url, &href) else {
            continue;
        };
        let title = raw
            .titles
            .get(i)
            .cloned()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| docname.clone());
        let local_idx = docs.len();
        docs.push(SphinxDoc {
            url: url.into(),
            title,
        });
        doc_index_map.insert(i, local_idx);
        entry_count += 1;
    }

    if docs.is_empty() {
        return Err(DocsIndexError::Parse(
            "Sphinx index contained no valid same-origin document URLs".into(),
        ));
    }

    let objtypes: HashMap<String, String> = raw
        .objtypes
        .into_iter()
        .map(|(k, v)| (k, v.into_slug()))
        .collect();

    let mut symbols = Vec::new();
    let mut push_symbol =
        |prefix: &str, name: &str, tuple: &[serde_json::Value], count: &mut usize| {
            if *count >= MAX_INDEX_ENTRIES || tuple.len() < 4 {
                return;
            }
            let Some(raw_doc_idx) = tuple[0].as_u64().map(|v| v as usize) else {
                return;
            };
            let Some(&local_doc_idx) = doc_index_map.get(&raw_doc_idx) else {
                return;
            };
            let objtype_key = tuple[1]
                .as_u64()
                .map(|v| v.to_string())
                .or_else(|| tuple[1].as_str().map(str::to_string))
                .unwrap_or_default();
            let objtype = objtypes
                .get(&objtype_key)
                .cloned()
                .unwrap_or_else(|| "symbol".to_string());
            let anchor_raw = tuple[3].as_str().unwrap_or("");
            let fullname = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}.{name}")
            };
            let resolved_anchor = match anchor_raw {
                "" => fullname.clone(),
                "-" => format!("{objtype}-{fullname}"),
                explicit => explicit.to_string(),
            };
            let base_doc = &docs[local_doc_idx];
            let Ok(mut target) = Url::parse(&base_doc.url) else {
                return;
            };
            if !resolved_anchor.is_empty() {
                target.set_fragment(Some(&resolved_anchor));
            }
            symbols.push(SphinxSymbol {
                fullname,
                shortname: name.to_string(),
                objtype,
                url: target.into(),
                doc_title: base_doc.title.clone(),
                anchor_provenance: AnchorProvenance::Declared,
            });
            *count += 1;
        };

    let mut sym_steps = 0usize;
    for (prefix, bucket) in raw.objects {
        if entry_count >= MAX_INDEX_ENTRIES {
            break;
        }
        match bucket {
            SphinxObjectsBucket::Map(map) => {
                for (name, tuple) in map {
                    sym_steps += 1;
                    if sym_steps.is_multiple_of(256) {
                        crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
                    }
                    push_symbol(&prefix, &name, &tuple, &mut entry_count);
                }
            }
            SphinxObjectsBucket::List(list) => {
                for tuple in list {
                    sym_steps += 1;
                    if sym_steps.is_multiple_of(256) {
                        crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
                    }
                    if let Some(name) = tuple.get(4).and_then(|v| v.as_str()) {
                        push_symbol(&prefix, name, &tuple, &mut entry_count);
                    }
                }
            }
        }
    }

    let mut headings = Vec::new();
    let mut heading_steps = 0usize;
    for (heading, entries) in raw.alltitles {
        if entry_count >= MAX_INDEX_ENTRIES {
            break;
        }
        for pair in entries {
            heading_steps += 1;
            if heading_steps.is_multiple_of(256) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            if entry_count >= MAX_INDEX_ENTRIES || pair.is_empty() {
                break;
            }
            let Some(raw_doc_idx) = pair[0].as_u64().map(|v| v as usize) else {
                continue;
            };
            let Some(&local_doc_idx) = doc_index_map.get(&raw_doc_idx) else {
                continue;
            };
            let base_doc = &docs[local_doc_idx];
            let Ok(mut target) = Url::parse(&base_doc.url) else {
                continue;
            };
            let anchor_prov = pair
                .get(1)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|frag| {
                    target.set_fragment(Some(frag));
                    AnchorProvenance::Declared
                });
            headings.push(SphinxHeading {
                heading: heading.clone(),
                url: target.into(),
                doc_title: base_doc.title.clone(),
                anchor_provenance: anchor_prov,
            });
            entry_count += 1;
        }
    }

    let remap_postings = |raw_map: HashMap<String, OneOrManyUsize>| -> HashMap<String, Vec<usize>> {
        let mut out = HashMap::with_capacity(raw_map.len());
        for (term, list) in raw_map {
            let mapped: Vec<usize> = list
                .into_vec()
                .into_iter()
                .filter_map(|idx| doc_index_map.get(&idx).copied())
                .collect();
            if !mapped.is_empty() {
                out.insert(term.to_ascii_lowercase(), mapped);
            }
        }
        out
    };

    Ok(SphinxIndex {
        docs,
        symbols,
        headings,
        titleterms: remap_postings(raw.titleterms),
        terms: remap_postings(raw.terms),
    })
}

impl SphinxIndex {
    pub(crate) fn all_page_urls(&self) -> Vec<String> {
        self.docs.iter().map(|d| d.url.clone()).collect()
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

        let mut candidates: Vec<IndexCandidate> = Vec::new();
        let mut seen_urls: HashSet<String> = HashSet::new();

        // 1. Exact & prefix symbol matches from `objects` (highest precision, declared `#anchor`).
        for (i, sym) in self.symbols.iter().enumerate() {
            if i.is_multiple_of(512) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            let full_lower = sym.fullname.to_ascii_lowercase();
            let short_lower = sym.shortname.to_ascii_lowercase();
            let is_exact_full = full_lower == raw_trimmed;
            let is_exact_short = short_lower == raw_trimmed;
            let all_tokens_in_symbol = tokens
                .iter()
                .all(|t| full_lower.contains(t.as_str()) || short_lower.contains(t.as_str()));

            let score = if is_exact_full {
                100.0
            } else if is_exact_short && tokens.len() == 1 {
                85.0
            } else if all_tokens_in_symbol {
                let is_exact_member = tokens
                    .last()
                    .is_some_and(|last| short_lower == last.as_str());
                if is_exact_member {
                    80.0
                } else {
                    45.0
                }
            } else {
                continue;
            };

            let exact = is_exact_full
                || (is_exact_short && tokens.len() == 1)
                || (all_tokens_in_symbol
                    && tokens
                        .last()
                        .is_some_and(|last| short_lower == last.as_str()));

            if seen_urls.insert(sym.url.clone()) {
                candidates.push(IndexCandidate {
                    url: sym.url.clone(),
                    title: format!("{} ({})", sym.fullname, sym.objtype),
                    snippet: format!("Sphinx symbol in {}", sym.doc_title),
                    score,
                    exact_symbol_match: exact,
                    anchor_provenance: Some(sym.anchor_provenance),
                });
            }
        }

        // 2. Section heading matches from `alltitles`.
        for (i, h) in self.headings.iter().enumerate() {
            if i.is_multiple_of(512) {
                crate::work::checkpoint().map_err(|_| DocsIndexError::Cancelled)?;
            }
            let lower = h.heading.to_ascii_lowercase();
            let matched = tokens.iter().filter(|t| lower.contains(t.as_str())).count();
            if matched == 0 {
                continue;
            }
            if matched == tokens.len() || (tokens.len() > 2 && matched * 2 >= tokens.len()) {
                let ratio = matched as f64 / tokens.len() as f64;
                let exact_heading = lower == raw_trimmed;
                let score = if exact_heading { 55.0 } else { 32.0 * ratio };
                if seen_urls.insert(h.url.clone()) {
                    let title = if h.heading.eq_ignore_ascii_case(&h.doc_title) {
                        h.doc_title.clone()
                    } else {
                        format!("{} ({})", h.heading, h.doc_title)
                    };
                    candidates.push(IndexCandidate {
                        url: h.url.clone(),
                        title,
                        snippet: format!("Sphinx section in {}", h.doc_title),
                        score,
                        exact_symbol_match: false,
                        anchor_provenance: h.anchor_provenance,
                    });
                }
            }
        }

        // 3. Document-level inverted index (`titleterms` + `terms`).
        let mut doc_scores: HashMap<usize, (f64, usize)> = HashMap::new();
        for tok in &tokens {
            let mut matched_docs: HashSet<usize> = HashSet::new();
            if let Some(list) = self.titleterms.get(tok) {
                let idf = 1.0
                    + (self.docs.len() as f64 / (list.len() as f64 + 1.0))
                        .ln()
                        .max(0.0);
                for &idx in list {
                    let entry = doc_scores.entry(idx).or_insert((0.0, 0));
                    entry.0 += 6.0 * idf;
                    if matched_docs.insert(idx) {
                        entry.1 += 1;
                    }
                }
            }
            if let Some(list) = self.terms.get(tok) {
                let idf = 1.0
                    + (self.docs.len() as f64 / (list.len() as f64 + 1.0))
                        .ln()
                        .max(0.0);
                for &idx in list {
                    let entry = doc_scores.entry(idx).or_insert((0.0, 0));
                    entry.0 += 2.0 * idf;
                    if matched_docs.insert(idx) {
                        entry.1 += 1;
                    }
                }
            }
        }

        for (doc_idx, (raw_score, matched_terms)) in doc_scores {
            let doc = &self.docs[doc_idx];
            if !seen_urls.insert(doc.url.clone()) {
                continue;
            }
            let coverage = matched_terms as f64 / tokens.len() as f64;
            let score = raw_score * (0.5 + coverage);
            candidates.push(IndexCandidate {
                url: doc.url.clone(),
                title: doc.title.clone(),
                snippet: format!("Sphinx documentation page: {}", doc.title),
                score,
                exact_symbol_match: false,
                anchor_provenance: None,
            });
        }

        candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.url.cmp(&b.url)));
        candidates.truncate(limit);
        Ok(candidates)
    }
}
