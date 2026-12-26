//! Whole-document `--find`: the terms asked for, what each matched, and when absence is certified.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use super::cmark::{self, VisiblePiece as SearchPiece};
use super::edition::numbered_version;
use super::floor_char_boundary;
use super::html_tree::Html;
use super::markdown::{
    is_empty_atx_heading, open_fence_at, open_fence_info_at, split_atx_heading,
    standalone_fence_lines,
};

/// Most terms one search accepts.
pub const MAX_FIND_TERMS: usize = 8;
/// Every item of a batch repeats its terms, so a long phrase is cut in the reply.
const MAX_ECHOED_QUERY_CHARS: usize = 120;

/// Default byte budget (~2,000 tokens) when CLI-only `--find` is used without explicit `--max-bytes`.
pub const DEFAULT_FIND_MAX_BYTES: usize = 8 * 1024;

const MAX_FIND_SNIPPET_BYTES: usize = 240;
const MAX_FIND_RESULT_MATCHES: usize = 64;
pub(super) const MAX_FIND_SECTION_CHARS: usize = 256;

pub(super) const PART_SEPARATOR: &str = "\n\n";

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
    out.serialize_str(&truncate_chars(query, MAX_ECHOED_QUERY_CHARS, false))
}

fn truncate_chars(text: &str, max: usize, trim_end: bool) -> Cow<'_, str> {
    match text.char_indices().nth(max) {
        Some((end, _)) => {
            let prefix = if trim_end {
                text[..end].trim_end()
            } else {
                &text[..end]
            };
            Cow::Owned(format!("{prefix}…"))
        }
        None => Cow::Borrowed(text),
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
            let full = self.checked_scope == super::ExtractionScope::Full.as_str();
            let tail = match (full, allow_raw_format) {
                (true, true) => "that text (hidden, navigation or metadata). Check the raw page.",
                (false, true) => "that text (hidden, navigation or metadata). Check the full scope or the raw page.",
                (false, false) => "that text (hidden, navigation or metadata). Check the full scope.",
                (true, false) => "rendered text (hidden markup, scripts or metadata).",
            };
            lines.push(format!(
                "The page source does contain {elsewhere} outside {tail}"
            ));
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
    let has_caution = |kind| find.terms.iter().any(|term| term.caution == Some(kind));
    let mut notes: Vec<Cow<'static, str>> = Vec::new();
    if total == 0 {
        notes.push(match (find.certified_absent, find.complete) {
            (true, _) if find.checked_scope.is_empty() => {
                "certified absent across complete document".into()
            }
            (true, _) => format!(
                "certified absent across complete {} document",
                find.checked_scope
            )
            .into(),
            (false, false) => "incomplete document; absence not certified".into(),
            (false, true) => "absence not certified".into(),
        });
    } else {
        if find.expanded {
            notes.push("expanded".into());
        }
        let missed = find.terms.iter().filter(|t| t.total_matches == 0).count();
        if missed > 0 {
            notes.push(format!("{missed} of {} phrases without a match", find.terms.len()).into());
        }
        if !find.complete {
            notes.push("incomplete document".into());
        }
    }
    if has_caution(FindCaution::PatternSyntax) {
        notes.push("phrases are matched as plain text".into());
    }
    if has_caution(FindCaution::OutsideScope) {
        notes.push("present elsewhere in page source".into());
    }
    if notes.is_empty() {
        format!("Find: {total} {noun}")
    } else {
        format!("Find: {total} {noun} ({})", notes.join("; "))
    }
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

pub(super) fn truncate_for_mode_with_source(
    content: &str,
    max_bytes: usize,
    is_markdown: bool,
) -> (String, bool, usize) {
    if is_markdown {
        let (out, truncated, _, copied) =
            super::markdown::truncate_focused_markdown(content, max_bytes);
        (out, truncated, copied)
    } else {
        let (out, truncated, _, copied) = super::truncate_utf8_with_source(content, max_bytes);
        (out, truncated, copied)
    }
}

pub(super) fn truncate_for_mode(
    content: &str,
    max_bytes: usize,
    is_markdown: bool,
) -> (String, bool) {
    let (out, truncated, _) = truncate_for_mode_with_source(content, max_bytes, is_markdown);
    (out, truncated)
}

pub(super) fn fits_safely(content: &str, max_bytes: usize, is_markdown: bool) -> bool {
    content.len() <= max_bytes && (!is_markdown || open_fence_at(content, content.len()).is_none())
}

pub(crate) fn normalize_heading_label(raw_heading: &str) -> String {
    let trimmed = raw_heading.trim_start_matches('#').trim();
    let visible = markdown_inline_visible(trimmed, true, None);
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn is_unsegmented_script(ch: char) -> bool {
    matches!(ch, '\u{1100}'..='\u{11ff}' | '\u{3041}'..='\u{30ff}'
        | '\u{3131}'..='\u{318e}' | '\u{31f0}'..='\u{31ff}'
        | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{a960}'..='\u{a97f}' | '\u{ac00}'..='\u{d7ff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9d}'
        | '\u{20000}'..='\u{2fa1f}' | '\u{30000}'..='\u{323af}')
}

pub(crate) struct HeadingBoundary<'a> {
    pub start: usize,
    pub(super) end: usize,
    pub level: u8,
    pub label: Cow<'a, str>,
    pub(super) source: Cow<'a, str>,
    pub(super) setext: bool,
}

pub(crate) fn heading_boundaries(markdown: &str) -> impl Iterator<Item = HeadingBoundary<'_>> {
    heading_boundaries_with_comments(markdown).0.into_iter()
}

pub(super) fn slice_comment_ranges(
    comments: &[std::ops::Range<usize>],
    start: usize,
    end: usize,
) -> Vec<std::ops::Range<usize>> {
    if comments.is_empty() || start >= end {
        return Vec::new();
    }
    let first = comments.partition_point(|c| c.end <= start);
    comments[first..]
        .iter()
        .take_while(|c| c.start < end)
        .filter_map(|c| {
            let (cs, ce) = (c.start.max(start) - start, c.end.min(end) - start);
            (cs < ce).then_some(cs..ce)
        })
        .collect()
}

pub(super) fn join_gapped_parts<'a>(
    items: impl Iterator<Item = (usize, &'a str)>,
    total_len: usize,
    mark_tail: bool,
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut prev: Option<usize> = None;
    for (idx, text) in items {
        if prev.is_some_and(|p| idx > p + 1) {
            parts.push("[...]");
        }
        parts.push(text);
        prev = Some(idx);
    }
    if mark_tail && prev.is_some_and(|i| i + 1 < total_len) {
        parts.push("[...]");
    }
    parts.join(PART_SEPARATOR)
}

pub(super) fn heading_boundaries_with_comments(
    markdown: &str,
) -> (Vec<HeadingBoundary<'_>>, Vec<std::ops::Range<usize>>) {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let fm_end = cmark::frontmatter_end(markdown);
    let body = &markdown[fm_end..];
    let comments = cmark::html_comment_ranges(markdown);
    let bytes = markdown.as_bytes();
    let mut out: Vec<HeadingBoundary<'_>> = Vec::new();
    let mut container_depth = 0usize;
    let mut c_idx = 0usize;

    for (ev, range) in Parser::new_ext(body, cmark::options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_) | Tag::Item) => container_depth += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item) => {
                container_depth = container_depth.saturating_sub(1);
            }
            Event::Start(Tag::Heading { level, .. }) if container_depth == 0 => {
                let abs_start = fm_end + range.start;
                let start = cmark::line_start_at(markdown, abs_start);
                if out.last().is_some_and(|prev| start < prev.end) {
                    continue;
                }
                while c_idx < comments.len() && comments[c_idx].end <= start {
                    c_idx += 1;
                }
                if comments.get(c_idx).is_some_and(|c| start >= c.start) {
                    continue;
                }
                let mut end = fm_end + range.end;
                end += usize::from(bytes.get(end) == Some(&b'\r'));
                end += usize::from(bytes.get(end) == Some(&b'\n'));
                let raw_no_nl = markdown[start..end].trim_end_matches(['\r', '\n']);
                let local_comments =
                    slice_comment_ranges(&comments, start, start + raw_no_nl.len());
                let has_comment = !local_comments.is_empty();
                let visible = cmark::strip_ranges(raw_no_nl, &local_comments);
                let lvl = level as u8;
                let trimmed_block = visible.trim_start_matches(' ');
                let is_atx = !visible.contains(['\n', '\r'])
                    && visible.len() - trimmed_block.len() <= 3
                    && trimmed_block.starts_with('#');
                let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
                let (label, source, setext) = if is_atx {
                    let Some((_, raw_label)) = atx_heading_label(trimmed_block) else {
                        continue;
                    };
                    if has_comment {
                        let collapsed = collapse(raw_label);
                        let src = format!("{} {collapsed}", "#".repeat(lvl.into()));
                        (Cow::Owned(collapsed), Cow::Owned(src), false)
                    } else {
                        let raw_block = raw_no_nl.trim_start_matches(' ');
                        let (_, lbl) = atx_heading_label(raw_block).unwrap_or((lvl, ""));
                        (Cow::Borrowed(lbl), Cow::Borrowed(raw_block), false)
                    }
                } else {
                    fn line_head(s: &str) -> &str {
                        s.rsplit_once(['\n', '\r']).map_or(s, |(h, _)| h).trim()
                    }
                    let text_part = line_head(&visible);
                    if text_part
                        .strip_prefix('|')
                        .or_else(|| text_part.strip_suffix('|'))
                        .is_some_and(|row| row.contains('|'))
                    {
                        continue;
                    }
                    let label = if has_comment {
                        Cow::Owned(collapse(text_part))
                    } else {
                        Cow::Borrowed(line_head(raw_no_nl))
                    };
                    (label, Cow::Borrowed(""), true)
                };
                out.push(HeadingBoundary {
                    start,
                    end,
                    level: lvl,
                    label,
                    source,
                    setext,
                });
            }
            _ => {}
        }
    }
    (out, comments)
}

