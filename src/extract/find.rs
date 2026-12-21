//! Whole-document `--find`: the terms asked for, what each matched, and when absence is certified.

use super::focus::{contains_folded, has_find_match};
use super::html_tree::Html;

/// Most terms one search accepts.
pub const MAX_FIND_TERMS: usize = 8;
/// Every item of a batch repeats its terms, so a long phrase is cut in the reply.
const MAX_ECHOED_QUERY_CHARS: usize = 120;

/// Distinct phrases searched together, each matched literally and without case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindTerms(Vec<String>);

impl FindTerms {
    /// Trims each phrase and drops blanks and repeats. `None` when no phrase is left.
    pub fn new(phrases: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut seen = std::collections::HashSet::new();
        let terms: Vec<String> = phrases
            .into_iter()
            .map(|phrase| phrase.trim().to_string())
            .filter(|phrase| !phrase.is_empty() && seen.insert(phrase.to_lowercase()))
            .collect();
        (!terms.is_empty()).then_some(Self(terms))
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub(crate) fn count(&self) -> usize {
        self.0.len()
    }
}

impl From<&str> for FindTerms {
    fn from(phrase: &str) -> Self {
        Self(vec![phrase.trim().to_string()])
    }
}

impl From<String> for FindTerms {
    fn from(phrase: String) -> Self {
        phrase.as_str().into()
    }
}

/// One section-anchored match returned by `--find`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FindMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub snippet: String,
}

/// Why a term without matches needs a second look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindCaution {
    /// The term reads as a search pattern that may match, so its absence is not certified.
    PatternSyntax,
    /// The page source holds the term outside the checked text.
    OutsideScope,
}

/// What one term matched.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FindTerm {
    #[serde(serialize_with = "serialize_echoed_query")]
    pub query: String,
    pub total_matches: usize,
    pub certified_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caution: Option<FindCaution>,
}

/// Whole-document phrase search outcome returned by `--find` / MCP `find`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FindResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub checked_scope: String,
    pub complete: bool,
    /// True only when every term is certified absent.
    pub certified_absent: bool,
    /// Sum over all terms.
    pub total_matches: usize,
    pub expanded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<FindMatch>,
    /// Per-term outcomes in the order asked. One term without a caution adds nothing to the
    /// fields above, so it is left out of the serialized form.
    #[serde(default, skip_serializing_if = "restates_totals")]
    pub terms: Vec<FindTerm>,
}

fn restates_totals(terms: &[FindTerm]) -> bool {
    terms.len() < 2 && terms.iter().all(|term| term.caution.is_none())
}

fn serialize_echoed_query<S: serde::Serializer>(query: &str, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(&clamp_chars(query, MAX_ECHOED_QUERY_CHARS))
}

fn clamp_chars(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]).into(),
        None => text.into(),
    }
}

impl FindResult {
    /// Attach acquisition provenance. Absence is certified only for a term without matches in a
    /// document that was both acquired and extracted completely.
    pub fn finalize_provenance(&mut self, digest: String, source_complete: bool) {
        self.digest = Some(digest);
        self.complete &= source_complete;
        self.certify();
    }

    pub(super) fn certify(&mut self) {
        for term in &mut self.terms {
            term.certified_absent = self.complete
                && term.total_matches == 0
                && term.caution != Some(FindCaution::PatternSyntax);
        }
        self.certified_absent = if self.terms.is_empty() {
            self.complete && self.total_matches == 0
        } else {
            self.terms.iter().all(|term| term.certified_absent)
        };
    }

    /// States which terms have no match, and what that does and does not establish.
    pub(super) fn absence_message(&self) -> Option<String> {
        let quoted = |term: &FindTerm| format!("\"{}\"", term.query);
        let absent = || self.terms.iter().filter(|term| term.total_matches == 0);
        let is_pattern = |term: &&FindTerm| term.caution == Some(FindCaution::PatternSyntax);
        let join = |terms: Vec<String>| terms.join(", ");

        let mut lines = Vec::new();
        let plain = join(absent().filter(|t| !is_pattern(t)).map(quoted).collect());
        if !plain.is_empty() {
            lines.push(if self.complete {
                format!(
                    "No matches for {plain} (certified absent across complete {} document).",
                    self.checked_scope
                )
            } else {
                format!("No matches for {plain} (document incomplete; absence not certified).")
            });
        }
        let elsewhere = join(
            absent()
                .filter(|term| term.caution == Some(FindCaution::OutsideScope))
                .map(quoted)
                .collect(),
        );
        if !elsewhere.is_empty() {
            let advice = if self.checked_scope == super::ExtractionScope::Full.as_str() {
                "Check the raw page."
            } else {
                "Check the full scope or the raw page."
            };
            lines.push(format!(
                "The page source does contain {elsewhere} outside that text (hidden, navigation or metadata). {advice}"
            ));
        }
        for term in absent().filter(is_pattern) {
            let parts = pattern_parts(&term.query).filter(|_| !has_pattern_syntax(&term.query));
            let advice = match parts.as_deref() {
                Some([plain]) => format!("Search \"{plain}\" instead."),
                Some(parts) => format!(
                    "Search {} as separate phrases.",
                    join(parts.iter().map(|part| format!("\"{part}\"")).collect())
                ),
                None => "Search for plain text instead.".to_string(),
            };
            lines.push(format!(
                "No matches for the literal text {} (absence not certified). Find does not read patterns. {advice}",
                quoted(term)
            ));
        }
        (!lines.is_empty()).then(|| lines.join("\n"))
    }
}

