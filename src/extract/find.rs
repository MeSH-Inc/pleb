//! Whole-document `--find`: the terms asked for, what each matched, and when absence is certified.

use super::focus::{contains_folded, has_find_match, SearchText};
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
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct FindMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub snippet: String,
}

/// Why a term without matches needs a second look.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FindCaution {
    /// The term reads as a search pattern, or as Markdown, that may match. Its absence is not
    /// certified.
    PatternSyntax,
    /// The page source holds the term outside the checked text.
    OutsideScope,
}

/// What one term matched.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct FindTerm {
    #[serde(serialize_with = "serialize_echoed_query")]
    pub query: String,
    pub total_matches: usize,
    pub certified_absent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caution: Option<FindCaution>,
}

/// Whole-document phrase search outcome returned by `--find` / MCP `find`.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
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
        self.absence_message_with_raw_hint(true)
    }

    /// Same as `absence_message`, omitting advice to read raw source when the
    /// calling surface (e.g. `pleb mcp --profile core`) exposes `scope` without `format="raw"`.
    pub(crate) fn absence_message_with_raw_hint(&self, allow_raw_format: bool) -> Option<String> {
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
            let is_full = self.checked_scope == super::ExtractionScope::Full.as_str();
            let line = match (is_full, allow_raw_format) {
                (true, true) => format!(
                    "The page source does contain {elsewhere} outside that text (hidden, navigation or metadata). Check the raw page."
                ),
                (false, true) => format!(
                    "The page source does contain {elsewhere} outside that text (hidden, navigation or metadata). Check the full scope or the raw page."
                ),
                (false, false) => format!(
                    "The page source does contain {elsewhere} outside that text (hidden, navigation or metadata). Check the full scope."
                ),
                (true, false) => format!(
                    "The page source does contain {elsewhere} outside rendered text (hidden markup, scripts or metadata)."
                ),
            };
            lines.push(line);
        }
        for term in absent().filter(is_pattern) {
            let reading = read_as_pattern(&term.query);
            let reason = if reading == PatternReading::Text {
                "Find skips Markdown marks such as ** and `."
            } else {
                "Find does not read patterns."
            };
            let plain: Option<Vec<String>> = match reading {
                PatternReading::Forms(forms) => {
                    let single = |mut form: Vec<String>| (form.len() == 1).then(|| form.remove(0));
                    forms.into_iter().map(single).collect()
                }
                _ => None,
            };
            let advice = match plain.as_deref() {
                Some([form]) => format!("Search \"{form}\" instead."),
                Some(forms) if forms.len() > MAX_FIND_TERMS => format!(
                    "Search its parts as separate phrases, up to {MAX_FIND_TERMS} in one read."
                ),
                Some(forms) => format!(
                    "Search {} as separate phrases.",
                    join(forms.iter().map(|form| format!("\"{form}\"")).collect())
                ),
                None => "Search for plain text instead.".to_string(),
            };
            lines.push(format!(
                "No matches for the literal text {} (absence not certified). {reason} {advice}",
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
        notes.push("phrases are matched as plain text".into());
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

/// How a term without literal matches reads to `grep`.
#[derive(Debug, PartialEq, Eq)]
enum PatternReading {
    /// As the same text.
    Text,
    /// As any of these forms. Between the pieces of one form stands any single character.
    Forms(Vec<Vec<String>>),
    /// As syntax that has no short list of forms, such as `.*` or `[0-9]`.
    Open,
}

const MAX_PATTERN_FORMS: usize = 32;

fn read_as_pattern(query: &str) -> PatternReading {
    if has_open_syntax(query) {
        return PatternReading::Open;
    }
    let mut seen: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
    let mut forms: Vec<Vec<String>> = Vec::new();
    for part in alternatives(query) {
        let Some(more) = forms_of(part) else {
            return PatternReading::Open;
        };
        for form in more {
            if form != [""] && !seen.contains(&form) {
                if forms.len() >= MAX_PATTERN_FORMS {
                    return PatternReading::Open;
                }
                seen.insert(form.clone());
                forms.push(form);
            }
        }
    }
    if forms.is_empty() || forms == [[query]] {
        PatternReading::Text
    } else {
        PatternReading::Forms(forms)
    }
}

/// The sides of `a|b`, or of `a\|b` as basic `grep` spells it. `a || b` is code.
fn alternatives(query: &str) -> impl Iterator<Item = &str> {
    let whole = !query.contains('|') || query.contains("||");
    query
        .split(move |ch| ch == '|' && !whole)
        .map(move |part| match part.strip_suffix('\\') {
            Some(basic) if !whole => basic,
            _ => part,
        })
}

/// The text one alternative stands for. `None` when that is not a short list.
///
/// Punctuation is often just text, so each sign counts as syntax only where a pattern would use
/// it: `colou?r` but not `the fee?`, `^Cost` but not `^1.2.3`, `total$` but not `US$`, and
/// `free.shipping` but not `8.5` or `U.S.`. `nozzle*` reads as words that start with `nozzle`.
fn forms_of(part: &str) -> Option<Vec<Vec<String>>> {
    let chars: Vec<char> = part.trim().chars().collect();
    let letters_before = |at: usize| {
        let run = chars[..at].iter().rev();
        run.take_while(|ch| ch.is_alphabetic()).count()
    };
    let letters_after = |at: usize| {
        let run = chars[at + 1..].iter();
        run.take_while(|ch| ch.is_alphabetic()).count()
    };
    let is_version = |rest: &[char]| {
        let digits = rest.iter().take_while(|ch| ch.is_ascii_digit()).count();
        digits > 0 && rest.get(digits) == Some(&'.')
    };

    let line_start = chars.first() == Some(&'^') && !is_version(&chars[1..]);
    let mut end = chars.len();
    if end > 1 && chars[end - 1] == '$' {
        let before = chars[end - 2];
        let closes_text = matches!(before, ')' | '.' | ':' | ',' | '!' | '?');
        if before != '\\' && (line_start || closes_text || letters_before(end - 1) > 2) {
            end -= 1;
        }
    }

    let mut forms = vec![vec![String::new()]];
    let push = |forms: &mut Vec<Vec<String>>, ch: char| {
        for piece in forms.iter_mut().filter_map(|form| form.last_mut()) {
            piece.push(ch);
        }
    };
    let pop = |forms: &mut Vec<Vec<String>>| {
        for piece in forms.iter_mut().filter_map(|form| form.last_mut()) {
            piece.pop();
        }
    };
    let mut at = usize::from(line_start);
    while at < end {
        let ch = chars[at];
        let previous = at.checked_sub(1).map(|before| chars[before]);
        let next = chars[at + 1..end].first().copied();
        let ends_word = !next.is_some_and(char::is_alphanumeric);
        match ch {
            '\\' if next.is_some_and(|ch| ch.is_ascii_punctuation()) => {
                push(&mut forms, chars[at + 1]);
                at += 1;
            }
            '.' if letters_before(at) > 0
                && letters_after(at) > 0
                && letters_before(at) + letters_after(at) > 3 =>
            {
                forms.iter_mut().for_each(|form| form.push(String::new()));
            }
            '?' if at > 0
                && (next.is_some_and(|ch| !ch.is_whitespace())
                    || (at > 1 && chars[at - 2] == '\\')) =>
            {
                let with = forms.clone();
                pop(&mut forms);
                forms.extend(with);
            }
            // A plural such as `reviews?`. Any other word before a final `?` is a question.
            '?' if previous == Some('s') => pop(&mut forms),
            '?' if previous.is_some_and(char::is_alphanumeric) => {}
            '*' if ends_word && next != Some('*') && letters_before(at) > 1 => {}
            '*' | '+' if ends_word && previous == Some(')') => return None,
            '[' if is_letter_in_both_cases(&chars[at..]) => {
                push(&mut forms, chars[at + 1]);
                at += 3;
            }
            _ => push(&mut forms, ch),
        }
        if forms.len() > MAX_PATTERN_FORMS {
            return None;
        }
        at += 1;
    }
    for form in &mut forms {
        if let [plain] = form.as_mut_slice() {
            *plain = plain.trim().to_string();
        }
    }
    Some(forms)
}

/// Whether `text` starts with a class like `[Uu]`, which matches one letter without case.
fn is_letter_in_both_cases(text: &[char]) -> bool {
    matches!(text, ['[', a, b, ']', ..]
        if a.is_alphabetic() && a != b && a.to_lowercase().eq(b.to_lowercase()))
}

/// Syntax that seldom occurs in prose or code, common in `grep` patterns, and without a short
/// list of plain forms.
fn has_open_syntax(text: &str) -> bool {
    const MARKS: [&str; 9] = [
        ".*", ".+", "[0-9", "[a-z", "[A-Z", "(?:", "(?i", "^#+", "^#*",
    ];
    let after = |mark: &str, is_syntax: fn(char) -> bool| {
        text.match_indices(mark).any(|(at, _)| {
            let rest = text[at + mark.len()..].chars().next();
            rest.is_some_and(is_syntax)
        })
    };
    let class_escape = || {
        text.match_indices('\\').any(|(at, _)| {
            let mut rest = text[at + 1..].chars();
            matches!(rest.next(), Some('d' | 'w' | 's' | 'b' | 'D' | 'W' | 'S'))
                && !rest.next().is_some_and(char::is_alphanumeric)
        })
    };
    MARKS.iter().any(|mark| text.contains(mark))
        || after(".{", |ch| ch.is_ascii_digit())
        || after(r".\{", |ch| ch.is_ascii_digit())
        || after(".?", char::is_alphanumeric)
        || (text.contains('(') && text.contains('|') && !text.contains("||"))
        || class_escape()
        || has_character_class(text)
}

/// Whether a bracket pair is used as a class: `[^)]*` or `gr[ae]y`, but not `rows[0]+1`, a
/// `[^1]` footnote or `[Docs](url)`.
fn has_character_class(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut next_close = 0usize;
    for open in 0..chars.len() {
        if chars[open] != '[' || is_letter_in_both_cases(&chars[open..]) {
            continue;
        }
        let negated = chars.get(open + 1) == Some(&'^');
        // A `]` in first place is a member of the class.
        let first = open + 1 + usize::from(negated);
        if next_close <= first {
            let Some(found) = (first + 1..chars.len()).find(|&at| chars[at] == ']') else {
                return false;
            };
            next_close = found;
        }
        let after = &chars[next_close + 1..];
        let after = after.strip_prefix(&['\\']).unwrap_or(after);
        let matched = match after.first() {
            Some('*' | '+' | '{') => negated || !(open > 0 && chars[open - 1].is_alphanumeric()),
            Some(ch) => ch.is_alphanumeric(),
            None => false,
        };
        if matched {
            return true;
        }
    }
    false
}

/// Whether a term without literal matches could match when read as a pattern or as Markdown.
///
/// The plain forms it stands for are looked up in the text. When none is there, both readings
/// agree that the term is absent.
#[cfg(test)]
pub(super) fn may_match_as_pattern(query: &str, content: &str, is_markdown: bool) -> bool {
    let search = SearchText::new(content, is_markdown, None);
    may_match_as_pattern_in(query, &search)
}

pub(super) fn may_match_as_pattern_in(query: &str, search: &SearchText<'_>) -> bool {
    // A search skips Markdown marks, so a phrase copied with them (`**Note:**`) finds nothing.
    let is_printed = |text: &str| {
        search.is_markdown() && text.contains(['*', '`']) && search.contains_raw_folded(text)
    };
    match read_as_pattern(query) {
        PatternReading::Text => is_printed(query),
        PatternReading::Open => true,
        PatternReading::Forms(forms) => forms.iter().any(|form| match form.as_slice() {
            [plain] => search.has_match(plain) || is_printed(plain),
            pieces => contains_spaced(search.lower_visible(), pieces),
        }),
    }
}

/// Whether `text` holds all `pieces` on one line with a single character between neighbours.
fn contains_spaced(text: &str, pieces: &[String]) -> bool {
    let pieces: Vec<String> = pieces.iter().map(|piece| piece.to_lowercase()).collect();
    let Some((first, others)) = pieces.split_first() else {
        return false;
    };
    if first.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = text[offset..].find(first.as_str()) {
        let start = offset + rel;
        let rest = &text[start + first.len()..];
        let matched = others
            .iter()
            .try_fold(rest, |rest, piece| {
                let mut rest = rest.chars();
                rest.next().filter(|&between| between != '\n')?;
                rest.as_str().strip_prefix(piece.as_str())
            })
            .is_some();
        if matched {
            return true;
        }
        offset = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Collect terms present in readable parts of an already-parsed HTML tree:
/// text, JSON blocks and descriptive attributes, but no styles, scripts, class names or URLs.
pub(super) fn terms_in_html(terms: &FindTerms, html: &Html) -> Vec<String> {
    let candidates: Vec<&str> = terms.iter().collect();
    find_terms_in_html(candidates, html)
}

/// Terms missing from the extracted `content` that readable parts of the HTML `source` hold:
/// text, JSON blocks and descriptive attributes, but no styles, scripts, class names or URLs.
pub(super) fn terms_elsewhere(
    terms: &FindTerms,
    content: &str,
    source: &str,
    is_markdown: bool,
) -> Vec<String> {
    let missing: Vec<&str> = terms
        .iter()
        .filter(|term| !has_find_match(content, term, is_markdown))
        .collect();
    if missing.is_empty() {
        return Vec::new();
    }
    let html = Html::parse_document(source);
    find_terms_in_html(missing, &html)
}

fn find_terms_in_html(mut missing: Vec<&str>, html: &Html) -> Vec<String> {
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
            "^Cost",
            "kit$",
            "colou?r|prices?",
            "pric*",
            "gar.en",
            "[Pp]rice",
            "pumps?",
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
    fn a_phrase_reads_as_grep_would_only_where_a_pattern_uses_the_sign() {
        let forms = |query: &str| match read_as_pattern(query) {
            PatternReading::Forms(forms) => {
                let shown: Vec<String> = forms.iter().map(|form| form.join("_")).collect();
                shown.join(", ")
            }
            other => format!("{other:?}"),
        };
        for (query, expected) in [
            ("^Cost", "Cost"),
            (r"^\- item", "- item"),
            ("total$", "total"),
            (r"^\$20\.04$", "$20.04"),
            ("colou?r", "color, colour"),
            ("https?://a", "http://a, https://a"),
            ("20 ?L", "20L, 20 L"),
            (r"ex\.? vat", "ex vat, ex. vat"),
            ("reviews?", "review"),
            ("Is it free?", "Is it free"),
            ("nozzle*", "nozzle"),
            ("[Uu]pdated", "updated"),
            ("Don.t save", "Don_t save"),
            (r"^Status|price\|a\.b", "Status, price, a.b"),
            ("price|", "price"),
        ] {
            assert_eq!(
                forms(query).to_lowercase(),
                expected.to_lowercase(),
                "{query}"
            );
        }
        for query in [
            "price",
            "^1.2.3",
            "^",
            "$",
            "US$",
            "40$",
            "$40",
            "8.5",
            "U.S.",
            "a.m.",
            "C++",
            "a*b",
            "**note**",
            "5 * 3",
            "a || b",
            "foo()",
            "[^1]",
            "rows[0]",
            "[Docs](url)",
            r"C:\data",
            r"C:\dir\",
            "?",
            "*.rs",
        ] {
            assert_eq!(forms(query), "Text", "{query}");
        }
        for query in [
            ".*",
            "a.+b",
            ".{0,9}x",
            r".\{9\}x",
            "4.?x",
            "[0-9]",
            "[^)]*",
            "gr[ae]y",
            r"\d",
            r"\bIVA\b",
            "(a|b)",
            "(kit)+",
            "^#+",
            "a?b?c?d?e?f?g",
        ] {
            assert_eq!(forms(query), "Open", "{query}");
        }
        assert_eq!(forms("rows[0]+1"), "Text", "code, not a class");
    }

    #[test]
    fn any_mix_of_signs_can_be_read() {
        let signs: Vec<char> = r"^$?*+.|\[]{}()ab9S é".chars().collect();
        let mut seed = 1u64;
        for _ in 0..20_000 {
            let mut query = String::new();
            for _ in 0..seed % 13 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                query.push(signs[(seed >> 33) as usize % signs.len()]);
            }
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1) >> 1;
            may_match_as_pattern(&query, "ab 9é **a.b** [S](b)\nba", true);
        }
    }

    #[test]
    fn a_phrase_copied_with_its_markdown_marks_is_not_certified_absent() {
        let body = "<main><h1>Kit</h1><p><strong>Note:</strong> call <code>open_valve()</code> \
                    first.</p></main>";
        for query in ["**Note:**", "`open_valve()`", "^\\*\\*Note"] {
            let doc = find(body, &[query], None);
            assert_eq!(
                outcomes(&doc),
                [(0, false, Some(FindCaution::PatternSyntax))],
                "{query}"
            );
        }
        let doc = find(body, &["**Note:**"], None);
        assert!(doc.content.contains("Find skips Markdown marks"));
        for query in ["**Warning:**", "`close_valve()`", "2**8"] {
            let doc = find(body, &[query], None);
            assert_eq!(outcomes(&doc), [(0, true, None)], "{query}");
        }
    }

    #[test]
    fn many_alternatives_point_at_the_phrase_limit() {
        let query = "price|a1|b2|c3|d4|e5|f6|g7|h8";
        let doc = find(SHOP, &[query], None);
        assert!(
            doc.content.ends_with("up to 8 in one read."),
            "{}",
            doc.content
        );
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

        // Core-profile wording advises checking `full` scope on clean reads without
        // referencing an unavailable `raw` format parameter.
        let clean_find = find(SHOP, &["1849"], None).find_result.unwrap();
        let clean_core = clean_find.absence_message_with_raw_hint(false).unwrap();
        assert!(clean_core.contains("Check the full scope."), "{clean_core}");
        assert!(!clean_core.contains("raw page"), "{clean_core}");

        let full_opts = ExtractOptions {
            scope: super::super::ExtractionScope::Full,
            find: FindTerms::new(["1849".to_string()]),
            ..Default::default()
        };
        let url = "https://shop.example.com/kit".parse().unwrap();
        let full_find = extract_document(SHOP, &url, Some("text/html"), &full_opts)
            .unwrap()
            .find_result
            .unwrap();
        let full_default = full_find.absence_message_with_raw_hint(true).unwrap();
        let full_core = full_find.absence_message_with_raw_hint(false).unwrap();
        assert!(
            full_default.contains("Check the raw page."),
            "{full_default}"
        );
        assert!(!full_core.contains("Check the raw page"), "{full_core}");
        assert!(full_core.contains("outside rendered text"), "{full_core}");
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