pub(super) fn atx_heading_label(block: &str) -> Option<(u8, &str)> {
    if let Some((level, _, label)) = split_atx_heading(block) {
        let prefix = label.trim_end_matches('#');
        let label = if prefix.is_empty() || prefix.ends_with([' ', '\t']) {
            prefix.trim_end()
        } else {
            label
        };
        Some((level, label))
    } else {
        is_empty_atx_heading(block).then(|| (block.trim_end().len() as u8, ""))
    }
}

#[derive(Clone, Copy)]
pub(super) enum TimestampMode {
    Disabled,
    Detect,
    Captions,
}

pub(super) fn split_subblock_ranges(
    body: &str,
    timestamps: TimestampMode,
    is_markdown: bool,
) -> Vec<(usize, usize)> {
    let timestamp = |line: &str| {
        line.strip_prefix('[')
            .and_then(|s| s.split_once("] "))
            .and_then(|(time, _)| time.split_once(':'))
            .is_some_and(|(m, s)| {
                m.len() >= 2
                    && s.len() == 2
                    && m.bytes().chain(s.bytes()).all(|b| b.is_ascii_digit())
                    && s.as_bytes()[0] < b'6'
            })
    };
    let mut cues = 0;
    let transcript = matches!(timestamps, TimestampMode::Captions)
        || matches!(timestamps, TimestampMode::Detect)
            && body.lines().filter(|l| !l.trim().is_empty()).all(|l| {
                cues += 1;
                timestamp(l)
            })
            && cues >= 2;
    let code_blocks = if is_markdown {
        cmark::code_block_ranges_in_slice(body)
    } else {
        Vec::new()
    };
    let mut ranges = Vec::new();
    let mut cur: Option<(usize, usize, bool)> = None;
    let flush = |cur: &mut Option<(usize, usize, bool)>, ranges: &mut Vec<(usize, usize)>| {
        if let Some((s, e, indented)) = cur.take() {
            let slice = &body[s..e];
            let ts = if indented {
                slice.trim_start_matches(['\r', '\n'])
            } else {
                slice.trim_start()
            };
            let trimmed = ts.trim_end();
            if !trimmed.is_empty() {
                let start = s + (slice.len() - ts.len());
                ranges.push((start, start + trimmed.len()));
            }
        }
    };
    let push_line = |cur: &mut Option<(usize, usize, bool)>, s: usize, e: usize, ind: bool| {
        if let Some((_, cur_end, _)) = cur {
            *cur_end = e;
        } else {
            *cur = Some((s, e, ind));
        }
    };
    let mut offset = 0usize;
    for raw_line in body.split_inclusive('\n') {
        let line = raw_line
            .strip_suffix('\n')
            .map_or(raw_line, |l| l.strip_suffix('\r').unwrap_or(l));
        let (line_start, line_end) = (offset, offset + line.len());
        offset += raw_line.len();
        if let Some(span) = is_markdown
            .then(|| cmark::code_block_at(&code_blocks, line_start))
            .flatten()
        {
            if span.is_fenced && line_start == span.open_line_start {
                flush(&mut cur, &mut ranges);
            }
            push_line(&mut cur, line_start, line_end, !span.is_fenced);
            if span.is_fenced && span.is_closed() && line_start == span.close_line_start {
                flush(&mut cur, &mut ranges);
            }
        } else if line.trim().is_empty() {
            flush(&mut cur, &mut ranges);
        } else {
            if transcript && timestamp(line) {
                flush(&mut cur, &mut ranges);
            }
            push_line(&mut cur, line_start, line_end, false);
        }
    }
    flush(&mut cur, &mut ranges);
    ranges
}

pub(super) struct FindOutcome {
    pub content: String,
    pub truncated: bool,
    pub result: FindResult,
}

pub(super) fn is_raw_target_query(q: &str) -> bool {
    q.contains("://")
        || ((q.starts_with('/') || q.starts_with('#'))
            && !q.bytes().all(|b| b == b'/' || b == b'#'))
        || q.contains("](")
}

pub(super) fn collect_doc_ref_labels(text: &str) -> Option<HashSet<String>> {
    let refs = cmark::collect_defined_ref_labels(text);
    (!refs.is_empty()).then_some(refs)
}

pub(super) fn is_md_emphasis_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '\u{2010}'..='\u{2027}'
                | '\u{2030}'..='\u{205E}'
                | '\u{3001}'..='\u{301F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}

fn has_md_markup(text: &str) -> bool {
    text.contains(['\\', '[', '*', '_', '`'])
}

pub(super) fn markdown_inline_visible(
    line: &str,
    strip_emphasis: bool,
    defined_refs: Option<&HashSet<String>>,
) -> String {
    if !has_md_markup(line) {
        return line.to_string();
    }
    cmark::visible_text_with_pieces(line, defined_refs, strip_emphasis, None)
}

fn build_markdown_searchable_with_refs(
    text: &str,
    defined_refs: Option<&HashSet<String>>,
) -> (String, Vec<SearchPiece>) {
    let mut pieces = Vec::new();
    let visible = cmark::visible_text_with_pieces(text, defined_refs, true, Some(&mut pieces));
    (visible, pieces)
}

pub(super) fn markdown_visible_text_cow_with_refs<'a>(
    text: &'a str,
    defined_refs: Option<&HashSet<String>>,
) -> Cow<'a, str> {
    if !has_md_markup(text) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(cmark::visible_text_with_pieces(
        text,
        defined_refs,
        true,
        None,
    ))
}

pub(super) fn markdown_visible_text_cow(text: &str) -> Cow<'_, str> {
    if !has_md_markup(text) {
        return Cow::Borrowed(text);
    }
    let defined_refs = collect_doc_ref_labels(text);
    markdown_visible_text_cow_with_refs(text, defined_refs.as_ref())
}

pub(super) fn fold_case_with_ascii(text: &str) -> (Cow<'_, str>, bool) {
    let ascii = text.is_ascii();
    let folded = if ascii {
        if text.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(text.to_ascii_lowercase())
        } else {
            Cow::Borrowed(text)
        }
    } else {
        Cow::Owned(unicase::UniCase::new(text).to_folded_case())
    };
    (folded, ascii)
}

struct FoldedSourceCursor<'a> {
    ascii: bool,
    folded: &'a str,
    chars: std::str::Chars<'a>,
    src_byte: usize,
    folded_byte: usize,
}

impl<'a> FoldedSourceCursor<'a> {
    fn new(text: &'a str, folded: &'a str, ascii: bool) -> Self {
        Self {
            ascii,
            folded,
            chars: text.chars(),
            src_byte: 0,
            folded_byte: 0,
        }
    }

    fn advance_to(&mut self, target_folded: usize) -> Option<usize> {
        if self.ascii {
            return Some(target_folded);
        }
        let mut utf8_buf = [0u8; 4];
        while self.folded_byte < target_folded {
            let c = self.chars.next()?;
            let clen = c.len_utf8();
            self.src_byte += clen;
            // Full Unicode case folding is idempotent and non-erasing, so when `folded`
            // starts with the exact UTF-8 bytes of `c`, `fold(c) == c` with zero allocation.
            self.folded_byte += if c.is_ascii() {
                1
            } else if self.folded[self.folded_byte..].starts_with(c) {
                clen
            } else {
                unicase::UniCase::new(c.encode_utf8(&mut utf8_buf) as &str)
                    .to_folded_case()
                    .len()
            };
        }
        (self.folded_byte == target_folded).then_some(self.src_byte)
    }
}

enum FoldedStep {
    Break,
    AdvanceEnd,
    AdvanceOne,
}

/// Walk aligned Unicode case-folded matches of `phrase` in `text` via a linear KMP matcher
/// and two monotonic source cursors (strict O(N + M) worst-case even under boundary rejection).
fn for_each_folded_span_in(
    text: &str,
    folded: &str,
    ascii: bool,
    phrase: &str,
    mut on_span: impl FnMut(usize, usize) -> FoldedStep,
) {
    if phrase.is_empty() || text.is_empty() {
        return;
    }
    let (needle, _) = fold_case_with_ascii(phrase);
    let hay = folded.as_bytes();
    let pat = needle.as_bytes();
    if pat.is_empty() || pat.len() > hay.len() {
        return;
    }
    let mut lps = vec![0usize; pat.len()];
    let mut lps_len = 0usize;
    for k in 1..pat.len() {
        while lps_len > 0 && pat[k] != pat[lps_len] {
            lps_len = lps[lps_len - 1];
        }
        if pat[k] == pat[lps_len] {
            lps_len += 1;
            lps[k] = lps_len;
        }
    }
    let mut start_cursor = FoldedSourceCursor::new(text, folded, ascii);
    let mut end_cursor = FoldedSourceCursor::new(text, folded, ascii);
    let first = pat[0];
    let mut i = 0usize;
    let mut j = 0usize;
    while i < hay.len() {
        if j == 0 {
            let Some(rel) = hay[i..].iter().position(|&b| b == first) else {
                break;
            };
            i += rel;
        }
        if hay[i] == pat[j] {
            i += 1;
            j += 1;
            if j == pat.len() {
                let pos = i - pat.len();
                let end_pos = i;
                let (Some(src_start), Some(src_end)) =
                    (start_cursor.advance_to(pos), end_cursor.advance_to(end_pos))
                else {
                    j = lps[j - 1];
                    continue;
                };
                match on_span(src_start, src_end) {
                    FoldedStep::Break => break,
                    FoldedStep::AdvanceEnd => j = 0,
                    FoldedStep::AdvanceOne => j = lps[j - 1],
                }
            }
        } else if j > 0 {
            j = lps[j - 1];
        } else {
            i += 1;
        }
    }
}