/// Format a compact `Find:` summary line shared by CLI stderr and MCP text headers. It leaves
/// the phrases out, like every diagnostic that may describe a signed-in page.
pub fn format_find_cue(find: &FindResult) -> String {
    let total = find.total_matches;
    let noun = if total == 1 { "match" } else { "matches" };
    let caution = |kind| find.terms.iter().any(|term| term.caution == Some(kind));
    let mut notes: Vec<String> = Vec::new();
    if total == 0 {
        notes.push(match (find.certified_absent, find.complete) {
            (true, _) if find.checked_scope.is_empty() => {
                "certified absent across complete document".into()
            }
            (true, _) => format!(
                "certified absent across complete {} document",
                find.checked_scope
            ),
            (false, false) => "incomplete document; absence not certified".into(),
            (false, true) => "absence not certified".into(),
        });
    } else {
        if find.expanded {
            notes.push("expanded".into());
        }
        let missed = find.terms.iter().filter(|t| t.total_matches == 0).count();
        if missed > 0 {
            notes.push(format!(
                "{missed} of {} phrases without a match",
                find.terms.len()
            ));
        }
        if !find.complete {
            notes.push("incomplete document".into());
        }
    }
    if caution(FindCaution::PatternSyntax) {
        notes.push("phrases are literal, not patterns".into());
    }
    if caution(FindCaution::OutsideScope) {
        notes.push("present elsewhere in page source".into());
    }
    let mut cue = format!("Find: {total} {noun}");
    if !notes.is_empty() {
        cue.push_str(&format!(" ({})", notes.join("; ")));
    }
    cue
}

/// What `grep` would look for given a term with `|` or escaped punctuation: `a|b` and `a\|b` as
/// their parts, `a\.b` as `a.b`. `None` when the term has neither.
fn pattern_parts(query: &str) -> Option<Vec<String>> {
    let splits = query.contains('|') && !query.contains("||");
    let mut parts = vec![String::new()];
    let mut chars = query.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek().is_some_and(char::is_ascii_punctuation) => {
                let escaped = chars.next().unwrap_or(ch);
                if escaped == '|' && splits {
                    parts.push(String::new());
                } else {
                    parts.last_mut()?.push(escaped);
                }
            }
            '|' if splits => parts.push(String::new()),
            _ => parts.last_mut()?.push(ch),
        }
    }
    let parts: Vec<String> = parts
        .iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty() && parts != [query]).then_some(parts)
}

/// Syntax that seldom occurs in prose or code but is common in `grep` patterns.
fn has_pattern_syntax(text: &str) -> bool {
    const MARKS: [&str; 7] = [".*", ".+", "[0-9", "[a-z", "[A-Z", "(?:", "(?i"];
    let class_escape = || {
        text.match_indices('\\').any(|(at, _)| {
            let mut rest = text[at + 1..].chars();
            matches!(rest.next(), Some('d' | 'w' | 's' | 'b' | 'D' | 'W' | 'S'))
                && !rest.next().is_some_and(char::is_alphanumeric)
        })
    };
    MARKS.iter().any(|mark| text.contains(mark))
        || (text.contains('(') && text.contains('|') && !text.contains("||"))
        || class_escape()
}

/// Whether a term without literal matches could match when read as a pattern.
///
/// Alternatives and escapes are settled by looking for the plain text they stand for: when none
/// of it is present, both readings agree that the term is absent.
pub(super) fn may_match_as_pattern(query: &str, content: &str, is_markdown: bool) -> bool {
    has_pattern_syntax(query)
        || pattern_parts(query).is_some_and(|parts| {
            parts
                .iter()
                .any(|part| has_find_match(content, part, is_markdown))
        })
}