fn collect_spans_in(
    text: &str,
    folded: &str,
    ascii: bool,
    phrase: &str,
    stop_after_first: bool,
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for_each_folded_span_in(text, folded, ascii, phrase, |s, e| {
        spans.push((s, e));
        if stop_after_first {
            FoldedStep::Break
        } else {
            FoldedStep::AdvanceEnd
        }
    });
    spans
}

pub(super) fn contains_folded(text: &str, phrase: &str) -> bool {
    if phrase.is_empty() || text.is_empty() {
        return false;
    }
    let (folded, ascii) = fold_case_with_ascii(text);
    !collect_spans_in(text, &folded, ascii, phrase, true).is_empty()
}

#[cfg(test)]
pub(super) fn find_all_folded_spans(text: &str, phrase: &str) -> Vec<(usize, usize)> {
    if phrase.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let (folded, ascii) = fold_case_with_ascii(text);
    collect_spans_in(text, &folded, ascii, phrase, false)
}

fn map_visible_span_to_source(
    pieces: &[SearchPiece],
    text: &str,
    vs: usize,
    ve: usize,
) -> Option<(usize, usize)> {
    if vs >= ve || pieces.is_empty() {
        return None;
    }
    let s_idx = pieces
        .partition_point(|p| p.vis_start <= vs)
        .saturating_sub(1);
    let e_idx = pieces
        .partition_point(|p| p.vis_start < ve)
        .saturating_sub(1);
    let sp = &pieces[s_idx];
    let ep = &pieces[e_idx];
    let src_start = sp.src_start + (vs - sp.vis_start);
    let src_end = ep.src_start + (ve - ep.vis_start);
    (src_start < src_end
        && src_end <= text.len()
        && text.is_char_boundary(src_start)
        && text.is_char_boundary(src_end))
    .then_some((src_start, src_end))
}

pub(super) struct SearchText<'a> {
    source: &'a str,
    is_markdown: bool,
    provided_refs: Option<&'a HashSet<String>>,
    owned_refs: OnceCell<Option<HashSet<String>>>,
    visible: OnceCell<Option<(String, Vec<SearchPiece>)>>,
    folded_raw: OnceCell<(String, bool)>,
    folded_vis: OnceCell<(String, bool)>,
    lower_vis: OnceCell<String>,
}

impl<'a> SearchText<'a> {
    pub(super) fn new(
        source: &'a str,
        is_markdown: bool,
        provided_refs: Option<&'a HashSet<String>>,
    ) -> Self {
        Self {
            source,
            is_markdown,
            provided_refs,
            owned_refs: OnceCell::new(),
            visible: OnceCell::new(),
            folded_raw: OnceCell::new(),
            folded_vis: OnceCell::new(),
            lower_vis: OnceCell::new(),
        }
    }

    pub(super) fn is_markdown(&self) -> bool {
        self.is_markdown
    }

    fn refs(&self) -> Option<&HashSet<String>> {
        if let Some(r) = self.provided_refs {
            return Some(r);
        }
        if !self.is_markdown || !has_md_markup(self.source) {
            return None;
        }
        self.owned_refs
            .get_or_init(|| collect_doc_ref_labels(self.source))
            .as_ref()
    }

    fn visible_data(&self) -> Option<&(String, Vec<SearchPiece>)> {
        self.visible
            .get_or_init(|| {
                if !self.is_markdown || !has_md_markup(self.source) {
                    return None;
                }
                let (vis, pieces) = build_markdown_searchable_with_refs(self.source, self.refs());
                (vis.len() != self.source.len()).then_some((vis, pieces))
            })
            .as_ref()
    }

    fn folded_raw(&self) -> (&str, bool) {
        let (s, ascii) = self.folded_raw.get_or_init(|| {
            let (folded, ascii) = fold_case_with_ascii(self.source);
            (folded.into_owned(), ascii)
        });
        (s.as_str(), *ascii)
    }

    fn folded_visible(&self) -> (&str, bool) {
        if let Some((vis, _)) = self.visible_data() {
            let (s, ascii) = self.folded_vis.get_or_init(|| {
                let (folded, ascii) = fold_case_with_ascii(vis);
                (folded.into_owned(), ascii)
            });
            (s.as_str(), *ascii)
        } else {
            self.folded_raw()
        }
    }

    pub(super) fn lower_visible(&self) -> &str {
        self.lower_vis.get_or_init(|| match self.visible_data() {
            Some((vis, _)) => vis.to_lowercase(),
            None => self.source.to_lowercase(),
        })
    }

    pub(super) fn contains_raw_folded(&self, phrase: &str) -> bool {
        let (folded, ascii) = self.folded_raw();
        !collect_spans_in(self.source, folded, ascii, phrase, true).is_empty()
    }

    fn collect_raw_spans(&self, phrase: &str, stop_after_first: bool) -> Vec<(usize, usize)> {
        let (folded, ascii) = self.folded_raw();
        collect_spans_in(self.source, folded, ascii, phrase, stop_after_first)
    }

    fn find_spans(&self, phrase: &str, stop_after_first: bool) -> Vec<(usize, usize)> {
        if phrase.is_empty() || self.source.is_empty() {
            return Vec::new();
        }
        let Some((visible, pieces)) = self.visible_data() else {
            return self.collect_raw_spans(phrase, stop_after_first);
        };
        let mut out = Vec::new();
        if !pieces.is_empty() {
            let (folded, ascii) = self.folded_visible();
            for_each_folded_span_in(visible, folded, ascii, phrase, |vs, ve| {
                if let Some(span) = map_visible_span_to_source(pieces, self.source, vs, ve) {
                    out.push(span);
                    if stop_after_first {
                        return FoldedStep::Break;
                    }
                }
                FoldedStep::AdvanceEnd
            });
        }
        if stop_after_first && !out.is_empty() {
            return out;
        }
        if is_raw_target_query(phrase) {
            let raw_spans = self.collect_raw_spans(phrase, stop_after_first);
            if raw_spans.is_empty() {
                return out;
            }
            if out.is_empty() {
                return raw_spans;
            }
            out.extend(raw_spans);
            out.sort_unstable();
            out.dedup_by(|next, prev| next.0 < prev.1);
        }
        out
    }

    pub(super) fn find_all(&self, phrase: &str) -> Vec<(usize, usize)> {
        self.find_spans(phrase, false)
    }

    pub(super) fn has_match(&self, query: &str) -> bool {
        let phrase = query.trim();
        !phrase.is_empty() && !self.source.is_empty() && !self.find_spans(phrase, true).is_empty()
    }
}

pub(super) fn has_find_match(text: &str, query: &str, is_markdown: bool) -> bool {
    SearchText::new(text, is_markdown, None).has_match(query)
}

struct CachedVisibleLine {
    line_start: usize,
    line_end: usize,
    visible: Option<(String, Vec<SearchPiece>)>,
}

struct CachedInlineCodeLine {
    line_start: usize,
    line_end: usize,
    spans: Vec<cmark::InlineCodeSpan>,
}

/// Monotonic line-bounds lookup for sorted non-overlapping byte spans, backed by
/// precomputed `pulldown-cmark` code block spans for O(log C) code classification.
pub(super) struct LineBoundsScanner<'a> {
    text: &'a str,
    fm_end: usize,
    last_line_start: usize,
    last_line_end: usize,
    code_blocks: Vec<cmark::CodeBlockSpan>,
    visible_cache: Option<CachedVisibleLine>,
    inline_code_cache: Option<CachedInlineCodeLine>,
}

impl<'a> LineBoundsScanner<'a> {
    pub(super) fn new(text: &'a str, is_markdown: bool) -> Self {
        Self::new_inner(text, is_markdown, true)
    }

    pub(super) fn new_slice(text: &'a str, is_markdown: bool) -> Self {
        Self::new_inner(text, is_markdown, false)
    }

    fn new_inner(text: &'a str, is_markdown: bool, allow_frontmatter: bool) -> Self {
        let (fm_end, code_blocks) = if is_markdown {
            if allow_frontmatter {
                (cmark::frontmatter_end(text), cmark::code_block_ranges(text))
            } else {
                (0, cmark::code_block_ranges_in_slice(text))
            }
        } else {
            (0, Vec::new())
        };
        Self {
            text,
            fm_end,
            last_line_start: 0,
            last_line_end: 0,
            code_blocks,
            visible_cache: None,
            inline_code_cache: None,
        }
    }

    pub(super) fn bounds_for(&mut self, (hit_start, hit_end): (usize, usize)) -> (usize, usize) {
        if self.last_line_end > 0
            && hit_start >= self.last_line_start
            && hit_end <= self.last_line_end
        {
            return (self.last_line_start, self.last_line_end);
        }
        let line_start = if self.last_line_end > 0
            && hit_start >= self.last_line_start
            && hit_start <= self.last_line_end
        {
            self.last_line_start
        } else {
            let from = (self.last_line_end
                + usize::from(self.text.as_bytes().get(self.last_line_end) == Some(&b'\n')))
            .min(hit_start);
            self.text[from..hit_start]
                .rfind('\n')
                .map_or(from, |rel| from + rel + 1)
        };
        let line_end = self.text[hit_end..]
            .find('\n')
            .map_or(self.text.len(), |rel| hit_end + rel);
        self.last_line_start = self.text[hit_start..hit_end]
            .rfind('\n')
            .map_or(line_start, |rel| hit_start + rel + 1);
        self.last_line_end = line_end;
        (line_start, line_end.max(hit_end).min(self.text.len()))
    }

    fn is_code_line_at(&self, line_start: usize) -> bool {
        line_start >= self.fm_end && cmark::code_block_at(&self.code_blocks, line_start).is_some()
    }

    fn inline_code_spans_at(
        &mut self,
        line_start: usize,
        line_end: usize,
    ) -> &[cmark::InlineCodeSpan] {
        let hit = self
            .inline_code_cache
            .as_ref()
            .is_some_and(|c| c.line_start == line_start && c.line_end == line_end);
        if !hit {
            let raw_line = &self.text[line_start..line_end];
            let spans = if raw_line.contains('`') {
                cmark::inline_code_spans(raw_line)
            } else {
                Vec::new()
            };
            self.inline_code_cache = Some(CachedInlineCodeLine {
                line_start,
                line_end,
                spans,
            });
        }
        self.inline_code_cache
            .as_ref()
            .map_or(&[], |c| c.spans.as_slice())
    }

    pub(super) fn visible_line_and_span(
        &mut self,
        line_start: usize,
        line_end: usize,
        rel_s: usize,
        rel_e: usize,
        defined_refs: Option<&HashSet<String>>,
    ) -> Option<(&str, (usize, usize))> {
        if line_start < self.fm_end || self.is_code_line_at(line_start) {
            return None;
        }
        let hit = self
            .visible_cache
            .as_ref()
            .is_some_and(|c| c.line_start == line_start && c.line_end == line_end);
        if !hit {
            let visible = visible_single_line(&self.text[line_start..line_end], defined_refs);
            self.visible_cache = Some(CachedVisibleLine {
                line_start,
                line_end,
                visible,
            });
        }
        let (visible, pieces) = self.visible_cache.as_ref()?.visible.as_ref()?;
        let vis_span = map_source_span_to_visible(pieces, visible, rel_s, rel_e)?;
        Some((visible.as_str(), vis_span))
    }
}

fn visible_single_line(
    raw_line: &str,
    defined_refs: Option<&HashSet<String>>,
) -> Option<(String, Vec<SearchPiece>)> {
    if !has_md_markup(raw_line) {
        return None;
    }
    let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
    let mut pieces = Vec::new();
    let body_vis =
        cmark::visible_text_with_pieces(&raw_line[indent..], defined_refs, true, Some(&mut pieces));
    let mut vis = String::with_capacity(indent + body_vis.len());
    vis.push_str(&raw_line[..indent]);
    vis.push_str(&body_vis);
    if indent > 0 {
        for p in &mut pieces {
            p.vis_start += indent;
            p.src_start += indent;
        }
        pieces.insert(
            0,
            SearchPiece {
                vis_start: 0,
                src_start: 0,
                len: indent,
            },
        );
    }
    (vis.len() < raw_line.len() && !pieces.is_empty()).then_some((vis, pieces))
}

fn map_source_span_to_visible(
    pieces: &[SearchPiece],
    visible: &str,
    rel_s: usize,
    rel_e: usize,
) -> Option<(usize, usize)> {
    if pieces.is_empty() {
        return None;
    }
    let p_s = pieces.partition_point(|p| p.src_start + p.len <= rel_s);
    let p_e = pieces
        .partition_point(|p| p.src_start < rel_e)
        .checked_sub(1)?;
    if p_s > p_e || p_s >= pieces.len() {
        return None;
    }
    let sp = &pieces[p_s];
    let ep = &pieces[p_e];
    let vis_s = sp.vis_start + rel_s.saturating_sub(sp.src_start);
    let vis_e = ep.vis_start + rel_e.saturating_sub(ep.src_start).min(ep.len);
    (vis_s < vis_e
        && vis_e <= visible.len()
        && visible.is_char_boundary(vis_s)
        && visible.is_char_boundary(vis_e)
        && vis_e - vis_s < rel_e.saturating_sub(rel_s))
    .then_some((vis_s, vis_e))
}

/// Return the enclosing fenced code block when `hit` lies inside its body (not on the opener line).
pub(super) fn open_fence_body_at(
    text: &str,
    hit: usize,
    is_markdown: bool,
) -> Option<cmark::CodeBlockSpan> {
    is_markdown
        .then(|| open_fence_info_at(text, hit))
        .flatten()
        .filter(|f| hit >= f.open_line_end)
}