/// Terms missing from the extracted `content` that readable parts of the HTML `source` hold:
/// text, JSON blocks and descriptive attributes, but no styles, scripts, class names or URLs.
pub(super) fn terms_elsewhere(
    terms: &FindTerms,
    content: &str,
    source: &str,
    is_markdown: bool,
) -> Vec<String> {
    let mut missing: Vec<&str> = terms
        .iter()
        .filter(|term| !has_find_match(content, term, is_markdown))
        .collect();
    let mut found = Vec::new();
    if missing.is_empty() {
        return found;
    }
    let mut look_in = |text: &str| {
        missing.retain(|term| {
            let present = contains_folded(text, term);
            if present {
                found.push((*term).to_string());
            }
            !present
        });
        missing.is_empty()
    };
    let html = Html::parse_document(source);
    for node in html.tree.root().descendants() {
        let done = if let Some(text) = node.value().as_text() {
            let readable = node
                .parent()
                .and_then(|parent| parent.value().as_element())
                .is_none_or(|parent| match parent.name() {
                    "style" => false,
                    "script" => parent
                        .attr("type")
                        .is_some_and(|kind| kind.to_ascii_lowercase().contains("json")),
                    _ => true,
                });
            readable && look_in(&text.text)
        } else if let Some(element) = node.value().as_element() {
            element.attrs().any(|(name, value)| {
                let descriptive = matches!(
                    name,
                    "content" | "alt" | "title" | "value" | "placeholder" | "aria-label"
                ) || name.starts_with("data-");
                descriptive && look_in(value)
            })
        } else {
            false
        };
        if done {
            break;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::{extract_document, ExtractOptions, ExtractedDocument};
    use super::*;

    const SHOP: &str = r#"<html><head><title>Hose kit</title>
<meta name="description" content="Ships worldwide">
<style>.zebra{color:red}</style><script>var hidden="walrus";</script>
<script type="application/ld+json">{"@type":"Product","offers":{"price":"1849.00"}}</script></head>
<body><main><h1>Hose kit</h1><p class="gecko">A coiled hose with fittings for garden pumps.</p>
<h2>Cost</h2><p>The listed price is 40 dollars for the kit.</p>
<h2>Supply</h2><p>Nine units are in stock today.</p></main></body></html>"#;

    fn find(body: &str, terms: &[&str], max_bytes: Option<usize>) -> ExtractedDocument {
        let options = ExtractOptions {
            find: FindTerms::new(terms.iter().map(ToString::to_string)),
            max_bytes,
            ..Default::default()
        };
        let url = "https://shop.example.com/kit".parse().unwrap();
        extract_document(body, &url, Some("text/html"), &options).unwrap()
    }

    fn outcomes(doc: &ExtractedDocument) -> Vec<(usize, bool, Option<FindCaution>)> {
        let result = doc.find_result.as_ref().unwrap();
        let terms = result.terms.iter();
        terms
            .map(|t| (t.total_matches, t.certified_absent, t.caution))
            .collect()
    }

    #[test]
    fn terms_drop_blanks_and_repeats() {
        let phrases = [" Price ", "", "price", "stock"].map(String::from);
        let terms = FindTerms::new(phrases).unwrap();
        assert_eq!(terms.iter().collect::<Vec<_>>(), ["Price", "stock"]);
        assert_eq!(FindTerms::new([" ".to_string()]), None);
    }

    #[test]
    fn each_term_reports_its_own_outcome() {
        let doc = find(SHOP, &["price", "stock", "warranty"], None);
        assert_eq!(
            outcomes(&doc),
            [(1, false, None), (1, false, None), (0, true, None)]
        );
        let result = doc.find_result.as_ref().unwrap();
        assert!(!result.certified_absent, "two terms are present");
        assert_eq!(result.total_matches, 2);
        let content = &doc.content;
        assert!(
            content.starts_with(
                "No matches for \"warranty\" (certified absent across complete clean document).\n\n"
            ),
            "{content}"
        );
        let (cost, supply) = (content.find("40 dollars"), content.find("Nine units"));
        assert!(cost.is_some() && cost < supply, "document order: {content}");
        assert_eq!(
            format_find_cue(result),
            "Find: 2 matches (expanded; 1 of 3 phrases without a match)"
        );
    }

    #[test]
    fn all_terms_absent_share_one_certificate() {
        let doc = find(SHOP, &["warranty", "refund"], None);
        assert!(doc.find_result.as_ref().unwrap().certified_absent);
        assert_eq!(
            doc.content,
            "No matches for \"warranty\", \"refund\" (certified absent across complete clean document)."
        );
    }

    #[test]
    fn overlapping_terms_count_separately_and_print_once() {
        let doc = find(SHOP, &["listed price", "price", "price is"], None);
        assert_eq!(doc.find_result.as_ref().unwrap().total_matches, 3);
        assert_eq!(doc.content.matches("40 dollars").count(), 1);
    }

    #[test]
    fn pattern_spelling_never_certifies_a_disputed_absence() {
        for query in [
            "price|stock",
            r"price\|stock",
            "pric(e|es)",
            "price.*kit",
            r"\$[0-9]+",
            r"\d+",
            r"\bprice\b",
            r"fittings for garden pumps\.",
        ] {
            let doc = find(SHOP, &[query], None);
            assert_eq!(
                outcomes(&doc),
                [(0, false, Some(FindCaution::PatternSyntax))],
                "{query}"
            );
            assert!(!doc.find_result.as_ref().unwrap().certified_absent);
            assert!(!doc.content.contains("certified absent"), "{}", doc.content);
        }
        let doc = find(SHOP, &["price|stock"], None);
        assert!(doc
            .content
            .ends_with("Search \"price\", \"stock\" as separate phrases."));
        let doc = find(SHOP, &[r"pumps\."], None);
        assert!(doc.content.ends_with("Search \"pumps.\" instead."));
    }

    #[test]
    fn literal_punctuation_keeps_its_certificate() {
        for query in [
            "warranty|refund",
            "C++",
            "What is the fee?",
            "foo()",
            "$40",
            "^1.2.3",
            r"C:\data",
            r"C:\Users\me\.ssh",
            r"example\.com",
            "[^1]",
            "a || b",
        ] {
            let doc = find(SHOP, &[query], None);
            assert_eq!(outcomes(&doc), [(0, true, None)], "{query}");
        }
    }

    #[test]
    fn a_term_only_in_page_source_keeps_its_scope_and_says_so() {
        for query in ["1849", "offers", "worldwide"] {
            let doc = find(SHOP, &[query], None);
            assert_eq!(
                outcomes(&doc),
                [(0, true, Some(FindCaution::OutsideScope))],
                "{query}"
            );
            assert!(doc.content.contains("The page source does contain"));
        }
        for query in ["gecko", "zebra", "walrus"] {
            let doc = find(SHOP, &[query], None);
            assert_eq!(outcomes(&doc), [(0, true, None)], "{query}");
        }
    }

    #[test]
    fn incomplete_acquisition_withdraws_only_the_certificate() {
        let mut doc = find(SHOP, &["price", "warranty"], None);
        let matches = doc.content.split_once("\n\n").unwrap().1.to_string();
        doc.finalize_find_provenance("digest".into(), false);
        assert_eq!(
            doc.content,
            format!("No matches for \"warranty\" (document incomplete; absence not certified).\n\n{matches}")
        );
        assert_eq!(outcomes(&doc), [(1, false, None), (0, false, None)]);
    }

    #[test]
    fn a_tight_cap_shows_every_matched_term_before_a_second_excerpt() {
        let mut body = String::from("<main><h1>Parts</h1>");
        for part in 0..200 {
            body.push_str(&format!(
                "<h2>Part {part}</h2><p>Fitting {part} joins the hose to the pump.</p>"
            ));
        }
        body.push_str("<h2>Supply</h2><p>Nine units are in stock today.</p></main>");
        for cap in [300, 400, 1_600] {
            let doc = find(&body, &["fitting", "stock", "warranty"], Some(cap));
            assert!(doc.content.len() <= cap, "{} > {cap}", doc.content.len());
            assert!(doc.truncated);
            for expected in ["Fitting 0", "in stock", "\"warranty\""] {
                assert!(doc.content.contains(expected), "{cap}: {}", doc.content);
            }
            let result = doc.find_result.as_ref().unwrap();
            assert!(result.matches.iter().any(|m| m.snippet.contains("stock")));
        }
    }

    #[test]
    fn every_cap_is_respected() {
        let terms = ["price", "stock", "warranty", "refund|return", "1849"];
        for cap in 1..700 {
            let doc = find(SHOP, &terms, Some(cap));
            assert!(doc.content.len() <= cap, "{} > {cap}", doc.content.len());
        }
    }

    #[test]
    fn one_plain_term_serializes_as_before() {
        let json = |terms: &[&str]| {
            serde_json::to_value(find(SHOP, terms, None).find_result.unwrap()).unwrap()
        };
        assert!(json(&["price"]).get("terms").is_none());
        assert!(json(&["warranty"]).get("terms").is_none());
        assert_eq!(
            json(&["price|stock"])["terms"][0]["caution"],
            "pattern_syntax"
        );
        assert_eq!(json(&["price", "stock"])["terms"][1]["query"], "stock");
        let long = "x".repeat(5_000);
        let echoed = json(&["price", &long])["terms"][1]["query"].to_string();
        assert!(echoed.len() < 300);
    }
}