/// Emit a bounded visible-text excerpt when a non-raw Markdown match spans wider than `budget`.
pub(super) fn try_visible_hit_excerpt(
    text: &str,
    span: (usize, usize),
    budget: usize,
    heading: &str,
    append_truncated: bool,
    raw_target_query: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<String> {
    if raw_target_query || span.1.saturating_sub(span.0) <= budget {
        return None;
    }
    visible_markdown_hit_excerpt(text, span, budget, heading, append_truncated, defined_refs)
}

pub(super) fn visible_markdown_hit_excerpt(
    text: &str,
    hit: (usize, usize),
    budget: usize,
    heading: &str,
    append_truncated: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<String> {
    let mut scanner = LineBoundsScanner::new_slice(text, true);
    let (line_start, line_end) = scanner.bounds_for(hit);
    let (vis_line, (vis_s, vis_e)) = scanner.visible_line_and_span(
        line_start,
        line_end,
        hit.0 - line_start,
        hit.1 - line_start,
        defined_refs,
    )?;
    let mut out = String::new();
    if !heading.is_empty()
        && line_start > heading.len()
        && heading.len() + "\n\n[...]\n\n".len() + (vis_e - vis_s) <= budget
    {
        out.push_str(heading);
        out.push_str("\n\n[...]\n\n");
    }
    let rem = budget.saturating_sub(out.len());
    let (excerpt, _, _) = window_snippet_in_line(vis_line, vis_s, vis_e, rem);
    out.push_str(&excerpt);
    if append_truncated {
        let trailing_marker = "\n\n[... truncated]";
        if line_end < text.len() && out.len() + trailing_marker.len() <= budget {
            out.push_str(trailing_marker);
        }
    }
    Some(out)
}

fn window_snippet_in_line(
    raw_line: &str,
    rel_start: usize,
    rel_end: usize,
    max_bytes: usize,
) -> (String, usize, usize) {
    if raw_line.len() <= max_bytes + 64 {
        let line = raw_line.trim();
        if !line.is_empty() && line.len() <= max_bytes {
            return (line.to_string(), 0, raw_line.len());
        }
    }
    let hit_len = rel_end.saturating_sub(rel_start);
    if hit_len >= max_bytes {
        let end = rel_start + raw_line[rel_start..].floor_char_boundary(max_bytes);
        return (raw_line[rel_start..end].trim().to_string(), rel_start, end);
    }
    let room = max_bytes.saturating_sub(6).max(hit_len); // room for two UTF-8 `…`
    let mut win_start =
        raw_line.ceil_char_boundary(rel_start.saturating_sub(room.saturating_sub(hit_len) / 2));
    let mut win_end = raw_line.floor_char_boundary(win_start.saturating_add(room));
    if win_end < rel_end {
        win_end = rel_end;
        win_start = raw_line.ceil_char_boundary(win_end.saturating_sub(room));
    }
    if win_start > 0 {
        if let Some(ws) = raw_line[win_start..rel_start]
            .find(char::is_whitespace)
            .filter(|&ws| ws <= 24)
        {
            win_start = raw_line.ceil_char_boundary(win_start + ws + 1);
        }
    }
    if win_end < raw_line.len() {
        if let Some(ws) = raw_line[rel_end..win_end]
            .rfind(char::is_whitespace)
            .filter(|&ws| win_end - (rel_end + ws) <= 24)
        {
            win_end = rel_end + ws;
        }
    }
    let core = raw_line[win_start..win_end].trim();
    let (pre, suf) = (win_start > 0, win_end < raw_line.len());
    let fit = core.len() + (usize::from(pre) + usize::from(suf)) * '…'.len_utf8() <= max_bytes;
    let (prefix, suffix) = (
        if fit && pre { "…" } else { "" },
        if fit && suf { "…" } else { "" },
    );
    (format!("{prefix}{core}{suffix}"), win_start, win_end)
}

/// Find the matched inline code span containing `rel_start..rel_end` and whether
/// `win_start` straddles any earlier matched inline code span on `line`.
fn inspect_inline_code_for_window(
    spans: &[cmark::InlineCodeSpan],
    rel_start: usize,
    rel_end: usize,
    win_start: usize,
) -> (Option<cmark::InlineCodeSpan>, bool) {
    let s_idx = spans.partition_point(|cs| cs.close_end <= win_start);
    let straddles_win_start = spans.get(s_idx).is_some_and(|cs| cs.open_start < win_start);
    let c_idx = spans.partition_point(|cs| cs.inner_end < rel_end);
    let containing = spans
        .get(c_idx)
        .copied()
        .filter(|cs| rel_start >= cs.inner_start && rel_end <= cs.inner_end);
    (containing, straddles_win_start)
}

/// Collapse whitespace runs to a single space outside matched inline code spans while
/// preserving interior spaces inside inline code spans.
fn collapse_ws_outside_inline_code(s: &str) -> String {
    let trimmed = s.trim();
    let spans = if trimmed.contains('`') {
        cmark::inline_code_spans(trimmed)
    } else {
        Vec::new()
    };
    if spans.is_empty() {
        return trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut cursor = 0usize;
    let push_seg = |seg: &str, dst: &mut String, trailing: bool| {
        let mut need_sp = seg.starts_with(char::is_whitespace);
        for word in seg.split_whitespace() {
            if need_sp && !dst.is_empty() && !dst.ends_with(' ') {
                dst.push(' ');
            }
            dst.push_str(word);
            need_sp = true;
        }
        if trailing && seg.ends_with(char::is_whitespace) && !dst.is_empty() && !dst.ends_with(' ')
        {
            dst.push(' ');
        }
    };
    for cs in spans {
        push_seg(&trimmed[cursor..cs.open_start], &mut out, true);
        out.push_str(&trimmed[cs.open_start..cs.close_end]);
        cursor = cs.close_end;
    }
    push_seg(&trimmed[cursor..], &mut out, false);
    out
}

fn format_find_snippet_line(
    section: Option<&str>,
    snippet: &str,
    is_markdown: bool,
    is_literal: bool,
) -> String {
    let rendered = if is_literal {
        super::format_markdown_inline_code(snippet.trim())
    } else if !is_markdown {
        snippet
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string()
    } else {
        collapse_ws_outside_inline_code(snippet)
    };
    match (section, is_markdown) {
        (Some(sec), true) => format!("\n- **{sec}**: {rendered}"),
        (Some(sec), false) => format!("\n[{sec}] {rendered}"),
        (None, _) => format!("\n- {rendered}"),
    }
}

fn make_find_snippet(
    scanner: &mut LineBoundsScanner<'_>,
    span: (usize, usize),
    max_bytes: usize,
    is_markdown: bool,
    raw_target_query: bool,
    defined_refs: Option<&HashSet<String>>,
) -> (String, usize, bool) {
    let (hit_start, hit_end) = span;
    let (line_start, line_end) = scanner.bounds_for(span);
    if line_start == line_end {
        return (String::new(), line_end, false);
    }
    let rel_start = hit_start.saturating_sub(line_start);
    let rel_end = hit_end
        .saturating_sub(line_start)
        .min(line_end - line_start);
    let is_literal =
        is_markdown && (line_start < scanner.fm_end || scanner.is_code_line_at(line_start));
    if is_markdown
        && !raw_target_query
        && rel_end.saturating_sub(rel_start) >= max_bytes
        && !is_literal
    {
        if let Some((vis_line, (vis_s, vis_e))) =
            scanner.visible_line_and_span(line_start, line_end, rel_start, rel_end, defined_refs)
        {
            let (snippet, _, vis_covered) =
                window_snippet_in_line(vis_line, vis_s, vis_e, max_bytes);
            let covered_end = if vis_covered >= vis_line.len() {
                line_end
            } else {
                hit_end
            };
            return (snippet, covered_end, false);
        }
    }
    let raw_line = &scanner.text[line_start..line_end];
    let (snippet, win_start, rel_covered) =
        window_snippet_in_line(raw_line, rel_start, rel_end, max_bytes);
    if is_markdown && !is_literal && raw_line.contains('`') {
        let spans = scanner.inline_code_spans_at(line_start, line_end);
        let (containing, straddles_win_start) =
            inspect_inline_code_for_window(spans, rel_start, rel_end, win_start);
        if let Some(cs) = containing {
            if win_start > cs.open_start || rel_covered < cs.close_end || straddles_win_start {
                let raw_line = &scanner.text[line_start..line_end];
                let code_inner = &raw_line[cs.inner_start..cs.inner_end];
                let (inner_snippet, _, inner_covered) = window_snippet_in_line(
                    code_inner,
                    rel_start - cs.inner_start,
                    rel_end - cs.inner_start,
                    max_bytes,
                );
                return (
                    inner_snippet,
                    line_start + cs.inner_start + inner_covered,
                    true,
                );
            }
        }
    }
    (snippet, line_start + rel_covered, is_literal)
}

fn trim_and_close_fence(out: &mut String, out_hit_end: usize, budget: usize) -> bool {
    let Some((_, _, f_open_start, _)) = open_fence_at(out, out.len()) else {
        return false;
    };
    if f_open_start >= out_hit_end {
        out.truncate(f_open_start);
        out.truncate(out.trim_end_matches(['\n', ' ']).len());
        return true;
    }
    let closure = super::markdown::fence_closure(out);
    if out.len() + closure.len() <= budget {
        out.push_str(&closure);
        return false;
    }
    let worst = closure.len() + usize::from(!closure.starts_with('\n'));
    let max_prefix = budget.saturating_sub(worst);
    if max_prefix >= out_hit_end {
        out.truncate(out.floor_char_boundary(max_prefix));
        let new_closure = super::markdown::fence_closure(out);
        if out.len() + new_closure.len() <= budget {
            out.push_str(&new_closure);
        }
        return true;
    }
    false
}

fn bounded_single_match_region(
    heading: &str,
    full_text: &str,
    span: (usize, usize),
    budget: usize,
    is_markdown: bool,
    raw_target_query: bool,
    defined_refs: Option<&HashSet<String>>,
) -> String {
    let (prefix, _, copied) = truncate_for_mode_with_source(full_text, budget, is_markdown);
    if copied >= span.1 {
        return prefix;
    }
    if is_markdown {
        if let Some(out) = try_visible_hit_excerpt(
            full_text,
            span,
            budget,
            heading,
            true,
            raw_target_query,
            defined_refs,
        ) {
            return out;
        }
    }
    let (hit_start, hit_end) = span;
    let hit_len = hit_end.saturating_sub(hit_start);
    let open_fence = open_fence_body_at(full_text, hit_start, is_markdown);
    let fence_lines = open_fence.as_ref().map(|f| {
        let body = &full_text[f.open_line_end..f.close_line_start.max(f.open_line_end)];
        standalone_fence_lines(f, body)
    });
    let fence_overhead = fence_lines
        .as_ref()
        .map(|(open, close)| open.len() + 1 + close.len());
    let header_reserve = fence_overhead
        .filter(|&ov| ov + hit_len <= budget)
        .unwrap_or(0);
    let mut out = String::with_capacity(budget.min(full_text.len() + 32));
    if !heading.is_empty()
        && heading.len() + "\n\n[...]\n\n".len() + header_reserve + hit_len < budget
    {
        out.push_str(heading);
        out.push_str("\n\n[...]\n\n");
    }
    let rem_budget = budget.saturating_sub(out.len());
    let (use_fence, fence_reserve) = match fence_overhead {
        Some(ov) if ov + hit_len <= rem_budget => (true, ov),
        _ => (false, 0),
    };
    let trailing_marker = "\n\n[... truncated]";
    let body_budget = rem_budget.saturating_sub(fence_reserve);
    let core_budget = if body_budget > trailing_marker.len() + hit_len + 16 {
        body_budget - trailing_marker.len()
    } else {
        body_budget
    };
    let (min_start, max_end) = match open_fence.as_ref().filter(|_| use_fence) {
        Some(f) => (f.open_line_end, f.close_line_start.max(hit_end)),
        None => (0, full_text.len()),
    };
    let before = core_budget.saturating_sub(hit_len) / 3;
    let mut start = full_text.ceil_char_boundary(hit_start.saturating_sub(before).max(min_start));
    if let Some(nl) = full_text[start..hit_start]
        .find('\n')
        .filter(|&nl| start > 0 && nl <= 80)
    {
        start += nl + 1;
    }
    let mut end = full_text.floor_char_boundary(start.saturating_add(core_budget).min(max_end));
    if end < hit_end {
        end = hit_end;
        start = full_text.ceil_char_boundary(end.saturating_sub(core_budget).max(min_start));
    }
    let snap_floor = hit_end.max(start);
    if end < max_end && end > snap_floor {
        if let Some(nl) = full_text[snap_floor..end].rfind('\n').filter(|&nl| nl > 0) {
            end = snap_floor + nl;
        }
    }
    let end = end.max(start);
    if let Some((open_line, _)) = fence_lines.as_ref().filter(|_| use_fence) {
        out.push_str(open_line);
    }
    let out_hit_end = out.len() + hit_end.saturating_sub(start).min(end - start);
    out.push_str(&full_text[start..end]);
    let rewound = is_markdown && trim_and_close_fence(&mut out, out_hit_end, budget);
    if (end < full_text.len() || rewound) && out.len() + trailing_marker.len() <= budget {
        out.push_str(trailing_marker);
    }
    if !fits_safely(&out, budget, is_markdown) {
        truncate_for_mode(&out, budget, is_markdown).0
    } else {
        out
    }
}

struct FindRegion<'a> {
    raw_label: Option<Cow<'a, str>>,
    heading: &'a str,
    body: &'a str,
    body_start: usize,
    start: usize,
    end: usize,
    level: u8,
    is_heading: bool,
    span_range: std::ops::Range<usize>,
}

impl<'a> FindRegion<'a> {
    fn plain(body: &'a str, body_start: usize, start: usize, end: usize) -> Self {
        Self {
            raw_label: None,
            heading: "",
            body,
            body_start,
            start,
            end,
            level: 0,
            is_heading: false,
            span_range: 0..0,
        }
    }
}

fn trimmed_slice_with_start(content: &str, start: usize, end: usize) -> (&str, usize) {
    let raw = &content[start..end];
    let lead: usize = raw
        .split_inclusive('\n')
        .take_while(|line| line.trim().is_empty())
        .map(str::len)
        .sum();
    if lead >= raw.len() {
        ("", end)
    } else {
        (raw[lead..].trim_end(), start + lead)
    }
}

/// Compute each heading's subtree end index and immediate enclosing heading index
/// in O(R) using a monotonic heading-level stack.
fn compute_heading_hierarchy(regions: &[FindRegion<'_>]) -> (Vec<usize>, Vec<Option<usize>>) {
    let mut subtree_end: Vec<usize> = (0..regions.len()).collect();
    let mut parent: Vec<Option<usize>> = vec![None; regions.len()];
    let mut stack: Vec<usize> = Vec::new();
    let pop_to = |stack: &mut Vec<usize>,
                  subtree_end: &mut [usize],
                  stop: usize,
                  should_pop: &dyn Fn(usize) -> bool| {
        while stack.last().copied().is_some_and(should_pop) {
            subtree_end[stack.pop().unwrap()] = stop;
        }
    };
    for (idx, region) in regions.iter().enumerate() {
        if !region.is_heading {
            pop_to(&mut stack, &mut subtree_end, idx.saturating_sub(1), &|_| {
                true
            });
            continue;
        }
        pop_to(
            &mut stack,
            &mut subtree_end,
            idx.saturating_sub(1),
            &|open| regions[open].level >= region.level,
        );
        parent[idx] = stack.last().copied();
        stack.push(idx);
    }
    if let Some(last_idx) = regions.len().checked_sub(1) {
        pop_to(&mut stack, &mut subtree_end, last_idx, &|_| true);
    }
    (subtree_end, parent)
}

fn enclosing_context_heading(
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    r_idx: usize,
) -> Option<usize> {
    let p_idx = parents.get(r_idx).copied().flatten()?;
    (regions.get(r_idx)?.is_heading
        && regions[p_idx].is_heading
        && regions[p_idx].level >= 2
        && !regions[p_idx].heading.is_empty())
    .then_some(p_idx)
}

fn find_section_label_with_parent(
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    cache: &mut HashMap<usize, Option<(String, usize)>>,
    r_idx: usize,
) -> Option<String> {
    let leaf = normalize_heading_label(regions[r_idx].raw_label.as_deref()?);
    if leaf.is_empty() {
        return None;
    }
    let sep = " > ";
    if let Some(p_idx) = enclosing_context_heading(regions, parents, r_idx) {
        let entry = cache.entry(p_idx).or_insert_with(|| {
            let label = normalize_heading_label(regions[p_idx].raw_label.as_deref()?);
            (!label.is_empty()).then(|| {
                let chars = label.chars().count();
                (label, chars)
            })
        });
        if let Some((parent, p_chars)) = entry.as_ref() {
            if !leaf.starts_with(parent.as_str()) {
                if *p_chars + sep.len() + leaf.chars().count() <= MAX_FIND_SECTION_CHARS {
                    return Some(format!("{parent}{sep}{leaf}"));
                }
                let p_budget = (MAX_FIND_SECTION_CHARS / 2).saturating_sub(sep.len());
                let p_short = truncate_chars(parent, p_budget, true);
                let l_budget = MAX_FIND_SECTION_CHARS
                    .saturating_sub(p_short.chars().count() + sep.len())
                    .max(12);
                return Some(format!(
                    "{p_short}{sep}{}",
                    truncate_chars(&leaf, l_budget, true)
                ));
            }
        }
    }
    Some(truncate_chars(&leaf, MAX_FIND_SECTION_CHARS, true).into_owned())
}

fn join_with_optional_parents<'a>(
    parts: impl Iterator<Item = (usize, usize, &'a str)> + Clone,
    cap: usize,
    regions: &[FindRegion<'_>],
    parents: &[Option<usize>],
    budget: usize,
    is_markdown: bool,
) -> Option<String> {
    let mut with_parents: Vec<&str> = Vec::with_capacity(cap * 2);
    let mut emitted_parents: HashSet<usize> = HashSet::new();
    let mut added_parent = false;
    for (first_r, last_r, part) in parts.clone() {
        if let Some(p_idx) = enclosing_context_heading(regions, parents, first_r) {
            if emitted_parents.insert(p_idx) {
                with_parents.push(regions[p_idx].heading);
                added_parent = true;
            }
        }
        for covered in first_r..=last_r {
            emitted_parents.insert(covered);
        }
        with_parents.push(part);
    }
    let joined_with_parents = with_parents.join("\n\n");
    if fits_safely(&joined_with_parents, budget, is_markdown) {
        return Some(joined_with_parents);
    }
    if !added_parent {
        return None;
    }
    let joined = parts
        .map(|(_, _, part)| part)
        .collect::<Vec<_>>()
        .join("\n\n");
    fits_safely(&joined, budget, is_markdown).then_some(joined)
}

/// Whole-document case-insensitive exact phrase search (`--find`).
#[cfg(test)]
pub(super) fn apply_find(
    content: &str,
    query: &str,
    scope: super::ExtractionScope,
    is_markdown: bool,
    max_bytes: Option<usize>,
    source_truncated: bool,
) -> FindOutcome {
    find_terms(
        content,
        &query.into(),
        &[],
        scope,
        is_markdown,
        max_bytes,
        source_truncated,
    )
}

/// A stretch of text that matched one or more terms.
struct FindHit {
    span: (usize, usize),
    /// Bit `i` is set when term `i` matched here.
    terms: u64,
}

/// One rendered excerpt and the terms it shows.
struct FindExcerpt {
    section: usize,
    snippet: String,
    line: String,
    terms: u64,
}

/// Excerpt indices in the order they earn space: first one for each term, then the rest in
/// document order. The second value is how many lead excerpts there are.
fn excerpt_priority(excerpts: &[FindExcerpt]) -> (Vec<usize>, usize) {
    let mut shown = 0u64;
    let (mut lead, rest): (Vec<usize>, Vec<usize>) = (0..excerpts.len()).partition(|&idx| {
        let adds = excerpts[idx].terms & !shown != 0;
        shown |= excerpts[idx].terms;
        adds
    });
    let leads = lead.len();
    lead.extend(rest);
    (lead, leads)
}

/// Finds every term in `content`. `elsewhere` lists terms the page source holds outside it.
pub(super) fn find_terms(
    content: &str,
    queries: &FindTerms,
    elsewhere: &[String],
    scope: super::ExtractionScope,
    is_markdown: bool,
    max_bytes: Option<usize>,
    source_truncated: bool,
) -> FindOutcome {
    let full_budget = max_bytes.unwrap_or(DEFAULT_FIND_MAX_BYTES);
    let defined_refs = is_markdown
        .then(|| collect_doc_ref_labels(content))
        .flatten();
    let defined_refs = defined_refs.as_ref();
    let search = SearchText::new(content, is_markdown, defined_refs);

    // Search original `content` directly so exact newline semantics are preserved
    // (no synthetic `\n\n` reconstruction between heading and body).
    let mut found: Vec<FindHit> = Vec::new();
    let mut result = FindResult {
        digest: None,
        checked_scope: scope.as_str().to_string(),
        complete: !source_truncated,
        certified_absent: false,
        total_matches: 0,
        expanded: false,
        matches: Vec::new(),
        terms: Vec::with_capacity(queries.count()),
    };
    for (idx, phrase) in queries.iter().enumerate() {
        let spans = search.find_all(phrase);
        let caution = if !spans.is_empty() {
            None
        } else if may_match_as_pattern_in(phrase, &search) {
            Some(FindCaution::PatternSyntax)
        } else {
            elsewhere
                .iter()
                .any(|term| term == phrase)
                .then_some(FindCaution::OutsideScope)
        };
        result.total_matches += spans.len();
        result.terms.push(FindTerm {
            query: phrase.to_string(),
            total_matches: spans.len(),
            certified_absent: false,
            caution,
        });
        let terms = 1u64 << idx.min(63);
        found.extend(spans.into_iter().map(|span| FindHit { span, terms }));
    }
    result.certify();
    found.sort_by_key(|hit| hit.span);
    // Terms can overlap (`list price`, `price`). Each stretch of text is shown once.
    found.dedup_by(|next, kept| {
        let overlaps = next.span.0 < kept.span.1;
        if overlaps {
            kept.span.1 = kept.span.1.max(next.span.1);
            kept.terms |= next.terms;
        }
        overlaps
    });
    let raw_target = |terms: u64| {
        queries
            .iter()
            .enumerate()
            .any(|(idx, phrase)| terms & (1 << idx.min(63)) != 0 && is_raw_target_query(phrase))
    };
    let total_matches = result.total_matches;
    let absence = result.absence_message();

    if found.is_empty() {
        let msg = absence.unwrap_or_default();
        let cut = msg.floor_char_boundary(full_budget.min(msg.len()));
        return FindOutcome {
            truncated: cut < msg.len(),
            content: msg[..cut].to_string(),
            result,
        };
    }

    // Misses lead the reply, where a reader of its first lines sees them. They may use up to
    // half of the budget. Past that the reply only counts them.
    let absent = result.terms.iter().filter(|t| t.total_matches == 0).count();
    let preamble = absence.map(|full| {
        let short = format!("No matches for {absent} of {} phrases.", queries.count());
        [full, short, String::new()]
            .into_iter()
            .map(|text| if text.is_empty() { text } else { text + "\n\n" })
            .find(|text| text.len() <= full_budget / 2)
            .unwrap_or_default()
    });
    let misses_unstated = preamble.as_ref().is_some_and(String::is_empty);
    let preamble = preamble.unwrap_or_default();
    let budget = full_budget - preamble.len();
    let matched_terms: Vec<String> = result
        .terms
        .iter()
        .filter(|term| term.total_matches > 0)
        .map(|term| match queries.count() {
            1 => format!("\"{}\"", term.query),
            _ => format!("\"{}\" ({})", term.query, term.total_matches),
        })
        .collect();
    let matched_terms = match matched_terms.join(", ") {
        long if matched_terms.len() > 1 && long.len() > budget / 4 => {
            format!("{} phrases", matched_terms.len())
        }
        all => all,
    };
    let outcome = |content: String, truncated: bool, expanded: bool, matches| FindOutcome {
        content: if preamble.is_empty() {
            content
        } else {
            format!("{preamble}{content}")
        },
        truncated: truncated || misses_unstated,
        result: FindResult {
            expanded,
            matches,
            ..result
        },
    };
    let mut regions: Vec<FindRegion<'_>> = Vec::new();
    let boundaries = if is_markdown {
        heading_boundaries_with_comments(content).0
    } else {
        Vec::new()
    };
    let plain_region = |end: usize| {
        let (body, body_start) = if is_markdown {
            trimmed_slice_with_start(content, 0, end)
        } else {
            (content, 0)
        };
        FindRegion::plain(body, body_start, 0, end)
    };
    if let Some(first) = boundaries.first() {
        if first.start > 0 {
            regions.push(plain_region(first.start));
        }
    } else {
        regions.push(plain_region(content.len()));
    }
    let mut iter = boundaries.into_iter().peekable();
    while let Some(hb) = iter.next() {
        let end = iter.peek().map_or(content.len(), |n| n.start);
        let (body, body_start) = trimmed_slice_with_start(content, hb.end, end);
        regions.push(FindRegion {
            raw_label: Some(if hb.setext { hb.label } else { hb.source }),
            heading: content[hb.start..hb.end].trim_end_matches(['\r', '\n']),
            body,
            body_start,
            start: hb.start,
            end,
            level: hb.level,
            is_heading: true,
            span_range: 0..0,
        });
    }

    // Map each hit's index into its enclosing region in O(M + R) without per-region Vecs.
    let mut r_cursor = 0usize;
    for (s_idx, hit) in found.iter().enumerate() {
        while r_cursor + 1 < regions.len() && regions[r_cursor + 1].start <= hit.span.0 {
            r_cursor += 1;
        }
        let range = &mut regions[r_cursor].span_range;
        *range = if range.start == range.end {
            s_idx..s_idx + 1
        } else {
            range.start..s_idx + 1
        };
    }

    let region_slice = |r_start: usize, r_end: usize, min_end: usize| -> &str {
        let raw = &content[r_start..r_end];
        &raw[..raw
            .trim_end()
            .len()
            .max(min_end.saturating_sub(r_start))
            .min(raw.len())]
    };

    let (subtree_ends, parents) = compute_heading_hierarchy(&regions);
    let mut label_cache: HashMap<usize, Option<(String, usize)>> = HashMap::new();
    let mut scanner = LineBoundsScanner::new(content, is_markdown);

    if let [only] = found.as_slice() {
        let raw_target_query = raw_target(only.terms);
        let r_idx = regions
            .iter()
            .position(|r| !r.span_range.is_empty())
            .expect("one hit guarantees a matching region");
        let span = only.span;
        let (snippet, _, _) = make_find_snippet(
            &mut scanner,
            span,
            MAX_FIND_SNIPPET_BYTES,
            is_markdown,
            raw_target_query,
            defined_refs,
        );
        let single_match = FindMatch {
            section: find_section_label_with_parent(&regions, &parents, &mut label_cache, r_idx),
            snippet,
        };
        let mut last_r = if regions[r_idx].is_heading && regions[r_idx].body.is_empty() {
            subtree_ends[r_idx]
        } else {
            r_idx
        };
        while regions[last_r].end < span.1 && last_r + 1 < regions.len() {
            last_r += 1;
        }
        let slice_start = regions[r_idx].start;
        let expanded_text = region_slice(slice_start, regions[last_r].end, span.1);
        let rel_span = (span.0 - slice_start, span.1 - slice_start);
        if let Some(joined) = join_with_optional_parents(
            std::iter::once((r_idx, last_r, expanded_text)),
            1,
            &regions,
            &parents,
            budget,
            is_markdown,
        ) {
            return outcome(joined, false, true, vec![single_match]);
        }
        let trimmed = bounded_single_match_region(
            regions[r_idx].heading,
            expanded_text,
            rel_span,
            budget,
            is_markdown,
            raw_target_query,
            defined_refs,
        );
        return outcome(trimmed, true, false, vec![single_match]);
    }

    // Several hits: build bounded deduplicated section-anchored snippets in document order.
    let matching_region_indices: Vec<usize> = regions
        .iter()
        .enumerate()
        .filter_map(|(idx, r)| (!r.span_range.is_empty()).then_some(idx))
        .collect();
    // Normalize heading labels lazily ONLY for matching regions.
    let matching_sections: Vec<Option<String>> = matching_region_indices
        .iter()
        .map(|&idx| find_section_label_with_parent(&regions, &parents, &mut label_cache, idx))
        .collect();

    // Count matching named sections by region index so duplicate heading names count distinctly.
    let named_section_count = matching_sections.iter().filter(|s| s.is_some()).count();
    let header = if named_section_count > 0 {
        format!(
            "Found {total_matches} matches for {matched_terms} across {named_section_count} section(s):"
        )
    } else {
        format!("Found {total_matches} matches for {matched_terms}:")
    };

    let mut excerpts: Vec<FindExcerpt> = Vec::new();
    // Deduplicate by region index (not normalized heading string) so duplicate heading names
    // (e.g. two `## Details` sections) preserve distinct snippets.
    let mut seen_snippets: HashMap<(usize, String, bool), usize> = HashMap::new();
    let mut unseen_terms = found.iter().fold(0u64, |all, hit| all | hit.terms);
    let mut est_snippet_bytes = header.len().saturating_add(1);
    let mut snippets_capped = false;
    'snippet_build: for (m_pos, (&r_idx, section_label)) in matching_region_indices
        .iter()
        .zip(&matching_sections)
        .enumerate()
    {
        let mut last_covered_end = 0usize;
        let mut covering = 0usize;
        for &FindHit { span, terms } in &found[regions[r_idx].span_range.clone()] {
            if span.1 <= last_covered_end {
                excerpts[covering].terms |= terms;
                unseen_terms &= !terms;
                continue;
            }
            if excerpts.len() >= MAX_FIND_RESULT_MATCHES && est_snippet_bytes > budget {
                snippets_capped = true;
                if unseen_terms == 0 {
                    break 'snippet_build;
                }
                if terms & unseen_terms == 0 {
                    continue;
                }
            }
            unseen_terms &= !terms;
            let (snippet, covered_end, is_literal) = make_find_snippet(
                &mut scanner,
                span,
                MAX_FIND_SNIPPET_BYTES,
                is_markdown,
                raw_target(terms),
                defined_refs,
            );
            last_covered_end = last_covered_end.max(covered_end);
            covering = *seen_snippets
                .entry((r_idx, snippet.clone(), is_literal))
                .or_insert(excerpts.len());
            if covering < excerpts.len() {
                excerpts[covering].terms |= terms;
                continue;
            }
            let line = format_find_snippet_line(
                section_label.as_deref(),
                &snippet,
                is_markdown,
                is_literal,
            );
            est_snippet_bytes = est_snippet_bytes.saturating_add(line.len());
            excerpts.push(FindExcerpt {
                section: m_pos,
                snippet,
                line,
                terms,
            });
        }
    }

    // 1) Try returning all unique matching sections in document order in O(R + M).
    let (mut section_intervals, mut section_bytes, mut sections_fit) = (Vec::new(), 0usize, true);
    let mut flush_interval = |f: usize, l: usize, me: usize| -> bool {
        let part = region_slice(regions[f].start, regions[l].end, me);
        section_bytes = section_bytes
            .saturating_add(usize::from(!section_intervals.is_empty()) * 2 + part.len());
        (section_bytes <= budget)
            .then(|| section_intervals.push((f, l, part)))
            .is_some()
    };
    let mut current: Option<(usize, usize, usize)> = None;
    for (m_pos, &r_idx) in matching_region_indices.iter().enumerate() {
        let region = &regions[r_idx];
        let max_hit_end = found[region.span_range.end - 1].span.1;
        let mut last_r = if region.is_heading
            && region.body.is_empty()
            && !matching_region_indices
                .get(m_pos + 1)
                .is_some_and(|&next_r| next_r <= subtree_ends[r_idx])
        {
            subtree_ends[r_idx]
        } else {
            r_idx
        };
        if regions[last_r].end < max_hit_end {
            last_r = regions
                .partition_point(|r| r.end < max_hit_end)
                .min(regions.len() - 1);
        }
        if let Some((_, cur_last, cur_min_end)) = current.as_mut().filter(|c| r_idx <= c.1) {
            *cur_last = (*cur_last).max(last_r);
            *cur_min_end = (*cur_min_end).max(max_hit_end);
        } else if let Some((f, l, me)) = current.replace((r_idx, last_r, max_hit_end)) {
            if !flush_interval(f, l, me) {
                sections_fit = false;
                current = None;
                break;
            }
        }
    }
    if let Some((f, l, me)) = current.filter(|_| sections_fit) {
        sections_fit = flush_interval(f, l, me);
    }
    let (priority, leads) = excerpt_priority(&excerpts);
    let as_matches = |chosen: &[usize]| -> Vec<FindMatch> {
        let mut listed: Vec<usize> = chosen
            .iter()
            .copied()
            .take(MAX_FIND_RESULT_MATCHES)
            .collect();
        listed.sort_unstable();
        listed
            .into_iter()
            .map(|idx| FindMatch {
                section: matching_sections[excerpts[idx].section].clone(),
                snippet: excerpts[idx].snippet.clone(),
            })
            .collect()
    };

    if sections_fit {
        if let Some(joined_sections) = join_with_optional_parents(
            section_intervals.iter().copied(),
            section_intervals.len(),
            &regions,
            &parents,
            budget,
            is_markdown,
        ) {
            return outcome(joined_sections, false, true, as_matches(&priority));
        }
    }

    // 2) Try returning all unique matching subblocks in O(blocks + spans) by intersecting
    //    subblock byte ranges against the already-computed global `found` slice.
    let mut block_parts: Vec<(usize, String)> = Vec::new();
    let mut block_bytes = 0usize;
    let mut blocks_fit = true;
    'blocks: for &r_idx in &matching_region_indices {
        let region = &regions[r_idx];
        let heading_end = region.start + region.heading.len();
        let ranges = if region.body.is_empty() {
            Vec::new()
        } else {
            split_subblock_ranges(region.body, TimestampMode::Detect, is_markdown)
        };
        let (mut chosen, mut b_idx) = (Vec::new(), 0usize);
        for hit in &found[region.span_range.clone()] {
            if hit.span.1 <= heading_end {
                continue;
            }
            while b_idx < ranges.len() && region.body_start + ranges[b_idx].1 <= hit.span.0 {
                b_idx += 1;
            }
            if let Some(&(bs, be)) = ranges.get(b_idx) {
                if hit.span.0 >= region.body_start + bs && hit.span.1 <= region.body_start + be {
                    if chosen.last().copied() != Some(b_idx) {
                        chosen.push(b_idx);
                    }
                    continue;
                }
            }
            blocks_fit = false;
            break 'blocks;
        }
        let body_part = join_gapped_parts(
            chosen
                .iter()
                .map(|&i| (i, &region.body[ranges[i].0..ranges[i].1])),
            ranges.len(),
            false,
        );
        let part = match (region.heading.is_empty(), body_part.is_empty()) {
            (true, true) => continue,
            (false, true) => region.heading.to_owned(),
            (true, false) => body_part,
            (false, false) => format!("{}{PART_SEPARATOR}{body_part}", region.heading),
        };
        block_bytes =
            block_bytes.saturating_add(usize::from(!block_parts.is_empty()) * 2 + part.len());
        if block_bytes > budget {
            blocks_fit = false;
            break;
        }
        block_parts.push((r_idx, part));
    }
    if blocks_fit && !block_parts.is_empty() {
        if let Some(joined_blocks) = join_with_optional_parents(
            block_parts
                .iter()
                .map(|(r_idx, part)| (*r_idx, *r_idx, part.as_str())),
            block_parts.len(),
            &regions,
            &parents,
            budget,
            is_markdown,
        ) {
            return outcome(joined_blocks, false, true, as_matches(&priority));
        }
    }

    // 3) Snippet fallback bounded by budget with exact total_matches header.
    let total_dedup = excerpts.len();

    if header.len() >= budget {
        let cut = floor_char_boundary(&header, budget);
        return outcome(header[..cut].to_string(), true, false, Vec::new());
    }

    let mut out = header;
    out.push('\n');
    let header_end = out.len();

    let total_dedup_label = if snippets_capped {
        format!("{total_dedup}+")
    } else {
        total_dedup.to_string()
    };
    let footer_for = |shown: usize| -> String {
        let (open, close) = if is_markdown { ("_", "._") } else { ("[", "]") };
        format!("\n{open}Showing {shown} of {total_dedup_label} snippets ({total_matches} total matches; truncated to {full_budget} bytes){close}")
    };
    let (mut chosen, mut used, mut truncated) = (Vec::new(), header_end, snippets_capped);
    for (rank, &idx) in priority.iter().enumerate() {
        let len = excerpts[idx].line.len();
        if used + len > budget {
            truncated = true;
            if leads > 1 && rank < leads {
                continue; // A long excerpt for one term leaves room to try the next term's.
            }
            break;
        }
        used += len;
        chosen.push(idx);
    }
    let kept = if leads > 1 { leads } else { 0 }; // One excerpt per term beats the footer.
    let mut footer = String::new();
    if truncated && header_end + footer_for(0).len() <= budget {
        footer = footer_for(chosen.len());
        while used + footer.len() > budget && chosen.len() > kept {
            used -= excerpts[chosen.pop().unwrap()].line.len();
            footer = footer_for(chosen.len());
        }
        if used + footer.len() > budget {
            footer.clear();
        }
    }
    let matches = as_matches(&chosen);
    chosen.sort_unstable();
    for idx in chosen {
        out.push_str(&excerpts[idx].line);
    }
    out.push_str(&footer);
    outcome(out, truncated, false, matches)
}

fn scan_literal_in(
    text: &str,
    folded: &str,
    ascii: bool,
    phrase: &str,
    mut accept: impl FnMut(usize, usize) -> bool,
) -> Option<(usize, usize)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let unsegmented = !phrase.contains('.') && phrase.chars().any(is_unsegmented_script);
    let raw_target = is_raw_target_query(phrase);
    let (check_left, check_right) = (
        !raw_target || phrase.starts_with(word),
        !raw_target || phrase.ends_with(word),
    );
    let mut found = None;
    for_each_folded_span_in(text, folded, ascii, phrase, |start, end| {
        let valid = unsegmented || {
            let (before, after) = (&text[..start], &text[end..]);
            let dotted_neighbor = (phrase.contains('.') || numbered_version(phrase))
                && ((phrase.starts_with(|c: char| c.is_ascii_digit())
                    && before.ends_with(['-', '+']))
                    || (check_left
                        && before
                            .strip_suffix(['.', '-'])
                            .is_some_and(|s| s.ends_with(word)))
                    || (check_right
                        && after
                            .strip_prefix(['.', '-'])
                            .is_some_and(|s| s.starts_with(word))));
            (!check_left || !before.ends_with(word))
                && (!check_right || !after.starts_with(word))
                && !dotted_neighbor
        };
        if valid && accept(start, end) {
            found = Some((start, end));
            FoldedStep::Break
        } else {
            FoldedStep::AdvanceOne
        }
    });
    found
}

fn scan_markdown_visible_or_raw(
    text: &str,
    phrase: &str,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
    lazy_refs: bool,
    mut accept: impl FnMut(usize, usize) -> bool,
) -> Option<(usize, usize)> {
    if phrase.is_empty() || text.is_empty() {
        return None;
    }
    let scan = |h: &str, f: &mut dyn FnMut(usize, usize) -> bool| {
        let (folded, ascii) = fold_case_with_ascii(h);
        scan_literal_in(h, &folded, ascii, phrase, f)
    };
    if !is_markdown || !has_md_markup(text) {
        return scan(text, &mut accept);
    }
    let owned_refs = lazy_refs.then(|| collect_doc_ref_labels(text)).flatten();
    let refs = if lazy_refs {
        owned_refs.as_ref()
    } else {
        defined_refs
    };
    let (visible, pieces) = build_markdown_searchable_with_refs(text, refs);
    if visible.len() == text.len() {
        return scan(text, &mut accept);
    }
    let mut saw_vis = false;
    let vis_hit = scan(&visible, &mut |vs, ve| {
        let Some((s, e)) = map_visible_span_to_source(&pieces, text, vs, ve) else {
            return false;
        };
        saw_vis = true;
        accept(s, e)
    })
    .and_then(|(vs, ve)| map_visible_span_to_source(&pieces, text, vs, ve));
    if vis_hit.is_some() || saw_vis || !is_raw_target_query(phrase) {
        return vis_hit;
    }
    scan(text, &mut accept)
}

pub(crate) fn find_phrase_span(
    text: &str,
    phrase: &str,
    accept: impl FnMut(usize, usize) -> bool,
) -> Option<(usize, usize)> {
    scan_markdown_visible_or_raw(text, phrase, true, None, true, accept)
}

#[cfg(test)]
pub(crate) fn phrase_span(text: &str, phrase: Option<&str>) -> Option<(usize, usize)> {
    phrase_span_for_mode(text, phrase, true)
}

pub(super) fn phrase_span_for_mode(
    text: &str,
    phrase: Option<&str>,
    is_markdown: bool,
) -> Option<(usize, usize)> {
    let defined_refs = is_markdown.then(|| collect_doc_ref_labels(text)).flatten();
    phrase_span_for_mode_with_refs(text, phrase, is_markdown, defined_refs.as_ref())
}

pub(super) fn phrase_span_for_mode_with_refs(
    text: &str,
    phrase: Option<&str>,
    is_markdown: bool,
    defined_refs: Option<&HashSet<String>>,
) -> Option<(usize, usize)> {
    scan_markdown_visible_or_raw(text, phrase?, is_markdown, defined_refs, false, |_, _| true)
}

pub(super) fn literal_span_in(
    text: &str,
    folded: &str,
    ascii: bool,
    phrase: &str,
) -> Option<(usize, usize)> {
    scan_literal_in(text, folded, ascii, phrase, |_, _| true)
}

pub(super) fn literal_span(text: &str, phrase: &str) -> Option<(usize, usize)> {
    if phrase.is_empty() || text.is_empty() {
        return None;
    }
    let (folded, ascii) = fold_case_with_ascii(text);
    literal_span_in(text, &folded, ascii, phrase)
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
